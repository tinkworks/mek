//! Which commit, and so which pull request, broke a red group of several (#423): mek judges parts of the group until one
//! is left.
//!
//! The queue made the group as a line of commits on its base. A pull request is one commit of that line where the queue
//! squashes or merges, and several where it rebases, and nothing in the line itself says whose a commit is. A *part* is a
//! commit that exists already: the base with the first commits of the group. Point 0 is the base, point `n` the whole
//! group. Each test halves what is in doubt, and the commit that is left is the step that turns the job red: the job
//! passed on the part before it, and failed with it. The rules, checked in `docs/verification/GroupSplit.tla`:
//!
//! - **Nothing is named on a guess.** Both sides of the step were judged in this split, the group itself by its own run.
//!   The base counts as untested: main can be red by itself, so when the first commit is the one left, the base is judged
//!   too, and if the job fails there nothing is named.
//! - **A failure is judged twice.** A passed answer needs everything to have worked; a failed one could be an outage that
//!   looked like one. So the part where the job failed is judged again with no earlier answer reused, and only a second
//!   failure names it.
//! - **Only a job that failed counts**, the same call with the same arguments. One with no answer (a part gets no
//!   machine, a file couldn't be read) says nothing of the code: the split of that job ends with nothing named.
//! - **It ends**: each test leaves less in doubt, so a job takes at most `ceil(log2 n) + 2` runs in a group of `n`.
//!
//! A commit's pull request is named only by GitHub's own data, never by the commit's message, which its author can have
//! written: `worker/split.rs`. One that passes alone and fails only with an earlier one of the group is named: its step
//! broke the group, and the earlier one lands without it.
//!
//! Every part is judged as if it changed what the whole group changes, so that `plan` asks for the same jobs in each:
//! a job that a part didn't need would say nothing of it.

use mek_runs::{Job, Outcome};

/// The split of one job that failed in a group.
#[derive(Clone, Debug)]
pub(crate) struct Split {
    /// The newest point where the job passed; 0 until one did, which `base` then has to confirm.
    passed: usize,
    /// The oldest point where it failed.
    failed: usize,
    /// How it went at the base, once that was tested.
    base: Option<bool>,
    /// Whether it failed again at `failed`, once that was judged a second time.
    again: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// Judge this point.
    Test(usize),
    /// Judge this point a second time, where the job failed, with no earlier answer reused.
    Again(usize),
    /// The job didn't fail a second time.
    Unsure,
    /// The job passes before this point and fails at it.
    Named(usize),
    /// The job fails on the base too.
    BaseFails,
}

impl Split {
    /// A group of `several` commits, in which the job failed. `None` for fewer than two: there is nothing to split.
    pub(crate) fn new(several: usize) -> Option<Split> {
        (several >= 2).then_some(Split { passed: 0, failed: several, base: None, again: None })
    }

    pub(crate) fn next(&self) -> Next {
        let doubt = self.failed.saturating_sub(self.passed);
        match self.base {
            Some(false) => Next::BaseFails,
            _ if doubt > 1 => Next::Test(self.passed.saturating_add(doubt / 2)),
            None if self.passed == 0 => Next::Test(0),
            _ => match self.again {
                None => Next::Again(self.failed),
                Some(true) => Next::Named(self.failed),
                Some(false) => Next::Unsure,
            },
        }
    }

    /// The job passed, or failed, at `point`, which [`Split::next`] asked for.
    pub(crate) fn record(&mut self, point: usize, passed: bool) {
        if point == 0 {
            self.base = Some(passed);
        } else if passed {
            self.passed = self.passed.max(point);
        } else {
            self.failed = self.failed.min(point);
        }
    }

    /// The job passed, or failed, when it was judged a second time.
    pub(crate) fn record_again(&mut self, passed: bool) {
        self.again = Some(!passed);
    }
}

/// The jobs whose failure turned a run red: an advisory one's doesn't.
pub(crate) fn failed(jobs: &[Job]) -> impl Iterator<Item = &Job> {
    jobs.iter().filter(|job| !job.advisory() && passed(job) == Some(false))
}

/// Whether the call `like` passed among `jobs`; `None` when they don't say.
pub(crate) fn went(jobs: &[Job], like: &Job) -> Option<bool> {
    passed(jobs.iter().find(|job| job.function == like.function && job.arguments == like.arguments)?)
}

fn passed(job: &Job) -> Option<bool> {
    match job.answer.as_ref().filter(|_| !job.taken_back)?.outcome {
        Outcome::Passed => Some(true),
        Outcome::Failed => Some(false),
        Outcome::NoAnswer | Outcome::Cancelled | Outcome::Skipped => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn job(function: &str, arguments: serde_json::Value, outcome: Option<Outcome>) -> Job {
        Job {
            id: 1,
            function: function.to_owned(),
            arguments,
            machine: false,
            inputs: None,
            attempt: 1,
            answer: outcome.map(|outcome| mek_runs::Answer::new(outcome, json!({}), "").expect("an answer")),
            answer_from: None,
            local_from: None,
            taken_back: false,
        }
    }

    #[test]
    fn only_a_job_that_passed_or_failed_says_anything() {
        let like = job("nagz", json!([{"a": 1}]), Some(Outcome::Failed));
        for (outcome, says) in [
            (Some(Outcome::Passed), Some(true)),
            (Some(Outcome::Failed), Some(false)),
            (Some(Outcome::NoAnswer), None),
            (Some(Outcome::Cancelled), None),
            (Some(Outcome::Skipped), None),
            (None, None),
        ] {
            let other = job("nagz", json!([]), Some(Outcome::Failed));
            assert_eq!(went(&[other, job("nagz", json!([{"a": 1}]), outcome)], &like), says, "{outcome:?}");
        }
        assert_eq!(went(&[], &like), None);
        let mut wrong = like.clone();
        wrong.taken_back = true;
        assert_eq!(went(&[wrong], &like), None, "an answer taken back is no answer");

        let advisory = job("nagz", json!([{"advisory": true}]), Some(Outcome::Failed));
        let jobs = [advisory, job("plan", json!([]), Some(Outcome::NoAnswer)), like.clone()];
        assert_eq!(failed(&jobs).collect::<Vec<_>>(), [&like]);
    }

    /// Model (tear-pbt): what `GroupSplit.tla` says, on the code, for groups larger than it checks.
    mod model {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        /// However the job goes at each point, the split ends within its bound, asks no point twice, and names only a
        /// point where the job fails right after one where it passes, or nobody when it fails on the base.
        #[test]
        fn a_split_ends_and_names_only_a_step_that_broke_the_job() {
            let case = gens::tuple((gens::u64_range(2..=80), gens::vec(gens::bool(), 81..=81), gens::u64_range(0..=80)));
            property(case, |_cx, (n, passes, outage): (u64, Vec<bool>, u64)| {
                let n = usize::try_from(n).expect("small");
                // One judgment says "failed" of code that passes: at `outage`, the group's own run or a part's.
                let outage = if passes[n] { n } else { usize::try_from(outage).expect("small") };
                let mut split = Split::new(n).expect("several");
                let mut asked = Vec::new();
                let end = loop {
                    match split.next() {
                        Next::Test(point) => {
                            prop_assert!(point < n && !asked.contains(&point), "{point} of {n}, after {asked:?}");
                            asked.push(point);
                            split.record(point, passes[point] && point != outage);
                        }
                        Next::Again(point) => split.record_again(passes[point]),
                        end => break end,
                    }
                };
                let most = usize::try_from(n.next_power_of_two().trailing_zeros()).expect("small") + 1;
                prop_assert!(asked.len() <= most, "{n} took {asked:?}");
                match end {
                    Next::Named(point) => prop_assert!(!passes[point] && passes[point - 1], "{point} after {asked:?}"),
                    Next::Unsure => prop_assert!(asked.contains(&outage) || outage == n),
                    _ => prop_assert!(!passes[0] || outage == 0),
                }
            })
            .check();
        }

        #[test]
        fn fewer_than_two_are_not_split() {
            assert!(Split::new(0).is_none() && Split::new(1).is_none());
        }
    }
}
