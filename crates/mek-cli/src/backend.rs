//! What every server mek can ask has to answer.

use crate::error::Error;
use crate::host::{Repository, Surroundings, mek_server};
use crate::hosts::Hosts;
use crate::model::{Checks, Filter, Job, Quota, Run, Runs, Stack};
use crate::text::Text;
use crate::token::MekToken;
use mek_ux::landing::Ready;
use std::future::Future;
use std::pin::Pin;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A server with CI in it.
///
/// What one can't do is [`Error::Unsupported`], which says why; that is what each method does until a
/// backend has its own. Never an empty list: that means that there is nothing.
pub trait Backend: Send + Sync {
    /// The host, as people write it.
    fn host(&self) -> &str;

    /// Why this backend lacks an operation.
    fn lacks(&self) -> &'static str;

    /// Runs, newest first.
    fn runs<'a>(&'a self, _repo: &'a Repository, _filter: &'a Filter) -> BoxFut<'a, Result<Runs, Error>> {
        unsupported(self.host(), self.lacks(), "list runs")
    }

    fn run<'a>(&'a self, _repo: &'a Repository, _run: u64) -> BoxFut<'a, Result<Run, Error>> {
        unsupported(self.host(), self.lacks(), "show a run")
    }

    /// Every job of a run's last attempt.
    fn jobs<'a>(&'a self, _repo: &'a Repository, _run: u64) -> BoxFut<'a, Result<Vec<Job>, Error>> {
        unsupported(self.host(), self.lacks(), "list a run's jobs")
    }

    /// A finished job's log.
    fn log<'a>(&'a self, _repo: &'a Repository, _job: u64) -> BoxFut<'a, Result<Text, Error>> {
        unsupported(self.host(), self.lacks(), "show a job's log")
    }

    /// The checks on a pull request's newest commit, and what is still to come.
    fn checks<'a>(&'a self, _repo: &'a Repository, _pull: u64) -> BoxFut<'a, Result<Checks, Error>> {
        unsupported(self.host(), self.lacks(), "list a pull request's checks")
    }

    /// The stack that `pull` is in: the pull requests below it down to the branch the stack lands on, it, and those
    /// above it as long as one alone is on the branch of the one before.
    fn stack<'a>(&'a self, _repo: &'a Repository, _pull: u64) -> BoxFut<'a, Result<Stack, Error>> {
        unsupported(self.host(), self.lacks(), "show a stack of pull requests")
    }

    /// As [`Backend::checks`], with the checks required to land on `into` rather than on the branch the pull
    /// request is on now: a layer of a stack is on another's branch, which requires nothing.
    fn checks_into<'a>(&'a self, _repo: &'a Repository, _pull: u64, _into: &'a str) -> BoxFut<'a, Result<Checks, Error>> {
        unsupported(self.host(), self.lacks(), "list a pull request's checks")
    }

    /// Puts a pull request on the branch `into`. Its commits and their checks stay as they are.
    fn retarget<'a>(&'a self, _repo: &'a Repository, _pull: u64, _into: &'a str) -> BoxFut<'a, Result<(), Error>> {
        unsupported(self.host(), self.lacks(), "move a pull request onto another branch")
    }

    /// Whether the host would merge a pull request now, if it is still `head` on the branch `into`. Asked just before
    /// [`Backend::land`], which a person who may bypass the branch's rules gets past them.
    fn ready<'a>(&'a self, _repo: &'a Repository, _pull: u64, _head: &'a str, _into: &'a str) -> BoxFut<'a, Result<Ready, Error>> {
        unsupported(self.host(), self.lacks(), "say whether a pull request may be merged")
    }

    /// Squash-merges a pull request if its newest commit is still `head`, and returns the commit it made. Asks once.
    /// `next`: the layer of a stack that lands right after it, named in the commit's `Mek-Lands-Next` trailer, with `skip-checks: true`.
    fn land<'a>(&'a self, _repo: &'a Repository, _pull: u64, _head: &'a str, _next: Option<u64>) -> BoxFut<'a, Result<Text, Error>> {
        unsupported(self.host(), self.lacks(), "merge a pull request")
    }

    /// Starts a finished run again: all of it, or only its failed jobs and what depends on them. Asks
    /// once: a second request could start it twice.
    fn rerun<'a>(&'a self, _repo: &'a Repository, _run: u64, _only_failed: bool) -> BoxFut<'a, Result<(), Error>> {
        unsupported(self.host(), self.lacks(), "start a run again")
    }

    /// Stops a run. That the host took the request doesn't mean that the run has ended.
    fn cancel<'a>(&'a self, _repo: &'a Repository, _run: u64) -> BoxFut<'a, Result<(), Error>> {
        unsupported(self.host(), self.lacks(), "cancel a run")
    }

    /// The limit on requests, as of the last answer.
    fn quota(&self) -> Option<Quota> {
        None
    }
}

fn unsupported<'a, T: Send + 'a>(host: &str, why: &'static str, operation: &'static str) -> BoxFut<'a, Result<T, Error>> {
    let error = Error::Unsupported { host: host.to_owned(), operation, why };
    Box::pin(std::future::ready(Err(error)))
}

/// mek's own server: where it is and its token, `MEK_TOKEN` or what `mek auth login` kept, which goes there and nowhere else. It
/// answers no question about runs yet (docs/cli.md names the endpoints it needs); what is mek's alone,
/// such as `mek settings`, asks it whatever host the repository is on.
#[derive(Clone, Debug)]
pub struct Mek {
    /// The URL, or why `MEK_URL` names none, said when it is asked.
    server: Result<String, String>,
    token: Option<MekToken>,
    /// The tokens `mek auth login` got, each for its own server.
    hosts: Hosts,
}

impl Mek {
    /// The server `MEK_URL` names, else mek's, with `MEK_TOKEN` if it is set. Neither is checked until
    /// the server is asked, so a question for GitHub doesn't fail on them.
    pub fn of(around: &dyn Surroundings) -> Mek {
        Mek { server: mek_server(around).map_err(|e| e.to_string()), token: MekToken::find(around), hosts: Hosts::of_user(around) }
    }

    /// A server at `server`, a URL without a final slash, with `token`.
    #[cfg(test)]
    pub(crate) fn at(server: &str, token: Option<&str>) -> Mek {
        Mek {
            server: Ok(server.to_owned()),
            token: token.map(|t| MekToken(t.to_owned())),
            hosts: Hosts::of_user(&crate::fake::Around::default()),
        }
    }

    /// Its URL, without a final slash.
    pub(crate) fn server(&self) -> Result<&str, Error> {
        self.server.as_deref().map_err(|why| Error::Usage(why.clone()))
    }

    /// Whether `MEK_TOKEN` is set, which wins over `mek auth login`'s.
    pub(crate) fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// Its token, or what to do without one.
    pub(crate) fn token(&self) -> Result<&MekToken, Error> {
        self.token.as_ref().ok_or_else(|| Error::SignIn {
            host: "mek".into(),
            hint: "set MEK_TOKEN to your mek API token; it is never taken from the command line".into(),
        })
    }

    /// The token for what an account may ask too: `MEK_TOKEN` when it is set, else the one `mek auth login` kept for
    /// `server`, and for no other server.
    pub(crate) fn token_or_login(&self, server: &str) -> Result<MekToken, Error> {
        if let Some(token) = &self.token {
            return Ok(token.clone());
        }
        self.hosts.token(server).map_err(|e| Error::Usage(e.to_string()))?.ok_or_else(|| Error::SignIn {
            host: server.to_owned(),
            hint: "run `mek auth login`, or set MEK_TOKEN to your mek API token".into(),
        })
    }
}

impl Backend for Mek {
    fn host(&self) -> &'static str {
        "mek"
    }

    fn lacks(&self) -> &'static str {
        "it has no API for this yet. Its checks on a pull request are on GitHub: --host github.com"
    }
}
