//! Asking about CI from a terminal or an agent: `mek run`, `mek pr` and `mek mcp`
//! (docs/cli.md).
//!
//! - [`OPERATIONS`] has every question once. [`Command`] makes the command line from it, and [`mcp`]
//!   the tools.
//! - [`Backend`] is a server that answers: [`GitHub`], at its three kinds of address, and [`Mek`], which
//!   can't answer anything yet and says so.
//! - [`Target`] is the server and repository a question is about, and [`Token::find`] the token for that
//!   server. A token goes to its own server only.
//! - [`Text`] is what strangers wrote, made safe to show.
//! - [`stack`] is a branch's change requests, one per commit, and how they restack and land.
//!
//! This crate knows nothing of mek's server, so a program can have one without the other.

mod answer;
mod backend;
mod budget;
mod change;
pub mod daemon;
mod error;
#[cfg(any(test, feature = "fake"))]
pub mod fake;
mod github;
pub mod hook;
mod host;
pub mod hosts;
mod log;
pub mod mcp;
mod model;
mod private;
pub mod stack;
mod table;
mod text;
mod time;
mod token;
mod wait;

pub use answer::{Answer, ChangeView, ChecksView, LogView, RunView, RunsView, Waiting, WhyView};
pub use backend::{Backend, BoxFut, Mek};
pub use budget::Budget;
pub use change::Writes;
pub use error::Error;
pub use github::GitHub;
pub use host::{Asked, Host, Machine, Repository, Surroundings, Target, mek_server};
pub use log::FirstError;
pub use mek_ux::wire::github_number;
pub use model::{Check, Checks, Filter, Job, Quota, Run, Runs, State, Verdict};
pub use table::{Context, Kind, Limits, Need, OPERATIONS, Operation, Param, Safety};
pub use text::Text;
pub use token::{MekToken, Token};
pub use wait::Sleep;

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Map, Value};
use std::io::Write;
use std::sync::Arc;

/// A command of this crate, for a clap enum to hold with `#[command(flatten)]`.
pub enum Command {
    Ask(Question),
    Mcp(Asked),
}

/// An operation with its parameters.
pub struct Question {
    operation: &'static Operation,
    params: Map<String, Value>,
    /// What `--json` names.
    fields: Option<Vec<String>>,
    asked: Asked,
}

const MCP: &str = "mcp";

fn arg(param: &Param) -> Arg {
    let kind = param.kind;
    let arg = Arg::new(param.name).help(param.help).value_parser(move |text: &str| kind.read(text)).value_name(match kind {
        Kind::Number if param.need == Need::Always => "ID",
        Kind::Number => "N",
        Kind::GitHub => "gh-N",
        Kind::Text | Kind::Repository => "NAME",
        Kind::Commit => "SHA",
        Kind::Seconds => "TIME",
        Kind::Switch => "",
    });
    let arg = if kind == Kind::Switch { arg.action(ArgAction::SetTrue) } else { arg };
    if param.need == Need::Always { arg.required(true) } else { arg.long(param.name) }
}

fn where_to_ask(command: clap::Command) -> clap::Command {
    command
        .arg(
            Arg::new("repo")
                .long("repo")
                .short('R')
                .value_name("[HOST/]OWNER/NAME")
                .help("The repository. Default: GH_REPO, else the git remote"),
        )
        .arg(
            Arg::new("host")
                .long("host")
                .value_name("HOST")
                .help("github.com, an Enterprise host or mek. Default: GH_HOST, else the git remote"),
        )
}

fn subcommand(operation: &'static Operation) -> clap::Command {
    let json = Arg::new("json")
        .long("json")
        .value_name("FIELDS")
        .value_delimiter(',')
        .value_parser(clap::builder::PossibleValuesParser::new(operation.fields.iter().copied()))
        .action(ArgAction::Append)
        .help("Print these fields as JSON, separated by commas");
    where_to_ask(clap::Command::new(operation.command.1).about(operation.about()).args(operation.params.iter().map(arg)).arg(json))
}

impl clap::Subcommand for Command {
    fn augment_subcommands(command: clap::Command) -> clap::Command {
        let groups = table::GROUPS.iter().map(|(name, about)| {
            let operations = OPERATIONS.iter().filter(|operation| operation.command.0 == *name);
            clap::Command::new(*name)
                .about(table::group_about(name, about))
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommands(operations.map(subcommand))
        });
        let mcp = clap::Command::new(MCP).about("Serve the same to an agent, over stdin and stdout (MCP)");
        command.subcommands(groups).subcommand(where_to_ask(mcp))
    }

    fn augment_subcommands_for_update(command: clap::Command) -> clap::Command {
        Self::augment_subcommands(command)
    }

    fn has_subcommand(name: &str) -> bool {
        name == MCP || table::GROUPS.iter().any(|(group, _)| *group == name)
    }
}

impl clap::FromArgMatches for Command {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Command, clap::Error> {
        let asked = |m: &ArgMatches| Asked { host: m.get_one::<String>("host").cloned(), repo: m.get_one::<String>("repo").cloned() };
        match matches.subcommand() {
            Some((MCP, mcp)) => Ok(Command::Mcp(asked(mcp))),
            Some((group, inner)) => {
                let (verb, inner) = inner.subcommand().ok_or_else(|| clap::Error::new(clap::error::ErrorKind::MissingSubcommand))?;
                let operation = OPERATIONS
                    .iter()
                    .find(|operation| operation.command == (group, verb))
                    .ok_or_else(|| clap::Error::new(clap::error::ErrorKind::InvalidSubcommand))?;
                let given = |p: &Param| Some((p.name.to_owned(), inner.get_one::<Value>(p.name)?.clone()));
                Ok(Command::Ask(Question {
                    operation,
                    params: operation.params.iter().filter_map(given).collect(),
                    fields: inner.get_many::<String>("json").map(|fields| fields.cloned().collect()),
                    asked: asked(inner),
                }))
            }
            None => Err(clap::Error::new(clap::error::ErrorKind::MissingSubcommand)),
        }
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

/// The context for what was `asked`, with the token of its host.
pub fn connect(
    asked: &Asked,
    around: &dyn Surroundings,
    limits: Limits,
    budget: Option<Arc<Budget>>,
    progress: impl Fn(&str) + Send + Sync + 'static,
) -> Result<Context, Error> {
    let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::System);
    let target = Target::choose(asked, around)?;
    let mek = Arc::new(Mek::of(around));
    let backend: Arc<dyn Backend> = match target.host.kind {
        host::Kind::Mek => mek.clone(),
        _ => Arc::new(
            GitHub::new(&target.host, Token::find(&target.host, around)?, trust(around)?, clock.clone())?.counted_in(budget.clone()),
        ),
    };
    let sleeper = Arc::new(mek_client::TokioSleeper);
    Ok(Context { backend, mek, repo: target.repo, clock, sleeper, limits, progress: Arc::new(progress), writes: None, budget })
}

/// The pull request of a branch.
#[derive(Clone, Debug)]
pub struct BranchPull {
    pub number: u64,
    pub title: Text,
    /// The branch it goes to.
    pub base: Text,
    /// Whether mek runs its jobs: it goes to the default branch, or to a layer of a stack on it.
    pub tested: bool,
}

/// The one open pull request of `repository` (`OWNER/NAME`) from `branch` at the remote `url`, which has to be that
/// repository: another's branch may have the same name. Its host is asked, with the token that `mek pr` would use.
///
/// # Errors
/// The remote is another repository, there is no pull request or more than one, or GitHub didn't say.
pub async fn pull_of_branch(repository: &str, url: &str, branch: &str, around: &dyn Surroundings) -> Result<BranchPull, Error> {
    // The URL isn't shown: it may have a password in it.
    let Some((host, _)) = host::from_url(url).filter(|(_, pushed)| pushed.to_string().eq_ignore_ascii_case(repository)) else {
        let text = format!("this branch's pushes don't go to {repository}, so mek can't tell its pull request: name it with --pr gh-N");
        return Err(Error::Usage(text));
    };
    let target = Target::choose(&Asked { host: Some(host.to_string()), repo: Some(repository.to_owned()) }, around)?;
    let Some(repo) = target.repo.as_ref().filter(|_| target.host.kind != host::Kind::Mek) else {
        return Err(Error::Usage("only GitHub says which pull request a branch has: name it with --pr gh-N".to_owned()));
    };
    let clock: mek_core::clock::SharedClock = Arc::new(mek_core::clock::System);
    GitHub::new(&target.host, Token::find(&target.host, around)?, trust(around)?, clock)?.pull_of(repo, branch).await
}

/// The public certificate authorities, and those in the file `SSL_CERT_FILE` names: an Enterprise Server
/// often has a certificate of its company's own.
fn trust(around: &dyn Surroundings) -> Result<mek_tls::Trust, Error> {
    let Some(path) = around.var("SSL_CERT_FILE") else { return Ok(mek_tls::Trust::WebPki) };
    let pem = std::fs::read(&path).map_err(|e| Error::Usage(format!("SSL_CERT_FILE: {e}")))?;
    let authorities = mek_tls::certs_from_pem(&pem, "SSL_CERT_FILE").map_err(|e| Error::Usage(e.to_string()))?;
    Ok(mek_tls::Trust::WebPkiPlus(authorities))
}

/// Runs a command and gives the program's exit code. The answer goes to stdout, everything else to
/// stderr.
pub async fn run(command: Command) -> u8 {
    let done = match command {
        Command::Ask(question) => ask(question, &Machine).await,
        Command::Mcp(asked) => {
            // Outlives a connection, so that signing in again doesn't start it anew.
            let budget = Arc::new(Budget::new(Arc::new(mek_core::clock::System)));
            let connect = move || connect(&asked, &Machine, Limits::TOOL, Some(budget.clone()), |_| ());
            let server = mcp::Server::new(OPERATIONS, Box::new(connect), Arc::new(mek_client::TokioSleeper), Writes::of_user(&Machine));
            let served = server.serve(tokio::io::stdin(), tokio::io::stdout()).await;
            Ok(served.map_or_else(|e| print_failed(&e), |()| 0))
        }
    };
    done.unwrap_or_else(|e| {
        eprintln!("mek: {e}");
        e.exit()
    })
}

/// Variables that agents were seen to set for the commands they run, whose shell can have a terminal. An agent
/// that isn't here counts as a person if its shell has a terminal.
const AGENTS: &[&str] = &["AI_AGENT", "CLAUDE_CODE_CHILD_SESSION", "CODEX_CI", "GEMINI_CLI"];

/// Agents have shells too, so who asks from one, or without a terminal, has their limits and is counted with
/// them.
fn writes(around: &dyn Surroundings) -> Option<Arc<Writes>> {
    let person =
        around.terminal() && !AGENTS.iter().filter_map(|name| around.var(name)).any(|value| !matches!(&*value, "" | "0" | "false"));
    (!person).then(|| Arc::new(Writes::of_user(around)))
}

async fn ask(question: Question, around: &dyn Surroundings) -> Result<u8, Error> {
    let writes = writes(around);
    question.operation.before_sign_in(writes.is_some())?;
    // Issues, settings, sessions, trust, vouches and mek's view of a repository live on mek's own server, so asking for
    // them needs no GitHub token.
    let mut asked = question.asked.clone();
    if matches!(question.operation.command.0, "issue" | "repo" | "settings" | "session" | "transfer" | "trust" | "vouch")
        && asked.host.is_none()
    {
        asked.host = Some("mek".to_owned());
    }
    let mut ctx = connect(&asked, around, Limits::TERMINAL, None, |doing| eprintln!("{doing}"))?;
    ctx.writes = writes;
    let answer = question.operation.call(&ctx, question.params).await?;
    let text = match &question.fields {
        Some(fields) => format!("{:#}\n", answer.pick(fields)),
        None => answer.text(ctx.clock.unix().as_secs()),
    };
    if question.fields.is_none() && matches!(&answer, Answer::Runs(view) if view.runs.more) {
        eprintln!("There are older runs: --limit shows more.");
    }
    let mut out = std::io::stdout().lock();
    Ok(match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        // Nobody reads it, but `mek run wait 7 | head` still asks whether the run is green.
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => print_failed(&e),
        _ => answer.exit(),
    })
}

/// A reader that has gone isn't a failure.
fn print_failed(error: &std::io::Error) -> u8 {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        return 0;
    }
    eprintln!("mek: writing the answer: {error}");
    3
}

#[cfg(test)]
mod tests;
