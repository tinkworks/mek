//! What a level of the fetch cache that every run reads may hold (#506): nothing a pull request could have written.
//! From the webhook to the spec each job gets, with the specs a pull request's and main's runs really make; then a model
//! of one warm slot, which a pull request's job, main's and another pull request's share.

use super::{Machined, lockfile, main_app, passing};
use crate::fake::sha;
use mek_machines::job::Spec;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const WINDOWS: &str = "x86_64-pc-windows-msvc";

/// A program whose jobs keep files in the fetch cache: a Windows target for each function that takes one, and `bazel()`.
fn keeping(function: &str) -> String {
    let call = match function {
        "bazel" => "bazel({ targets: [\"//a\"], when: p.cache })".to_owned(),
        "clippy" => format!("clippy({{ sets: [{{ name: \"linux\" }}, {{ name: \"windows\", target: \"{WINDOWS}\" }}], when: p.cache }})"),
        other => format!("{other}({{ target: \"{WINDOWS}\", when: p.cache }})"),
    };
    format!("const p = await plan({{ check: {{ cache: {{ paths: [\"**\"] }} }} }}); await {call};")
}

/// The specs of the jobs that keep files in the cache, in the order main's push, pull request 5, pull request 6 made them.
async fn runs_of(function: &str) -> (Vec<Spec>, Arc<Machined>) {
    let machines = passing();
    let (app, _) = main_app(&machines);
    // Pull request 6 has merge files of its own: another merge's job is its own, and an answer isn't taken from 5's.
    app.github.pull(6, &sha(4), &sha(3), &sha(1));
    app.github.merge(6, &sha(0x69));
    app.github.lock_at(&sha(0x69), &lockfile("three"));
    app.github.file_at(&sha(0x69), ".bazelversion", "9.3.3\n");
    app.github.file_at(&sha(0x69), "MODULE.bazel", "module(name = \"x\")\n");
    for at in [sha(3), sha(9), sha(0x69)] {
        app.github.file_at(&at, crate::pipeline::FILE, &keeping(function));
    }
    app.deliver_push("refs/heads/trunk");
    app.work().await;
    app.deliver("opened");
    app.work().await;
    app.deliver_for("opened", 6);
    app.work().await;
    let specs = mek_core::clock::lock(&machines.specs).iter().map(|(_, s)| s.clone()).filter(|s| s.fetch.cache.is_some()).collect();
    (specs, machines)
}

/// Which level an object of the store is, from its URL: `main`, `pr-5`, or what else a path may name.
fn level(url: &str) -> String {
    let path = url.split('?').next().unwrap_or_default();
    path.split('/').skip_while(|part| *part != "fetch").nth(3).unwrap_or_default().to_owned()
}

/// The object a manifest URL names, with no signature.
fn object(url: &str) -> String {
    url.split('?').next().unwrap_or_default().to_owned()
}

/// Every function whose command keeps files in the fetch cache, in a pull request's run and in main's, reads and writes
/// only levels that stay apart: a pull request writes its own, and main's level is written by main's run alone, from a job
/// made `clean`. No level is written by every run.
#[tokio::test]
async fn no_function_that_keeps_files_writes_a_level_every_run_reads_from_a_pull_requests_job() {
    for function in ["bazel", "lint", "docs", "check", "clippy"] {
        let (specs, _) = runs_of(function).await;
        assert_eq!(specs.len(), 3, "{function}: main's job, then each pull request's");
        for (spec, writes) in specs.iter().zip(["main", "pr-5", "pr-6"]) {
            let cache = spec.fetch.cache.as_ref().expect("a cache");
            let put = cache.put.as_ref().map(|put| level(&put.manifest));
            assert_eq!(put.as_deref(), Some(writes), "{function}: the level its job writes");
            assert_eq!(cache.clean, writes == "main", "{function} {writes}: only main's job starts clean");
            let reads: Vec<String> = cache.levels.iter().map(|l| level(&l.manifest)).collect();
            let wanted: &[&str] = if writes == "main" { &["main"] } else { &[writes, "main"] };
            assert_eq!(reads, wanted, "{function} {writes}: what it reads");
        }
    }
}

/// Main's level is written from mek's own machines only: main's run gives a runner no job, and a pull request's job there
/// writes its own level.
#[tokio::test]
async fn mains_run_gives_a_runner_no_job_that_keeps_files() {
    for function in ["lint", "docs", "check"] {
        let (machines, mac) = (passing(), passing());
        let (mut app, _) = main_app(&machines);
        app.worker = app.worker.with_machines_on("mac", mac.clone());
        for at in [sha(3), sha(9)] {
            app.github.file_at(&at, crate::pipeline::FILE, &format!("await {function}({{ target: \"{WINDOWS}\", on: \"mac\" }});"));
        }
        app.deliver_push("refs/heads/trunk");
        app.work().await;
        assert_eq!(mek_core::clock::lock(&mac.specs).len(), 0, "{function}: main's run");
        app.deliver("opened");
        app.work().await;
        let specs = mek_core::clock::lock(&mac.specs).clone();
        assert_eq!(specs.len(), 1, "{function}: the pull request's run");
        let cache = specs[0].1.fetch.cache.as_ref().expect("a cache");
        assert_eq!(cache.put.as_ref().map(|put| level(&put.manifest)).as_deref(), Some("pr-5"), "{function}");
        assert_eq!(mek_core::clock::lock(&machines.specs).len(), 0, "{function}: nothing ran on mek's own machines instead");
    }
}

/// A merge group of one pull request has a machine, whose job reads main's level and writes none.
#[tokio::test]
async fn a_merge_group_of_one_reads_mains_level_and_writes_none() {
    let machines = passing();
    let (app, _) = main_app(&machines);
    // The group runs the base's pipeline: it asks for what the pull request's run has no answer to.
    app.github.file_at(&sha(9), crate::pipeline::FILE, "await shellTest();");
    app.github.file_at(&sha(3), crate::pipeline::FILE, &format!("await lint({{ target: \"{WINDOWS}\" }});"));
    app.github.main_line(&[sha(3), sha(0x30)]);
    app.github.lock_at(&sha(0x30), &lockfile("three"));
    app.github.same_tree(&sha(9), &sha(0x30));
    app.deliver("opened");
    app.work().await;
    let before = mek_core::clock::lock(&machines.specs).len();
    app.deliver_group_of(5);
    app.work().await;
    let specs = mek_core::clock::lock(&machines.specs).clone();
    assert_eq!(specs.len(), before + 1, "the group's lint has a machine");
    let cache = specs[before].1.fetch.cache.as_ref().expect("a cache");
    assert!(cache.put.is_none(), "a group writes no level");
    let reads: Vec<String> = cache.levels.iter().map(|l| level(&l.manifest)).collect();
    assert_eq!(reads, ["main"]);
}

/// What a file in the slot's `~/.cache/cargo-xwin` is: what mek's tool fetched, or what the code of pull request `n` left.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum File {
    Sdk,
    Left(u64),
}

/// What the slot's record of the cache's key says (`~/.cache/mek-fetch-keys`), which a job's code can change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Record {
    This,
    Other,
    Nothing,
}

/// One warm slot and the store, as `fetch_phase` in `apps/mek/src/cmd/job.rs` treats a spec's cache, with the figures it
/// reads from the spec itself. A file is only a name, so what reaches a level is what the sets say.
#[derive(Default)]
struct Slot {
    cache: BTreeSet<File>,
    record: Option<Record>,
    store: BTreeMap<String, BTreeSet<File>>,
}

impl Slot {
    /// A job of `spec` on the slot, then its command, whose code (`by` is the pull request's number; main's own code is
    /// reviewed, and leaves nothing) leaves a file in the slot and sets its record to `after`.
    fn job(&mut self, spec: &Spec, by: Option<u64>, after: Record) {
        let cache = spec.fetch.cache.as_ref().expect("a cache");
        // A clean job's `drop_kept` empties `~/.cache`, which holds the files and the record of keys.
        if cache.clean {
            self.cache.clear();
            self.record = None;
        }
        let kept = self.record.unwrap_or(Record::Nothing);
        let mut restored = false;
        if kept == Record::Nothing {
            let hit = cache.levels.iter().find_map(|level| self.store.get(&object(&level.manifest)));
            if let Some(files) = hit {
                restored = true;
                self.cache.extend(files.iter().copied());
            }
        }
        // The fetch adds what the cache lacks: mek's own tool, run before the repository's code.
        self.cache.insert(File::Sdk);
        let put = cache.put.as_ref().map(|put| object(&put.manifest));
        let save = match kept {
            Record::This => false,
            Record::Other => put.as_ref().is_some_and(|put| !self.store.contains_key(put)),
            Record::Nothing => !restored,
        };
        if let (true, Some(put)) = (save, put) {
            self.store.insert(put, self.cache.clone());
        }
        self.record = Some(Record::This);
        if let Some(n) = by {
            self.cache.insert(File::Left(n));
            self.record = Some(after);
        }
    }
}

/// Model (tear-pbt): whatever order a pull request's job, main's and another pull request's run on one slot in, and
/// whatever the first leaves in `~/.cache` and does to its record, and whenever the store loses its objects, no file a pull request's code left is in a level that
/// every run reads: main's. Its own level may hold it, which only its own later runs read.
#[test]
fn nothing_a_pull_request_left_on_a_slot_reaches_a_level_every_run_reads() {
    use tear_pbt::prelude::*;
    use tear_pbt::property;

    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("a runtime");
    let (specs, _) = runtime.block_on(runs_of("lint"));
    assert_eq!(specs.len(), 3);
    let after = [Record::This, Record::Other, Record::Nothing];
    property(gens::vec(gens::u8_range(0..=u8::MAX), 0..=24), move |_cx, steps: Vec<u8>| {
        let mut slot = Slot::default();
        for step in steps {
            let which = usize::from(step % 4);
            if which == 3 {
                // The store loses its objects (a lifecycle rule, or a new key): the slot's files outlive them.
                slot.store.clear();
                continue;
            }
            let by = [None, Some(5), Some(6)][which];
            slot.job(&specs[which], by, after[usize::from(step / 4 % 3)]);
            for (object, files) in &slot.store {
                let shared = object.contains("/main/") || object.contains("/shared/");
                prop_assert!(!shared || files.iter().all(|f| *f == File::Sdk), "{object} holds {files:?} after {step}");
            }
        }
    })
    .check();
}

/// The same slot, one run at a time, as the three jobs of the issue (#506): a pull request's, then main's, then another
/// pull request's. Main's saves only what its own tool fetched, and the other pull request restores that.
#[test]
fn a_pull_requests_job_then_mains_then_another_pull_requests_on_one_slot() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().expect("a runtime");
    let (specs, _) = runtime.block_on(runs_of("lint"));
    let mut slot = Slot::default();
    // Its code leaves a file and forgets which key the slot holds, so the next job fetches as if the slot were new.
    slot.job(&specs[1], Some(5), Record::Nothing);
    assert!(slot.cache.contains(&File::Left(5)));
    slot.job(&specs[0], None, Record::This);
    let main = slot.store.iter().find(|(name, _)| name.contains("/main/")).expect("main's level was saved");
    assert_eq!(main.1, &BTreeSet::from([File::Sdk]), "what mek's tool fetched, and nothing of pull request 5's");
    assert_eq!(slot.cache, BTreeSet::from([File::Sdk]), "its `~/.cache` was emptied first");
    slot.job(&specs[2], Some(6), Record::This);
    assert!(slot.cache.contains(&File::Sdk), "pull request 6 restored main's level");
    assert!(!slot.cache.contains(&File::Left(5)), "and has nothing of 5's");
}
