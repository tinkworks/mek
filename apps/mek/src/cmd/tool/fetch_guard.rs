//! `mek tool fetch-guard`: runs a download whose tool has no limit on a slow connection (cargo-xwin gives its HTTP client
//! none), as `cargo fetch`'s own limit does for the crates: a try that crawls is stopped, and another one starts on new
//! connections. The last try may crawl, so a slow network still passes, until the time for all of them is over.
//!
//! The speed is the machine's: a machine has one job, and its fetch phase runs one command at a time. Where the kernel
//! doesn't say what came (`/proc`: a Mac), only the time for all tries counts.
//!
//! For a command that can be stopped at any point and started again. `cargo xwin cache xwin` can: it checks each file
//! that a stopped try left against Microsoft's SHA-256, unpacks again from the start, and writes its `DONE` last. A try
//! that is stopped is never the command's answer, and `mek job` saves a cache only after an answer of 0.

use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;

use super::{exit_of, process};

/// What a guarded download may do.
#[derive(Clone, Copy, Debug)]
struct Limits {
    /// How many tries are stopped when they crawl, before the one that isn't.
    guarded: u32,
    /// A try crawls when fewer bytes than this came in a second, over a whole `window`.
    bytes_per_sec: u64,
    window: Duration,
    /// For all tries together.
    total: Duration,
    /// How often a try is looked at.
    look: Duration,
}

/// The speed and the window are `cargo fetch`'s (`FETCH` in `mek_github`'s `commands`). The total is under the 30 minutes
/// `mek job` gives the command, so that this says why it ended, and over the 1,064 s the SDK took at its slowest (simee,
/// 2026-12-19).
const LIMITS: Limits = Limits {
    guarded: 2,
    bytes_per_sec: 1_000_000,
    window: Duration::from_secs(10),
    total: Duration::from_mins(25),
    look: Duration::from_millis(100),
};

/// Linux's `USER_HZ`: what `/proc/<pid>/stat` counts a process's time in.
const TICKS_PER_SEC: u64 = 100;

/// What a try has done since it started, as counters that only grow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Done {
    received: u64,
    /// Processor time, in ticks: a try that unpacks what came receives nothing, and doesn't crawl.
    ticks: u64,
}

/// One window of a try after another.
struct Watch {
    began: Duration,
    then: Done,
}

impl Watch {
    /// Whether the window that ends `at` (since the try's start) was a crawl: little came, and the processor was idle, under
    /// a fifth of one core. False within a window.
    fn crawled(&mut self, at: Duration, now: Done, limits: &Limits) -> bool {
        let took = at.saturating_sub(self.began);
        if took < limits.window {
            return false;
        }
        let secs = took.as_secs().max(1);
        let received = now.received.saturating_sub(self.then.received);
        let ticks = now.ticks.saturating_sub(self.then.ticks);
        *self = Watch { began: at, then: now };
        received < limits.bytes_per_sec.saturating_mul(secs) && ticks < TICKS_PER_SEC.saturating_mul(secs) / 5
    }
}

/// How one try ended.
enum Ended {
    Exit(i32),
    Crawled,
    OutOfTime,
}

pub(super) fn run(argv: &[String]) -> anyhow::Result<i32> {
    guard(argv, &LIMITS, done)
}

fn guard(argv: &[String], limits: &Limits, done: impl Fn(u32) -> Option<Done>) -> anyhow::Result<i32> {
    let (program, args) = argv.split_first().context("fetch-guard needs a command")?;
    let shown = argv.join(" ");
    let began = Instant::now();
    let mut n = 0u32;
    loop {
        let mut child = process(program).args(args).stdin(Stdio::null()).spawn().with_context(|| format!("running {program}"))?;
        let ended = one(&mut child, n < limits.guarded, began, limits, &done);
        if !matches!(ended, Ok(Ended::Exit(_))) {
            let _ = child.kill();
            let _ = child.wait();
        }
        match ended? {
            Ended::Exit(code) => return Ok(code),
            Ended::Crawled => {
                n = n.saturating_add(1);
                println!(
                    "mek tool fetch-guard: `{shown}` got under {} MB/s for {} s: stopped, and tried again on new connections",
                    limits.bytes_per_sec / 1_000_000,
                    limits.window.as_secs()
                );
            }
            Ended::OutOfTime => {
                println!(
                    "mek tool fetch-guard: gave up on `{shown}`: it wasn't done after {} s and {} tries. Its server or the network \
                     is slow; nothing of it is kept in mek's cache. Run the check again",
                    limits.total.as_secs(),
                    n.saturating_add(1)
                );
                return Ok(1);
            }
        }
    }
}

#[expect(clippy::disallowed_methods, reason = "std has no wait with a deadline, and the speed has to be looked at anyway")]
fn one(
    child: &mut Child,
    guarded: bool,
    all_began: Instant,
    limits: &Limits,
    done: &impl Fn(u32) -> Option<Done>,
) -> anyhow::Result<Ended> {
    let began = Instant::now();
    let pid = child.id();
    let mut watch: Option<Watch> = None;
    loop {
        if let Some(status) = child.try_wait().context("waiting for the download")? {
            return Ok(Ended::Exit(exit_of(status)));
        }
        if all_began.elapsed() >= limits.total {
            return Ok(Ended::OutOfTime);
        }
        if guarded && let Some(now) = done(pid) {
            let at = began.elapsed();
            if watch.get_or_insert(Watch { began: at, then: now }).crawled(at, now, limits) {
                return Ok(Ended::Crawled);
            }
        }
        std::thread::sleep(limits.look);
    }
}

/// What the machine received and how long process `pid` ran, where the kernel says.
fn done(pid: u32) -> Option<Done> {
    Some(Done {
        received: received(&std::fs::read_to_string("/proc/net/dev").ok()?)?,
        ticks: ticks(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?,
    })
}

/// The bytes every interface but loopback received, from `/proc/net/dev`. `None` when it names no such interface.
fn received(dev: &str) -> Option<u64> {
    dev.lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim() != "lo")
        .filter_map(|(_, counts)| counts.split_whitespace().next()?.parse::<u64>().ok())
        .reduce(u64::saturating_add)
}

/// The user and system time in `/proc/<pid>/stat`, in ticks: its fields 14 and 15. The second is the program's name in
/// brackets, which may have spaces and brackets of its own.
fn ticks(stat: &str) -> Option<u64> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let (user, system): (u64, u64) = (fields.next()?.parse().ok()?, fields.next()?.parse().ok()?);
    Some(user.saturating_add(system))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STILL: Done = Done { received: 0, ticks: 0 };

    /// A window of no time: every look is a whole one.
    fn at_once(total: Duration) -> Limits {
        Limits { window: Duration::ZERO, look: Duration::from_millis(1), total, ..LIMITS }
    }

    fn sh(script: &str) -> Vec<String> {
        ["sh", "-c", script].iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_window_crawls_when_little_came_and_nothing_was_computed() {
        let secs = Duration::from_secs;
        let after = |received: u64, ticks: u64| {
            let mut watch = Watch { began: Duration::ZERO, then: Done { received: 7, ticks: 3 } };
            watch.crawled(secs(10), Done { received: 7 + received, ticks: 3 + ticks }, &LIMITS)
        };
        assert!(after(0, 0), "a stall");
        assert!(after(3_000_000, 30), "300 kB/s");
        assert!(!after(10_000_000, 0), "1 MB/s");
        assert!(!after(0, 200), "unpacking what came");

        // Each window is judged by what came in it, not by the ones before.
        let mut watch = Watch { began: Duration::ZERO, then: STILL };
        let fast = Done { received: 900_000_000, ticks: 0 };
        assert!(!watch.crawled(secs(9), STILL, &LIMITS), "no whole window yet");
        assert!(!watch.crawled(secs(10), fast, &LIMITS));
        assert!(!watch.crawled(secs(19), fast, &LIMITS));
        assert!(watch.crawled(secs(20), fast, &LIMITS), "the last file stalls after a fast start");
    }

    #[test]
    fn a_try_that_crawls_is_stopped_and_the_next_one_answers() {
        let scratch = mek_testkit::Scratch::new("guard-again");
        let tries = scratch.path().join("tries");
        // The first try hangs for good; a later one answers.
        let script = format!("echo x >> '{0}'; [ $(wc -l < '{0}') -ge 2 ] || exec sleep 600; exit 3", tries.display());
        let ran = || std::fs::read_to_string(&tries).map_or(0, |s| s.lines().count());
        // Only what the first try does is a crawl, once it is under way.
        let limits = at_once(Duration::from_secs(60));
        assert_eq!(guard(&sh(&script), &limits, |_| (ran() == 1).then_some(STILL)).expect("ran"), 3);
        assert!(ran() >= 2);
    }

    #[test]
    fn the_last_try_may_crawl_but_not_past_the_time_for_all() {
        let began = Instant::now();
        let limits = at_once(Duration::from_millis(200));
        assert_eq!(guard(&sh("exec sleep 600"), &limits, |_| Some(STILL)).expect("ran"), 1, "a try that was stopped never passes");
        assert!(began.elapsed() >= Duration::from_millis(200), "the third try had the rest of the time");
        // Where the speed isn't known, only the time counts.
        assert_eq!(guard(&sh("exec sleep 600"), &limits, |_| None).expect("ran"), 1);
        assert_eq!(guard(&sh("exit 0"), &at_once(Duration::from_secs(60)), |_| None).expect("ran"), 0);
    }

    #[test]
    fn the_kernels_counters_are_read() {
        let dev = "Inter-|   Receive                                                |  Transmit\n\
                   \u{20}face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n\
                   \u{20}   lo: 9999999      10    0    0    0     0          0         0  9999999      10    0    0    0     0       0          0\n\
                   \u{20} eth0:1500000     900    0    0    0     0          0         0    80000     700    0    0    0     0       0          0\n\
                   \u{20} eth1:     500       9    0    0    0     0          0         0      100       1    0    0    0     0       0          0\n";
        assert_eq!(received(dev), Some(1_500_500));
        assert_eq!(received("nothing"), None);
        let stat = "42 (cargo (x) y) S 1 42 42 0 -1 4194304 100 0 0 0 250 50 7 7 20 0 9 0 100 1 2";
        assert_eq!(ticks(stat), Some(300));
        assert_eq!(ticks("42 (cargo) S 1"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_says_what_this_process_did() {
        assert!(std::fs::read_to_string("/proc/self/stat").ok().and_then(|stat| ticks(&stat)).is_some());
    }
}
