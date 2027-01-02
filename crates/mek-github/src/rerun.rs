//! "Re-run" on one of mek's checks (docs/design.md, "When someone presses Re-run"): what the event asks for, what
//! was asked and waits, and which answers of the round before a new round keeps. `worker/rerun.rs` acts on it.

use crate::api::{CHECK, Sha};
use crate::lock::JUDGE;
use crate::pipeline::{VERDICT, external_id, report_name, timed};
use crate::webhook::{EventRepository, Installation};
use mek_core::clock::lock;
use mek_runs::{Answer, Commit, Job, Listed, Outcome};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Mutex;

/// The one action of `check_run` and `check_suite` that mek acts on.
pub(crate) const REREQUESTED: &str = "rerequested";

/// How many events for all checks are remembered, to ignore a copy.
const REMEMBERED: usize = 64;

/// What was asked to run again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct What {
    /// Every job that didn't pass.
    pub(crate) all: bool,
    /// The jobs whose calls have these `report` names, also if they passed.
    pub(crate) names: BTreeSet<String>,
    /// mek restarted, and nobody knows what was asked: any job may have been, so none keeps an earlier round's answer.
    pub(crate) lost: bool,
}

impl What {
    pub(crate) fn all() -> What {
        What { all: true, ..What::default() }
    }

    pub(crate) fn lost() -> What {
        What { lost: true, ..What::all() }
    }

    /// What the check `name` stands for; `None` if mek posts no check of that name.
    pub(crate) fn of(name: &str) -> Option<What> {
        if name == VERDICT || name == CHECK {
            return Some(What::all());
        }
        let report = report_name(name.strip_prefix(VERDICT)?.strip_prefix(" / ")?)?;
        Some(What { names: BTreeSet::from([report.to_owned()]), ..What::default() })
    }

    pub(crate) fn and(mut self, other: What) -> What {
        self.names.extend(other.names);
        What { all: self.all || other.all, names: self.names, lost: self.lost || other.lost }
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
    /// The signature of an event for all checks, which [`Remembered`] has.
    pub(crate) suite: Option<[u8; 32]>,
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

    /// Nothing came of it: the same event may come again.
    pub(crate) fn forget(&self, signature: &[u8; 32]) {
        lock(&self.0).retain(|known| known != signature);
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

    /// Whether a look is under way, and what it runs at `head`, or the next one will: all, unless less was asked.
    pub(crate) fn doing(&self, repository: &str, number: u64, head: &Sha) -> (bool, What) {
        let pulls = lock(&self.0);
        let pull = pulls.get(&(repository.to_owned(), number));
        let asked = pull.and_then(|pull| pull.doing.as_ref()).filter(|asked| asked.head == *head);
        (pull.is_some_and(|pull| pull.looking), asked.map_or_else(What::all, |asked| asked.what.clone()))
    }

    /// The next look goes on with `round`, which an earlier look or an earlier start of mek left open, before anything
    /// asked now; `also` is run in it too.
    pub(crate) fn resumes(&self, repository: &str, number: u64, head: &Sha, round: i32, also: What) {
        let mut pulls = lock(&self.0);
        let pull = pulls.entry((repository.to_owned(), number)).or_default();
        let doing = pull.doing.take().filter(|doing| doing.head == *head);
        let doing = doing.unwrap_or_else(|| Asked { head: head.clone(), what: What::lost(), round: Some(round) });
        pull.doing = Some(Asked { what: doing.what.and(also), ..doing });
    }

    /// A look begins, and takes what was asked. What an earlier look left unanswered goes first: with its own round
    /// if it has one, else together with what was asked since.
    pub(crate) fn look(&self, repository: &str, number: u64) -> Looking<'_> {
        let key = (repository.to_owned(), number);
        let mut pulls = lock(&self.0);
        let pull = pulls.entry(key.clone()).or_default();
        pull.looking = true;
        pull.doing = match (pull.doing.take(), pull.next.take()) {
            (Some(doing), Some(next)) if doing.head == next.head => {
                if doing.round.is_some() {
                    pull.next = Some(next);
                    Some(doing)
                } else {
                    Some(Asked { what: doing.what.and(next.what), ..doing })
                }
            }
            (doing, next) => next.or(doing),
        };
        Looking { reruns: self, key }
    }

    /// What was asked of the look at `number`, if it is about `head`.
    pub(crate) fn asked(&self, repository: &str, number: u64, head: &Sha) -> Option<Asked> {
        let pulls = lock(&self.0);
        pulls.get(&(repository.to_owned(), number))?.doing.clone().filter(|asked| asked.head == *head)
    }

    /// Whether the last look at `number` was at a round after the first, which has no answer yet.
    pub(crate) fn in_later_round(&self, repository: &str, number: u64) -> bool {
        let pulls = lock(&self.0);
        let doing = pulls.get(&(repository.to_owned(), number)).and_then(|pull| pull.doing.as_ref());
        doing.is_some_and(|asked| asked.round.is_some_and(|round| round > 1))
    }

    /// `round` answers what was asked.
    pub(crate) fn answers(&self, repository: &str, number: u64, round: i32) {
        if let Some(asked) = lock(&self.0).get_mut(&(repository.to_owned(), number)).and_then(|pull| pull.doing.as_mut()) {
            asked.round = Some(round);
        }
    }

    /// The look goes on with `round`, which nobody asked for: a new judge did, or the round before was stopped. A look
    /// tried again finds it here, and so knows `what` was asked for, if anything.
    pub(crate) fn begins(&self, repository: &str, number: u64, head: &Sha, round: i32, what: What) {
        let mut pulls = lock(&self.0);
        let pull = pulls.entry((repository.to_owned(), number)).or_default();
        pull.doing = Some(Asked { head: head.clone(), what, round: Some(round) });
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

/// Also when a newer delivery stops the look in the middle, or it failed: then what was asked is kept for the next.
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

/// What a kept answer's summary starts with: its numbers, time included, are of the round before.
pub const KEPT: &str = "Kept from the run before: this job wasn't asked to run again.";

/// `id` with the round it is of: the first has none, so its checks look as they did before there were others.
pub fn with_round(id: &str, round: i32) -> String {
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

/// Whether `id`, of any check, is of a run of `files`.
pub(crate) fn names(id: &str, files: &Commit) -> bool {
    id.strip_prefix(&external_id(files.as_str())).is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// Whether the verdict with this `id` speaks for its files: `runs`, the store's at that commit, has no newer round of
/// them, nor one that hasn't come to its end or has an [`outdated`] answer. Without a run of them there is only the check to go by.
pub(crate) fn speaks(runs: &[Listed], id: &str) -> bool {
    let newest = runs.iter().filter(|l| names(id, &l.run.about.files)).max_by_key(|l| l.run.about.round);
    newest.is_none_or(|l| {
        let stale = l.jobs.iter().any(|(job, _)| outdated(job));
        l.run.outcome.is_some_and(|outcome| outcome != Outcome::Cancelled)
            && !stale
            && with_round(without_round(id), l.run.about.round) == id
    })
}

/// Whether the run `open`, which goes on for `doing`, will answer a press for `what` on the check with this `id`.
pub(crate) fn will_answer(open: &Listed, doing: &What, what: &What, id: Option<&str>) -> bool {
    let round = open.run.about.round;
    let answered = |id: &str| names(id, &open.run.about.files) && with_round(without_round(id), round) == id && !is_running(id);
    if id.is_some_and(answered) {
        return false;
    }
    let red = |job: &Job| job.answer.as_ref().is_some_and(|a| matches!(a.outcome, Outcome::Failed | Outcome::NoAnswer));
    if what.all && open.jobs.iter().any(|(job, _)| red(job)) {
        return false;
    }
    // The first round runs every job; a later one for all runs what didn't pass.
    let passed = id.is_some_and(|id| without_round(id).ends_with(" passed"));
    round == 1 || ((doing.all || !what.all) && (what.names.is_subset(&doing.names) || (doing.all && !passed)))
}

/// Whether another judge than this mek's ([`JUDGE`]) gave `job` its answer about a lockfile (#554). An answer from before
/// they said who judged counts as another's. `Skipped` and `NoAnswer` are nobody's opinion.
pub(crate) fn judged_by_another(job: &Job) -> bool {
    let judged = |answer: &Answer| matches!(answer.outcome, Outcome::Passed | Outcome::Failed) && answer.value["judge"] != JUDGE;
    job.function == "lockRules" && job.answer.as_ref().is_some_and(judged)
}

/// Whether the answer of `job` no longer counts, so that its run's verdict doesn't either: another judge gave it, or it was
/// taken back, as a local answer is that mek's own run contradicts (#431).
pub(crate) fn outdated(job: &Job) -> bool {
    job.taken_back || judged_by_another(job)
}

/// A round after the first: what was asked, and the jobs of the round before.
pub(crate) struct Again {
    pub(crate) what: What,
    pub(crate) before: Vec<Job>,
    /// The jobs that this round had, without an answer, before this look: nothing but their own work answers them.
    pub(crate) begun: Vec<Job>,
}

/// How long after its run ended a share's answer can be kept: a day less than the split it ran by is sure to be there
/// ([`mek_runs::FIRST_LIFE`]). Beside a share that runs by a new split, an older answer would leave a test out.
const SHARE_LIFE: std::time::Duration = mek_runs::FIRST_LIFE.saturating_sub(std::time::Duration::from_hours(24));

/// The jobs of the round `before` whose answers the next may keep, `now` in milliseconds since the Unix epoch.
pub(crate) fn of_round(before: Listed, now: i64) -> Vec<Job> {
    let life = i64::try_from(SHARE_LIFE.as_millis()).unwrap_or(i64::MAX);
    let old = before.times.ended_ms.is_some_and(|ended| now.saturating_sub(ended) >= life);
    let jobs = before.jobs.into_iter().map(|(job, _)| job);
    jobs.filter(|job| !old || timed(&job.function, &job.arguments).is_none()).collect()
}

impl Again {
    /// Whether the call with this `report` was asked for by name.
    pub(crate) fn names(&self, report: Option<&str>) -> bool {
        report.is_some_and(|report| self.what.names.contains(report))
    }

    /// Whether this round began the job of this call before this look, and it has no answer.
    pub(crate) fn has_begun(&self, function: &str, arguments: &serde_json::Value) -> bool {
        self.begun.iter().any(|job| job.function == function && job.arguments == *arguments)
    }

    /// The answer of the round before that `job`, which has none, keeps instead of doing its work. `own`: whether the
    /// change may have a machine now.
    ///
    /// A passed answer that has inputs isn't kept here. The store reuses it, by today's rules, or the job runs.
    pub(crate) fn kept(&self, job: &Job, report: Option<&str>, own: bool) -> Option<Answer> {
        if self.what.lost || self.names(report) || self.has_begun(&job.function, &job.arguments) {
            return None;
        }
        let before = self.before.iter().find(|b| b.function == job.function && b.arguments == job.arguments)?;
        if judged_by_another(before) {
            return None;
        }
        let answer = before.answer.as_ref()?;
        let keep = match answer.outcome {
            Outcome::Passed => {
                let ours = !before.machine || (own && crate::pipeline::by_these_rules(answer));
                before.inputs.is_none() && job.inputs.is_none() && !before.taken_back && ours
            }
            Outcome::Failed | Outcome::NoAnswer => !self.what.all,
            Outcome::Cancelled | Outcome::Skipped => false,
        };
        if !keep {
            return None;
        }
        let note = KEPT;
        let mut answer = answer.clone();
        if !answer.summary.starts_with(note) {
            let noted = Answer::new(answer.outcome, answer.value, &format!("{note}\n\n{}", answer.summary)).ok()?;
            answer = Answer { log: answer.log, ..noted };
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
        What { names: names.iter().map(|n| (*n).to_owned()).collect(), ..What::default() }
    }

    #[test]
    fn a_check_stands_for_its_job_or_for_all() {
        assert_eq!(What::of("mek"), Some(What::all()));
        assert_eq!(What::of("mek / Cargo.lock"), Some(What::all()));
        assert_eq!(What::of("mek / windows"), Some(only(&["windows"])));
        for other in ["", "ci", "mekkee", "mek / ", "mek / mek", "mek / a b", "mek/ a", "Mek"] {
            assert_eq!(What::of(other), None, "{other}");
        }
    }

    #[test]
    fn what_is_asked_adds_up() {
        assert_eq!(only(&["a"]).and(only(&["b"])), only(&["a", "b"]));
        assert_eq!(only(&["a"]).and(What::all()), What { all: true, ..only(&["a"]) }, "a passed job asked for by name still runs");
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
        reruns.ask("o/r", 5, at(2), What::all());
        reruns.ask("o/r", 5, at(3), only(&["a"]));
        let _look = reruns.look("o/r", 5);
        assert_eq!(reruns.asked("o/r", 5, &at(3)).map(|a| a.what), Some(only(&["a"])));
    }

    /// A look that failed leaves what was asked: with no round yet, what is asked next joins it.
    #[test]
    fn what_a_failed_look_leaves_goes_first() {
        let reruns = Reruns::default();
        reruns.ask("o/r", 5, at(2), only(&["a"]));
        drop(reruns.look("o/r", 5));
        reruns.ask("o/r", 5, at(2), only(&["b"]));
        drop(reruns.look("o/r", 5));
        assert_eq!(reruns.doing("o/r", 5, &at(2)), (false, only(&["a", "b"])));
        reruns.ask("o/r", 5, at(3), only(&["c"]));
        drop(reruns.look("o/r", 5));
        assert_eq!(reruns.doing("o/r", 5, &at(3)), (false, only(&["c"])), "a newer commit's replaces it");

        // A round left open by an earlier start goes before what is asked now, once.
        reruns.resumes("o/r", 6, &at(2), 2, What::default());
        reruns.ask("o/r", 6, at(2), only(&["a"]));
        let look = reruns.look("o/r", 6);
        assert_eq!(reruns.asked("o/r", 6, &at(2)), Some(Asked { head: at(2), what: What::lost(), round: Some(2) }));
        assert!(look.done());
    }

    fn job(outcome: Option<Outcome>, inputs: bool, machine: bool) -> Job {
        Job {
            id: 1,
            function: "test".to_owned(),
            arguments: json!([]),
            machine,
            inputs: inputs.then(|| Inputs::from_digest([1; 32])),
            attempt: 1,
            answer: outcome.map(|outcome| Answer {
                outcome,
                value: json!({ "source": mek_runs::MACHINE_RULES }),
                summary: "it said".to_owned(),
                log: None,
            }),
            answer_from: None,
            local_from: None,
            taken_back: false,
        }
    }

    #[test]
    fn only_what_the_rules_say_is_kept() {
        let kept = |what: &What, before: Job, report: Option<&str>, own: bool| {
            let new = Job { answer: None, ..before.clone() };
            Again { what: what.clone(), before: vec![before], begun: Vec::new() }.kept(&new, report, own).map(|a| a.outcome)
        };
        let (passed, failed, none) = (Outcome::Passed, Outcome::Failed, Outcome::NoAnswer);
        let (all, one) = (What::all(), only(&["a"]));
        for outcome in [failed, none] {
            assert_eq!(kept(&What::all(), job(Some(outcome), false, true), None, true), None, "all that didn't pass runs");
            assert_eq!(kept(&one, job(Some(outcome), true, true), None, true), Some(outcome), "not the one asked for");
            assert_eq!(kept(&one, job(Some(outcome), true, true), Some("b"), true), Some(outcome));
            assert_eq!(kept(&one, job(Some(outcome), true, true), Some("a"), true), None, "its own failure isn't reused");
        }
        for what in [&all, &one] {
            assert_eq!(kept(what, job(Some(passed), false, true), None, true), Some(passed));
            assert_eq!(kept(what, job(Some(passed), false, true), None, false), None, "trust is judged now");
            assert_eq!(kept(what, job(Some(passed), true, true), None, true), None, "the store's to reuse");
            assert_eq!(kept(what, Job { taken_back: true, ..job(Some(passed), false, true) }, None, true), None);
            assert_eq!(kept(what, job(Some(Outcome::Cancelled), false, true), None, true), None);
            assert_eq!(kept(what, job(None, false, true), None, true), None);
        }
        assert_eq!(kept(&one, job(Some(passed), false, true), Some("a"), true), None, "asked for by name");
        for (machine, outcome) in [(true, None), (false, Some(passed))] {
            let mut before = job(Some(passed), false, machine);
            before.answer.as_mut().expect("an answer").value = Value::Null;
            assert_eq!(kept(&all, before, None, true), outcome, "a machine's of other rules runs again");
        }
    }

    /// A round takes nothing of the one before for a job it has begun, nor when nobody knows what was asked.
    #[test]
    fn a_job_that_may_have_been_asked_for_keeps_nothing() {
        let (before, new) = (job(Some(Outcome::Passed), false, true), job(None, false, true));
        let kept = |what: What, begun: Vec<Job>| Again { what, before: vec![before.clone()], begun }.kept(&new, None, true).is_some();
        assert!(kept(What::all(), Vec::new()) && kept(What::all(), vec![Job { arguments: json!(["x"]), ..new.clone() }]));
        assert!(!kept(What::all(), vec![new.clone()]) && !kept(only(&["a"]), vec![new.clone()]), "begun");
        assert!(!kept(What::lost(), Vec::new()) && !kept(only(&["a"]).and(What::lost()), Vec::new()), "lost");
    }

    /// The split that an old share ran by may be gone, and the other share would run by another.
    #[test]
    fn a_share_of_long_ago_is_not_kept() {
        let share = Job { arguments: json!([{"partition": "1/2", "archive": true}]), ..job(Some(Outcome::Passed), false, true) };
        let alone = Job { arguments: json!([{"partition": "1/2"}]), ..share.clone() };
        let about = mek_runs::NewRun {
            repository: mek_runs::Repository { id: 1, name: "a/b".to_owned() },
            scope: mek_runs::Scope::Pull(1),
            files: Commit::new(&sha(1)).expect("a commit"),
            head: None,
            round: 1,
        };
        let run = mek_runs::Run { id: 1, about, outcome: Some(Outcome::Failed), summary: None, timing: None };
        let jobs = vec![(share.clone(), mek_runs::Times::default()), (alone.clone(), mek_runs::Times::default())];
        let of = |ended_ms, now| {
            of_round(Listed { run: run.clone(), times: mek_runs::Times { started_ms: Some(0), ended_ms }, jobs: jobs.clone() }, now)
        };
        let day = 24 * 60 * 60 * 1_000;
        assert_eq!(of(Some(day), 30 * day - 1), [share.clone(), alone.clone()]);
        assert_eq!(of(Some(day), 30 * day), std::slice::from_ref(&alone), "29 days after its end");
        assert_eq!(of(None, 90 * day), [share, alone], "a store without times deletes no split");
    }

    #[test]
    fn a_kept_answer_says_so_once() {
        let mut before = job(Some(Outcome::Failed), false, false);
        for _ in 0..2 {
            let again = Again { what: only(&["a"]), before: vec![before.clone()], begun: Vec::new() };
            before.answer = again.kept(&job(None, false, false), None, true);
            let summary = before.answer.as_ref().map_or_default(|a| a.summary.clone());
            assert_eq!((summary.matches("Kept from").count(), summary.ends_with("it said")), (1, true), "{summary}");
        }
    }
}
