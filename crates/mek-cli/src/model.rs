//! CI in mek's words, the same for every backend.

use crate::text::Text;
use serde::Serialize;

/// Where a run, a job or a check is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Running,
    /// Waits for a person: an approval.
    Blocked,
    Passed,
    /// Finished without an opinion.
    Neutral,
    Skipped,
    Failed,
    Cancelled,
    /// Finished, in a way this version of mek doesn't know. Never green.
    Unknown,
}

impl State {
    pub fn verdict(self) -> Verdict {
        match self {
            State::Passed | State::Neutral => Verdict::Green,
            State::Skipped => Verdict::None,
            State::Queued | State::Running | State::Blocked => Verdict::Pending,
            State::Failed | State::Cancelled | State::Unknown => Verdict::Red,
        }
    }

    /// Whether it waits for a deployment's approval or for its timer, so that it may go on by itself.
    /// `detail` is the host's word.
    pub(crate) fn held(self, detail: Option<&Text>) -> bool {
        self == State::Blocked && detail.is_some_and(|word| word.as_str() == "waiting")
    }

    pub(crate) fn word(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Running => "running",
            State::Blocked => "blocked",
            State::Passed => "passed",
            State::Neutral => "neutral",
            State::Skipped => "skipped",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
            State::Unknown => "unknown",
        }
    }
}

/// What a state means for a merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Green,
    Red,
    Pending,
    /// Nothing has run, so there is nothing to judge. What was skipped hasn't passed, though GitHub counts
    /// it so.
    None,
}

impl Verdict {
    /// Of all of them: red if one is red, even while others run.
    pub(crate) fn of(states: impl IntoIterator<Item = State>) -> Verdict {
        states.into_iter().map(State::verdict).fold(Verdict::None, |all, one| match (all, one) {
            (Verdict::Red, _) | (_, Verdict::Red) => Verdict::Red,
            (Verdict::Pending, _) | (_, Verdict::Pending) => Verdict::Pending,
            (all, Verdict::None) => all,
            (_, one) => one,
        })
    }

    pub(crate) fn word(self) -> &'static str {
        match self {
            Verdict::Green => "green",
            Verdict::Red => "red",
            Verdict::Pending => "pending",
            Verdict::None => "none",
        }
    }
}

/// One run of a pipeline (on GitHub, of a workflow), for a set of files: mostly a commit's, but not
/// always.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: u64,
    pub state: State,
    /// The host's own word, where it says more than `state`: `timed_out`, `action_required`.
    pub detail: Option<Text>,
    pub workflow: Text,
    pub title: Text,
    pub event: Text,
    pub branch: Option<Text>,
    /// `None` for files that aren't committed.
    pub commit: Option<Text>,
    pub attempt: u64,
    pub created_at: Option<Text>,
    pub updated_at: Option<Text>,
    pub url: Text,
}

/// Runs, newest first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Runs {
    pub runs: Vec<Run>,
    /// There are older ones.
    pub more: bool,
}

/// Which runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub branch: Option<String>,
    /// A full commit id.
    pub commit: Option<String>,
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: u64,
    pub state: State,
    pub detail: Option<Text>,
    pub name: Text,
    /// The first step that failed.
    pub failed_step: Option<Text>,
    pub started_at: Option<Text>,
    pub completed_at: Option<Text>,
    pub url: Text,
}

/// One check on a commit, whoever posted it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub name: Text,
    pub state: State,
    pub detail: Option<Text>,
    /// The app that posted it.
    pub app: Option<Text>,
    /// Its one-line result, if it has one.
    pub title: Option<Text>,
    pub url: Option<Text>,
}

/// The checks on a pull request's newest commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checks {
    pub commit: Text,
    pub title: Text,
    pub checks: Vec<Check>,
    /// The runs on the commit that go on: a job gets its check only when it is its turn.
    pub unfinished: Vec<Text>,
    /// The runs that wait for a person to approve them.
    pub blocked: Vec<Text>,
    /// The runs that wait for a deployment's approval or for its timer: GitHub has one word for both.
    pub held: Vec<Text>,
    /// The required checks that nobody has posted.
    pub missing: Vec<Text>,
    /// The required checks that were skipped.
    pub skipped: Vec<Text>,
    /// What can't be judged, and why. The lists hold what is known all the same.
    pub unknown: Vec<String>,
}

/// A stack of pull requests: each one's branch is on the one below it, and the bottom one's is on the branch the
/// stack lands on (docs/stacks.md).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stack {
    /// The branch the stack lands on: the repository's default branch.
    pub into: Text,
    /// Bottom first.
    pub layers: Vec<Layer>,
    /// More than one open pull request is on the top layer's branch, so the stack ends there.
    pub forks_above: bool,
}

/// One pull request of a [`Stack`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer {
    pub number: u64,
    pub title: Text,
    /// Its newest commit.
    pub head: Text,
    /// The branch it is on now: the layer below's, or the one the stack lands on.
    pub base: Text,
    /// Whether its head has the layer below's head in it. If not, its checks never saw that layer's newest commit,
    /// and landing would put together what nothing has checked.
    pub on_below: bool,
    /// Why GitHub wouldn't merge it now, whatever its checks say: a draft, a conflict, or a rule of the branch.
    pub stuck: Option<&'static str>,
}

/// How much of the host's limit on requests is left. It is one limit for everything that uses the same
/// account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quota {
    pub remaining: u64,
    /// Of how many, if it says so.
    pub limit: Option<u64>,
    /// When it starts again, in seconds since the Unix epoch.
    pub resets: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_worst_state_decides() {
        use State::{Blocked, Cancelled, Failed, Neutral, Passed, Running, Skipped, Unknown};
        for (states, verdict) in [
            (vec![], Verdict::None),
            (vec![Passed, Neutral, Skipped], Verdict::Green),
            (vec![Passed, Running], Verdict::Pending),
            (vec![Blocked], Verdict::Pending),
            (vec![Running, Failed, Passed], Verdict::Red),
            (vec![Passed, Cancelled], Verdict::Red),
            (vec![Unknown, Passed], Verdict::Red),
        ] {
            assert_eq!(Verdict::of(states.clone()), verdict, "{states:?}");
        }
    }

    #[test]
    fn the_words_are_the_ones_in_the_json() {
        let json = |v: serde_json::Result<String>| v.expect("json").trim_matches('"').to_owned();
        for s in [State::Queued, State::Running, State::Blocked, State::Passed, State::Neutral, State::Skipped, State::Failed] {
            assert_eq!(json(serde_json::to_string(&s)), s.word());
        }
        for v in [Verdict::Green, Verdict::Red, Verdict::Pending, Verdict::None] {
            assert_eq!(json(serde_json::to_string(&v)), v.word());
        }
    }
}
