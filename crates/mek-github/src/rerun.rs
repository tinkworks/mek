//! "Re-run" on one of mek's checks (docs/design.md, "When someone presses Re-run"): what the event asks for, what
//! was asked and waits, and which answers of the round before a new round keeps. `worker/rerun.rs` acts on it.

use crate::api::{CHECK, Sha};
use crate::pipeline::{VERDICT, report_name};
use crate::webhook::{EventRepository, Installation};
use mek_core::clock::lock;
use mek_runs::{Answer, Commit, Job, Outcome};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;

/// The one action of `check_run` and `check_suite` that mek acts on.
pub(crate) const REREQUESTED: &str = "rerequested";

/// How many events for all checks are remembered, to ignore a copy.
const REMEMBERED: usize = 64;

/// What was asked to run again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum What {
    /// Every job that didn't pass.
    All,
    /// The jobs whose calls have these `report` names.
    Only(BTreeSet<String>),
}

impl What {
    /// What the check `name` stands for; `None` if mek posts no check of that name.
    pub(crate) fn of(name: &str) -> Option<What> {
        if name == VERDICT || name == CHECK {
            return Some(What::All);
        }
        let report = report_name(name.strip_prefix(VERDICT)?.strip_prefix(" / ")?)?;
        Some(What::Only(BTreeSet::from([report.to_owned()])))
    }

    /// Whether a round for `self` runs all that `other` asks for.
    pub(crate) fn covers(&self, other: &What) -> bool {
        match (self, other) {
            (What::All, _) => true,
            (What::Only(_), What::All) => false,
            (What::Only(mine), What::Only(theirs)) => theirs.is_subset(mine),
        }
    }

    fn and(self, other: What) -> What {
        match (self, other) {
            (What::Only(mut mine), What::Only(theirs)) => {
                mine.extend(theirs);
                What::Only(mine)
            }
            _ => What::All,
        }
    }
}

/// The check that was pressed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pressed {
    /// GitHub's number for it.
    pub(crate) id: u64,
    pub(crate) name: String,
}

/// A `rerequested` event for mek's own checks. Like any delivery it is a hint: which pull request the commit belongs
/// to, and whether the check is still the newest of its name, GitHub is asked.
#[derive(Clone, Debug)]
pub(crate) struct RerunJob {
    pub(crate) head: Commit,
    /// `None`: all checks.
    pub(crate) pressed: Option<Pressed>,
    /// When mek accepted the delivery, milliseconds since the Unix epoch.
    pub(crate) receipt: i64,
}

/// The same question, whenever it came.
impl PartialEq for RerunJob {
    fn eq(&self, other: &Self) -> bool {
        (&self.head, &self.pressed) == (&other.head, &other.pressed)
    }
}

impl Eq for RerunJob {}

/// What a signed `check_run` or `check_suite` event is.
pub(crate) enum Event {
    /// Not a re-run, or not of mek's own checks.
    NotOurs,
    Malformed,
    Rerun {
        head: Commit,
        pressed: Option<Pressed>,
        repository: EventRepository,
        installation: Installation,
    },
}

#[derive(Deserialize)]
struct Action {
    action: String,
}

#[derive(Deserialize)]
struct App {
    id: u64,
}

#[derive(Deserialize)]
struct CheckRunEvent {
    check_run: CheckRun,
    repository: EventRepository,
    installation: Installation,
}

#[derive(Deserialize)]
struct CheckRun {
    id: u64,
    name: String,
    head_sha: String,
    app: App,
}

#[derive(Deserialize)]
struct CheckSuiteEvent {
    check_suite: CheckSuite,
    repository: EventRepository,
    installation: Installation,
}

#[derive(Deserialize)]
struct CheckSuite {
    head_sha: String,
    app: App,
}

/// Reads an event whose signature was checked. The action comes first: GitHub also sends each check's `created` and
/// `completed`, of which mek needs nothing.
pub(crate) fn read(suite: bool, body: &[u8], app_id: u64) -> Event {
    match serde_json::from_slice::<Action>(body) {
        Err(_) => return Event::Malformed,
        Ok(event) if event.action != REREQUESTED => return Event::NotOurs,
        Ok(_) => {}
    }
    let (head, app, pressed, repository, installation) = if suite {
        let Ok(event) = serde_json::from_slice::<CheckSuiteEvent>(body) else { return Event::Malformed };
        (event.check_suite.head_sha, event.check_suite.app, None, event.repository, event.installation)
    } else {
        let Ok(event) = serde_json::from_slice::<CheckRunEvent>(body) else { return Event::Malformed };
        let pressed = Pressed { id: event.check_run.id, name: event.check_run.name };
        (event.check_run.head_sha, event.check_run.app, Some(pressed), event.repository, event.installation)
    };
    if app.id != app_id || pressed.as_ref().is_some_and(|pressed| What::of(&pressed.name).is_none()) {
        return Event::NotOurs;
    }
    let Some(head) = Commit::new(&head) else { return Event::Malformed };
    Event::Rerun { head, pressed, repository, installation }
}

/// The last events for all checks, by signature: the same bytes are the same delivery, sent again.
#[derive(Default)]
pub(crate) struct Remembered(Mutex<VecDeque<[u8; 32]>>);

impl Remembered {
    pub(crate) fn has(&self, signature: &[u8; 32]) -> bool {
        lock(&self.0).contains(signature)
    }

    pub(crate) fn add(&self, signature: [u8; 32]) {
        let mut last = lock(&self.0);
        if last.len() >= REMEMBERED {
            last.pop_front();
        }
        last.push_back(signature);
    }
}

/// What was asked for one pull request, at one commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Asked {
    pub(crate) head: Sha,
    pub(crate) what: What,
    /// The round that answers it, once there is one: a look tried again goes on with that round.
    pub(crate) round: Option<i32>,
}

#[derive(Default)]
struct Pull {
    /// Whether the worker is looking at it.
    looking: bool,
    /// What the look answers. One that was stopped leaves it for the next.
    doing: Option<Asked>,
    /// What came during a look, for the one after.
    next: Option<Asked>,
}

/// What was asked to run again and hasn't been answered, by repository and pull request. In memory, like the queue.
#[derive(Default)]
pub(crate) struct Reruns(Mutex<BTreeMap<(String, u64), Pull>>);

impl Reruns {
    /// Keeps what was asked for the next look. True if a look is under way: its end starts the next one
    /// ([`Looking::done`]). Otherwise the caller queues one.
    pub(crate) fn ask(&self, repository: &str, number: u64, head: Sha, what: What) -> bool {
        let mut pulls = lock(&self.0);
        let pull = pulls.entry((repository.to_owned(), number)).or_default();
        let what = match pull.next.take() {
            Some(waiting) if waiting.head == head => waiting.what.and(what),
            _ => what,
        };
        pull.next = Some(Asked { head, what, round: None });
        pull.looking
    }

    /// What the look under way at `head` runs, if one is: all, unless it was asked for less.
    pub(crate) fn looking(&self, repository: &str, number: u64, head: &Sha) -> Option<What> {
        let pulls = lock(&self.0);
        let pull = pulls.get(&(repository.to_owned(), number)).filter(|pull| pull.looking)?;
        let asked = pull.doing.as_ref().filter(|asked| asked.head == *head);
        Some(asked.map_or(What::All, |asked| asked.what.clone()))
    }

    /// A look begins, and takes what was asked.
    pub(crate) fn look(&self, repository: &str, number: u64) -> Looking<'_> {
        let key = (repository.to_owned(), number);
        let mut pulls = lock(&self.0);
        let pull = pulls.entry(key.clone()).or_default();
        pull.looking = true;
        if pull.doing.is_none() {
            pull.doing = pull.next.take();
        }
        Looking { reruns: self, key }
    }

    /// What was asked of the look at `number`, if it is about `head`.
    pub(crate) fn asked(&self, repository: &str, number: u64, head: &Sha) -> Option<Asked> {
        let pulls = lock(&self.0);
        pulls.get(&(repository.to_owned(), number))?.doing.clone().filter(|asked| asked.head == *head)
    }

    /// `round` answers what was asked.
    pub(crate) fn answers(&self, repository: &str, number: u64, round: i32) {
        if let Some(asked) = lock(&self.0).get_mut(&(repository.to_owned(), number)).and_then(|pull| pull.doing.as_mut()) {
            asked.round = Some(round);
        }
    }

    /// Forgets what waits, when no look will come for it.
    pub(crate) fn forget(&self, repository: &str, number: u64) {
        let key = (repository.to_owned(), number);
        let mut pulls = lock(&self.0);
        if let Some(pull) = pulls.get_mut(&key) {
            pull.next = None;
            if !pull.looking && pull.doing.is_none() {
                pulls.remove(&key);
            }
        }
    }
}

/// A look at a pull request, until it is dropped.
pub(crate) struct Looking<'a> {
    reruns: &'a Reruns,
    key: (String, u64),
}

impl Looking<'_> {
    /// The look came to its end, so what was asked of it is answered. True if more was asked meanwhile.
    pub(crate) fn done(self) -> bool {
        let mut pulls = lock(&self.reruns.0);
        let Some(pull) = pulls.get_mut(&self.key) else { return false };
        (pull.looking, pull.doing) = (false, None);
        pull.next.is_some()
    }
}

/// Also when a newer delivery stops the look in the middle.
impl Drop for Looking<'_> {
    fn drop(&mut self) {
        let mut pulls = lock(&self.reruns.0);
        if let Some(pull) = pulls.get_mut(&self.key) {
            pull.looking = false;
            if pull.doing.is_none() && pull.next.is_none() {
                pulls.remove(&self.key);
            }
        }
    }
}

/// `id` with the round it is of: the first has none, so its checks look as they did before there were others.
pub(crate) fn with_round(id: &str, round: i32) -> String {
    if round > 1 { format!("{id} round {round}") } else { id.to_owned() }
}

/// `id` without its round.
pub(crate) fn without_round(id: &str) -> &str {
    match id.rsplit_once(" round ") {
        Some((rest, round)) if !round.is_empty() && round.bytes().all(|b| b.is_ascii_digit()) => rest,
        _ => id,
    }
}

/// The id of the [`VERDICT`] that says the run with the verdict's id `id` is going on again.
pub(crate) fn running(id: &str, round: i32) -> String {
    with_round(&format!("{id} running"), round)
}

/// Whether `id` is [`running`]'s: no answer yet.
pub(crate) fn is_running(id: &str) -> bool {
    without_round(id).ends_with(" running")
}

/// A round after the first: what was asked, and the jobs of the round before.
pub(crate) struct Again {
    pub(crate) what: What,
    pub(crate) before: Vec<Job>,
}

impl Again {
    /// Whether the call with this `report` was asked for by name.
    pub(crate) fn names(&self, report: Option<&str>) -> bool {
        matches!((&self.what, report), (What::Only(names), Some(report)) if names.contains(report))
    }

    /// The answer of the round before that `job`, which has none, keeps instead of doing its work. `own`: whether the
    /// change may have a machine now.
    ///
    /// A passed answer that has inputs isn't kept here. The store reuses it, by today's rules, or the job runs.
    pub(crate) fn kept(&self, job: &Job, report: Option<&str>, own: bool) -> Option<Answer> {
        if self.names(report) {
            return None;
        }
        let before = self.before.iter().find(|b| b.function == job.function && b.arguments == job.arguments)?;
        let answer = before.answer.as_ref()?;
        let keep = match answer.outcome {
            Outcome::Passed => before.inputs.is_none() && job.inputs.is_none() && !before.taken_back && (own || !before.machine),
            Outcome::Failed | Outcome::NoAnswer => self.what != What::All,
            Outcome::Cancelled | Outcome::Skipped => false,
        };
        if !keep {
            return None;
        }
        let note = "Kept from the run before: this job wasn't asked to run again.";
        let mut answer = answer.clone();
        if !answer.summary.starts_with(note) {
            answer = Answer::new(answer.outcome, answer.value, &format!("{note}\n\n{}", answer.summary)).ok()?;
        }
        Some(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::sha;
    use mek_runs::Inputs;
    use serde_json::{Value, json};

    fn at(n: u8) -> Sha {
        Sha::of(&Commit::new(&sha(n)).expect("a commit"))
    }

    fn only(names: &[&str]) -> What {
        What::Only(names.iter().map(|n| (*n).to_owned()).collect())
    }

    #[test]
    fn a_check_stands_for_its_job_or_for_all() {
        assert_eq!(What::of("mek"), Some(What::All));
        assert_eq!(What::of("mek / Cargo.lock"), Some(What::All));
        assert_eq!(What::of("mek / windows"), Some(only(&["windows"])));
        for other in ["", "ci", "mekkee", "mek / ", "mek / mek", "mek / a b", "mek/ a", "Mek"] {
            assert_eq!(What::of(other), None, "{other}");
        }
    }

    #[test]
    fn what_is_asked_adds_up() {
        assert!(What::All.covers(&only(&["a"])) && What::All.covers(&What::All) && !only(&["a"]).covers(&What::All));
        assert!(only(&["a", "b"]).covers(&only(&["a"])) && !only(&["a"]).covers(&only(&["b"])));
        assert_eq!(only(&["a"]).and(only(&["b"])), only(&["a", "b"]));
        assert_eq!(only(&["a"]).and(What::All), What::All);
    }

    #[test]
    fn an_id_keeps_its_round_apart() {
        assert_eq!(with_round("x pipeline 1", 1), "x pipeline 1");
        assert_eq!(with_round("x pipeline 1", 3), "x pipeline 1 round 3");
        for (id, rest) in [("a round 2", "a"), ("a", "a"), ("a round ", "a round "), ("a round x", "a round x")] {
            assert_eq!(without_round(id), rest);
        }
        assert!(is_running(&running("x", 2)) && is_running(&running("x", 1)) && !is_running("x round 2"));
    }

    /// Clicks before a look are one; those during it wait for the next; a look that was stopped leaves its own.
    #[test]
    fn what_is_asked_waits_for_the_right_look() {
        let reruns = Reruns::default();
        assert!(!reruns.ask("o/r", 5, at(2), only(&["a"])));
        assert!(!reruns.ask("o/r", 5, at(2), only(&["b"])));
        let look = reruns.look("o/r", 5);
        assert_eq!(reruns.asked("o/r", 5, &at(2)).map(|a| a.what), Some(only(&["a", "b"])));
        assert_eq!(reruns.asked("o/r", 5, &at(3)), None, "another commit isn't asked about");
        reruns.answers("o/r", 5, 2);
        assert!(reruns.ask("o/r", 5, at(2), only(&["c"])), "a look is under way");
        drop(look);
        let look = reruns.look("o/r", 5);
        assert_eq!(reruns.asked("o/r", 5, &at(2)), Some(Asked { head: at(2), what: only(&["a", "b"]), round: Some(2) }));
        assert!(look.done(), "more was asked");
        let look = reruns.look("o/r", 5);
        assert_eq!(reruns.asked("o/r", 5, &at(2)).map(|a| a.what), Some(only(&["c"])));
        assert!(!look.done());
        assert!(lock(&reruns.0).is_empty(), "nothing is left");
    }

    #[test]
    fn a_question_about_a_newer_commit_replaces_the_one_that_waits() {
        let reruns = Reruns::default();
        reruns.ask("o/r", 5, at(2), What::All);
        reruns.ask("o/r", 5, at(3), only(&["a"]));
        let _look = reruns.look("o/r", 5);
        assert_eq!(reruns.asked("o/r", 5, &at(3)).map(|a| a.what), Some(only(&["a"])));
    }

    fn job(outcome: Option<Outcome>, inputs: bool, machine: bool) -> Job {
        Job {
            id: 1,
            function: "test".to_owned(),
            arguments: json!([]),
            machine,
            inputs: inputs.then(|| Inputs::from_digest([1; 32])),
            attempt: 1,
            answer: outcome.map(|outcome| Answer { outcome, value: Value::Null, summary: "it said".to_owned() }),
            answer_from: None,
            local_from: None,
            taken_back: false,
        }
    }

    #[test]
    fn only_what_the_rules_say_is_kept() {
        let kept = |what: &What, before: Job, report: Option<&str>, own: bool| {
            let new = Job { answer: None, ..before.clone() };
            Again { what: what.clone(), before: vec![before] }.kept(&new, report, own).map(|a| a.outcome)
        };
        let (passed, failed, none) = (Outcome::Passed, Outcome::Failed, Outcome::NoAnswer);
        let one = only(&["a"]);
        for outcome in [failed, none] {
            assert_eq!(kept(&What::All, job(Some(outcome), false, true), None, true), None, "all that didn't pass runs");
            assert_eq!(kept(&one, job(Some(outcome), true, true), None, true), Some(outcome), "not the one asked for");
            assert_eq!(kept(&one, job(Some(outcome), true, true), Some("b"), true), Some(outcome));
            assert_eq!(kept(&one, job(Some(outcome), true, true), Some("a"), true), None, "its own failure isn't reused");
        }
        for what in [&What::All, &one] {
            assert_eq!(kept(what, job(Some(passed), false, true), None, true), Some(passed));
            assert_eq!(kept(what, job(Some(passed), false, true), None, false), None, "trust is judged now");
            assert_eq!(kept(what, job(Some(passed), true, true), None, true), None, "the store's to reuse");
            assert_eq!(kept(what, Job { taken_back: true, ..job(Some(passed), false, true) }, None, true), None);
            assert_eq!(kept(what, job(Some(Outcome::Cancelled), false, true), None, true), None);
            assert_eq!(kept(what, job(None, false, true), None, true), None);
        }
        assert_eq!(kept(&one, job(Some(passed), false, true), Some("a"), true), None, "asked for by name");
    }

    #[test]
    fn a_kept_answer_says_so_once() {
        let mut before = job(Some(Outcome::Failed), false, false);
        for _ in 0..2 {
            let again = Again { what: only(&["a"]), before: vec![before.clone()] };
            before.answer = again.kept(&job(None, false, false), None, true);
            let summary = before.answer.as_ref().map_or_default(|a| a.summary.clone());
            assert_eq!((summary.matches("Kept from").count(), summary.ends_with("it said")), (1, true), "{summary}");
        }
    }
}
