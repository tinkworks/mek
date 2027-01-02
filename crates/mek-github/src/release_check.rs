//! `releaseCheck()` (#467): whether the release build of a package still works, and how large its binaries are beside
//! main's. The machine builds and checks (`mek tool release-check`) and its exit code alone decides; its last log line says
//! what it got to ([`Built`]), which makes the check's title.
//!
//! Main's sizes are those of main's own run of the same build, read from the store: no other run's are ever shown as
//! main's. They decide nothing (docs/design.md, "Does the release build still work").

use std::collections::BTreeMap;

use mek_machines::dispatch::Done;
use mek_machines::job::Ending;
use mek_runs::{Answer, Job, Listed};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::pipeline::{Context, options_of};

pub(crate) const NAME: &str = "releaseCheck";

/// How the last line of the machine's log starts; [`Built`] as JSON follows.
const MARK: &str = "mek release-check: ";

/// The most binaries an answer names.
const MAX_BINARIES: usize = 16;

/// In a job's value: each binary's bytes, by name.
const BINARIES: &str = "binaries";

/// What `mek tool release-check` did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Built {
    /// Each binary's bytes, by name. Empty: the build failed, or the package has none.
    #[serde(default)]
    pub binaries: BTreeMap<String, u64>,
    /// The build failed.
    #[serde(default)]
    pub broken: bool,
    /// The `checks` that failed, and those that matched no test, each by its place in the call from 1.
    #[serde(default)]
    pub failed: Vec<usize>,
    #[serde(default)]
    pub empty: Vec<usize>,
}

impl Built {
    /// Whether the release build works: it compiled to a binary, and every check ran and passed.
    #[must_use]
    pub fn passed(&self) -> bool {
        !self.broken && !self.binaries.is_empty() && self.failed.is_empty() && self.empty.is_empty()
    }

    /// The last line of the machine's log.
    #[must_use]
    pub fn line(&self) -> String {
        format!("{MARK}{}", json!(self))
    }

    /// What a job's log ends with. `mek job` may add lines of its own after the command's.
    fn read(log: &[u8]) -> Option<Built> {
        let end = log.get(log.len().saturating_sub(16 << 10)..).unwrap_or(log);
        let end = String::from_utf8_lossy(end);
        let built: Built = serde_json::from_str(end.lines().rev().find_map(|line| line.strip_prefix(MARK))?).ok()?;
        let plain = |name: &String| crate::commands::plain_name(name);
        (built.binaries.len() <= MAX_BINARIES && built.binaries.keys().all(plain)).then_some(built)
    }

    /// The title of a check that failed in the build or in one of `checks`.
    fn why(&self, checks: usize) -> String {
        let which = |places: &[usize]| places.iter().map(usize::to_string).collect::<Vec<_>>().join(", ");
        if self.broken {
            "The release build failed".to_owned()
        } else if self.binaries.is_empty() {
            "The package has no binary with these features".to_owned()
        } else if self.failed.is_empty() {
            format!("Check {} of {checks} matched no test", which(&self.empty))
        } else {
            format!("Check {} of {checks} failed on the release build", which(&self.failed))
        }
    }
}

/// Main's own sizes of the same build, and the commit they are of.
struct Mains {
    commit: String,
    binaries: BTreeMap<String, u64>,
}

/// What decides which bytes the build writes: the call without what it checks or how it is shown.
fn build_of(arguments: &Value) -> Map<String, Value> {
    const BUILD: &[&str] = &["env", "features", "noDefaultFeatures", "on", "package", "profile", "workspace"];
    options_of(arguments).map_or_default(|options| {
        options.iter().filter(|(k, _)| BUILD.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
    })
}

/// The sizes that a run of `repository`'s main other than `this` has for the build of `arguments`, of the newest in `runs`.
fn mains(runs: &[Listed], repository: u64, this: mek_runs::RunId, arguments: &Value) -> Option<Mains> {
    let build = build_of(arguments);
    runs.iter().filter(|l| l.run.about.is_push() && l.run.about.repository.id == repository && l.run.id != this).find_map(|listed| {
        let job = listed.jobs.iter().map(|(job, _)| job).find(|job| job.function == NAME && build_of(&job.arguments) == build)?;
        let binaries: BTreeMap<String, u64> = serde_json::from_value(job.answer.as_ref()?.value.get(BINARIES)?.clone()).ok()?;
        (!binaries.is_empty()).then(|| Mains { commit: listed.run.about.files.as_str().to_owned(), binaries })
    })
}

/// Bytes in MiB with one decimal, rounded.
fn mib(bytes: u64) -> String {
    let tenths = bytes.saturating_mul(10).saturating_add(1 << 19) >> 20;
    format!("{}.{} MiB", tenths / 10, tenths % 10)
}

/// `now` beside main's `then`. Less than 0.05 MiB is no change: the paths in a binary differ from machine to machine.
fn change(now: u64, then: u64) -> String {
    match (mib(now.abs_diff(then)), now > then) {
        (same, _) if same == "0.0 MiB" => "as on main".to_owned(),
        (more, true) => format!("{more} more than on main"),
        (less, false) => format!("{less} less than on main"),
    }
}

/// The title's end and the summary's lines for the sizes of `binaries`.
fn sizes(binaries: &BTreeMap<String, u64>, main: Option<&Mains>) -> (String, String) {
    let then = |name: &str| main.and_then(|m| m.binaries.get(name)).copied();
    let of = |name: &str, bytes: u64| match then(name) {
        Some(then) => format!("{}, {}", mib(bytes), change(bytes, then)),
        None => mib(bytes),
    };
    let title = match binaries.iter().next() {
        Some((name, bytes)) if binaries.len() == 1 => format!("{name} is {}", of(name, *bytes)),
        _ => format!("{} binaries", binaries.len()),
    };
    let mut lines: Vec<String> = binaries.iter().map(|(name, bytes)| format!("- `{name}`: {}", of(name, *bytes))).collect();
    lines.push(match main {
        Some(main) => format!("\nMain's size is its own run's, at {}.", main.commit.get(..7).unwrap_or_default()),
        None => "\nNo recent run of main has a size of this build.".to_owned(),
    });
    (title, lines.join("\n"))
}

/// `answer`, a machine's for a call with `checks`, with what it `built` in its title, summary and value.
fn told(
    mut answer: Answer,
    ending: Option<Ending>,
    built: Option<Built>,
    checks: usize,
    main: Option<&Mains>,
) -> Result<Answer, mek_runs::Error> {
    let passed = match ending {
        Some(Ending::Passed) => true,
        Some(Ending::Failed) => false,
        // Out of time, or no answer: the machine's own words say so.
        _ => return Ok(answer),
    };
    let Some(built) = built else {
        if passed {
            answer.summary.insert_str(0, "The sizes aren't known: the end of the job's log isn't here.\n\n");
        }
        return Ok(answer);
    };
    let (sized, lines) = sizes(&built.binaries, main);
    let (title, said) = match (passed, checks) {
        (true, 0) => {
            (format!("Passed: {sized}"), "The release build works. The call names no `checks`, so nothing ran the binary.".to_owned())
        }
        (true, n) => (format!("Passed: {sized}"), format!("The release build works, and each of its `checks` passed ({n}).")),
        // Killed, or another failure than one it told of: the exit code is all there is.
        (false, _) if built.passed() => return Ok(answer),
        (false, n) => (built.why(n), String::new()),
    };
    answer.value["title"] = title.into();
    answer.value[BINARIES] = json!(built.binaries);
    if let Some(main) = main {
        answer.value["main"] = json!({"commit": main.commit, BINARIES: main.binaries});
    }
    let sizes = if built.binaries.is_empty() { String::new() } else { format!("{lines}\n\n") };
    let said = if said.is_empty() { said } else { format!("{said}\n\n") };
    let log = answer.log.take();
    let mut answer = Answer::new(answer.outcome, answer.value, &format!("{said}{sizes}{}", answer.summary))?;
    answer.log = log;
    Ok(answer)
}

/// What the machine said, before [`Done`] is turned into an answer.
pub(crate) fn said(done: &Result<Done, String>) -> (Option<Ending>, Option<Built>) {
    done.as_ref().map_or((None, None), |done| (done.report.as_ref().map(|r| r.ending), Built::read(&done.log)))
}

impl Context<'_> {
    /// `answer` of `job`, a `releaseCheck()`, with what the machine `said` and main's sizes.
    pub(crate) async fn release_checked(
        &self,
        job: &Job,
        answer: Answer,
        (ending, built): (Option<Ending>, Option<Built>),
    ) -> Result<Answer, mek_runs::Error> {
        let checks = options_of(&job.arguments).and_then(|o| o.get("checks")?.as_array()).map_or(0, Vec::len);
        let main = match &built {
            Some(built) if !built.binaries.is_empty() => self.mains_sizes(job).await,
            _ => None,
        };
        told(answer, ending, built, checks, main.as_ref())
    }

    /// Main's sizes at the commit that the change is merged into, or else of the newest run of main there is: main's run may
    /// still be going, or have taken several merges at once. A store that can't say gives none.
    async fn mains_sizes(&self, job: &Job) -> Option<Mains> {
        let of = |runs: &[Listed]| mains(runs, self.repository_id, self.held.run(), &job.arguments);
        let at_base = match self.base.commit() {
            Some(base) => self.store.at_head(&self.repository, &base).await.map(|runs| of(&runs)),
            None => Ok(None),
        };
        let found = match at_base {
            Ok(None) => self.store.recent(Some(&self.repository)).await.map(|runs| of(&runs)),
            other => other,
        };
        found.unwrap_or_else(|error| {
            tracing::warn!(%error, "reading main's sizes of a release build");
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_runs::Outcome;

    fn built(bytes: u64) -> Built {
        Built { binaries: BTreeMap::from([("app".to_owned(), bytes)]), ..Built::default() }
    }

    fn answer(outcome: Outcome) -> Answer {
        Answer::new(outcome, json!({"title": "machine's"}), "said").expect("an answer").with_log("log")
    }

    #[test]
    fn a_log_says_what_was_built_in_its_last_line_of_ours() {
        let told = Built { failed: vec![2], ..built(5) };
        let log = format!("{}\nPASS x\n{}\nmek job: disk after the command\n", built(1).line(), told.line());
        assert_eq!(Built::read(log.as_bytes()), Some(told));
        for none in ["", "mek release-check: {", "x mek release-check: {}"] {
            assert_eq!(Built::read(none.as_bytes()), None, "{none}");
        }
        let odd = Built { binaries: BTreeMap::from([("a`b".to_owned(), 1)]), ..Built::default() };
        assert_eq!(Built::read(odd.line().as_bytes()), None, "no name of a binary");
    }

    #[test]
    fn nothing_built_or_nothing_matched_is_no_pass() {
        assert!(built(1).passed());
        assert!(!Built::default().passed(), "no binary");
        assert!(!Built { broken: true, ..built(1) }.passed());
        assert!(!Built { failed: vec![1], ..built(1) }.passed());
        assert!(!Built { empty: vec![1], ..built(1) }.passed(), "a check that ran no test");
    }

    #[test]
    fn the_title_says_the_size_and_its_change() {
        let main = |bytes| Mains { commit: "0123456789".to_owned(), binaries: built(bytes).binaries };
        let title = |main: Option<Mains>| {
            let told = told(answer(Outcome::Passed), Some(Ending::Passed), Some(built(60 << 20)), 1, main.as_ref()).expect("told");
            assert_eq!(told.log, answer(Outcome::Passed).log);
            (told.value["title"].as_str().expect("a title").to_owned(), told.summary)
        };
        assert_eq!(title(Some(main(58 << 20))).0, "Passed: app is 60.0 MiB, 2.0 MiB more than on main");
        assert_eq!(title(Some(main(61 << 20))).0, "Passed: app is 60.0 MiB, 1.0 MiB less than on main");
        assert_eq!(title(Some(main((60 << 20) + 9_000))).0, "Passed: app is 60.0 MiB, as on main");
        assert!(title(Some(main(1))).1.contains("its own run's, at 0123456."));
        let (none, summary) = title(None);
        assert_eq!(none, "Passed: app is 60.0 MiB");
        assert!(summary.contains("No recent run of main") && summary.ends_with("said"), "{summary}");
    }

    #[test]
    fn a_failure_says_what_failed() {
        let title = |ending, built| {
            let told = told(answer(Outcome::Failed), Some(ending), built, 3, None).expect("told");
            told.value["title"].as_str().expect("a title").to_owned()
        };
        let broken = Built { broken: true, ..Built::default() };
        assert_eq!(title(Ending::Failed, Some(broken.clone())), "The release build failed");
        assert_eq!(title(Ending::Failed, Some(Built::default())), "The package has no binary with these features");
        assert_eq!(
            title(Ending::Failed, Some(Built { failed: vec![1, 3], empty: vec![2], ..built(1) })),
            "Check 1, 3 of 3 failed on the release build"
        );
        assert_eq!(title(Ending::Failed, Some(Built { empty: vec![2], ..built(1) })), "Check 2 of 3 matched no test");
        // What the machine says of itself stands.
        assert_eq!(title(Ending::TimedOut, Some(broken)), "machine's");
        assert_eq!(title(Ending::Failed, Some(built(1))), "machine's");
        assert_eq!(title(Ending::Failed, None), "machine's");
    }
}
