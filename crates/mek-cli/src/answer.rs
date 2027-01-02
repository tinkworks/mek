//! What an operation answers: as JSON, as text for a terminal, and as an exit code.

use crate::log::FirstError;
use crate::model::{Check, Job, Run, Runs, State, Verdict};
use crate::text::Text;
use crate::time;
use serde::Serialize;
use serde_json::{Map, Value};

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum Answer {
    Runs(RunsView),
    Run {
        #[serde(flatten)]
        view: Box<RunView>,
        /// Whether the question was if the run is green, so that the exit code says it.
        #[serde(skip)]
        judged: bool,
    },
    Why(WhyView),
    Log(LogView),
    Checks(ChecksView),
    Changed(ChangeView),
    Settings(crate::table::SettingsView),
    People(crate::table::PeopleView),
    Issues(crate::table::IssuesView),
    Issue(Box<crate::table::IssueView>),
    Repo(crate::table::RepoView),
    Session(crate::table::SessionView),
    Stack(crate::table::StackView),
}

#[derive(Clone, Debug, Serialize)]
pub struct RunsView {
    #[serde(flatten)]
    pub runs: Runs,
    #[serde(skip)]
    pub(crate) repo: String,
    #[serde(skip)]
    pub(crate) filtered: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunView {
    #[serde(flatten)]
    pub run: Run,
    pub jobs: Vec<Job>,
    /// How many jobs are left out of `jobs`.
    pub omitted: usize,
    pub first_error: Option<FirstError>,
    /// Why a failed run has no first error here.
    pub note: Option<String>,
}

/// Why a run is red. Its size has a limit by its parts: an error of 3 KB and a few names.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WhyView {
    pub run: u64,
    pub state: State,
    pub url: Text,
    /// How many jobs are red, the first one included.
    pub failed_jobs: usize,
    pub first_error: Option<FirstError>,
    /// Why there is no error here.
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LogView {
    pub job: u64,
    pub log: Text,
    /// The start is missing.
    pub cut: bool,
}

/// What waiting does for checks that aren't green yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Waiting {
    /// Something runs.
    Helps,
    /// Nothing runs, and somebody has to do something first.
    Useless,
    /// Nothing runs that mek can see, but it may go on by itself: a timer, or another service.
    Unclear,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChecksView {
    pub number: u64,
    pub title: Text,
    pub commit: Text,
    pub verdict: Verdict,
    pub checks: Vec<Check>,
    /// How many checks are left out of `checks`.
    pub omitted: usize,
    /// Runs on the commit that go on, so they can still post checks.
    pub unfinished: Vec<Text>,
    /// Runs and checks that wait for a person.
    pub blocked: Vec<Text>,
    /// Runs and checks that wait for a deployment's approval or for its timer.
    pub held: Vec<Text>,
    /// Required checks that nobody has posted yet.
    pub missing: Vec<Text>,
    /// Required checks that were skipped.
    pub skipped: Vec<Text>,
    /// Whether asking again later can have another answer. None if it is green or red.
    pub waiting: Option<Waiting>,
    /// What mek couldn't find out, so that the verdict is only about the checks it saw.
    pub note: Option<String>,
}

/// A run after mek asked for a change of it.
#[derive(Clone, Debug, Serialize)]
pub struct ChangeView {
    #[serde(skip)]
    pub(crate) asked: &'static str,
    pub repository: String,
    pub workflow: Text,
    pub event: Text,
    pub branch: Option<Text>,
    pub run: u64,
    pub attempt: u64,
    pub state: State,
    pub url: Text,
    /// What the host doesn't show yet.
    pub note: Option<String>,
}

impl Answer {
    /// The program's exit code (docs/cli.md): not zero only when the question was whether something is
    /// green.
    pub fn exit(&self) -> u8 {
        let verdict = match self {
            Answer::Run { view, judged: true } => view.run.state.verdict(),
            Answer::Checks(checks) => checks.verdict,
            Answer::Stack(stack) => stack.verdict,
            Answer::Run { .. }
            | Answer::Runs(_)
            | Answer::Why(_)
            | Answer::Log(_)
            | Answer::Changed(_)
            | Answer::Settings(_)
            | Answer::People(_)
            | Answer::Issues(_)
            | Answer::Issue(_)
            | Answer::Repo(_)
            | Answer::Session(_) => Verdict::Green,
        };
        match verdict {
            Verdict::Green => 0,
            Verdict::Red => 1,
            Verdict::Pending | Verdict::None => 8,
        }
    }

    /// The fields named, of the answer or, for a list of runs or issues, of each of them.
    pub fn pick(&self, fields: &[String]) -> Value {
        let pick = |value: Value| match value {
            Value::Object(all) => all.into_iter().filter(|(name, _)| fields.contains(name)).collect::<Map<_, _>>().into(),
            other => other,
        };
        let value = serde_json::to_value(self).unwrap_or_default();
        let each = |list: &str| value[list].as_array().cloned().unwrap_or_default().into_iter().map(pick).collect();
        match self {
            Answer::Runs(_) => each("runs"),
            Answer::Issues(_) => each("issues"),
            _ => pick(value),
        }
    }

    /// For a person, at the time `now` in seconds since the Unix epoch.
    pub fn text(&self, now: u64) -> String {
        match self {
            Answer::Runs(view) => view.text(now),
            Answer::Run { view, .. } => view.text(now),
            Answer::Why(view) => explained(view.first_error.as_ref(), view.note.as_deref()).trim_start().to_owned(),
            Answer::Log(view) if view.log.as_str().is_empty() => String::new(),
            Answer::Log(view) => format!("{}\n", view.log.as_str()),
            Answer::Checks(view) => view.text(),
            Answer::Changed(view) => view.text(),
            Answer::Settings(view) => view.text(),
            Answer::People(view) => view.text(),
            Answer::Issues(view) => view.text(),
            Answer::Issue(view) => view.text(),
            Answer::Repo(view) => view.text(),
            Answer::Session(view) => view.text(),
            Answer::Stack(view) => view.text(),
        }
    }
}

impl RunsView {
    fn text(&self, now: u64) -> String {
        if self.runs.runs.is_empty() {
            return format!("No runs in {}{}.\n", self.repo, if self.filtered { " for that branch or commit" } else { "" });
        }
        let mut rows = vec![["STATE", "RUN", "WORKFLOW", "BRANCH", "AGE", "TITLE"].map(str::to_owned).to_vec()];
        rows.extend(self.runs.runs.iter().map(|run| {
            vec![
                run.state.word().to_owned(),
                run.id.to_string(),
                short(&run.workflow, 24),
                run.branch.as_ref().map_or_else(|| "-".to_owned(), |b| short(b, 32)),
                age(run.created_at.as_ref(), now),
                short(&run.title, 72),
            ]
        }));
        columns(&rows)
    }
}

impl RunView {
    fn text(&self, now: u64) -> String {
        let run = &self.run;
        let mut out = format!("{}: {}\n", run.state.word(), run.title.as_str());
        if let Some(detail) = &run.detail {
            out.push_str(&format!("  the host's word for it: {}\n", detail.as_str()));
        }
        let branch = run.branch.as_ref().map_or(String::new(), |b| format!(" on {}", b.as_str()));
        let commit = run.commit.as_ref().map_or("files not committed", short_commit);
        out.push_str(&format!("  {}, {}{branch} at {commit}, attempt {}, ", run.workflow.as_str(), run.event.as_str(), run.attempt));
        out.push_str(&format!("{} old\n  {}\n", age(run.created_at.as_ref(), now), run.url.as_str()));
        if !self.jobs.is_empty() {
            let mut rows = vec![["STATE", "JOB", "TIME", "NAME"].map(str::to_owned).to_vec()];
            rows.extend(self.jobs.iter().map(|job| {
                let time = job.started_at.as_ref().and_then(|at| time::unix(at.as_str())).filter(|_| job.state.word() != "skipped");
                let end = job.completed_at.as_ref().map_or(Some(now), |at| time::unix(at.as_str()));
                let time = time.zip(end).map_or("-".to_owned(), |(from, to)| time::span(to.saturating_sub(from)));
                vec![job.state.word().to_owned(), job.id.to_string(), time, job.name.as_str().to_owned()]
            }));
            out.push_str(&format!("\n{}", columns(&rows)));
        }
        if self.omitted > 0 {
            out.push_str(&format!("and {} more\n", self.omitted));
        }
        out.push_str(&explained(self.first_error.as_ref(), self.note.as_deref()));
        out
    }
}

impl ChecksView {
    fn text(&self) -> String {
        let far = if self.note.is_some() { ", as far as mek can see" } else { "" };
        let commit = short_commit(&self.commit);
        let mut out = format!("{}{far}: gh-{} {}, at {commit}\n", self.verdict.word(), self.number, self.title.as_str());
        for (what, names) in [
            ("Not finished", &self.unfinished),
            ("Waits for a person's approval", &self.blocked),
            ("Waits for a deployment's approval or timer", &self.held),
            ("Required, and not there", &self.missing),
            ("Required, but skipped", &self.skipped),
        ] {
            if !names.is_empty() {
                out.push_str(&format!("  {what}: {}\n", names.iter().map(Text::as_str).collect::<Vec<_>>().join(", ")));
            }
        }
        match self.waiting {
            Some(Waiting::Useless) => out.push_str("  Waiting alone won't make it green: somebody has to act.\n"),
            Some(Waiting::Unclear) => out.push_str("  Nothing is running, so waiting may not help.\n"),
            Some(Waiting::Helps) | None => {}
        }
        if let Some(note) = &self.note {
            out.push_str(&format!("  {note}\n"));
        }
        if self.checks.is_empty() {
            return out + "\nNo check has been posted on this commit.\n";
        }
        let mut rows = vec![["STATE", "CHECK", "BY", "RESULT"].map(str::to_owned).to_vec()];
        rows.extend(self.checks.iter().map(|check| {
            let or_dash = |text: &Option<Text>, length| text.as_ref().map_or("-".to_owned(), |t| short(t, length));
            vec![check.state.word().to_owned(), short(&check.name, 60), or_dash(&check.app, 24), or_dash(&check.title, 72)]
        }));
        out.push_str(&format!("\n{}", columns(&rows)));
        if self.omitted > 0 {
            out.push_str(&format!("and {} more\n", self.omitted));
        }
        out
    }
}

impl ChangeView {
    fn text(&self) -> String {
        let note = self.note.as_ref().map_or(String::new(), |note| format!("{note}\n"));
        let branch = self.branch.as_ref().map_or(String::new(), |b| format!(" on {}", b.as_str()));
        format!(
            "Asked for a {}. Attempt {}: {}\n  {}, {}{branch} in {}\n  {}\n{note}",
            self.asked,
            self.attempt,
            self.state.word(),
            self.workflow.as_str(),
            self.event.as_str(),
            self.repository,
            self.url.as_str()
        )
    }
}

/// The first error, or why there is none.
fn explained(error: Option<&FirstError>, note: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(error) = error {
        let step = error.step.as_ref().map_or(String::new(), |step| format!(", step {}", step.as_str()));
        out.push_str(&format!("\nFirst error, in {}{step}:\n", error.job.as_str()));
        out.extend(error.log.as_str().lines().map(|line| format!("{}\n", format!("  {line}").trim_end())));
        out.push_str(&format!("The whole log: mek run log {}\n", error.job_id));
    }
    if let Some(note) = note {
        out.push_str(&format!("\n{note}\n"));
    }
    out
}

fn age(at: Option<&Text>, now: u64) -> String {
    at.and_then(|at| time::unix(at.as_str())).map_or("-".to_owned(), |at| time::span(now.saturating_sub(at)))
}

pub(crate) fn short(text: &Text, length: usize) -> String {
    match text.as_str().char_indices().nth(length) {
        Some((end, _)) => format!("{}…", &text.as_str()[..end]),
        None => text.as_str().to_owned(),
    }
}

fn short_commit(commit: &Text) -> &str {
    commit.as_str().get(..7).unwrap_or(commit.as_str())
}

/// Rows of cells, each column as wide as its widest cell.
pub(crate) fn columns(rows: &[Vec<String>]) -> String {
    let width = |column: usize| rows.iter().filter_map(|row| row.get(column)).map(|cell| cell.chars().count()).max().unwrap_or(0);
    let widths: Vec<usize> = (0..rows.first().map_or(0, Vec::len)).map(width).collect();
    rows.iter()
        .map(|row| {
            let line: String = row.iter().zip(&widths).map(|(cell, width)| format!("{cell:<width$}  ")).collect();
            format!("{}\n", line.trim_end())
        })
        .collect()
}
