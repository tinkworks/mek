//! The dependencies main compiled, kept in the fetch cache's bucket for the repositories `MEK_BUILT_DEPS_TRIAL` names
//! (docs/machines.md, "Compiled dependencies"; `mek_machines::built`).
//!
//! Only main's own run writes a set: the first call of the run that would compile it, as a job that compiles and runs
//! nothing, on a machine that takes no warm slot, and only when main's set is of other files or another image. No check
//! uses a set yet. A pull request's job runs without one and counts; once it has ended, the same job runs with the set, and
//! what differs goes to mek's log and nowhere else ([`Trial`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mek_core::clock::lock;
use mek_machines::built::{self, Built, Files, Made, Manifest, NO_SET, compiled};
use mek_machines::dispatch::Done;
use mek_machines::job::{Ending, Spec};
use mek_machines::{Size, fetch};
use mek_runs::Job;
use serde_json::Value;

use crate::api::Sha;
use crate::archive::{self, Mint};
use crate::commands::{self, Command};
use crate::machines::Machines;
use crate::pipeline::{Context, HEAD_LIFE, options_of, place, workspace};
use crate::trees::{Listing, Trees};

/// What this mek knows of sets across runs.
#[derive(Default)]
pub(crate) struct Known {
    /// The facts of the set that main's run last started a job to make, by repository and set: making one that fails isn't
    /// tried again at every push, only for other facts or after a restart.
    tried: Mutex<BTreeMap<String, String>>,
    /// Whether a trial runs: one at a time, as each takes a machine that a check could have.
    trying: AtomicBool,
}

/// The compiled dependencies of one run.
pub(crate) struct BuiltDeps {
    known: Arc<Known>,
    /// In main's own run, the call that makes each set: the first that asked.
    writers: Mutex<BTreeMap<String, String>>,
}

impl BuiltDeps {
    pub(crate) fn new(known: Arc<Known>) -> BuiltDeps {
        BuiltDeps { known, writers: Mutex::default() }
    }
}

/// The set a call's job would compile the dependencies of, and the command that only compiles them. `None` for a call that
/// has none: another function, another place than mek's machines, or one that keeps something else from its fetch phase.
fn set(function: &str, arguments: &Value) -> Option<(String, Command)> {
    if !matches!(place(arguments), Ok(None)) {
        return None;
    }
    let command = commands::compiles(function, options_of(arguments))?;
    let name = built::name(&workspace(arguments).ok()?, &command.argv, &command.env);
    Some((name, command))
}

impl Context<'_> {
    /// Whether main's own run has this call make a set: the first call of the run that could.
    pub(crate) fn writes_built(&self, function: &str, arguments: &Value) -> bool {
        let (Some(deps), true, Some(_)) = (&self.built_deps, self.push, &self.fetch_cache) else { return false };
        let Some((name, _)) = set(function, arguments) else { return false };
        // By what it runs, as `writes_crates`.
        let call = format!("{function} {:?}", commands::command(function, options_of(arguments)));
        *lock(&deps.writers).entry(name).or_insert_with(|| call.clone()) == call
    }

    /// The spec of main's job for this call: it compiles what the call would and runs nothing, and its set is put.
    pub(crate) fn built_writer(&self, function: &str, arguments: &Value) -> Option<Spec> {
        let bucket = self.fetch_cache.as_deref().filter(|_| self.writes_built(function, arguments))?;
        let (name, command) = set(function, arguments)?;
        let life = fetch::url_life(Duration::from_secs(command.limit_secs));
        let put = built::place(bucket, &self.repository, &name, "PUT", self.clock.unix(), life);
        let mut spec = self.spec(function, arguments, command);
        spec.fetch.built = Some(Built { name, image: self.image(), get: None, put: Some(put) });
        Some(spec)
    }

    /// Whether main's run has no set to make for this call: main's is of these files and this image, a job was started for
    /// them already, or there is no telling, when another push is soon enough.
    pub(crate) async fn built_kept(&self, function: &str, arguments: &Value) -> bool {
        let (Some(deps), Some((name, _))) = (&self.built_deps, set(function, arguments)) else { return true };
        let looked = async {
            let files = self.built_files().await?;
            let facts = format!("{files:?} {}", self.image());
            let kept = self.main_has(&name, &files).await?;
            let tried = lock(&deps.known.tried).insert(format!("{} {name}", self.repository), facts.clone());
            Ok::<_, String>(kept || tried == Some(facts))
        };
        looked.await.unwrap_or_else(|why| {
            tracing::warn!(why, function, "asking whether main's compiled dependencies are kept");
            true
        })
    }

    /// The trial to follow `job`, whose answer counts: for the first attempt of a pull request's own job that main's
    /// run would make a set for. `None` for every other.
    pub(crate) fn trial(&self, job: &Job, machines: &Arc<dyn Machines>, tenant: &str) -> Option<Trial> {
        let deps = self.built_deps.as_ref().filter(|_| self.own && !self.push && !self.unpushed)?;
        self.change.get("number").and_then(Value::as_u64)?;
        if job.attempt > 1 || self.round > 1 {
            return None;
        }
        let bucket = self.fetch_cache.as_deref()?;
        let (name, _) = set(&job.function, &job.arguments)?;
        let command = commands::command(&job.function, options_of(&job.arguments)).ok()?;
        // It starts once the first has ended, which can take its whole limit.
        let life = fetch::url_life(Duration::from_secs(command.limit_secs.saturating_mul(2)));
        let get = built::place(bucket, &self.repository, &name, "GET", self.clock.unix(), life);
        let mut spec = self.spec(&job.function, &job.arguments, command);
        spec.fetch.built = Some(Built { name, image: self.image(), get: Some(get), put: None });
        Some(Trial {
            known: deps.known.clone(),
            machines: machines.clone(),
            tenant: tenant.to_owned(),
            repository: self.repository.clone(),
            job: format!("trial-{}", job.id),
            spec,
            mint: self.mint.clone(),
            presence: self.presence.clone(),
            trees: self.trees.clone(),
            mirror: self.mirror.clone(),
            merge: self.merge.clone(),
        })
    }

    async fn built_files(&self) -> Result<Files, String> {
        let entries = self.tree_entries(self.merge).await.map_err(|e| e.to_string())?;
        Ok(files_of(&entries))
    }

    /// Whether main's set `name` is whole, and of `files` and this image. What only a machine can tell isn't asked.
    async fn main_has(&self, name: &str, files: &Files) -> Result<bool, String> {
        let Some(bucket) = self.fetch_cache.as_deref() else { return Ok(false) };
        let now = self.clock.unix();
        let text = self.presence.text(built::place(bucket, &self.repository, name, "GET", now, HEAD_LIFE).manifest).await?;
        let Some(set) = text.and_then(|text| Manifest::read(&text).ok()) else { return Ok(false) };
        if set.made.files != *files || set.made.image != self.image() {
            return Ok(false);
        }
        for part in built::place(bucket, &self.repository, name, "HEAD", now, HEAD_LIFE).parts.into_iter().take(set.parts.len()) {
            if !self.presence.present(part).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// What this run's machines are: their image, its pinned tools and the system packages a job sees.
    fn image(&self) -> String {
        let packages = mek_core::packages::text(&mek_core::packages::seen(self.packages.as_deref()));
        format!("{} packages:{packages}", crate::pipeline::machine_image())
    }
}

fn files_of(entries: &Listing) -> Files {
    Files::of(entries.iter().map(|entry| (entry.path.to_owned(), entry.sha.to_owned())))
}

/// A second run of a job whose answer counts, with main's compiled dependencies. It posts nothing and answers nothing.
pub(crate) struct Trial {
    known: Arc<Known>,
    machines: Arc<dyn Machines>,
    tenant: String,
    repository: String,
    /// Its name in its booking: no run's, so that the end of the pull request's run isn't its end.
    job: String,
    spec: Spec,
    mint: Mint,
    presence: Arc<dyn archive::Presence>,
    /// Where the files of `merge`, the job's, are once it starts, and where to list them from when they aren't there.
    trees: Arc<Trees>,
    mirror: Option<crate::mirrored::Mirror>,
    merge: Sha,
}

/// Ends the one trial at a time.
struct Trying(Arc<Known>);

impl Drop for Trying {
    fn drop(&mut self) {
        self.0.trying.store(false, SeqCst);
    }
}

impl Trial {
    /// Runs the job again and logs what differs from `counted`, unless another trial runs or main has no set for it.
    pub(crate) async fn run(self, counted: Done) {
        let (repository, function) = (self.repository.clone(), self.spec.function.clone());
        if self.known.trying.swap(true, SeqCst) {
            return tracing::info!(repository, function, "no trial of compiled dependencies: another runs");
        }
        let _trying = Trying(self.known.clone());
        match self.tried(&counted).await {
            Ok(said) => tracing::info!(repository, function, same = said.differs.is_empty(), "compiled dependencies tried: {said}"),
            Err(why) => tracing::info!(repository, function, why, "no trial of compiled dependencies"),
        }
    }

    async fn tried(self, counted: &Done) -> Result<Compared, String> {
        // A machine for a set that isn't there, or is another's, would compare nothing.
        let built = self.spec.fetch.built.as_ref().ok_or("its job has no set")?;
        let manifest = built.get.as_ref().map_or_default(|get| get.manifest.clone());
        let set = Manifest::read(&self.presence.text(manifest).await?.ok_or("main has no set")?)?;
        let files = match &self.mirror {
            Some(mirror) => mirror.tree(&self.trees, &self.repository, &self.merge).await.ok(),
            None => self.trees.get(&self.repository, self.merge.as_str()),
        };
        let files = files.map_or_else(|| set.made.files.clone(), |tree| files_of(&tree));
        // The rest only a machine can tell, and the files too when they couldn't be listed.
        let mine = Made { files, image: built.image.clone(), ..set.made.clone() };
        let differs = mine.differs(&set.made);
        if !differs.is_empty() {
            return Err(format!("main's is for another: {}", differs.join(", ")));
        }
        let spec = archive::minted(self.spec, &self.mint).await?;
        // Never on a warm slot, whose own `target/` is what would be tried.
        let done = crate::machines::answer(&*self.machines, self.tenant, None, self.job, Size::PERFORMANCE_8X, spec).await?;
        if let Some(why) = done.report.as_ref().filter(|r| r.ending == Ending::Broken && r.summary.contains(NO_SET)) {
            return Err(shown(&why.summary));
        }
        Ok(compare(counted, &done))
    }
}

/// Text from a job's log for mek's own, without what could be a secret.
fn shown(text: &str) -> String {
    crate::scrub::scrub(text).unwrap_or_else(|_| "not shown".to_owned())
}

/// What a job's log says it did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Did {
    /// How often nextest said each test's result.
    tests: BTreeMap<String, usize>,
    /// What cargo and the compiler warned of and refused.
    findings: BTreeMap<String, usize>,
    /// The repository's own crates that cargo compiled.
    own: BTreeMap<String, usize>,
    /// How many others it compiled.
    elsewhere: usize,
}

impl Did {
    fn of(log: &[u8]) -> Did {
        let mut did = Did::default();
        for line in String::from_utf8_lossy(log).lines() {
            let (of, what) = match (result(line), compiled(line)) {
                (Some(result), _) => (&mut did.tests, result),
                (None, Some(crate_)) if crate_.own => (&mut did.own, crate_.name.to_owned()),
                (None, Some(_)) => {
                    did.elsewhere = did.elsewhere.saturating_add(1);
                    continue;
                }
                (None, None) if line.starts_with("warning") || line.starts_with("error") => (&mut did.findings, line.to_owned()),
                (None, None) => continue,
            };
            let n = of.entry(what).or_default();
            *n = n.saturating_add(1);
        }
        did
    }
}

/// A test's result and name in nextest's line `        PASS [   0.004s] (1/9) crate::binary module::test`. How long it took
/// and its place among the others differ from run to run.
fn result(line: &str) -> Option<String> {
    let (status, rest) = line.trim_start().split_once(" [")?;
    let known = ["PASS", "FAIL", "LEAK", "LEAK-FAIL", "TIMEOUT", "ABORT"].contains(&status) || status.starts_with("SIG");
    let (took, mut name) = rest.split_once("] ")?;
    name = name.trim_start();
    if let Some((_, after)) = name.strip_prefix('(').and_then(|name| name.split_once(") ")) {
        name = after.trim_start();
    }
    (known && took.ends_with('s')).then(|| format!("{status} {name}"))
}

/// The two runs beside each other.
struct Compared {
    /// What differs, in words; empty: the set changed nothing that a check says.
    differs: Vec<String>,
    /// The time of each, and what the second said of its set.
    figures: String,
}

impl std::fmt::Display for Compared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let differs = if self.differs.is_empty() { "nothing differs".to_owned() } else { self.differs.join("; ") };
        write!(f, "{differs}; {}", self.figures)
    }
}

/// The most names of one kind of difference that are said.
const NAMES: usize = 5;

fn compare(counted: &Done, tried: &Done) -> Compared {
    let mut differs = Vec::new();
    let ended = |done: &Done| done.report.as_ref().map(|r| (r.ending, r.exit));
    if ended(counted) != ended(tried) {
        differs.push(format!("the end: {:?} without the set, {:?} with it", ended(counted), ended(tried)));
    }
    if counted.dropped > 0 || tried.dropped > 0 {
        differs.push("a log was cut off, so its lines can't be compared".to_owned());
    }
    let (without, with) = (Did::of(&counted.log), Did::of(&tried.log));
    for (what, a, b) in [
        ("tests", &without.tests, &with.tests),
        ("findings", &without.findings, &with.findings),
        ("own crates compiled", &without.own, &with.own),
    ] {
        let names: BTreeSet<&String> = a.keys().chain(b.keys()).filter(|name| a.get(*name) != b.get(*name)).collect();
        if !names.is_empty() {
            let some: Vec<&str> = names.iter().take(NAMES).map(|name| name.as_str()).collect();
            differs.push(format!("{} {what}: {}", names.len(), shown(&some.join(", "))));
        }
    }
    if with.tests.is_empty() && without.tests.is_empty() {
        differs.push("neither log names a test".to_owned());
    }
    let mut figures = format!("{} tests, {} own crates", without.tests.len(), without.own.len());
    for (which, done, did) in [("without", counted, &without), ("with", tried, &with)] {
        let phases = done.report.as_ref().map_or_default(|r| r.phases);
        let _ = write!(
            figures,
            "; {which}: {} crates from elsewhere compiled, fetch {} ms (the set {} ms), command {} ms, start {} ms, {}",
            did.elsewhere, phases.fetch_ms, phases.restore_ms, phases.run_ms, done.timing.start_ms, done.cost
        );
    }
    if let Some(said) = String::from_utf8_lossy(&tried.log).lines().find(|line| line.starts_with("mek job: main's compiled dependencies")) {
        let _ = write!(figures, "; {}", shown(said));
    }
    Compared { differs, figures }
}

#[cfg(test)]
mod tests {
    use mek_machines::job::{Phases, Report};

    use super::*;

    const LOG: &str = "   Compiling serde v1.0.1\n   Compiling erk v0.1.0 (/work/src/apps/erk)\nwarning: unused\n\
                       \x20       PASS [   0.004s] (1/2) erk::e2e a::b\n        FAIL [   1.204s] (2/2) erk c::d\n\
                       \x20       SLOW [> 60.000s] erk c::d\n";

    fn done(log: &str) -> Done {
        let report = Report {
            ending: Ending::Passed,
            exit: Some(0),
            summary: String::new(),
            phases: Phases::default(),
            parts: None,
            output_base: None,
            compared: true,
        };
        Done {
            id: "1".to_owned(),
            machine: mek_machines::MachineId("m".to_owned()),
            report: Some(report),
            log: log.as_bytes().to_vec(),
            dropped: 0,
            cost: mek_machines::Cents(1),
            over: None,
            timing: mek_machines::dispatch::Timing::default(),
        }
    }

    #[test]
    fn two_runs_differ_in_what_they_found_and_not_in_their_times_or_dependencies() {
        let set = "mek job: main's compiled dependencies are in target/: 30 MB\n";
        let with = LOG.replace("   Compiling serde v1.0.1\n", set).replace("0.004", "0.914").replace("(1/2)", "(2/2)");
        let same = compare(&done(LOG), &done(&with));
        assert_eq!(same.differs, Vec::<String>::new(), "{same}");
        assert!(same.to_string().contains("without: 1 crates") && same.to_string().contains("with: 0 crates"), "{same}");
        assert!(same.to_string().contains("30 MB"), "{same}");
        for (from, to, what) in [
            ("PASS", "FAIL", "tests"),
            ("a::b", "a::c", "tests"),
            ("warning: unused", "warning: used", "findings"),
            ("   Compiling erk v0.1.0 (/work/src/apps/erk)\n", "", "own crates"),
        ] {
            let other = compare(&done(LOG), &done(&LOG.replace(from, to)));
            assert!(other.differs.len() == 1 && other.differs[0].contains(what), "{other}");
        }
    }

    #[test]
    fn what_cant_be_compared_isnt_the_same() {
        let mut cut = done(LOG);
        cut.dropped = 1;
        let mut failed = done(LOG);
        failed.report.as_mut().expect("a report").exit = Some(1);
        let none = Done { report: None, ..done(LOG) };
        for other in [cut, failed, none] {
            assert_eq!(compare(&done(LOG), &other).differs.len(), 1);
        }
        assert_ne!(compare(&done(""), &done("")).differs, Vec::<String>::new(), "no test in either");
    }
}
