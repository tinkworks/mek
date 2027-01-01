//! A server on localhost with a script for answers, and surroundings without the machine's real tokens.

use crate::host::Surroundings;
use mek_core::clock::lock;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

/// A request the server got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    /// With its query.
    pub path: String,
    /// Names in lower case.
    pub headers: BTreeMap<String, String>,
    /// As much as `content-length` says.
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// An answer.
#[derive(Clone, Debug)]
pub struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Reply {
    pub fn json(body: &serde_json::Value) -> Reply {
        Reply { status: 200, headers: vec![], body: body.to_string().into_bytes() }
    }

    pub fn text(body: impl Into<Vec<u8>>) -> Reply {
        Reply { status: 200, headers: vec![], body: body.into() }
    }

    pub fn status(status: u16) -> Reply {
        // A careless error would quote it. A 304 has no body.
        let body: &[u8] = if status == 304 { b"" } else { br#"{"message":"what the host said"}"# };
        Reply { status, headers: vec![], body: body.to_vec() }
    }

    pub fn redirect(to: impl Into<String>) -> Reply {
        Reply::status(302).with("location", to)
    }

    /// The same with another status.
    #[must_use]
    pub fn code(mut self, status: u16) -> Reply {
        self.status = status;
        self
    }

    #[must_use]
    pub fn with(mut self, name: &'static str, value: impl Into<String>) -> Reply {
        self.headers.push((name, value.into()));
        self
    }
}

/// An HTTP/1.1 server on 127.0.0.1. It stops when this drops.
pub struct FakeServer {
    /// `127.0.0.1:PORT`.
    pub address: String,
    requests: Arc<Mutex<Vec<Request>>>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeServer {
    /// A server that answers with `answer`. It gets the server's own address too.
    ///
    /// # Panics
    /// If there is no port to listen on.
    pub async fn start(answer: impl Fn(&Request, &str) -> Reply + Send + Sync + 'static) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let address = listener.local_addr().expect("an address").to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, own) = (requests.clone(), address.clone());
        let answer = Arc::new(answer);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (answer, seen, own) = (answer.clone(), seen.clone(), own.clone());
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        match stream.read_u8().await {
                            Ok(byte) => head.push(byte),
                            Err(_) => return,
                        }
                    }
                    let mut request = parse(&String::from_utf8_lossy(&head));
                    let length = request.header("content-length").and_then(|n| n.parse::<usize>().ok()).unwrap_or(0);
                    request.body = vec![0; length];
                    if stream.read_exact(&mut request.body).await.is_err() {
                        return;
                    }
                    let reply = answer(&request, &own);
                    lock(&seen).push(request);
                    let mut out = format!("HTTP/1.1 {} X\r\nconnection: close\r\ncontent-length: {}\r\n", reply.status, reply.body.len());
                    out.extend(reply.headers.iter().map(|(name, value)| format!("{name}: {value}\r\n")));
                    let _ = stream.write_all(&[out.as_bytes(), b"\r\n", &reply.body].concat()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        FakeServer { address, requests, task }
    }

    /// What was asked so far.
    pub fn requests(&self) -> Vec<Request> {
        lock(&self.requests).clone()
    }

    /// The paths asked for so far.
    pub fn paths(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.path).collect()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn parse(head: &str) -> Request {
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split(' ').map(str::to_owned);
    let (method, path) = (first.next().unwrap_or_default(), first.next().unwrap_or_default());
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(name, value)| (name.to_lowercase(), value.trim().to_owned())).collect();
    Request { method, path, headers, body: Vec::new() }
}

/// [`Surroundings`] that hold only what a test puts there.
#[derive(Clone, Debug, Default)]
pub struct Around {
    vars: BTreeMap<String, String>,
    remotes: Vec<(String, String)>,
    gh: BTreeMap<String, String>,
    terminal: bool,
}

impl Around {
    #[must_use]
    pub fn var(mut self, name: &str, value: &str) -> Around {
        self.vars.insert(name.to_owned(), value.to_owned());
        self
    }

    #[must_use]
    pub fn remote(mut self, name: &str, url: &str) -> Around {
        self.remotes.push((name.to_owned(), url.to_owned()));
        self
    }

    /// A person types.
    #[must_use]
    pub fn at_a_terminal(mut self) -> Around {
        self.terminal = true;
        self
    }

    /// A token `gh` has stored.
    #[must_use]
    pub fn gh(mut self, host: &str, token: &str) -> Around {
        self.gh.insert(host.to_owned(), token.to_owned());
        self
    }
}

impl Surroundings for Around {
    fn var(&self, name: &str) -> Option<String> {
        self.vars.get(name).cloned()
    }

    fn remotes(&self) -> Vec<(String, String)> {
        self.remotes.clone()
    }

    fn gh_token(&self, host: &str) -> Option<String> {
        self.gh.get(host).cloned()
    }

    fn terminal(&self) -> bool {
        self.terminal
    }
}

/// A [`Backend`](crate::Backend) that answers from what a test puts in it.
#[cfg(test)]
pub(crate) mod script {
    use crate::backend::{Backend, BoxFut};
    use crate::error::Error;
    use crate::host::Repository;
    use crate::model::{Check, Checks, Filter, Job, Quota, Run, Runs, Stack, State};
    use crate::table::{Context, Limits};
    use crate::text::Text;
    use mek_core::clock::{Clock as _, Fake, lock};
    use mek_core::retry::Sleeper;
    use mek_ux::landing::{self, Ready};
    use std::collections::VecDeque;
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Default)]
    pub(crate) struct Script {
        /// The answers to each look at a run. The last one stays.
        pub(crate) looks: Mutex<VecDeque<Result<State, Error>>>,
        pub(crate) jobs: Vec<Job>,
        pub(crate) log: Option<Result<String, Error>>,
        pub(crate) checks: Vec<State>,
        pub(crate) unfinished: Vec<Text>,
        pub(crate) blocked: Vec<Text>,
        pub(crate) held: Vec<Text>,
        pub(crate) missing: Vec<Text>,
        pub(crate) skipped: Vec<Text>,
        pub(crate) unknown: Vec<String>,
        pub(crate) quota: Option<Quota>,
        pub(crate) filters: Mutex<Vec<(String, Filter)>>,
        /// The attempt that the last look shows; each one before it shows the one before. Default: 1.
        pub(crate) attempt: Option<u64>,
        /// The changes asked for, and what the host says to each one.
        pub(crate) changes: Arc<Mutex<Vec<String>>>,
        pub(crate) refuses: Option<Error>,
        /// The stack every pull request is in, and the layers whose checks are red.
        pub(crate) stack: Option<Stack>,
        pub(crate) red: Vec<u64>,
        /// How many merges GitHub refuses with a 405 before it takes one, as while it looks at a moved pull request.
        pub(crate) not_yet: Mutex<usize>,
        /// The pull requests whose merge GitHub refuses with a 409, as when a commit came after the judged one.
        pub(crate) fails: Vec<u64>,
        /// The pull requests that a rule of the branch they land on blocks, and how often GitHub doesn't know yet.
        pub(crate) blocks: Vec<u64>,
        pub(crate) unsure: Mutex<usize>,
    }

    impl Script {
        fn change(&self, what: String) -> BoxFut<'_, Result<(), Error>> {
            lock(&self.changes).push(what);
            Box::pin(std::future::ready(self.refuses.clone().map_or(Ok(()), Err)))
        }
    }

    pub(crate) fn run(id: u64, state: State) -> Run {
        Run {
            id,
            state,
            detail: None,
            workflow: Text::line("CI"),
            title: Text::line("Fix \x1b[31mit"),
            event: Text::line("push"),
            branch: Some(Text::line("main")),
            commit: Some(Text::line(&"a".repeat(40))),
            attempt: 1,
            created_at: Some(Text::line("2026-12-13T14:00:00Z")),
            updated_at: None,
            url: Text::line("https://github.com/o/r/actions/runs/1"),
        }
    }

    pub(crate) fn job(id: u64, state: State, completed: Option<&str>) -> Job {
        Job {
            id,
            state,
            detail: None,
            name: Text::line(&format!("job {id}")),
            failed_step: (state == State::Failed).then(|| Text::line("Tests")),
            started_at: Some(Text::line("2026-12-13T14:00:00Z")),
            completed_at: completed.map(Text::line),
            url: Text::line(""),
        }
    }

    impl Backend for Script {
        fn host(&self) -> &'static str {
            "github.com"
        }

        fn lacks(&self) -> &'static str {
            "it is a script"
        }

        fn runs<'a>(&'a self, repo: &'a Repository, filter: &'a Filter) -> BoxFut<'a, Result<Runs, Error>> {
            lock(&self.filters).push((repo.to_string(), filter.clone()));
            let runs = (1..=filter.limit as u64).map(|id| run(id, State::Passed)).collect();
            Box::pin(std::future::ready(Ok(Runs { runs, more: true })))
        }

        fn run<'a>(&'a self, _repo: &'a Repository, id: u64) -> BoxFut<'a, Result<Run, Error>> {
            let mut looks = lock(&self.looks);
            let attempt = self.attempt.unwrap_or(1).saturating_sub(u64::from(looks.len() > 1));
            let look = if looks.len() > 1 { looks.pop_front() } else { looks.front().cloned() };
            let look = look.unwrap_or(Ok(State::Passed)).map(|state| Run { attempt, ..run(id, state) });
            Box::pin(std::future::ready(look))
        }

        fn jobs<'a>(&'a self, _repo: &'a Repository, _run: u64) -> BoxFut<'a, Result<Vec<Job>, Error>> {
            Box::pin(std::future::ready(Ok(self.jobs.clone())))
        }

        fn log<'a>(&'a self, _repo: &'a Repository, job: u64) -> BoxFut<'a, Result<Text, Error>> {
            let log = self.log.clone().unwrap_or_else(|| Ok(format!("error: in job {job}\n")));
            Box::pin(std::future::ready(log.map(|log| Text::block(&log))))
        }

        fn checks<'a>(&'a self, _repo: &'a Repository, _pull: u64) -> BoxFut<'a, Result<Checks, Error>> {
            let check = |(n, state): (usize, &State)| Check {
                name: Text::line(&format!("check {n}")),
                state: *state,
                detail: None,
                app: None,
                title: None,
                url: None,
            };
            let checks = self.checks.iter().enumerate().map(check).collect();
            Box::pin(std::future::ready(Ok(Checks {
                commit: Text::line(&"b".repeat(40)),
                title: Text::line("A title"),
                checks,
                unfinished: self.unfinished.clone(),
                blocked: self.blocked.clone(),
                held: self.held.clone(),
                missing: self.missing.clone(),
                skipped: self.skipped.clone(),
                unknown: self.unknown.clone(),
            })))
        }

        fn stack<'a>(&'a self, _repo: &'a Repository, pull: u64) -> BoxFut<'a, Result<Stack, Error>> {
            let found = self.stack.clone().filter(|s| s.layers.iter().any(|l| l.number == pull));
            Box::pin(std::future::ready(found.ok_or(Error::NotFound { what: "reading the pull request", host: "github.com".into() })))
        }

        fn checks_into<'a>(&'a self, _repo: &'a Repository, pull: u64, into: &'a str) -> BoxFut<'a, Result<Checks, Error>> {
            lock(&self.changes).push(format!("checks {pull} into {into}"));
            let layer = self.stack.as_ref().and_then(|s| s.layers.iter().find(|l| l.number == pull));
            let state = if self.red.contains(&pull) { State::Failed } else { State::Passed };
            let check = Check { name: Text::line("ci"), state, detail: None, app: None, title: None, url: None };
            Box::pin(std::future::ready(Ok(Checks {
                commit: layer.map_or_else(|| Text::line(&"b".repeat(40)), |l| l.head.clone()),
                title: Text::line("A title"),
                checks: vec![check],
                unfinished: vec![],
                blocked: vec![],
                held: vec![],
                missing: vec![],
                skipped: vec![],
                unknown: vec![],
            })))
        }

        fn retarget<'a>(&'a self, _repo: &'a Repository, pull: u64, into: &'a str) -> BoxFut<'a, Result<(), Error>> {
            self.change(format!("retarget {pull} {into}"))
        }

        fn ready<'a>(&'a self, _repo: &'a Repository, pull: u64, _head: &'a str, _into: &'a str) -> BoxFut<'a, Result<Ready, Error>> {
            let mut unsure = lock(&self.unsure);
            let wait = *unsure > 0;
            *unsure = unsure.saturating_sub(1);
            let state = match () {
                () if wait => "unknown",
                () if self.blocks.contains(&pull) => "blocked",
                () => "clean",
            };
            Box::pin(std::future::ready(Ok(landing::ready(Some(state), false))))
        }

        fn land<'a>(&'a self, _repo: &'a Repository, pull: u64, head: &'a str, next: Option<u64>) -> BoxFut<'a, Result<Text, Error>> {
            let mut not_yet = lock(&self.not_yet);
            if *not_yet > 0 {
                *not_yet -= 1;
                let refused = Error::Status { what: "merging the pull request", host: "github.com".into(), status: 405 };
                return Box::pin(std::future::ready(Err(refused)));
            }
            if self.fails.contains(&pull) {
                let refused = Error::Status { what: "merging the pull request", host: "github.com".into(), status: 409 };
                return Box::pin(std::future::ready(Err(refused)));
            }
            let then = next.map_or(String::new(), |next| format!(" then {next}"));
            lock(&self.changes).push(format!("land {pull} {}{then}", &head[..7]));
            let done = self.refuses.clone().map_or_else(|| Ok(Text::line(&format!("{pull:0>40}"))), Err);
            Box::pin(std::future::ready(done))
        }

        fn rerun<'a>(&'a self, repo: &'a Repository, run: u64, only_failed: bool) -> BoxFut<'a, Result<(), Error>> {
            self.change(format!("rerun {repo} {run}{}", if only_failed { " failed" } else { "" }))
        }

        fn cancel<'a>(&'a self, repo: &'a Repository, run: u64) -> BoxFut<'a, Result<(), Error>> {
            self.change(format!("cancel {repo} {run}"))
        }

        fn quota(&self) -> Option<Quota> {
            self.quota
        }
    }

    /// Sleeps by moving the clock.
    #[derive(Clone)]
    pub(crate) struct Jump(pub(crate) Fake, pub(crate) Arc<Mutex<Vec<u64>>>);

    impl Sleeper for Jump {
        fn sleep(&self, time: Duration) -> impl Future<Output = ()> + Send {
            lock(&self.1).push(time.as_secs());
            self.0.advance(time);
            std::future::ready(())
        }
    }

    /// A context that asks `script` about `o/r`, and the sleeps it takes.
    pub(crate) fn context(script: Script, limits: Limits) -> (Context, Arc<Mutex<Vec<u64>>>) {
        let clock = Fake::default();
        assert_eq!(clock.unix().as_secs(), 1_700_000_000, "the tests count from here");
        let sleeps = Arc::new(Mutex::new(Vec::new()));
        let sleeper = Arc::new(Jump(clock.clone(), sleeps.clone()));
        let repo = Repository::parse("o/r");
        let ctx = Context {
            backend: Arc::new(script),
            mek: Arc::new(crate::backend::Mek::at("http://127.0.0.1:9", None)),
            repo,
            clock: Arc::new(clock),
            sleeper,
            limits,
            progress: Arc::new(|_| ()),
            writes: None,
            budget: None,
        };
        (ctx, sleeps)
    }
}
