//! What a job found on its warm slot, for one line of its log and the check's `Time:` line: how far the slot's checkout
//! and its last build were from the job's commit, what was dropped for room, and the free space. It is there to explain
//! why one warm build takes seconds and the next as long as a clean machine's (docs/machines.md, "How warm was it").
//!
//! The slot's last jobs are in [`RECORD`], in the checkout's repository: root's alone, so a job's command can't write it.
//! The log is public where the repository is: the line has commits of that repository, functions and figures, and a
//! command only as eight digits of its digest.

#![deny(clippy::arithmetic_side_effects)]

use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use mek_machines::job::{OnSlot, Spec};

use super::room::{Made, gib};

/// The file with the slot's last jobs, the latest last: for each kind its last that ended, and its last that began since.
/// That one may have been cut off and have built nothing, so it doesn't take the other's place.
const RECORD: &str = "mek-jobs";

/// How many jobs the record keeps.
const KEPT: usize = 32;

/// A job's command as the record and the log name it: its function, and eight digits of a digest of what runs, where and
/// with which variables. Two jobs of one kind ran the same command, so cargo built the same things for both. nextest's filter
/// (`-E`) is left out: it can vary by commit, and picks what runs from the same build.
pub(super) fn kind(spec: &Spec) -> String {
    let filter = |n: usize| spec.argv.get(n).is_some_and(|a| a == "-E");
    let argv = spec.argv.iter().enumerate().filter(|(n, _)| !filter(*n) && !n.checked_sub(1).is_some_and(filter));
    let argv: Vec<&String> = argv.map(|(_, a)| a).collect();
    let what = serde_json::to_vec(&(&argv, &spec.workspace, &spec.env)).unwrap_or_default();
    let digest = ring::digest::digest(&ring::digest::SHA256, &what);
    let hex: String = digest.as_ref().iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}/{hex}", spec.function)
}

/// An earlier job of the slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Earlier {
    pub commit: String,
    /// Its [`kind`]; `None` for a job of before the record.
    pub kind: Option<String>,
    /// Whether its command ran to an end: one that was cut off may have built nothing.
    pub ended: bool,
}

/// The slot's last jobs, the latest last; none where there is no record. A line that can't be read is left out.
pub(super) fn earlier(git_dir: &Path) -> Vec<Earlier> {
    let text = std::fs::read_to_string(git_dir.join(RECORD)).unwrap_or_default();
    let read = |line: &str| {
        let mut words = line.split(' ');
        let (commit, kind, how) = (words.next()?, words.next()?, words.next()?);
        let fine = commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
        fine.then(|| Earlier { commit: commit.to_owned(), kind: Some(kind.to_owned()), ended: how == "ended" })
    };
    text.lines().filter_map(read).collect()
}

/// Records that a job of `kind` has the slot at `commit`, and whether its command has `ended`.
pub(super) fn record(git_dir: &Path, commit: &str, kind: &str, ended: bool) -> anyhow::Result<()> {
    let mut jobs = earlier(git_dir);
    jobs.retain(|j| j.kind.as_deref() != Some(kind) || (j.ended && !ended));
    jobs.push(Earlier { commit: commit.to_owned(), kind: Some(kind.to_owned()), ended });
    let mut text = String::new();
    for job in jobs.iter().skip(jobs.len().saturating_sub(KEPT)) {
        let how = if job.ended { "ended" } else { "began" };
        let _ = writeln!(text, "{} {} {how}", job.commit, job.kind.as_deref().unwrap_or_default());
    }
    // Whole or not at all: a machine can stop at any moment.
    let part = git_dir.join(format!("{RECORD}.part"));
    std::fs::write(&part, text).with_context(|| format!("writing {}", part.display()))?;
    std::fs::rename(&part, git_dir.join(RECORD)).context("recording the slot's job")
}

/// An earlier job, and how many files differ between its commit and this job's; `None` when git couldn't say.
pub(super) type Distance = (Earlier, Option<u32>);

/// What the slot's checkout did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Moved {
    /// The slot's last job; `None` on a new slot.
    pub last: Option<Distance>,
    /// Its last job of this job's [`kind`] whose command ended: what the kept build is of.
    pub same: Option<Distance>,
    /// How many of the commit's files have a new modification time, for which cargo builds their crates again.
    pub rewritten: u32,
    pub fetched: Duration,
    pub checked_out: Duration,
    /// Comparing the files with the commit's.
    pub compared: Duration,
    /// The commit's files.
    pub files: super::tree::Listing,
}

/// How many of `files`, below `src`, were written at `since` or later.
pub(super) fn written_since<'a>(src: &Path, files: impl Iterator<Item = &'a str>, since: SystemTime) -> u32 {
    let new = |f: &&str| std::fs::symlink_metadata(src.join(f)).and_then(|m| m.modified()).is_ok_and(|at| at >= since);
    u32::try_from(files.filter(new).count()).unwrap_or(u32::MAX)
}

/// The slot's number, as its machine's environment has it.
pub(super) fn number() -> Option<u8> {
    std::env::var(mek_machines::slots::SLOT_ENV).ok()?.parse().ok()
}

/// The figures of slot `n` for the report: `moved` is `None` when the checkout failed, `made` when the volume couldn't be measured.
pub(super) fn figures(n: Option<u8>, moved: Option<&Moved>, made: Option<&Made>) -> OnSlot {
    OnSlot {
        n,
        rewritten: moved.map(|m| m.rewritten),
        known: moved.is_some_and(|m| m.same.is_some()),
        differ: moved.and_then(|m| m.same.as_ref()).and_then(|(_, files)| *files),
        dropped: made.filter(|m| !m.dropped.is_empty()).map_or(0, |m| m.after.free.saturating_sub(m.before.free)),
        free_before: made.map(|m| m.before.free),
        free_after: None,
    }
}

/// The line for the job's log.
pub(super) fn line(n: Option<u8>, moved: Option<&Moved>, made: Option<&Made>) -> String {
    let mut out = format!("mek job: slot{}: ", n.map_or_else(String::new, |n| format!(" {n}")));
    let job = |(job, files): &Distance| {
        let commit = job.commit.get(..10).unwrap_or_default();
        let cut = if job.ended { "" } else { ", cut off" };
        let kind = job.kind.as_deref().unwrap_or("a job of no record");
        let files = files.map_or_else(|| "unknown".to_owned(), |n| n.to_string());
        format!("{commit} ({kind}{cut}), files that differ: {files}")
    };
    match moved {
        None => out.push_str("its checkout failed: the source is elsewhere, so cargo builds every crate of it again"),
        Some(m) => {
            let _ = match &m.last {
                Some(last) => write!(out, "last job {}", job(last)),
                None => write!(out, "no job before"),
            };
            let _ = match &m.same {
                Some(same) => write!(out, "; last with this command {}", job(same)),
                None => write!(out, "; none before with this command"),
            };
            let _ = write!(
                out,
                "; files rewritten: {}; fetch {:.2} s, checkout {:.2} s, compare {:.2} s",
                m.rewritten,
                m.fetched.as_secs_f64(),
                m.checked_out.as_secs_f64(),
                m.compared.as_secs_f64()
            );
        }
    }
    if let Some(made) = made {
        let _ = if made.dropped.is_empty() {
            write!(out, "; nothing dropped for room, {} free", gib(made.after.free))
        } else {
            write!(out, "; dropped for room: {}", made.filled())
        };
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::super::room::{Rung, Space};
    use super::*;

    fn commit(c: char) -> String {
        c.to_string().repeat(40)
    }

    #[test]
    fn the_record_keeps_each_kinds_last_job_and_the_latest_last() {
        let scratch = mek_testkit::Scratch::new("slot-record");
        let dir = scratch.path();
        assert_eq!(earlier(dir), []);
        record(dir, &commit('a'), "test/1", true).expect("a");
        record(dir, &commit('b'), "lint/1", true).expect("b");
        record(dir, &commit('c'), "test/1", false).expect("c");
        let of = |c, kind: &str, ended| Earlier { commit: commit(c), kind: Some(kind.to_owned()), ended };
        assert_eq!(earlier(dir), [of('a', "test/1", true), of('b', "lint/1", true), of('c', "test/1", false)], "cut off so far");
        record(dir, &commit('c'), "test/1", true).expect("c ended");
        assert_eq!(earlier(dir), [of('b', "lint/1", true), of('c', "test/1", true)]);
        for n in 0..40 {
            record(dir, &commit('d'), &format!("k/{n}"), true).expect("more kinds");
        }
        assert_eq!((earlier(dir).len(), earlier(dir)[31].kind.as_deref()), (KEPT, Some("k/39")));
        std::fs::write(dir.join(RECORD), format!("junk\n{} test/1 ended\nx y z\n", commit('e'))).expect("junk");
        assert_eq!(earlier(dir), [of('e', "test/1", true)]);
    }

    #[test]
    fn the_line_and_the_figures_say_what_the_job_found() {
        let space = |free| Space { total: 48 << 30, used: 0, free };
        let job = |c, kind: Option<&str>, ended| Earlier { commit: commit(c), kind: kind.map(str::to_owned), ended };
        let moved = Moved {
            last: Some((job('a', Some("lint/1"), false), Some(3))),
            same: Some((job('b', Some("test/2"), true), Some(310))),
            rewritten: 4,
            fetched: Duration::from_millis(1_200),
            checked_out: Duration::from_millis(6_310),
            compared: Duration::from_millis(90),
            ..Moved::default()
        };
        let none = Made { before: space(12 << 30), after: space(12 << 30), dropped: Vec::new() };
        assert_eq!(
            line(Some(3), Some(&moved), Some(&none)),
            "mek job: slot 3: last job aaaaaaaaaa (lint/1, cut off), files that differ: 3; last with this command bbbbbbbbbb (test/2), \
             files that differ: 310; files rewritten: 4; fetch 1.20 s, checkout 6.31 s, compare 0.09 s; nothing dropped for room, 12.0 GiB free\n"
        );
        let some = Made { before: space(3 << 30), after: space(20 << 30), dropped: vec![Rung::Incremental, Rung::Target] };
        let fresh = Moved { last: Some((job('a', None, true), None)), ..Moved::default() };
        assert_eq!(
            line(None, Some(&fresh), Some(&some)),
            "mek job: slot: last job aaaaaaaaaa (a job of no record), files that differ: unknown; none before with this command; \
             files rewritten: 0; fetch 0.00 s, checkout 0.00 s, compare 0.00 s; dropped for room: target's incremental state, then target/ \
             (3.0 GiB free then, 20.0 GiB now)\n"
        );
        assert!(line(Some(0), None, None).contains("its checkout failed"));
        let figures = figures(Some(3), Some(&moved), Some(&some));
        assert_eq!((figures.rewritten, figures.differ, figures.dropped >> 30), (Some(4), Some(310), 17));
    }

    #[test]
    fn a_kind_is_the_command_and_shows_none_of_its_variables() {
        let spec = |argv: &[&str], value: &str| -> Spec {
            serde_json::from_value(serde_json::json!({
                "id": "", "function": "test", "workspace": "", "env": { "A": value },
                "source": { "kind": "tarball", "url": "", "token": "", "commit": "" }, "argv": argv, "time_limit_secs": 1,
            }))
            .expect("a spec")
        };
        let one = kind(&spec(&["cargo", "test"], "a-value"));
        assert_eq!(one, kind(&spec(&["cargo", "test"], "a-value")));
        assert!(one.starts_with("test/") && one.len() == 13 && !one.contains("a-value"), "{one}");
        assert_ne!(one, kind(&spec(&["cargo", "test", "-p", "a"], "a-value")));
        assert_ne!(one, kind(&spec(&["cargo", "test"], "b")));
        assert_eq!(one, kind(&spec(&["cargo", "test", "-E", "test(a)"], "a-value")), "a filter builds nothing else");
    }
}
