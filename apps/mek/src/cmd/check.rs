//! `mek check`: a pipeline's platform-neutral jobs, run on this machine before the push (#430; docs/cli.md, "Before the
//! push"). Each that passes is signed with the user's reseetz key, kept in the git directory for the next `mek check`,
//! and, with `--pr`, sent to mek, whose run of that pull request takes it where the inputs are the same.
//!
//! The files are the worktree's tracked ones merged with the branch they go to, as mek tests them, in a directory of their
//! own: a job never sees what is untracked, and never writes in the worktree. An answer is signed only when the job's
//! tools have the versions of mek's machines.

mod children;
mod ran;
mod send;
mod tree;

use anyhow::Context as _;
use children::{Children, End, EndsAll};
use mek_github::local::{Neutral, Planned};
use mek_server::local_key::{LocalKey, Passed};
use ran::{Ended, Place, kit_of, run_job};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Run the pipeline's checks that answer the same on every machine, and let the push take the answers.
///
/// Reads `mek/pull-request.js` and runs the `format`, `goFormat`, `shellLint` and `textLint` jobs it calls for. It starts
/// only rustfmt and cargo metadata, gofmt, shellcheck, shfmt, actionlint, zizmor, yamllint, typos and lychee from your
/// PATH, and no script of the repository. They run as you, with your network and without your environment.
///
/// It checks your tracked files, committed or not, merged with the branch they go to as you last fetched it. Untracked
/// files are left out.
///
/// With --pr, each pass is signed with your reseetz key and sent to mek. mek takes it for that pull request alone, when
/// your key is one it lists, the repository's `trust` setting is `local`, and the push has the same files on the same
/// main. Main runs every job itself. Before it runs a job, it asks mek whether it would take the answers, and the remote
/// whether main has moved; if they couldn't count, it says why and runs nothing.
///
/// Exit codes: 0 all passed, 1 one failed, 2 nothing could be checked (such as no pipeline, a conflict with the branch, or
/// a key that can't be used), 3 an answer wasn't sent or wouldn't count, 8 a job couldn't run here or a changed file was left out, 129, 130 or 143 stopped.
#[derive(clap::Args)]
pub(crate) struct Args {
    /// Send the answers for a pull request: gh-N (or N), or without it the open one of the branch HEAD is pushed to, which GitHub is
    /// asked for as `mek pr` does. Without --pr nothing leaves this machine.
    #[arg(long, value_name = "gh-N", value_parser = pull_number)]
    #[expect(clippy::option_option, reason = "clap's way to say: an option whose value may be left out")]
    pr: Option<Option<u64>>,
    /// The branch or commit the change goes to. Default: the remote's default branch, as last fetched.
    #[arg(long, value_name = "REF")]
    base: Option<String>,
    /// Run every job, also one that passed on the same files before.
    #[arg(long)]
    fresh: bool,
    /// The worktree to check. Default: the current directory.
    #[arg(long, env = "MEK_WORKTREE")]
    worktree: Option<PathBuf>,
    /// The repository, OWNER/NAME. Default: the git remote (upstream, else origin, else the only one).
    #[arg(long)]
    repo: Option<String>,
    /// The signing key's file, as `reseetz key new` makes it; an agent has one of its own. Default: `MEK_CHECK_KEY`, else
    /// `$XDG_CONFIG_HOME/reseetz/key.pk8` (or `~/.config`).
    #[arg(long, env = "MEK_CHECK_KEY")]
    key: Option<PathBuf>,
    /// mek's server. Default: `MEK_URL`, else <https://mek.fly.dev>. `https://` unless the host is loopback.
    #[arg(long, env = "MEK_URL")]
    server: Option<String>,
}

/// How a job of this `mek check` ended.
enum Said {
    Passed {
        took: Duration,
        /// The signed receipt, or why there is none.
        receipt: Result<Vec<u8>, String>,
    },
    Reused {
        receipt: Vec<u8>,
        ago: Duration,
    },
    Failed {
        took: Duration,
        log: String,
    },
    NotRun(String),
}

pub(crate) async fn run(a: Args) -> anyhow::Result<ExitCode> {
    let children = Arc::new(Children::new());
    // Also where this ends by a failure, such as writing to a terminal that is gone.
    let _ended = EndsAll(children.clone());
    let mut pressed = std::pin::pin!(tokio::signal::ctrl_c());
    let mut closed = std::pin::pin!(closed());
    let why = tokio::select! {
        biased;
        // Nobody is there to read a word.
        code = &mut closed => return Ok(end_now(&children, code).await),
        _ = &mut pressed => None,
        done = check(a, children.clone()) => match done {
            Ok(code) => return Ok(code),
            Err(why) => Some(why),
        },
    };
    if let Some(why) = why {
        // Ctrl+C ends the git that prepares the files too, and its failure may be seen first.
        if tokio::time::timeout(Duration::from_millis(100), &mut pressed).await.is_err() {
            eprintln!("mek check: {}", mek_cli::Text::block(&format!("{why:#}")).as_str());
            return Ok(ExitCode::from(NOTHING_CHECKED));
        }
    }
    let mut again = std::pin::pin!(tokio::signal::ctrl_c());
    // It listens from its first poll on: before the line that tells of it.
    let twice = tokio::select! {
        biased;
        _ = &mut again => true,
        () = std::future::ready(()) => false,
    };
    children.stop(if twice { End::AtOnce } else { End::Asked });
    eprintln!("Stopping when the running tools have ended; Ctrl+C again ends them at once.");
    tokio::select! {
        () = children.none_left() => Ok(ExitCode::from(STOPPED)),
        _ = &mut again, if !twice => Ok(end_now(&children, STOPPED).await),
        code = &mut closed => Ok(end_now(&children, code).await),
    }
}

/// The exit code after Ctrl+C.
const STOPPED: u8 = 130;

/// Ends the tools. Each job holds the scratch directory and runs on a thread that the runtime waits for, so it is removed
/// once they have ended.
async fn end_now(children: &Children, code: u8) -> ExitCode {
    children.stop(End::AtOnce);
    children.none_left().await;
    ExitCode::from(code)
}

/// Returns when the terminal is closed or mek is told to end, with the exit code for it. The tools have process groups of
/// their own, which the terminal doesn't tell.
#[cfg(unix)]
async fn closed() -> u8 {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut hangup), Ok(mut terminate)) = (signal(SignalKind::hangup()), signal(SignalKind::terminate())) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = hangup.recv() => 129,
        _ = terminate.recv() => 143,
    }
}

#[cfg(not(unix))]
async fn closed() -> u8 {
    std::future::pending().await
}

/// The exit code when no job could be chosen or started, which is no job's failure.
const NOTHING_CHECKED: u8 = 2;

/// Prints a line that may have a name from the repository in it.
fn say(line: &str) {
    println!("{}", mek_cli::Text::block(line).as_str());
}

async fn check(a: Args, children: Arc<Children>) -> anyhow::Result<ExitCode> {
    let began = Instant::now();
    let worktree = a.worktree.map_or_else(std::env::current_dir, Ok)?;
    let repository = match a.repo {
        Some(repo) => repo,
        None => mek_cli::daemon::remote_repo(&worktree)?,
    };
    // Before any work: what --pr can't do without.
    let key = key(a.key, a.pr.is_some())?;
    let sender = match a.pr {
        Some(number) => Some((send::Sender::new(&repository, a.server.as_deref())?, number)),
        None => None,
    };

    // On another thread, so that Ctrl+C is seen while git works.
    let tree = tokio::task::spawn_blocking({
        let (worktree, repository, base) = (worktree.clone(), repository.clone(), a.base.clone());
        move || tree::Tree::of(&worktree, &repository, base.as_deref()).map(Arc::new)
    });
    let tree = tree.await??;
    say(&tree.line());
    for left in &tree.left_out {
        say(&format!("  left out: {left}"));
    }
    let mut packages = None;
    let sender = match (sender, &key) {
        (Some((sender, number)), Some(key)) => {
            let (number, terms, moved) =
                tokio::join!(pull(number, &worktree, &repository, &tree), sender.terms(key), has_moved(&worktree, &tree, a.base.is_none()));
            let (number, elsewhere) = number?;
            let refused = match terms {
                // mek said nothing about the answers.
                Err(send::No::Answer(why)) => Some(why),
                Err(send::No::Counts(why)) => Some(format!("an answer for gh-{number} wouldn't count, as {why}")),
                Ok(terms) => {
                    packages = terms.packages.as_deref().and_then(mek_core::packages::parse);
                    let moved = moved.then(|| format!("{} has moved since you fetched it: `git fetch` first", tree.onto));
                    elsewhere.or(moved).map(|why| format!("an answer for gh-{number} wouldn't count, as {why}"))
                }
            };
            if let Some(why) = refused {
                say(&format!("Nothing run: {why}. Without --pr the jobs run for you alone."));
                return Ok(ExitCode::from(3));
            }
            Some((sender, number))
        }
        _ => None,
    };
    let planned = mek_github::local::plan(tree.store(), tree.name.clone(), &tree.base, &tree.merge, packages.as_deref());
    let planned = planned.await.map_err(anyhow::Error::msg)?;
    let Some(planned) = planned else { anyhow::bail!("these files have no mek/pull-request.js, so mek has no jobs to run") };

    let kept = Kept::of(&worktree)?;
    let (jobs, mut ended) = (planned.jobs.clone(), Vec::new());
    let mut to_run = Vec::new();
    for job in jobs {
        match key.as_ref().filter(|_| !a.fresh).and_then(|key| kept.find(key, &repository, &job)) {
            Some((receipt, ago)) => ended.push(show(job, Said::Reused { receipt, ago })),
            None => to_run.push(job),
        }
    }
    if !to_run.is_empty() {
        let place = tokio::task::spawn_blocking({
            let tree = tree.clone();
            move || Place::new(&tree, children).map(Arc::new)
        });
        let place = place.await??;
        let (done, mut each) = tokio::sync::mpsc::unbounded_channel();
        for job in to_run {
            let (place, done) = (place.clone(), done.clone());
            tokio::task::spawn_blocking(move || {
                let ran = one(&place, &job);
                let _ = done.send((job, ran));
            });
        }
        drop(done);
        while let Some((job, ran)) = each.recv().await {
            let said = match ran {
                Ok((ran, tools)) => judge(ran, tools, key.as_ref(), &repository, &job, &kept),
                Err(why) => Said::NotRun(why),
            };
            ended.push(show(job, said));
        }
    }
    let sent = match sender {
        Some((sender, number)) => send_all(&sender, number, key.as_ref(), &ended, &tree).await,
        None => None,
    };
    Ok(finish(&planned, &ended, began.elapsed(), sent, tree.left_out.len()))
}

/// `--pr`'s value.
fn pull_number(text: &str) -> Result<u64, &'static str> {
    mek_cli::github_number(text).ok_or("not a pull request, as gh-12")
}

/// The pull request `given`, else the open one of the branch that HEAD is pushed to, which is shown. With it, why these
/// files aren't what mek tests for it, if so.
async fn pull(given: Option<u64>, worktree: &Path, repository: &str, tree: &tree::Tree) -> anyhow::Result<(u64, Option<String>)> {
    if let Some(number) = given {
        return Ok((number, None));
    }
    let to = tree::pushed(worktree)?;
    let pull = mek_cli::pull_of_branch(repository, &to.url, &to.branch, &mek_cli::Machine).await?;
    say(&format!("For gh-{}: {}", pull.number, pull.title.as_str()));
    let (into, number) = (pull.base.as_str(), pull.number);
    let elsewhere = if !pull.tested {
        Some(format!("gh-{number} goes to {into}, which is neither the default branch nor a layer of a stack on it"))
    } else if !tree::is_at(worktree, into, &tree.base) {
        Some(format!("gh-{number} goes to {into}, and these files are merged with {}: name its branch with --base", tree.onto))
    } else {
        None
    };
    Ok((number, elsewhere))
}

/// How long the remote may take to say where its branch is.
const REMOTE_ANSWERS: Duration = Duration::from_secs(5);

/// Whether the remote's branch has another commit than the one fetched: every pull request's merge is then another. `false`
/// where the remote doesn't say, as without a network, and for a `--base`, which is the user's choice (`fetched`).
async fn has_moved(worktree: &Path, tree: &tree::Tree, fetched: bool) -> bool {
    let Some(mut command) = tree::ask_remote(worktree, &tree.onto).filter(|_| fetched) else { return false };
    // Ended also when this is no longer waited for.
    let git = EndsAll(Arc::new(Children::new()));
    let children = git.0.clone();
    let asked = tokio::task::spawn_blocking(move || children.output(&mut command));
    let Ok(Ok(Ok(said))) = tokio::time::timeout(REMOTE_ANSWERS, asked).await else { return false };
    let said = String::from_utf8_lossy(&said.stdout);
    said.split_whitespace().next().is_some_and(|at| at != tree.base)
}

/// One job's run, and why its tools' answer isn't mek's, if so. The error says why it couldn't run.
fn one(place: &Place, job: &Neutral) -> Result<(Ended, Option<String>), String> {
    if let Some(why) = &job.refused {
        return Err(why.clone());
    }
    place.nothing_above()?;
    let kit = kit_of(place, job)?;
    let ended = run_job(place, job, &kit).map_err(|e| format!("{e:#}"))?;
    // Again, as others may write in a shared temporary directory.
    place.nothing_above()?;
    Ok((ended, kit.other))
}

/// What a job's end comes to: a pass on mek's own tools is signed and kept.
fn judge(ran: Ended, other_tools: Option<String>, key: Option<&LocalKey>, repository: &str, job: &Neutral, kept: &Kept) -> Said {
    if !ran.passed {
        return Said::Failed { took: ran.took, log: ran.log };
    }
    let receipt = match (other_tools, key) {
        (Some(why), _) => Err(why),
        (None, None) => Err("no signing key".to_owned()),
        (None, Some(key)) => {
            let passed = Passed {
                repository: repository.to_owned(),
                function: job.function.clone(),
                inputs: job.inputs,
                started_ns: ran.started_ns,
                elapsed_ns: u64::try_from(ran.took.as_nanos()).unwrap_or(u64::MAX),
                log: mek_cli::daemon::sha256(ran.log.as_bytes()),
            };
            key.receipt(&passed).inspect(|receipt| kept.keep(job, receipt))
        }
    };
    Said::Passed { took: ran.took, receipt }
}

/// Prints a job's line as it ends.
fn show(job: Neutral, said: Said) -> (Neutral, Said) {
    say(&line(&job.name, &said));
    (job, said)
}

fn line(name: &str, said: &Said) -> String {
    let name = mek_cli::Text::line(name);
    let name = name.as_str();
    match said {
        Said::Passed { took, receipt: Ok(_) } => format!("  passed   {name}  {}", secs(*took)),
        Said::Passed { took, receipt: Err(why) } => {
            format!("  passed   {name}  {} (not signed: {})", secs(*took), mek_cli::Text::line(why).as_str())
        }
        Said::Reused { ago, .. } => format!("  reused   {name}  passed on the same files {} ago", span(*ago)),
        Said::Failed { took, .. } => format!("  failed   {name}  {}", secs(*took)),
        Said::NotRun(why) => format!("  not run  {name}  {}", mek_cli::Text::line(why).as_str()),
    }
}

/// The most of a failed job's output that is shown: its end.
const SHOWN_LINES: usize = 40;
const SHOWN_BYTES: usize = 8 << 10;

/// What is said after the jobs' lines, and the exit code.
fn finish(planned: &Planned, ended: &[(Neutral, Said)], took: Duration, sent: Option<Result<String, String>>, left_out: usize) -> ExitCode {
    for (job, said) in ended {
        if let Said::Failed { log, .. } = said {
            let (end, cut) = mek_cli::Text::block(log).tail(Some(SHOWN_LINES), SHOWN_BYTES);
            println!("\n{} failed{}:\n{}", job.function, if cut { ", the end of what it said" } else { "" }, end.as_str());
        }
    }
    println!();
    if let Some(why) = &planned.broken {
        println!("The pipeline stopped early: {}", mek_cli::Text::line(why).as_str());
    }
    let names = |names: &std::collections::BTreeSet<String>| names.iter().cloned().collect::<Vec<_>>().join(", ");
    if !planned.not_needed.is_empty() {
        println!("Not needed for this change: {}.", names(&planned.not_needed));
    }
    if !planned.elsewhere.is_empty() {
        println!("Left to mek: {}.", names(&planned.elsewhere));
    }
    println!("{}", tally(ended, took));
    if left_out > 0 {
        println!("Not all of the change was checked: {left_out} changed {} left out.", if left_out == 1 { "file is" } else { "files are" });
    }
    let unsent = match sent {
        Some(Ok(said)) => {
            say(&said);
            false
        }
        Some(Err(why)) => {
            say(&format!("Not sent: {why}"));
            true
        }
        None => false,
    };
    ExitCode::from(exit(planned, ended, unsent, left_out > 0))
}

/// Green means that all of it passed (docs/cli.md).
fn exit(planned: &Planned, ended: &[(Neutral, Said)], unsent: bool, left_out: bool) -> u8 {
    if ended.iter().any(|(_, said)| matches!(said, Said::Failed { .. })) {
        1
    } else if left_out || planned.broken.is_some() || ended.iter().any(|(_, said)| matches!(said, Said::NotRun(_))) {
        8
    } else if unsent {
        3
    } else {
        0
    }
}

fn tally(ended: &[(Neutral, Said)], took: Duration) -> String {
    if ended.is_empty() {
        return format!("No job here for mek check: the pipeline calls no format or text lint for this change ({}).", secs(took));
    }
    let count = |of: fn(&Said) -> bool| ended.iter().filter(|(_, said)| of(said)).count();
    let all = [
        (count(|s| matches!(s, Said::Failed { .. })), "failed"),
        (count(|s| matches!(s, Said::NotRun(_))), "not run"),
        (count(|s| matches!(s, Said::Passed { .. })), "passed"),
        (count(|s| matches!(s, Said::Reused { .. })), "reused"),
    ];
    let said: Vec<String> = all.iter().filter(|(n, _)| *n > 0).map(|(n, word)| format!("{n} {word}")).collect();
    format!("{} in {}.", said.join(", "), secs(took))
}

/// Sends every signed pass. `None` when there is none to send.
async fn send_all(
    sender: &send::Sender,
    number: u64,
    key: Option<&LocalKey>,
    ended: &[(Neutral, Said)],
    tree: &tree::Tree,
) -> Option<Result<String, String>> {
    let key = key?;
    let receipts: Vec<&[u8]> = ended
        .iter()
        .filter_map(|(_, said)| match said {
            Said::Passed { receipt: Ok(receipt), .. } | Said::Reused { receipt, .. } => Some(receipt.as_slice()),
            _ => None,
        })
        .collect();
    if receipts.is_empty() {
        return None;
    }
    for (at, receipt) in receipts.iter().enumerate() {
        if let Err(why) = sender.send(number, key, receipt).await {
            return Some(Err(if at == 0 { why } else { format!("{why} ({at} of {} were sent)", receipts.len()) }));
        }
    }
    let answers = if receipts.len() == 1 { "1 answer".to_owned() } else { format!("{} answers", receipts.len()) };
    Some(Ok(format!("Sent {answers} for gh-{number}: for a push of these files, while {} is at {}.", tree.onto, short(&tree.base))))
}

/// The signing key; `None` without a file at the default place, unless it is `needed`.
fn key(given: Option<PathBuf>, needed: bool) -> anyhow::Result<Option<LocalKey>> {
    let named = given.is_some();
    let path = match given {
        Some(path) => path,
        None => match default_key() {
            Some(path) => path,
            None if needed => anyhow::bail!("set MEK_CHECK_KEY, XDG_CONFIG_HOME or HOME"),
            None => return Ok(None),
        },
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !named && !needed => return Ok(None),
        Err(e) => anyhow::bail!("reading the signing key {}: {e} (`reseetz key new` makes one)", path.display()),
    };
    if let Ok(Some(mode)) = mek_tls::keyfile::exposed(&path) {
        anyhow::bail!("{} is readable by others (mode {mode:o}); chmod 600 it", path.display());
    }
    LocalKey::from_pkcs8(&bytes).map(Some).with_context(|| format!("{} isn't a key that `reseetz key new` makes", path.display()))
}

/// Where reseetz keeps the user's key.
fn default_key() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    let config = set("XDG_CONFIG_HOME").or_else(|| set("HOME").map(|home| home.join(".config")))?;
    Some(config.join("reseetz/key.pk8"))
}

/// The receipts of earlier passes, in the git directory that a repository's worktrees share. Each is read back only with
/// the key that signed it, so nobody else can put one there.
struct Kept(PathBuf);

/// The most receipts that are kept, each a few hundred bytes.
const MAX_KEPT: usize = 200;

impl Kept {
    fn of(worktree: &Path) -> anyhow::Result<Kept> {
        let dir = tree::git(worktree, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        Ok(Kept(PathBuf::from(dir).join("mek-check")))
    }

    fn file(&self, job: &Neutral) -> PathBuf {
        self.0.join(mek_cli::daemon::hex(&job.inputs))
    }

    /// The receipt of a pass on the same inputs, and how long ago that was.
    fn find(&self, key: &LocalKey, repository: &str, job: &Neutral) -> Option<(Vec<u8>, Duration)> {
        let receipt = std::fs::read(self.file(job)).ok()?;
        let passed = key.read(&receipt, repository, &job.function, job.inputs)?;
        Some((receipt, Duration::from_nanos(ran::now_ns().saturating_sub(passed.started_ns))))
    }

    /// Keeps a receipt, and drops the oldest past [`MAX_KEPT`]. A failure costs the next `mek check` a run, no more.
    fn keep(&self, job: &Neutral, receipt: &[u8]) {
        if let Err(error) = super::write_atomic(&self.file(job), receipt) {
            tracing::warn!(%error, "couldn't keep an answer for the next mek check");
        }
        let Ok(files) = std::fs::read_dir(&self.0) else { return };
        let mut files: Vec<_> = files.flatten().filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f.path()))).collect();
        files.sort();
        for (_, old) in files.iter().take(files.len().saturating_sub(MAX_KEPT)) {
            let _ = std::fs::remove_file(old);
        }
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn secs(took: Duration) -> String {
    format!("{:.1}s", took.as_secs_f64())
}

fn span(ago: Duration) -> String {
    match ago.as_secs() {
        s @ 0..60 => format!("{s}s"),
        s @ 60..3600 => format!("{}m", s / 60),
        s @ 3600..86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str) -> Neutral {
        Neutral {
            function: name.to_owned(),
            name: name.to_owned(),
            workspace: String::new(),
            argv: Vec::new(),
            env: std::collections::BTreeMap::new(),
            needs: Vec::new(),
            refused: None,
            inputs: [1; 32],
        }
    }

    #[test]
    fn a_job_is_one_line_that_says_why() {
        let took = Duration::from_millis(1240);
        let lines = [
            (Said::Passed { took, receipt: Ok(vec![1]) }, "  passed   format  1.2s"),
            (Said::Passed { took, receipt: Err("no signing key".to_owned()) }, "  passed   format  1.2s (not signed: no signing key)"),
            (Said::Reused { receipt: vec![1], ago: Duration::from_mins(12) }, "  reused   format  passed on the same files 12m ago"),
            (Said::Passed { took, receipt: Err("typos 1.\u{1b}[31m0".to_owned()) }, "  passed   format  1.2s (not signed: typos 1.0)"),
            (Said::Failed { took, log: String::new() }, "  failed   format  1.2s"),
            (Said::NotRun("needs typos 1.53.0\u{1b}[31m".to_owned()), "  not run  format  needs typos 1.53.0"),
        ];
        for (said, want) in lines {
            assert_eq!(line("format", &said), want);
        }
    }

    /// A job that couldn't run, and a pipeline that stopped, are never green; a failure comes before both.
    #[test]
    fn green_is_all_of_it() {
        let passed = || (job("format"), Said::Passed { took: Duration::ZERO, receipt: Ok(vec![1]) });
        let failed = || (job("textLint"), Said::Failed { took: Duration::ZERO, log: String::new() });
        let not_run = || (job("shellLint"), Said::NotRun("no shfmt".to_owned()));
        let planned = Planned::default();
        assert_eq!(exit(&planned, &[], false, false), 0);
        assert_eq!(exit(&planned, &[passed()], false, false), 0);
        assert_eq!(exit(&planned, &[passed()], true, false), 3);
        assert_eq!(exit(&planned, &[passed(), not_run()], true, false), 8);
        assert_eq!(exit(&planned, &[passed(), not_run(), failed()], true, false), 1);
        assert_eq!(exit(&planned, &[passed()], false, true), 8, "a changed file was left out");
        let broken = Planned { broken: Some("TypeError".to_owned()), ..Planned::default() };
        assert_eq!(exit(&broken, &[passed()], false, false), 8);
        assert_eq!(tally(&[passed(), not_run(), failed()], Duration::from_secs(3)), "1 failed, 1 not run, 1 passed in 3.0s.");
    }
}
