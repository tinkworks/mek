//! The pull requests waiting to be looked at, in memory: a restart loses them (docs/hosting.md).

use crate::group::queues::{Candidate, MergeQueue};
use crate::rerun::RerunJob;
use crate::settings::Repository;
use mek_core::clock::lock;
use mek_runs::{Commit, RunConclusion, RunId, RunStatus};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// More than this many waiting deliveries are refused, and GitHub shows those deliveries as failed.
pub(crate) const MAX_WAITING: usize = 300;

/// The most runs of one repository whose local answers are checked at once. They are apart from the repository's share of
/// places.
///
/// [`MAX_WAITING`] of them may wait beside the deliveries: they never take a delivery's place there either.
const MAX_LOCAL: usize = 2;

/// What to look at. Nothing here says what it looked like when GitHub sent the event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Job {
    pub(crate) repository: Repository,
    pub(crate) kind: Kind,
    pub(crate) installation: u64,
}

/// What a `pull_request` delivery carries beyond its number: the push time, and when mek accepted
/// it. They are not part of what makes two deliveries the same — the number is.
#[derive(Clone, Debug)]
pub(crate) struct PullJob {
    pub(crate) number: u64,
    /// `pull_request.updated_at` as milliseconds since the Unix epoch, when the event had one.
    pub(crate) push_time: Option<i64>,
    /// When mek accepted the delivery, milliseconds since the Unix epoch.
    pub(crate) receipt: i64,
}

/// Which kind of delivery a job is.
#[derive(Clone, Debug)]
pub(crate) enum Kind {
    /// The pull request with this number, and the timing of the delivery that said so.
    Pull(PullJob),
    /// A run of the repository's default branch.
    Run(RunEvent),
    /// A candidate of a merge queue, GitHub's or another, to be judged before it lands.
    Group(GroupJob),
    /// Something was pushed: bring the repository's git mirror up to date (#51). One waiting is enough,
    /// since the fetch takes every ref as it is then.
    Mirror,
    /// A push to the default branch: run the pipeline's jobs that write what pull requests read, at the branch's
    /// newest commit as GitHub says then. Which commit the delivery named doesn't matter, so two waiting for one
    /// repository are one, and one that runs doesn't hold a newer one back from waiting.
    Push,
    /// Someone pressed "Re-run" on a check of mek's.
    Rerun(RerunJob),
    /// A worktree's files that aren't pushed (#45). Two are the same when they are of one worktree, and the newer one
    /// takes the place of one that waits.
    Unpushed(crate::unpushed::UnpushedJob),
    /// The local answers that this run took are to be checked, or were contradicted (#431). Nobody waits for it, so it goes
    /// after everything else ([`Queue::take_except`]).
    Local(RunId),
}

/// What a merge queue wants judged, checked with GitHub before anything is: the delivery is a hint.
#[derive(Clone, Debug)]
pub(crate) struct GroupJob {
    /// The queue that recognized the delivery.
    pub(crate) queue: Arc<dyn MergeQueue>,
    pub(crate) candidate: Candidate,
    /// When mek accepted the delivery, milliseconds since the Unix epoch.
    pub(crate) receipt: i64,
}

/// Two pull deliveries are the same job when they name the same pull request, whatever their
/// timing: the worker looks at the pull request as it is now.
impl PartialEq for Kind {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Kind::Pull(a), Kind::Pull(b)) => a.number == b.number,
            (Kind::Run(a), Kind::Run(b)) => a == b,
            (Kind::Group(a), Kind::Group(b)) => {
                let (a, b) = (&a.candidate, &b.candidate);
                (&a.head, &a.base, &a.base_ref) == (&b.head, &b.base, &b.base_ref)
            }
            (Kind::Mirror, Kind::Mirror) | (Kind::Push, Kind::Push) => true,
            (Kind::Rerun(a), Kind::Rerun(b)) => a == b,
            (Kind::Unpushed(a), Kind::Unpushed(b)) => a.worktree == b.worktree,
            (Kind::Local(a), Kind::Local(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Kind {}

/// A `workflow_run` delivery, parsed after the signature check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunEvent {
    pub(crate) run: u64,
    pub(crate) head_branch: String,
    pub(crate) head_sha: Commit,
    pub(crate) status: RunStatus,
    pub(crate) conclusion: Option<RunConclusion>,
    pub(crate) attempt: i32,
    /// The red run a test of the bisect was for, as the run's name says: then it isn't one of main's (#40).
    pub(crate) bisects: Option<u64>,
}

#[derive(Default)]
struct Waiting {
    jobs: VecDeque<Job>,
    closed: bool,
}

#[derive(Default)]
pub(crate) struct Queue {
    waiting: Mutex<Waiting>,
    wake: Notify,
}

impl Queue {
    /// Adds `job`; false when the queue is full or closed. One that is already waiting isn't added
    /// again, as the worker will see the newest state anyway. One that the worker has begun is, as it
    /// may have read the state before this event.
    pub(crate) fn push(&self, job: Job) -> bool {
        let mut waiting = lock(&self.waiting);
        if waiting.closed {
            return false;
        }
        if let Some(at) = waiting.jobs.iter().position(|other| *other == job) {
            // The others read the newest state when they are looked at; this one carries its files.
            if let (Kind::Unpushed(_), Some(older)) = (&job.kind, waiting.jobs.get_mut(at)) {
                *older = job;
            }
        } else {
            let local = |job: &Job| matches!(job.kind, Kind::Local(_));
            if waiting.jobs.iter().filter(|other| local(other) == local(&job)).count() >= MAX_WAITING {
                return false;
            }
            waiting.jobs.push_back(job);
        }
        drop(waiting);
        self.wake.notify_one();
        true
    }

    /// The next job. With `closing`, an empty queue closes, and takes no more.
    #[cfg(test)]
    pub(crate) fn take(&self, closing: bool) -> Option<Job> {
        self.take_except(closing, &[], usize::MAX)
    }

    /// The first job that isn't the same as one in `busy`, which stays waiting: the worker looks at a pull
    /// request once at a time, and at different ones at once. A job whose repository has `for_one` in `busy` already
    /// stays waiting too, and doesn't hold up the ones behind it. A check of local answers is taken only when nothing else can
    /// be, and at most [`MAX_LOCAL`] for a repository. With `closing`, an empty queue closes.
    pub(crate) fn take_except(&self, closing: bool, busy: &[Job], for_one: usize) -> Option<Job> {
        let mut waiting = lock(&self.waiting);
        let local = |job: &Job| matches!(job.kind, Kind::Local(_));
        let full = |job: &Job| {
            let same = busy.iter().filter(|b| b.repository == job.repository && local(b) == local(job)).count();
            same >= if local(job) { MAX_LOCAL } else { for_one }
        };
        let free = |job: &Job| !busy.contains(job) && !full(job);
        let first = waiting.jobs.iter().position(|job| !local(job) && free(job));
        let next = first.or_else(|| waiting.jobs.iter().position(free));
        let job = next.and_then(|at| waiting.jobs.remove(at));
        waiting.closed |= closing && waiting.jobs.is_empty() && busy.is_empty();
        job
    }

    /// Resolves when a job was added since the last call.
    pub(crate) async fn added(&self) {
        self.wake.notified().await;
    }

    /// Whether a job the same as `job` waits.
    pub(crate) fn has(&self, job: &Job) -> bool {
        lock(&self.waiting).jobs.contains(job)
    }

    pub(crate) fn len(&self) -> usize {
        lock(&self.waiting).jobs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A push to the default branch waits once: a newer one is answered by the same run, which reads the branch as it
    /// is then. One that arrives while a run goes waits for one more run, and a third waits with it.
    #[test]
    fn pushes_during_a_run_wait_for_one_more_run() {
        let repository = crate::fake::repository();
        let push = |repository: &Repository| Job { repository: repository.clone(), kind: Kind::Push, installation: 1 };
        let queue = Queue::default();
        assert!(queue.push(push(&repository)));
        assert!(queue.push(push(&repository)), "a newer push replaces the waiting one");
        assert_eq!(queue.len(), 1);
        let running = queue.take_except(false, &[], 1).expect("the push");
        assert!(queue.push(push(&repository)));
        assert!(queue.push(push(&repository)));
        assert_eq!(queue.len(), 1, "pushes during the run are one more run");
        assert!(queue.take_except(false, std::slice::from_ref(&running), 2).is_none(), "one run at a time for a repository");
        assert!(queue.take_except(false, &[], 1).is_some(), "once it has ended, the next");
    }

    /// A repository with its share of places taken waits, and the others' jobs behind it don't.
    #[test]
    fn a_busy_repository_leaves_places_for_the_others() {
        let pull = |repository: &str, number| Job {
            repository: Repository::parse(repository).expect("a repository"),
            kind: Kind::Pull(PullJob { number, push_time: None, receipt: 0 }),
            installation: 1,
        };
        let queue = Queue::default();
        for job in [pull("octo/busy", 1), pull("octo/busy", 2), pull("octo/busy", 3), pull("octo/quiet", 1)] {
            assert!(queue.push(job));
        }
        let mut busy: Vec<Job> = std::iter::from_fn(|| queue.take_except(false, &[], 2)).take(2).collect();
        assert_eq!(busy, [pull("octo/busy", 1), pull("octo/busy", 2)]);
        busy.push(queue.take_except(false, &busy, 2).expect("the other repository's"));
        assert_eq!(busy[2], pull("octo/quiet", 1));
        assert!(queue.take_except(false, &busy, 2).is_none(), "the busy one has its two");
        busy.remove(0);
        assert_eq!(queue.take_except(false, &busy, 2), Some(pull("octo/busy", 3)), "once one has ended");
    }

    /// A check of local answers waits behind every push, whenever it came, takes none of their places, and is one of a few.
    #[test]
    fn local_answers_are_checked_when_nothing_else_waits() {
        let repository = crate::fake::repository();
        let of = |kind| Job { repository: repository.clone(), kind, installation: 1 };
        let pull = |number| of(Kind::Pull(PullJob { number, push_time: None, receipt: 0 }));
        let queue = Queue::default();
        for job in [of(Kind::Local(1)), of(Kind::Local(2)), of(Kind::Local(3)), pull(1), pull(2), pull(3)] {
            assert!(queue.push(job));
        }
        assert!(queue.push(of(Kind::Local(3))) && queue.len() == 6, "one look at a run is enough");
        let mut busy: Vec<Job> = Vec::new();
        while let Some(job) = queue.take_except(false, &busy, 2) {
            busy.push(job);
        }
        assert_eq!(busy, [pull(1), pull(2), of(Kind::Local(1)), of(Kind::Local(2))]);
        busy.remove(0);
        assert_eq!(queue.take_except(false, &busy, 2), Some(pull(3)), "the checks take none of the pushes' places");
    }

    /// However many checks of local answers wait, a delivery is taken as before.
    #[test]
    fn waiting_checks_of_local_answers_cost_no_delivery() {
        let of = |kind| Job { repository: crate::fake::repository(), kind, installation: 1 };
        let pull = |number| of(Kind::Pull(PullJob { number, push_time: None, receipt: 0 }));
        let max = u64::try_from(MAX_WAITING).expect("small");
        let queue = Queue::default();
        for run in 0..i64::try_from(max).expect("small") {
            assert!(queue.push(of(Kind::Local(run))));
        }
        assert!(!queue.push(of(Kind::Local(-1))), "they have a limit of their own");
        assert!((0..max).all(|number| queue.push(pull(number))));
        assert!(!queue.push(pull(max)), "the deliveries' limit is as it was");
    }

    /// Model (tear-pbt): whatever the order of events and work, each accepted event is followed by a
    /// look at its pull request or run, none waits twice, and the queue stays within its limit.
    mod model {
        use super::*;
        use std::collections::BTreeSet;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        fn run_event(run: u64) -> RunEvent {
            RunEvent {
                run,
                head_branch: "trunk".to_owned(),
                head_sha: Commit::new(&format!("{run:040x}")).expect("a commit"),
                status: RunStatus::Requested,
                conclusion: None,
                attempt: 1,
                bisects: None,
            }
        }

        fn job(repository: &Repository, kind: u64, id: u64) -> Job {
            let kind = match kind {
                0 => Kind::Pull(PullJob { number: id, push_time: None, receipt: 0 }),
                1 => Kind::Run(run_event(id)),
                _ => Kind::Group(GroupJob {
                    queue: Arc::new(crate::group::fake::FakeQueue::default()),
                    candidate: Candidate {
                        head: Commit::new(&format!("{id:040x}")).expect("a commit"),
                        head_ref: String::new(),
                        base: Commit::new(&format!("{:040x}", 0)),
                        base_ref: "refs/heads/trunk".to_owned(),
                        made: None,
                    },
                    receipt: 0,
                }),
            };
            Job { repository: repository.clone(), kind, installation: 1 }
        }

        fn key(job: &Job) -> (u64, u64) {
            match &job.kind {
                Kind::Pull(pull) => (0, pull.number),
                Kind::Run(run) => (1, run.run),
                Kind::Group(group) => (2, u64::from_str_radix(group.candidate.head.as_str(), 16).expect("made from a number")),
                Kind::Mirror => (3, 0),
                Kind::Push => (4, 0),
                Kind::Rerun(_) => (5, 0),
                Kind::Unpushed(_) => (6, 0),
                Kind::Local(run) => (7, run.unsigned_abs()),
            }
        }

        #[test]
        fn every_accepted_event_is_looked_at() {
            let repository = crate::fake::repository();
            let max = u64::try_from(MAX_WAITING).expect("small");
            // 0 takes a job; any other number is an event for a pull request, a run or a merge group.
            let step = gens::u64_range(0..=max.saturating_mul(4));
            property(gens::vec(step, 0..=1_000), |_cx, steps: Vec<u64>| {
                let queue = Queue::default();
                let mut unseen = BTreeSet::new();
                for step in steps {
                    if step == 0 {
                        let taken = queue.take(false).map(|job| key(&job));
                        prop_assert_eq!(taken.is_none(), unseen.is_empty());
                        prop_assert!(taken.is_none_or(|k| unseen.remove(&k)), "{taken:?} was waiting twice");
                    } else {
                        let (kind, id) = (step % 3, step / 3 + 1);
                        if queue.push(job(&repository, kind, id)) {
                            unseen.insert((kind, id));
                        } else {
                            prop_assert_eq!(unseen.len(), MAX_WAITING);
                        }
                    }
                    prop_assert_eq!(queue.len(), unseen.len());
                }
                while let Some(job) = queue.take(true) {
                    prop_assert!(unseen.remove(&key(&job)));
                }
                prop_assert!(unseen.is_empty());
                prop_assert!(!queue.push(job(&repository, 0, 1)), "it is closed");
            })
            .check();
        }
    }
}
