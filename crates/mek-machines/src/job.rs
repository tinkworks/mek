//! What passes between mek and the program on a machine (`mek job`), whoever provides the machine:
//! Fly, or a runner on someone's own computer (#231).
//!
//! The machine is started with its booking's id and a token, `MEK_JOB` and `MEK_JOB_TOKEN`. With them
//! it asks mek for its [`Spec`], fetches the source the spec names, runs the spec's `argv` with no
//! shell, sends its log in pieces and ends with one [`Report`]. The token is an HMAC of the id under a
//! secret only mek holds, so it opens that job's routes and no other, and mek keeps no list of tokens.
//! Every route checks it in constant time before it reads a byte of the body.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;

use ring::hmac;
use serde::{Deserialize, Serialize};

use crate::fetch::Fetch;

/// The most a job's log may hold; past it, later pieces are dropped and the report says so.
pub const MAX_LOG: usize = 8 << 20;

/// The most one log piece may be.
pub const MAX_PIECE: usize = 256 << 10;

/// Where the job's files come from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// A gzipped tarball of one commit, fetched with a bearer token that can read only that
    /// repository and expires within the hour (GitHub's `/tarball/{sha}`). The first directory in it
    /// is dropped. mek's own git service (#185) replaces this.
    Tarball {
        /// The URL.
        url: String,
        /// The token, sent as `Authorization: Bearer`. Never written to the log.
        token: String,
        /// The commit, to check the tarball's directory name against.
        commit: String,
    },
}

/// What the machine is to do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    /// The booking's id: the job, as the machine knows it.
    pub id: String,
    /// The function that asked for it, such as `test`: for the log.
    pub function: String,
    /// The files.
    pub source: Source,
    /// The directory to run in, relative to the source's root; empty for the root.
    pub workspace: String,
    /// Commands run first, with the network, to fetch what the command needs: `cargo fetch --locked`,
    /// `bazel fetch` (#230). Each with no shell; mek's functions build them, never a pipeline.
    #[serde(default)]
    pub prepare: Vec<Vec<String>>,
    /// What mek's own code does with the network before `prepare`: pinned downloads, and the cache
    /// restored before and saved after `prepare` (#230, [`crate::fetch`]).
    #[serde(default, skip_serializing_if = "Fetch::is_empty")]
    pub fetch: Fetch,
    /// Whether the source needs a `.git` (`commands::needs_git`): HEAD at the commit, the index and the commit's
    /// objects, for tests that read git (`git ls-files`, `git archive HEAD`). A machine with no slot's checkout
    /// fetches the commit with git instead of the tarball, and says so as its own failure when that fails.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub git: bool,
    /// The id of the commit's tree, 40 hex digits: `mek job` runs nothing on other files ([`NOT_THE_COMMITS`]). `None`
    /// for a box run, and from a mek of before this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// The packages of mek's list the job sees, by name (#164, `mek_core::packages`): the machine has them all, and one
    /// that isn't named says which setting names it. `None`: the repository never set the setting, and sees them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packages: Option<Vec<String>>,
    /// The command and its arguments, run with no shell and no network. In `prepare`, `argv` and `env`'s
    /// values, a leading `~/` is the job's home ([`crate::fetch::HOME`]). mek's functions build it; no
    /// pipeline writes it.
    pub argv: Vec<String>,
    /// The command's environment, besides `PATH`, `HOME` and the toolchain's: names and values mek's
    /// functions allow.
    pub env: BTreeMap<String, String>,
    /// The longest the command may run, in seconds; then it is killed and the report says so.
    pub time_limit_secs: u64,
    /// Files that differ from the source's commit, written over it before anything runs: a developer's
    /// working tree for a box run (#278). Empty for every pipeline job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlay: Vec<OverlayFile>,
    /// What the command may reach: none for a pipeline's jobs, the internet for a box run (owner's decision,
    /// 2026-12-19; tiers between the two are #288).
    #[serde(default, skip_serializing_if = "Network::is_none")]
    pub network: Network,
    /// A file the jobs of one run pass to each other, such as a partitioned `test()`'s archive of test binaries (#407).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<Handoff>,
    /// Which run of the same files a pipeline's job is of, from 1: more when it runs again on them. It tells mek's
    /// dispatches apart (`mek-github`'s `dispatch_key`), and the machine isn't told.
    #[serde(skip)]
    pub round: i32,
    /// The checks one machine runs for several jobs (a pipeline's `together`), in place of `prepare` and `argv`: the
    /// report has one [`PartReport`] for each, in this order. At most [`MAX_PARTS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
}

/// The most checks one machine runs together: with it a report stays well under what mek takes of one.
pub const MAX_PARTS: usize = 16;

/// The most of one part's log that is kept: all of them, and what is said of them all, fit in [`MAX_LOG`].
pub const MAX_PART_LOG: usize = MAX_LOG / (MAX_PARTS + 1);

/// One check of a [`Spec::parts`]: what a job of its own would be, on the source and with the time that all share.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// The function that asked for it, such as `shellLint`.
    pub function: String,
    /// The directory to run in, as [`Spec::workspace`].
    pub workspace: String,
    /// Run first, with the network. One that several parts of a workspace name runs once.
    pub prepare: Vec<Vec<String>>,
    /// The command, with no network.
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// When it runs: the parts of a lower stage have ended, and their processes are stopped, before the `prepare` of a
    /// higher one starts. So a part can't change the answer of one of a lower stage, whatever code of the repository's
    /// it runs.
    pub stage: u8,
}

/// How the [`Spec::parts`] of a job ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parts {
    /// What the lines that divide the job's log have in them ([`part_line`]). `mek job` makes it up and no part sees
    /// it, so none can write such a line.
    pub mark: String,
    /// One for each part, in the spec's order.
    pub ended: Vec<PartReport>,
}

/// How one part ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartReport {
    /// [`Ending::Broken`] when its `prepare` failed or its command didn't start.
    pub ending: Ending,
    pub exit: Option<i32>,
    pub summary: String,
    /// How long its command ran.
    pub run_ms: u64,
    /// How many bytes of its log past [`MAX_PART_LOG`] weren't kept.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: u64,
}

/// The line before part `label`'s log (its place in [`Spec::parts`], or [`ALL_PARTS`]) in the job's.
#[must_use]
pub fn part_line(mark: &str, label: &str) -> String {
    format!("mek part {mark} {label}\n")
}

/// The label of what the log says of all parts, after the last one's.
pub const ALL_PARTS: &str = "all";

/// A file handed from one job to others of the same run, through the store ([`crate::fetch::handoff`]): the job that
/// builds it puts it after its command passed, the jobs that use it get it before theirs. Nothing but the jobs of that
/// one run knows its name, so it is not main's cache ([docs/design.md], "Who may write the cache").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handoff {
    /// Names the file in the run, as its object does: the same for every job that puts or gets it, so two jobs of one
    /// run with different archives are two dispatches (`mek-github`'s `dispatch_key`).
    pub key: String,
    /// Where the file is, relative to the job's home, inside it (no `..`): the command writes or reads it there.
    pub path: String,
    /// The directory that holds the source (`src`) and cargo's `target` on every machine of the handoff, so that paths
    /// compiled into what one builds lead to the same files on the others: where a warm slot has them
    /// ([`crate::slots::MOUNT`]), so the build runs on one, and a machine with no slot puts them there too. `None`, from a
    /// mek before this: the machine's own directory, and no slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// A signed URL to fetch it from before the command; the machine checks nothing but that it came.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub get: Option<String>,
    /// A signed URL to put it to once the command has passed. A command that fails puts nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub put: Option<String>,
    /// For the job that builds an archive of tests: how to split them among the shares that run from it, which it puts
    /// before the archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<Splitting>,
    /// For a share in main's own run: a signed URL to put how long each of its tests took ([`crate::split::Times`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
}

/// What a machine needs to split an archive's tests by recorded time ([`crate::split`]). Its URLs are signed: secrets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Splitting {
    /// The command that lists the built tests as JSON, which compiles nothing after the build.
    pub list: Vec<String>,
    /// How many shares.
    pub shares: u8,
    /// Where to get what main's run recorded, the newest recording first: each is whole when all of its files are there.
    pub times: Vec<Vec<String>>,
    /// Where to put the split ([`crate::split::text`]); with nothing there the shares split by count.
    pub put: String,
}

/// What a report's summary starts with when a job could not put or get its [`Handoff`]: not the command's fault, so mek
/// builds the call on its own machine as it would without one.
pub const HANDOFF_FAILED: &str = "mek handoff failed";

/// The largest file a handoff puts: one `PUT` to the store, whose single upload ends at 5 GiB.
pub const MAX_HANDOFF: u64 = 4 << 30;

/// One file of a [`Spec::overlay`]: written with its content and mode, or deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayFile {
    /// Relative to the source's root, with `/` between parts, never `..`, absolute, or into `.git`.
    pub path: String,
    /// The content's SHA-256 in hex, which the machine fetches from mek (`GET /machine/jobs/{id}/blobs/{hash}`)
    /// and checks; `None` deletes the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// git's mode: `100644`, `100755`, or `120000` for a symlink whose content is its target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

/// The most files an overlay may name: the daemon's limit for one change.
pub const MAX_OVERLAY: usize = 1000;

/// The largest file of an overlay, and so the largest answer `mek job` takes from mek: the daemon's 4 MiB.
pub const MAX_BLOB: usize = 4 << 20;

/// Whether `path` may be written by an overlay: relative, no empty, `.` or `..` part, nothing under `.git`, at
/// most 1024 bytes, and no NUL or backslash.
#[must_use]
pub fn overlay_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.starts_with('/')
        && !path.contains(['\\', '\0'])
        && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
        && path.split('/').next() != Some(".git")
}

/// Whether `hash` is a SHA-256 in lowercase hex.
#[must_use]
pub fn hex_sha256(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What a job's command may reach.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    /// Loopback only (`unshare --net`; a Mac can't, and refuses the job): every pipeline job.
    #[default]
    None,
    /// The host's network, as the machine has it, without Fly's private one: a box run's default.
    Full,
    /// HTTPS to package registries only, through `mek job`'s proxy ([`crate::net::Tier::Registries`]).
    Registries,
    /// HTTPS to registries and source hosts only, through `mek job`'s proxy ([`crate::net::Tier::Source`]).
    Source,
}

impl Network {
    /// Whether it is [`Network::None`], for serde: a spec that says nothing means none.
    #[must_use]
    pub fn is_none(&self) -> bool {
        *self == Network::None
    }

    /// A box run's network for `tier`.
    #[must_use]
    pub fn of(tier: crate::net::Tier) -> Network {
        match tier {
            crate::net::Tier::Offline => Network::None,
            crate::net::Tier::Registries => Network::Registries,
            crate::net::Tier::Source => Network::Source,
            crate::net::Tier::Full => Network::Full,
        }
    }
}

/// What a job's summary starts with when its source's files weren't its commit's, whichever way they came. It ends as
/// [`Ending::Failed`] with no exit code: its command never ran, and another try would end the same.
pub const NOT_THE_COMMITS: &str = "couldn't check: the files aren't the commit's";

/// How a job ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    /// The command exited 0.
    Passed,
    /// The command exited otherwise.
    Failed,
    /// The command ran past its time limit and was killed.
    TimedOut,
    /// The machine couldn't run it: the source didn't fetch, the command didn't start. Says nothing
    /// about the code.
    Broken,
}

/// The time each phase took, in milliseconds: every millisecond on the machine is attributed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Phases {
    /// From the program's start to its spec in hand.
    pub spec_ms: u64,
    /// Fetching and unpacking the source, the fetch phase, then the `prepare` commands.
    pub fetch_ms: u64,
    /// Of `fetch_ms`, the source: a slot's checkout, or the tarball's download and unpacking.
    #[serde(default)]
    pub source_ms: u64,
    /// Of `source_ms`, comparing the files with the commit's tree.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub compare_ms: u64,
    /// Of `source_ms`, a box run's overlay: fetching its blobs and writing them over the source (#278).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub overlay_ms: u64,
    /// Of `fetch_ms`, handing the files to the job's user and readying a slot's cache.
    #[serde(default)]
    pub ready_ms: u64,
    /// Of `fetch_ms`, restoring the cache, whether it was there or not, and fetching a [`Handoff`] file: of one that comes
    /// beside the source, the time after it.
    #[serde(default)]
    pub restore_ms: u64,
    /// Of `fetch_ms`, the pinned downloads.
    #[serde(default)]
    pub download_ms: u64,
    /// Of `fetch_ms`, saving the cache.
    #[serde(default)]
    pub save_ms: u64,
    /// The command.
    pub run_ms: u64,
    /// After the command: putting its [`Handoff`] to the store.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub publish_ms: u64,
    /// Not a time but what explains them: what the job found on its warm slot. `None` with no slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<OnSlot>,
}

impl Phases {
    /// Every phase together: what the machine's own clock saw of the job, without its boot and the report's way back.
    #[must_use]
    pub fn on_machine_ms(&self) -> u64 {
        self.spec_ms.saturating_add(self.fetch_ms).saturating_add(self.run_ms).saturating_add(self.publish_ms)
    }
}

/// What a job found on its warm slot and left there, in numbers only: a public check shows them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OnSlot {
    /// Which of the repository's slots.
    pub n: Option<u8>,
    /// How many files the checkout wrote; `None` when it failed and the source came another way.
    pub rewritten: Option<u32>,
    /// Whether the slot has run the same command to its end before.
    pub known: bool,
    /// How many files differ from the commit at which it last did; `None` when it never did, or git couldn't say.
    pub differ: Option<u32>,
    /// The bytes that dropping kept state for room made free.
    pub dropped: u64,
    /// The volume's free bytes before that, and when the command had ended.
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde's skip_serializing_if passes a reference")]
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The machine's last word on a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub ending: Ending,
    /// The command's exit code, when it exited.
    pub exit: Option<i32>,
    /// One line on what happened, for the check's title.
    pub summary: String,
    pub phases: Phases,
    /// How each of [`Spec::parts`] ended, when the job had any and got as far as running them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<Parts>,
    /// On a warm slot, whether its volume holds Bazel's output base when the job ends ([`crate::slots`]). `None` where
    /// there is no volume, and from a `mek job` of before this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_base: Option<bool>,
    /// Whether the files were compared with the commit's tree before the command ran. A `mek job` of before this says
    /// nothing, and a pass of it is no answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compared: bool,
}

/// The token for job `id` under `secret`, as lowercase hex.
pub fn token(secret: &[u8], id: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let tag = hmac::sign(&key, id.as_bytes());
    tag.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A machine's token: what a reused machine (a warm slot or a spare) keeps in its config, so that it can ask mek
/// which job it was started for ([`Seat`]) without a config update before each job. It opens only that question,
/// for that machine. The `machine:` prefix keeps it from ever being a job's token.
#[must_use]
pub fn machine_token(secret: &[u8], machine: &str) -> String {
    token(secret, &format!("machine:{machine}"))
}

/// Whether `presented` is machine `machine`'s token under `secret`, compared in constant time.
#[must_use]
pub fn verify_machine(secret: &[u8], machine: &str, presented: &str) -> bool {
    verify(secret, &format!("machine:{machine}"), presented)
}

/// What mek answers a reused machine that asks for its job: the job, its token and its spec, in one round trip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seat {
    pub job: String,
    pub token: String,
    pub spec: Spec,
}

/// Whether `presented` is job `id`'s token under `secret`, compared in constant time.
pub fn verify(secret: &[u8], id: &str, presented: &str) -> bool {
    let Some(tag) = unhex(presented) else { return false };
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    hmac::verify(&key, id.as_bytes(), &tag).is_ok()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() != 64 {
        return None;
    }
    let digit = |b: u8| char::from(b).to_digit(16).and_then(|d| u8::try_from(d).ok());
    s.as_bytes().chunks(2).map(|p| digit(p[0])?.checked_mul(16)?.checked_add(digit(p[1])?)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_opens_its_own_job_only() {
        let t = token(b"secret", "aaaaaaa1");
        assert_eq!(t.len(), 64);
        assert!(verify(b"secret", "aaaaaaa1", &t));
        assert!(!verify(b"secret", "aaaaaaa2", &t));
        assert!(!verify(b"other", "aaaaaaa1", &t));
        assert!(!verify(b"secret", "aaaaaaa1", &t[..62]));
        assert!(!verify(b"secret", "aaaaaaa1", &"z".repeat(64)));
    }

    #[test]
    fn a_spec_and_a_report_read_back_as_written() {
        let spec = Spec {
            id: "aaaaaaa1".to_owned(),
            function: "test".to_owned(),
            source: Source::Tarball {
                url: "https://api.github.com/repos/o/r/tarball/abc".to_owned(),
                token: "t".to_owned(),
                commit: "abc".to_owned(),
            },
            workspace: String::new(),
            prepare: vec![vec!["cargo".to_owned(), "fetch".to_owned(), "--locked".to_owned()]],
            fetch: Fetch::default(),
            argv: vec!["cargo".to_owned(), "nextest".to_owned(), "run".to_owned()],
            env: BTreeMap::from([("RUST_BACKTRACE".to_owned(), "1".to_owned())]),
            time_limit_secs: 1800,
            overlay: Vec::new(),
            git: false,
            tree: None,
            packages: None,
            network: crate::job::Network::None,
            handoff: None,
            round: 0,
            parts: Vec::new(),
        };
        let json = serde_json::to_string(&spec).expect("json");
        assert!(json.contains(r#""kind":"tarball""#));
        assert!(!json.contains(r#""fetch":"#), "a spec with no fetch phase reads as before: {json}");
        assert!(!json.contains("handoff"), "a spec with no handoff reads as before: {json}");
        assert_eq!(serde_json::from_str::<Spec>(&json).expect("back"), spec);
        let handed = Spec {
            handoff: Some(Handoff {
                split: None,
                record: None,
                key: "k".to_owned(),
                path: "a.tar.zst".to_owned(),
                root: None,
                get: None,
                put: Some("https://x/y".to_owned()),
            }),
            ..spec
        };
        let json = serde_json::to_string(&handed).expect("json");
        assert!(json.contains(r#""put":"https://x/y""#) && !json.contains(r#""get""#), "{json}");
        assert_eq!(serde_json::from_str::<Spec>(&json).expect("back"), handed);
        let report = Report {
            ending: Ending::TimedOut,
            exit: None,
            summary: "killed at 30 min".to_owned(),
            phases: Phases::default(),
            parts: None,
            output_base: None,
            compared: true,
        };
        let json = serde_json::to_string(&report).expect("json");
        assert!(json.contains(r#""ending":"timed_out""#));
        assert_eq!(serde_json::from_str::<Report>(&json).expect("back"), report);
    }
}
