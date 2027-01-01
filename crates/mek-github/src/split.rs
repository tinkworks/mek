//! Which pull request broke a red group of several (#423): mek judges parts of the group until one is named.
//!
//! The queue made the group as a line of commits on its base, one for each pull request, so a *part* is a commit that
//! exists already: the base with the first pull requests of the group. Point 0 is the base, point `n` the whole group.
//! Each test halves what is in doubt, and the one named is the pull request whose step turns the job red: the job passed
//! on the part before it, and failed with it. The rules, checked in `docs/verification/GroupSplit.tla`:
//!
//! - **Nobody is named on a guess.** Both sides of the step were judged in this split, the group itself by its own run.
//!   The base counts as untested: main can be red by itself, so when the first pull request is the one left, the base is
//!   judged too, and if the job fails there nobody is named.
//! - **Only a job that failed counts**, the same call with the same arguments. One with no answer (a part gets no
//!   machine, GitHub was down) says nothing of the code: the split of that job ends with nobody named.
//! - **It ends**: each test leaves less in doubt, so a group of `n` takes at most `ceil(log2 n) + 1`.
//!
//! A pull request that passes alone and fails only with an earlier one of the group is named: its step broke the group,
//! and the earlier one lands without it. What a pull request did in its own check is not asked.
//!
//! Every part is judged as if it changed what the whole group changes, so that `plan` asks for the same jobs in each:
//! a job that a part didn't need would say nothing of it. Answers are reused by their inputs as in any run.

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// Judge this point.
    Test(usize),
    /// The job passes before this point and fails at it.
    Named(usize),
    /// The job fails on the base too.
    BaseFails,
}

impl Split {
    /// A group of `several` pull requests, in which the job failed. `None` for fewer than two: there is nothing to split.
    pub(crate) fn new(several: usize) -> Option<Split> {
        (several >= 2).then_some(Split { passed: 0, failed: several, base: None })
    }

    pub(crate) fn next(&self) -> Next {
        let doubt = self.failed.saturating_sub(self.passed);
        match self.base {
            Some(false) => Next::BaseFails,
            _ if doubt > 1 => Next::Test(self.passed.saturating_add(doubt / 2)),
            None if self.passed == 0 => Next::Test(0),
            _ => Next::Named(self.failed),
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

/// The pull request that the first line of a queue's commit says it is: GitHub ends a squash's with `(#12)` and starts a
/// merge's with `Merge pull request #12 from `. A hint, never a fact: a title is its author's to write.
pub(crate) fn hint(line: &str) -> Option<u64> {
    let digits = match line.strip_prefix("Merge pull request #") {
        Some(rest) => rest.split_once(" from ")?.0,
        None => line.trim_end().strip_suffix(')')?.rsplit_once("(#")?.1,
    };
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| digits.parse().ok())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_hint_is_the_number_github_wrote_into_the_commits_first_line() {
        assert_eq!(hint("Add a thing (#12)"), Some(12));
        assert_eq!(hint("Revert \"Add a thing (#12)\" (#13)"), Some(13), "the last is GitHub's");
        assert_eq!(hint("Merge pull request #14 from octo/fix-(#12)"), Some(14));
        for none in ["", "Add a thing", "(#)", "(#1x)", "(#+1)", "(#12) more", "#12", "Merge pull request #1", "(#99999999999999999999999)"]
        {
            assert_eq!(hint(none), None, "{none}");
        }
    }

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
            let case = gens::tuple((gens::u64_range(2..=80), gens::vec(gens::bool(), 81..=81)));
            property(case, |_cx, (n, mut passes): (u64, Vec<bool>)| {
                let n = usize::try_from(n).expect("small");
                passes[n] = false;
                let mut split = Split::new(n).expect("several");
                let mut asked = Vec::new();
                let end = loop {
                    match split.next() {
                        Next::Test(point) => {
                            prop_assert!(point < n && !asked.contains(&point), "{point} of {n}, after {asked:?}");
                            asked.push(point);
                            split.record(point, passes[point]);
                        }
                        end => break end,
                    }
                };
                let most = usize::try_from(n.next_power_of_two().trailing_zeros()).expect("small") + 1;
                prop_assert!(asked.len() <= most, "{n} took {asked:?}");
                match end {
                    Next::Named(point) => prop_assert!(!passes[point] && passes[point - 1], "{point} after {asked:?}"),
                    _ => prop_assert!(!passes[0]),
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
