//! `actions({ workflow, inputs })`: a job of the repository's own GitHub Actions, for what mek's machines can't run
//! yet (a Windows runner, `/dev/kvm`). mek starts `workflow` from the default branch's copy of it with `inputs`
//! and `ref`, the merge's commit, waits for the run and answers with its conclusion, so the run is one more job
//! of mek's verdict.
//!
//! It runs on GitHub's runners, under the repository's own Actions settings and minutes. The workflow must take a
//! `ref` input and check it out. mek starts it only for a pull request from the repository itself, never a fork's
//! (as it gives a fork no machine): the copy that runs is the default branch's, but it checks out the pull
//! request's code with the default branch's secrets.

use crate::api::{Error, Github, Sha};
use crate::settings::Repository;
use mek_runs::{Answer, Outcome};
use serde_json::{Map, Value, json};
use std::time::Duration;

/// What starting and reading a run needs: Actions write (which reads too) and Contents read, as the bisect's.
pub(crate) const PERMISSIONS: &[(&str, &str)] = crate::bisect::PERMISSIONS;

/// How often a run is read while it goes: one call per job each time, and a Windows run takes minutes.
pub(crate) const POLL: Duration = Duration::from_secs(15);

/// The longest mek waits for a run before it answers "no answer".
pub(crate) const LIMIT: Duration = Duration::from_mins(90);

/// The most inputs a call passes, as GitHub's own limit on a dispatch.
const MAX_INPUTS: usize = 10;

/// What a run of the pipeline lends to `actions()`: the App, to ask for a token that may start a workflow, and a
/// nap between reads that tests make instant.
pub(crate) struct Workflows<'a> {
    pub(crate) github: &'a Github,
    pub(crate) installation: u64,
    pub(crate) repository: &'a Repository,
    /// Whether the pull request comes from the repository itself: a fork's starts nothing.
    pub(crate) own: bool,
    pub(crate) nap: &'a (dyn Fn(Duration) -> futures_util::future::BoxFuture<'a, ()> + Send + Sync),
}

/// A call's workflow and inputs, checked: a workflow file's name, and inputs that are short strings by plain names.
/// `ref` is mek's to give.
pub(crate) fn options(fields: Option<&Map<String, Value>>) -> Result<(String, Map<String, Value>), String> {
    let empty = Map::new();
    let fields = fields.unwrap_or(&empty);
    let workflow = match fields.get("workflow").and_then(Value::as_str) {
        Some(w)
            if w.len() <= 100
                && std::path::Path::new(w).extension().is_some_and(|e| e == "yml" || e == "yaml")
                && w.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) =>
        {
            w.to_owned()
        }
        _ => return Err("actions: `workflow` is a file name in .github/workflows, such as \"ci.yml\"".to_owned()),
    };
    let inputs = match fields.get("inputs") {
        None => Map::new(),
        Some(Value::Object(inputs)) if inputs.len() < MAX_INPUTS => inputs.clone(),
        Some(_) => return Err(format!("actions: `inputs` is an object of at most {} strings", MAX_INPUTS - 1)),
    };
    for (name, value) in &inputs {
        let plain = !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        if !plain || name == "ref" {
            return Err(format!("actions: `inputs` can't set {name:.64}: a plain name, and not `ref`, which mek sets to the merge"));
        }
        match value.as_str() {
            Some(v) if v.len() <= 200 && !v.contains(char::is_control) => {}
            _ => return Err(format!("actions: `inputs.{name}` is a string of at most 200 characters")),
        }
    }
    Ok((workflow, inputs))
}

/// Starts the call's run at `merge` and waits for it: its answer.
/// Where a job keeps the run it started, so that a later start of mek (a deploy) waits on that run instead of
/// starting another: the run's store, the job and its attempt.
pub(crate) struct Kept<'a> {
    pub(crate) store: &'a dyn mek_runs::Store,
    pub(crate) held: mek_runs::Held,
    pub(crate) job: mek_runs::JobId,
    pub(crate) attempt: i16,
}

/// The note a job keeps for the run it started: the run's id and page.
fn note(run: u64, url: Option<&str>) -> String {
    json!({"run": run, "url": url}).to_string()
}

fn unnote(note: &str) -> Option<(u64, Option<String>)> {
    let value: Value = serde_json::from_str(note).ok()?;
    let run = value.get("run")?.as_u64()?;
    Some((run, value.get("url").and_then(Value::as_str).map(str::to_owned)))
}

pub(crate) async fn run(
    workflows: &Workflows<'_>,
    fields: Option<&Map<String, Value>>,
    merge: &Sha,
    kept: &Kept<'_>,
) -> Result<Answer, Error> {
    let (workflow, mut inputs) = match options(fields) {
        Ok(checked) => checked,
        Err(refused) => return Err(Error::Runs(mek_runs::Error::Refused(refused))),
    };
    if !workflows.own {
        let value = json!({"conclusion": "neutral", "title": "Not for a fork"});
        return Answer::new(Outcome::NoAnswer, value, "mek starts a repository's workflows only for its own pull requests, not a fork's.")
            .map_err(Error::Runs);
    }
    inputs.insert("ref".to_owned(), Value::String(merge.as_str().to_owned()));
    let api = workflows.github.installation_with(workflows.installation, workflows.repository, PERMISSIONS).await?;
    let branch = api.repository().await?.default_branch;
    // A run this attempt started before a restart of mek: wait on it.
    let earlier = kept.store.started(kept.job, kept.attempt).await.map_err(Error::Runs)?.as_deref().and_then(unnote);
    let (run, url) = match earlier {
        Some(started) => {
            tracing::info!(run = started.0, %workflow, "waiting on the run this job started before mek restarted");
            started
        }
        None => match api.dispatch_run(&workflow, &branch, Value::Object(inputs)).await {
            // Another mek may have noted its own run first: that one stands.
            Ok((run, url)) => {
                let noted = note(run, url.as_deref());
                let stays = kept.store.note_started(kept.held, kept.job, kept.attempt, &noted).await.map_err(Error::Runs)?;
                unnote(&stays).unwrap_or((run, url))
            }
            Err(error) => {
                let value = json!({"conclusion": "neutral", "title": "Not started"});
                let text = format!("mek couldn't start `{workflow}` (it needs the App's Actions write permission): {error}");
                return Answer::new(Outcome::NoAnswer, value, &text).map_err(Error::Runs);
            }
        },
    };
    let page = url.clone().unwrap_or_else(|| format!("https://github.com/{}/actions/runs/{run}", workflows.repository));
    let mut waited = Duration::ZERO;
    let conclusion = loop {
        (workflows.nap)(POLL).await;
        waited = waited.saturating_add(POLL);
        // A fresh look each time: the token is cached, and one that expired is asked for again.
        let api = workflows.github.installation_with(workflows.installation, workflows.repository, PERMISSIONS).await?;
        match api.run_state(run).await {
            Ok((status, conclusion)) if status == "completed" => break conclusion.unwrap_or_default(),
            Ok(_) => {}
            Err(error) => tracing::warn!(run, %error, "couldn't read a started run; reading it again"),
        }
        if waited >= LIMIT {
            let value = json!({"conclusion": "neutral", "title": "Still running", "run": run, "url": page});
            let text = format!("`{workflow}` hadn't ended after {} minutes: {page}", LIMIT.as_secs() / 60);
            return Answer::new(Outcome::NoAnswer, value, &text).map_err(Error::Runs);
        }
    };
    answer(&workflow, run, &page, &conclusion).map_err(Error::Runs)
}

/// The answer for a run that ended with `conclusion`.
fn answer(workflow: &str, run: u64, page: &str, conclusion: &str) -> Result<Answer, mek_runs::Error> {
    let passed = conclusion == "success";
    let (outcome, check) = if passed { (Outcome::Passed, "success") } else { (Outcome::Failed, "failure") };
    let title = if passed { "Passed".to_owned() } else { format!("The run's conclusion: {conclusion:.40}") };
    let value = json!({"ok": passed, "conclusion": check, "title": title, "run": run, "url": page});
    Answer::new(outcome, value, &format!("`{workflow}` ran on GitHub's runners: {page}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked(fields: Value) -> Result<(String, Map<String, Value>), String> {
        options(fields.as_object())
    }

    #[test]
    fn a_call_names_a_workflow_file_and_plain_string_inputs() {
        let (workflow, inputs) =
            checked(json!({"workflow": "ci-dispatch.yml", "inputs": {"workflow": "ci", "jobs": "windows,kvm"}})).expect("ok");
        assert_eq!(workflow, "ci-dispatch.yml");
        assert_eq!(inputs.len(), 2);
        for refused in [
            json!({}),
            json!({"workflow": "../x.yml"}),
            json!({"workflow": "ci"}),
            json!({"workflow": "a b.yml"}),
            json!({"workflow": "ci.yml", "inputs": {"ref": "main"}}),
            json!({"workflow": "ci.yml", "inputs": {"jobs": 1}}),
            json!({"workflow": "ci.yml", "inputs": {"a b": "x"}}),
            json!({"workflow": "ci.yml", "inputs": {"jobs": "a\nb"}}),
            json!({"workflow": "ci.yml", "inputs": [1]}),
        ] {
            assert!(checked(refused.clone()).is_err(), "{refused}");
        }
    }

    #[test]
    fn only_success_passes() {
        let page = "https://github.com/o/r/actions/runs/7";
        let passed = answer("ci.yml", 7, page, "success").expect("answer");
        assert_eq!(passed.outcome, Outcome::Passed);
        assert_eq!(passed.value["url"], page);
        for other in ["failure", "cancelled", "timed_out", "skipped", ""] {
            assert_eq!(answer("ci.yml", 7, page, other).expect("answer").outcome, Outcome::Failed, "{other}");
        }
    }
}
