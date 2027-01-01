//! Answering `git clone` and `git fetch` from a mirror (#185): one `git upload-pack` per request, as git's own
//! `http-backend` runs it, for protocol v2 and reading only.
//!
//! **Only what a branch or a tag reaches.** git itself would give any object of the mirror to whoever names its id:
//! deleted and force-pushed commits, and the merge commits mek fetched for pull requests. So each command is checked
//! before git sees it (`admit`). The caller decides who may read the repository before it asks here.
//!
//! **Every answer ends.** [`Limits`] holds the bytes an answer may have, the time it may take, and how long git or the
//! client may stay silent. Past one of them, or when the client goes away, git is stopped, its children included.
//!
//! **Memory is bounded**: the answer passes through in a few chunks, and `CONFIG` holds git's own buffers small.

mod admit;

use crate::browse::{Deadline, Failure};
use crate::{Error, Name, Store, git};
use admit::Refused;
use bytes::{Bytes, BytesMut};
use mek_core::clock::SharedClock;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

/// The largest piece of an answer read from git at once, and how many wait for the client.
const CHUNK: usize = 64 << 10;
const WAITING: usize = 4;
/// How much of git's stderr is kept for the log.
const MAX_STDERR: u64 = 2000;

/// What git is told for each request: one thread and small buffers, as mek's machine is small and serves other
/// requests meanwhile; and the filters of a partial clone that cost no more than a whole one (`blob:none`,
/// `blob:limit`, `tree:0`), no others.
const CONFIG: &[&str] = &[
    "core.bigFileThreshold=16m",
    "core.deltaBaseCacheLimit=32m",
    "core.packedGitLimit=128m",
    "core.packedGitWindowSize=16m",
    "pack.deltaCacheSize=16m",
    "pack.threads=1",
    "pack.windowMemory=32m",
    "uploadpack.allowFilter=true",
    // The last that matches decides: branches and tags, and nothing else a mirror might have.
    "uploadpack.hideRefs=refs",
    "uploadpack.hideRefs=!refs/heads",
    "uploadpack.hideRefs=!refs/tags",
    "uploadpackfilter.allow=false",
    "uploadpackfilter.blob:limit.allow=true",
    "uploadpackfilter.blob:none.allow=true",
    "uploadpackfilter.tree.allow=true",
    "uploadpackfilter.tree.maxDepth=0",
];

/// What a client asks.
#[derive(Debug)]
pub enum Ask {
    /// What this server can do: the first request of every clone and fetch.
    Capabilities,
    /// A command of protocol v2 (`ls-refs` or `fetch`), the body of the client's request.
    Command(Bytes),
}

/// What one answer may take.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The most bytes it may have.
    pub bytes: u64,
    /// How long the check of what it asks for may take, before git starts. The client hears nothing meanwhile.
    pub check: Duration,
    /// How long git may take, all of it.
    pub total: Duration,
    /// How long git may print nothing, or the client take nothing. git says something at least every 5 s while it
    /// makes a pack.
    pub idle: Duration,
}

/// Why an answer was cut short.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Stopped {
    /// Past [`Limits::total`] or [`Limits::idle`].
    #[error("the answer took too long")]
    Timeout,
    /// Past [`Limits::bytes`].
    #[error("the answer is too large")]
    TooLarge,
    /// The client went away.
    #[error("the client went away")]
    Gone,
    /// git couldn't be started, or its output not read.
    #[error("git's output can't be read")]
    Unreadable,
}

/// An answer's pieces in order. It ends after the last one, or with why it was cut short.
pub type Answer = mpsc::Receiver<Result<Bytes, Stopped>>;

impl Store {
    /// git's answer to `ask` from `name`'s mirror, which must be there ([`Store::exists`]). `held` is dropped once git
    /// has ended, whatever ends it: the caller's turn. Call it on a tokio runtime.
    #[must_use]
    pub fn serve(&self, clock: SharedClock, name: &Name, ask: Ask, limits: Limits, held: impl Send + 'static) -> Answer {
        let (answers, answer) = mpsc::channel(WAITING);
        let (store, name) = (self.clone(), name.clone());
        tokio::spawn(async move {
            let _held = held;
            store.reply(&clock, &name, ask, limits, &answers).await;
        });
        answer
    }

    async fn reply(&self, clock: &SharedClock, name: &Name, ask: Ask, limits: Limits, answers: &mpsc::Sender<Result<Bytes, Stopped>>) {
        let (repository, started) = (name.full_name(), clock.now());
        let since = |start| clock.now().saturating_duration_since(start).as_millis();
        let input = match ask {
            Ask::Capabilities => None,
            Ask::Command(body) => match self.admitted(clock, name, body, limits.check).await {
                Ok(command) => Some(command),
                Err(why) => {
                    tracing::warn!(repository, ms = since(started), %why, "refused a git request");
                    let _ = tokio::time::timeout(limits.idle, answers.send(Ok(why.packet()))).await;
                    return;
                }
            },
        };
        let check_ms = since(started);
        let mut child = match self.upload_pack(name, input.is_none()) {
            Ok(child) => child,
            Err(error) => {
                tracing::error!(repository, %error, "could not serve git");
                let _ = tokio::time::timeout(limits.idle, answers.send(Err(Stopped::Unreadable))).await;
                return;
            }
        };
        let ended = deliver(&mut child, &input.unwrap_or_default(), limits, answers).await;
        let ms = since(started);
        match ended {
            Ok((bytes, status, _)) if status.success() => tracing::info!(repository, bytes, check_ms, ms, "served git"),
            // git has told the client why, in the protocol.
            Ok((bytes, status, stderr)) => tracing::warn!(repository, bytes, check_ms, ms, %status, ?stderr, "git refused a request"),
            Err(why) => tracing::warn!(repository, check_ms, ms, %why, "stopped serving git"),
        }
    }

    /// The command to give git ([`admit`]), off the async runtime and within `limit`.
    async fn admitted(&self, clock: &SharedClock, name: &Name, body: Bytes, limit: Duration) -> Result<Bytes, Refused> {
        let (store, name, clock) = (self.clone(), name.clone(), clock.clone());
        let checked = tokio::task::spawn_blocking(move || {
            let now = clock.now();
            admit::admit(&store, &name, &body, Deadline { clock: &*clock, at: now.checked_add(limit).unwrap_or(now) })
        });
        checked.await.unwrap_or_else(|_| Err(Refused::Unchecked(Failure::Git(Error::Read("the check stopped".to_owned())))))
    }

    /// `git upload-pack`, started on `name`'s mirror: for its capabilities, or for one command on its stdin.
    fn upload_pack(&self, name: &Name, capabilities: bool) -> Result<Child, Error> {
        let path = self.path(name);
        let mut command = git(&path);
        for setting in CONFIG {
            command.args(["-c", setting]);
        }
        command.args(["upload-pack", "--strict", "--stateless-rpc"]);
        if capabilities {
            command.arg("--advertise-refs");
        }
        command.arg(&path).env("GIT_PROTOCOL", "version=2");
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        sys::own_group(&mut command);
        Command::from(command).kill_on_drop(true).spawn().map_err(|source| Error::Start { what: "upload-pack", source })
    }
}

/// [`pump`] within [`Limits::total`]. Cut short, git is stopped, and the answer breaks off instead of looking whole.
async fn deliver(
    child: &mut Child,
    input: &[u8],
    limits: Limits,
    answers: &mpsc::Sender<Result<Bytes, Stopped>>,
) -> Result<(u64, ExitStatus, String), Stopped> {
    let ended = tokio::time::timeout(limits.total, pump(child, input, limits, answers)).await.unwrap_or(Err(Stopped::Timeout));
    if let Err(why) = &ended {
        sys::stop(child).await;
        let _ = tokio::time::timeout(limits.idle, answers.send(Err(*why))).await;
    }
    ended
}

/// Gives git `input` and passes what it prints on, until it ends: how many bytes, how it ended, and the start of its
/// stderr.
async fn pump(
    child: &mut Child,
    input: &[u8],
    limits: Limits,
    answers: &mpsc::Sender<Result<Bytes, Stopped>>,
) -> Result<(u64, ExitStatus, String), Stopped> {
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (Some(mut stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else { return Err(Stopped::Unreadable) };
    let write = async move {
        // git may end without reading all of it; how it ended says what that means.
        let _ = stdin.write_all(input).await;
        Ok(())
    };
    let ((), bytes, stderr) = tokio::try_join!(write, pass(stdout, limits, answers), said(stderr))?;
    let status = child.wait().await.map_err(|_| Stopped::Unreadable)?;
    Ok((bytes, status, stderr))
}

/// Passes `from` on to the client piece by piece; how many bytes there were.
async fn pass(mut from: impl AsyncRead + Unpin, limits: Limits, answers: &mpsc::Sender<Result<Bytes, Stopped>>) -> Result<u64, Stopped> {
    let mut passed: u64 = 0;
    loop {
        let mut piece = BytesMut::with_capacity(CHUNK);
        let read = tokio::select! {
            read = tokio::time::timeout(limits.idle, from.read_buf(&mut piece)) => read,
            () = answers.closed() => return Err(Stopped::Gone),
        };
        let length = read.map_err(|_| Stopped::Timeout)?.map_err(|_| Stopped::Unreadable)?;
        if length == 0 {
            return Ok(passed);
        }
        passed = u64::try_from(length)
            .ok()
            .and_then(|length| passed.checked_add(length))
            .filter(|passed| *passed <= limits.bytes)
            .ok_or(Stopped::TooLarge)?;
        match tokio::time::timeout(limits.idle, answers.send(Ok(piece.freeze()))).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(Stopped::Gone),
            Err(_) => return Err(Stopped::Timeout),
        }
    }
}

/// The start of what git says on stderr, all of it read so that git never waits.
async fn said(mut stderr: impl AsyncRead + Unpin) -> Result<String, Stopped> {
    let mut start = Vec::new();
    let _ = (&mut stderr).take(MAX_STDERR).read_to_end(&mut start).await;
    let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
    Ok(String::from_utf8_lossy(&start).trim().to_owned())
}

#[cfg(unix)]
mod sys {
    use super::Child;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    /// `git upload-pack` starts `git pack-objects`: in a group of their own, both can be stopped.
    pub(super) fn own_group(command: &mut Command) {
        command.process_group(0);
    }

    /// Kills the group, then reaps git. The group's id can't be another's: git isn't reaped before.
    pub(super) async fn stop(child: &mut Child) {
        if let Some(id) = child.id() {
            #[expect(
                clippy::disallowed_methods,
                reason = "std has no safe killpg and the workspace forbids `unsafe`; once per answer cut short. The shell's own `kill`: the image has no other"
            )]
            let mut kill = tokio::process::Command::new("sh");
            kill.args(["-c", "kill -s KILL -- \"-$1\"", "sh", &id.to_string()]);
            let _ = kill.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().await;
        }
        let _ = child.kill().await;
    }
}

#[cfg(not(unix))]
mod sys {
    use super::Child;
    use std::process::Command;

    pub(super) fn own_group(_: &mut Command) {}

    pub(super) async fn stop(child: &mut Child) {
        let _ = child.kill().await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mek_core::clock::System;
    use mek_testkit::Scratch;
    use std::sync::Arc;
    use tokio::sync::oneshot;

    /// Generous: a test that waits for it has failed.
    const LONG: Duration = Duration::from_secs(60);
    const LIMITS: Limits = Limits { bytes: 1 << 20, check: LONG, total: LONG, idle: LONG };

    fn mirror(scratch: &Scratch) -> (Store, Name) {
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        let remote = crate::tests::remote(&source);
        let store = Store::new(scratch.join("mirror"));
        let name = Name::parse("o/r").expect("a name");
        store.fetch(&System, &name, &remote, None).expect("fetch");
        (store, name)
    }

    /// The answer's bytes, and why it was cut short if it was.
    pub(crate) async fn whole(mut answer: Answer) -> (Vec<u8>, Option<Stopped>) {
        let mut all = Vec::new();
        while let Some(piece) = answer.recv().await {
            match piece {
                Ok(piece) => all.extend_from_slice(&piece),
                Err(why) => return (all, Some(why)),
            }
        }
        (all, None)
    }

    /// `command=ls-refs` in protocol v2's packet lines.
    fn ls_refs() -> Ask {
        Ask::Command(Bytes::from_static(b"0014command=ls-refs\n0000"))
    }

    #[tokio::test]
    async fn git_answers_in_protocol_v2_and_gives_the_turn_back() {
        let scratch = Scratch::new("git-serve");
        let (store, name) = mirror(&scratch);
        let (turn, ended) = oneshot::channel::<()>();
        let answer = store.serve(Arc::new(System), &name, Ask::Capabilities, LIMITS, turn);
        let (said, cut) = whole(answer).await;
        let said = String::from_utf8_lossy(&said).into_owned();
        assert!(cut.is_none() && said.starts_with("000eversion 2\n"), "{said}");
        assert!(said.contains("fetch=") && said.contains("filter") && said.contains("shallow"), "{said}");
        assert!(ended.await.is_err(), "the turn is dropped");

        let (refs, cut) = whole(store.serve(Arc::new(System), &name, ls_refs(), LIMITS, ())).await;
        let refs = String::from_utf8_lossy(&refs).into_owned();
        assert!(cut.is_none() && refs.contains("refs/heads/main"), "{refs}");
    }

    #[tokio::test]
    async fn an_answer_past_its_bytes_is_cut_short() {
        let scratch = Scratch::new("git-serve-large");
        let (store, name) = mirror(&scratch);
        let (turn, ended) = oneshot::channel::<()>();
        let limits = Limits { bytes: 10, ..LIMITS };
        let (said, cut) = whole(store.serve(Arc::new(System), &name, ls_refs(), limits, turn)).await;
        assert_eq!((said.len(), cut), (0, Some(Stopped::TooLarge)));
        assert!(ended.await.is_err(), "the turn is dropped");
    }

    /// A `fetch` of `lines`.
    fn fetch(lines: &[&str]) -> Ask {
        let packet = |line: &str| format!("{:04x}{line}\n", line.len().saturating_add(5));
        let lines: String = lines.iter().map(|line| packet(line)).collect();
        Ask::Command(Bytes::from(format!("{}0001{lines}0000", packet("command=fetch"))))
    }

    /// What `store` answers to a `fetch` of `id` alone: a pack, or not.
    pub(crate) async fn gives(store: &Store, name: &Name, id: &str) -> bool {
        let want = format!("want {id}");
        let (said, cut) = whole(store.serve(Arc::new(System), name, fetch(&[&want, "done"]), LIMITS, ())).await;
        let said = String::from_utf8_lossy(&said).into_owned();
        assert_eq!(cut, None);
        if said.starts_with("000dpackfile\n") {
            return true;
        }
        assert_eq!(said, format!("004aERR upload-pack: not our ref {id}\n"), "nothing else is said");
        false
    }

    /// The source's objects that its branches and tags reach, and those they don't any more, after a deleted branch, a
    /// deleted tag, a force push and a pull request's merge commit that mek fetched by id. The mirror has them all.
    fn left_behind(scratch: &Scratch) -> (Store, Name, Vec<String>, Vec<String>) {
        let (store, name) = mirror(scratch);
        let source = scratch.join("remote");
        let work = |args: &[&str]| {
            let mut command = git(&source.join(".git"));
            command.arg("--work-tree").arg(&source).args(args);
            for who in ["AUTHOR", "COMMITTER"] {
                command.env(format!("GIT_{who}_NAME"), "t").env(format!("GIT_{who}_EMAIL"), "t@example.com");
            }
            let output = crate::run("test", &mut command).expect("git in the remote");
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        let change = |text: &str| {
            std::fs::write(source.join("a.txt"), text).expect("write");
            work(&["commit", "--quiet", "-a", "-m", text]);
            work(&["rev-parse", "HEAD"])
        };
        let object = |rev: &str| work(&["rev-parse", rev]);
        let remote = source.to_str().expect("UTF-8");
        let mirrored = || drop(store.fetch(&System, &name, remote, None).expect("fetch"));

        // Reached: an old commit, its directory and its file, a tag, and a tag that only another tag names.
        let old = object("main");
        work(&["tag", "-a", "inner", "-m", "inner"]);
        work(&["tag", "-a", "outer", "-m", "outer", "inner"]);
        work(&["tag", "file", "main:a.txt"]);
        let reached = vec![old.clone(), object("main^{tree}"), object("main:a.txt"), object("outer"), object("inner")];
        work(&["tag", "-d", "inner"]);

        // A deleted branch of two commits, a deleted tag, and a commit of main that a force push takes away.
        work(&["checkout", "--quiet", "-b", "gone"]);
        let mut gone = vec![change("secret"), object("gone^{tree}"), object("gone:a.txt")];
        gone.push(change("more"));
        work(&["tag", "-a", "gone-tag", "-m", "gone", "main"]);
        gone.push(object("gone-tag"));
        work(&["checkout", "--quiet", "main"]);
        gone.push(change("pushed by mistake"));
        mirrored();
        work(&["branch", "-D", "gone"]);
        work(&["tag", "-d", "gone-tag"]);
        work(&["reset", "--quiet", "--hard", &old]);
        change("instead");
        mirrored();
        // GitHub's merge of a pull request, which mek fetches by its id.
        let merge = work(&["commit-tree", "-p", "main", "-p", &gone[0], "-m", "merge", "main^{tree}"]);
        store.fetch_objects(&System, &name, remote, None, &[&merge]).expect("the merge commit");
        gone.push(merge);

        let all: Vec<&str> = reached.iter().chain(&gone).map(String::as_str).collect();
        assert!(store.has(&name, &all).expect("has"), "the mirror has them all");
        (store, name, reached, gone)
    }

    /// An object is served by its id only while a branch or a tag reaches it. What the mirror still has beside that is
    /// refused in the same words as what it never had.
    #[tokio::test]
    async fn only_what_a_branch_or_a_tag_reaches_is_served() {
        let scratch = Scratch::new("git-serve-unreached");
        let (store, name, reached, gone) = left_behind(&scratch);
        for id in &reached {
            assert!(gives(&store, &name, id).await, "{id}");
        }
        for id in gone.iter().map(String::as_str).chain([&*"12".repeat(20)]) {
            assert!(!gives(&store, &name, id).await, "{id}");
        }
        // One refused want refuses the request.
        let (wants, limits) = ([format!("want {}", reached[0]), format!("want {}", gone[0])], LIMITS);
        let (said, _) = whole(store.serve(Arc::new(System), &name, fetch(&[&wants[0], &wants[1], "done"]), limits, ())).await;
        assert!(String::from_utf8_lossy(&said).contains("not our ref") && said.len() == 0x4a, "no pack");
    }

    /// Nor does git learn of it from a client that says it has it: no acknowledgement, and no parent of a shallow
    /// commit when the history is deepened.
    #[tokio::test]
    async fn an_unreached_object_cant_be_had_as_a_shared_or_shallow_one() {
        let scratch = Scratch::new("git-serve-known");
        let (store, name, reached, gone) = left_behind(&scratch);
        let main = store.refs(&name).expect("refs").into_iter().find(|r| r.name == "refs/heads/main").expect("main").object;
        let ask = async |lines: &[&str]| {
            let (said, cut) = whole(store.serve(Arc::new(System), &name, fetch(lines), LIMITS, ())).await;
            assert_eq!(cut, None);
            String::from_utf8_lossy(&said).into_owned()
        };
        let want = format!("want {main}");
        let said = ask(&[&want, &format!("have {}", reached[0])]).await;
        assert!(said.contains(&format!("ACK {}", reached[0])), "{said}");
        for id in &gone {
            let said = ask(&[&want, &format!("have {id}")]).await;
            assert!(said.contains("NAK") && !said.contains(id.as_str()), "{said}");
        }
        // `gone[3]`'s parent is `gone[0]`: git would send it to whoever has the one and not its history.
        let shallow = format!("shallow {}", gone[3]);
        let said = ask(&[&want, &shallow, "deepen 2147483647", "done"]).await;
        assert!(said.contains("packfile") && !said.contains(&format!("unshallow {}", gone[3])), "{said}");
    }

    /// A request that can't be checked in time is refused, never served unchecked.
    #[tokio::test]
    async fn without_its_check_nothing_is_served() {
        let scratch = Scratch::new("git-serve-unchecked");
        let (store, name) = mirror(&scratch);
        let main = store.refs(&name).expect("refs")[0].object.clone();
        let limits = Limits { check: Duration::ZERO, ..LIMITS };
        let (said, cut) = whole(store.serve(Arc::new(System), &name, fetch(&[&format!("want {main}"), "done"]), limits, ())).await;
        let said = String::from_utf8_lossy(&said).into_owned();
        assert!(cut.is_none() && said.contains("ERR mek can't check this request now"), "{said}");
    }

    /// A client that reads nothing, or one that goes away, can't keep the turn.
    #[tokio::test]
    async fn a_silent_client_and_one_that_left_lose_the_turn() {
        let (answers, answer) = mpsc::channel(1);
        let limits = Limits { idle: Duration::from_millis(1), ..LIMITS };
        let stalled = pass(vec![0_u8; 3 * CHUNK].as_slice(), limits, &answers).await;
        assert_eq!(stalled, Err(Stopped::Timeout));
        drop(answer);
        assert_eq!(pass(&b"more"[..], LIMITS, &answers).await, Err(Stopped::Gone));
        // git that prints nothing.
        let (answers, _answer) = mpsc::channel(1);
        let (silent, _other) = tokio::io::duplex(1);
        assert_eq!(pass(silent, limits, &answers).await, Err(Stopped::Timeout));
    }

    /// Past the whole time git is stopped. A stand-in that never ends by itself: only the limit can end it, however
    /// slow the host.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_answer_past_its_time_is_stopped() {
        #[expect(clippy::disallowed_methods, reason = "a stand-in for a git that never ends")]
        let mut command = std::process::Command::new("sleep");
        command.arg("600").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        sys::own_group(&mut command);
        let mut child = Command::from(command).kill_on_drop(true).spawn().expect("sleep");
        let (answers, answer) = mpsc::channel(1);
        let limits = Limits { total: Duration::from_millis(1), ..LIMITS };
        let ended = deliver(&mut child, b"", limits, &answers).await;
        drop(answers);
        assert_eq!(ended.err(), Some(Stopped::Timeout));
        assert!(child.id().is_none(), "it is stopped and reaped");
        assert_eq!(whole(answer).await, (Vec::new(), Some(Stopped::Timeout)), "the client sees it break off");
    }

    /// Stopping git stops what it started: the group's other process holds the pipe open until it is dead.
    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_kills_the_children_too() {
        #[expect(clippy::disallowed_methods, reason = "a stand-in for git that starts a child")]
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "sleep 600 & echo started; wait"]).stdin(Stdio::null()).stdout(Stdio::piped());
        sys::own_group(&mut command);
        let mut child = Command::from(command).kill_on_drop(true).spawn().expect("sh");
        let mut stdout = child.stdout.take().expect("stdout");
        let mut line = [0_u8; 8];
        stdout.read_exact(&mut line).await.expect("it started");
        sys::stop(&mut child).await;
        let mut rest = Vec::new();
        tokio::time::timeout(LONG, stdout.read_to_end(&mut rest)).await.expect("the child is dead too").expect("read");
    }
}
