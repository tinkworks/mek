//! The `job` user's processes on this machine, as Linux lists them in `/proc`: none may be left when a job's source is
//! about to be fetched and compared with its commit.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use mek_core::clock::Clock;
use mek_core::retry::Sleeper;
use mek_core::wait::{Budget, until};

/// How long processes that were ended may take to go. One that waits on a busy disk goes only after that.
const GONE: Budget = Budget { cap: Duration::from_secs(10), poll: Duration::from_millis(10) };

/// Linux's `ESRCH`: a process that ended after its file was opened.
const NO_SUCH_PROCESS: i32 = 3;

/// Waits until `look` finds no process, for as long as [`GONE`]. `end` ends them all: asked only when `look` finds one that
/// it wasn't asked about before, so never when there is none.
pub(super) async fn none_left<S: Sleeper>(
    clock: &dyn Clock,
    sleeper: &S,
    mut look: impl FnMut() -> anyhow::Result<BTreeSet<u32>>,
    mut end: impl FnMut(),
) -> anyhow::Result<()> {
    let mut told = BTreeSet::new();
    let looked = until(clock, sleeper, "the processes of an earlier job to end", GONE, || {
        let live = match look() {
            Ok(live) => live,
            Err(e) => return Some(Err(e)),
        };
        if live.is_empty() {
            return Some(Ok(()));
        }
        if !live.is_subset(&told) {
            end();
            told.extend(live);
        }
        None
    });
    looked.await?
}

/// The processes in `proc` that run as `uid` and haven't ended.
pub(super) fn live(proc: &Path, uid: u32) -> anyhow::Result<BTreeSet<u32>> {
    let mut found = BTreeSet::new();
    for entry in std::fs::read_dir(proc).with_context(|| format!("listing {}", proc.display()))? {
        let entry = entry.with_context(|| format!("listing {}", proc.display()))?;
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else { continue };
        let path = entry.path().join("status");
        let status = match std::fs::read(&path) {
            Ok(status) => status,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(NO_SUCH_PROCESS) => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        // A process's name may be any bytes.
        if is_live(&String::from_utf8_lossy(&status), uid).with_context(|| format!("{} isn't as expected", path.display()))? {
            found.insert(pid);
        }
    }
    Ok(found)
}

/// Whether the process with this `status` has `uid` as any of its four user ids and hasn't ended. One whose first thread has
/// ended is a zombie by its state, and still runs while it has other threads. `None`: a line is missing.
fn is_live(status: &str, uid: u32) -> Option<bool> {
    let field = |name: &str| status.lines().find_map(|line| line.strip_prefix(name));
    let uids = field("Uid:")?;
    let ended = field("State:")?.trim_start().starts_with(['Z', 'X']);
    let threads: u32 = field("Threads:")?.trim().parse().ok()?;
    Some(uids.split_whitespace().any(|id| id.parse() == Ok(uid)) && (!ended || threads > 1))
}

#[cfg(test)]
mod tests {
    use super::super::tests::Moves;
    use super::*;
    use mek_core::clock::Fake;

    fn status(state: &str, uids: &str, threads: u32) -> String {
        format!("Name:\ta\nUmask:\t0022\nState:\t{state}\nPid:\t1\nUid:\t{uids}\nGid:\t7\t7\t7\t7\nThreads:\t{threads}\n")
    }

    #[test]
    fn only_processes_of_the_user_that_havent_ended_are_found() {
        let scratch = mek_testkit::Scratch::new("job-processes");
        let proc = scratch.path();
        let (ours, roots) = ("1001\t1001\t1001\t1001", "0\t0\t0\t0");
        for (pid, text) in [
            ("1", status("S (sleeping)", roots, 1)),
            ("20", status("R (running)", ours, 1)),
            ("21", status("Z (zombie)", ours, 1)),
            ("22", status("Z (zombie)", ours, 2)),
            ("23", status("D (disk sleep)", "1001\t0\t0\t0", 1)),
            ("24", status("S (sleeping)", "10011\t10011\t10011\t10011", 1)),
            ("self", status("R (running)", ours, 1)),
        ] {
            std::fs::create_dir(proc.join(pid)).expect("made");
            std::fs::write(proc.join(pid).join("status"), text).expect("written");
        }
        // One that ended since the directory was listed.
        std::fs::create_dir(proc.join("25")).expect("made");
        assert_eq!(live(proc, 1001).expect("read"), BTreeSet::from([20, 22, 23]));

        std::fs::write(proc.join("20/status"), b"Name:\t\xff\n").expect("written");
        assert!(live(proc, 1001).is_err(), "what can't be told isn't nothing");
        assert!(live(&proc.join("none"), 1001).is_err());
    }

    /// What was asked of a wait whose looks find `found`, one after the other and then the last again: how often it ended
    /// processes, how long it took and whether none is left.
    async fn waited(found: &[&[u32]]) -> (u32, Duration, bool) {
        let clock = Fake::at_unix(0);
        let (mut looks, mut ends) = (found.iter(), 0_u32);
        let mut last = BTreeSet::new();
        let look = || {
            if let Some(next) = looks.next() {
                last = next.iter().copied().collect();
            }
            Ok(last.clone())
        };
        let done = none_left(&clock, &Moves(clock.clone()), look, || ends = ends.saturating_add(1)).await;
        (ends, clock.unix(), done.is_ok())
    }

    #[tokio::test]
    async fn processes_are_ended_once_each_and_waited_for_up_to_a_limit() {
        assert_eq!(waited(&[&[]]).await, (0, Duration::ZERO, true), "nothing to end, nothing started");
        assert_eq!(waited(&[&[4, 5], &[4], &[4], &[]]).await, (1, GONE.poll * 3, true));
        assert_eq!(waited(&[&[4], &[4, 6], &[6], &[]]).await, (2, GONE.poll * 3, true), "one that came since is ended too");
        assert_eq!(waited(&[&[4]]).await, (1, GONE.cap, false));
        let clock = Fake::at_unix(0);
        let sleeper = Moves(clock.clone());
        let unread = none_left(&clock, &sleeper, || anyhow::bail!("unread"), || panic!("nothing is known to end"));
        assert_eq!(unread.await.expect_err("it can't tell").to_string(), "unread");
    }
}
