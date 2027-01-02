//! A pipeline's platform-neutral jobs, named on a developer's machine for `mek check` (#430, docs/design.md "Answers
//! from the owner's machine"): which of them the pipeline calls for a merge, what each runs, and its inputs, made by
//! the code that names them for a pull request's run.
//!
//! The program runs as it does on work that isn't pushed (`crate::unpushed`): `plan` answers, and every other function
//! is skipped. So a pipeline that goes on only when a job passed may call for more at the push.

use super::{
    FILE, Kind, MAX_MANIFESTS, MAX_SOURCE, MAX_TEXT, ProgramOptions, Request, Runtime, Sha, TreeEntry, arguments, commands, digest,
    function, limits, neutral_facts, options_for, options_of, package_name, place, plan_config, plan_reach, platforms_value, reach_value,
    shell_inputs, shell_kept, take_report, together, together_function, validate_call, when_false_args, without_advisory, workspace,
    workspace_manifests,
};
use crate::mirrored::Mirror;
use crate::repo_toml;
use mek_core::packages::Package;
use mek_runs::JobId;
use psychoscript::HostValue;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::sync::mpsc;

/// What a pipeline calls for on a merge.
#[derive(Debug, Default)]
pub struct Planned {
    /// The neutral jobs, in the order the program calls them, each once.
    pub jobs: Vec<Neutral>,
    /// The neutral functions it calls with `when: false`, sorted.
    pub not_needed: BTreeSet<String>,
    /// The other functions it calls, which mek runs itself.
    pub elsewhere: BTreeSet<String>,
    /// How the program failed, or a call of it mek refuses. What was called before still stands.
    pub broken: Option<String>,
}

/// A neutral job.
#[derive(Clone, Debug)]
pub struct Neutral {
    pub function: String,
    /// The function with its options, for a person.
    pub name: String,
    /// The directory it runs in, from the repository's root; empty for the root.
    pub workspace: String,
    /// What it runs. A program called `mek` is mek itself.
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// The programs its answer depends on, at the versions mek's machines have.
    pub needs: Vec<Need>,
    /// Why this can't be run as mek runs it.
    pub refused: Option<String>,
    /// The digest of its inputs (`mek_runs::Inputs`), the subject of its receipt.
    pub inputs: [u8; 32],
}

/// A program a job needs, at one version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Need {
    /// One of `ci/tools.txt`'s.
    Tool { name: &'static str, version: &'static str },
    /// A Rust toolchain with rustfmt.
    Rust(String),
}

/// The tools `ci/tools.txt` pins, which mek's machines are made from.
fn pinned(name: &'static str) -> Result<Need, String> {
    let lines = include_str!("../../machine/tools.txt").lines();
    let found = lines.filter(|line| !line.starts_with('#')).find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some(name)).then(|| words.next()).flatten()
    });
    found.map(|version| Need::Tool { name, version }).ok_or_else(|| format!("mek pins no version of {name}"))
}

/// Names what this mek's tools come from: two meks with the same one give a job the same inputs.
#[must_use]
pub fn tools() -> String {
    format!("{}/{}/{}", super::MEK_VERSION, super::SOURCE_RULES, super::machine_tools())
}

/// What the pipeline of the commit `merge` calls for, `merge` being the change's merge into `base`. Both are in the
/// repository `name` of `store`, whose `packages` setting is `packages`. `None`: it has no pipeline.
///
/// # Errors
/// git couldn't read the files, or the pipeline isn't text that mek runs.
pub async fn plan(
    store: mek_git::Store,
    name: mek_git::Name,
    base: &str,
    merge: &str,
    packages: Option<&[&'static Package]>,
) -> Result<Option<Planned>, String> {
    let sha = |id: &str| mek_runs::Commit::new(id).map(|id| Sha::of(&id)).ok_or_else(|| format!("{id:.80} isn't a commit's id"));
    let files = Files { mirror: Mirror::new(Arc::new(store), name), base: sha(base)?, merge: sha(merge)? };
    let Some(source) = files.text(FILE, MAX_SOURCE).await? else { return Ok(None) };
    let entries = files.mirror.tree(&files.merge).await.map_err(|e| e.to_string())?;
    let mut calls = Calls { files: &files, facts: neutral_facts(packages), entries, values: Vec::new(), planned: Planned::default() };
    calls.run(&source).await;
    Ok(Some(calls.planned))
}

/// The files of the change's merge.
struct Files {
    mirror: Mirror,
    base: Sha,
    merge: Sha,
}

impl Files {
    /// The text of the file at `path`; `None` when there is none.
    async fn text(&self, path: &str, max: usize) -> Result<Option<String>, String> {
        use crate::api::File;
        match self.mirror.file(&self.merge, path, max).await.map_err(|e| e.to_string())? {
            File::Missing => Ok(None),
            File::TooLarge => Err(format!("{path} is over {} KiB", max >> 10)),
            File::Bytes(bytes) => String::from_utf8(bytes.into()).map(Some).map_err(|_| format!("{path} isn't UTF-8 text")),
        }
    }
}

/// The program's calls so far. A job's id is its place in `values`, which has what the program gets for it.
struct Calls<'a> {
    files: &'a Files,
    /// What the answers depend on beside the files.
    facts: Vec<(String, String)>,
    entries: Vec<TreeEntry>,
    values: Vec<Value>,
    planned: Planned,
}

impl Calls<'_> {
    async fn run(&mut self, source: &str) {
        let (requests, mut calls) = mpsc::unbounded_channel();
        let runtime = Runtime::make().limits(limits()).globals(move |_| {
            let names = super::FUNCTIONS.iter().chain(commands::MACHINE).map(|(name, _)| *name);
            let own = [(together::NAME, HostValue::from(together_function(&requests)))];
            names.map(|name| (name, HostValue::from(function(name, &requests)))).chain(own).collect::<Vec<_>>()
        });
        // As work that isn't pushed has it (`worker/unpushed.rs`).
        let change = json!({ "number": null, "labels": [], "unpushed": true });
        let options = ProgramOptions::new().run_id("check".to_owned()).bindings([("change", change)]);
        let program = runtime.program(source, &options);
        let mut running = std::pin::pin!(program.run_async());
        let outcome = loop {
            tokio::select! {
                biased;
                Some(call) = calls.recv() => self.answer(call).await,
                outcome = &mut running => break outcome,
            }
        };
        let error = match &outcome {
            Ok(outcome) => outcome.result.as_ref().err().map(|e| format!("{}: {}", e.kind.name(), e.message_lossy())),
            Err(interrupted) => Some(format!("interrupted: {interrupted:?}")),
        };
        // A refused call is why the program failed, when it did.
        if self.planned.broken.is_none() {
            self.planned.broken = error;
        }
    }

    async fn answer(&mut self, call: Request) {
        match call {
            Request::Start { function, arguments, reply } => {
                let started = self.start(function, arguments).await;
                let _ = reply.send(self.noted(started));
            }
            Request::Together { arguments, reply } => {
                let started = self.together(arguments.as_ref()).await;
                let _ = reply.send(self.noted(started));
            }
            Request::Wait { job, reply } => {
                let value = job.and_then(|id| usize::try_from(id).ok()).and_then(|at| self.values.get(at)).cloned();
                let _ = reply.send(value.ok_or_else(|| "no such job".to_owned()));
            }
        }
    }

    fn noted<T>(&mut self, started: Result<T, String>) -> Result<T, String> {
        started.inspect_err(|why| {
            self.planned.broken.get_or_insert_with(|| why.clone());
        })
    }

    async fn together(&mut self, given: Option<&Value>) -> Result<Vec<JobId>, String> {
        let mut ids = Vec::new();
        for (function, args) in together::checks(given)? {
            ids.push(self.start(function, Some(args)).await?);
        }
        Ok(ids)
    }

    async fn start(&mut self, function: &str, given: Option<Value>) -> Result<JobId, String> {
        let args = arguments(function, &options_for(function), given)?;
        validate_call(function, &args)?;
        let (args, _) = take_report(args);
        let value = if function == "plan" {
            self.plan_value(&args).await?
        } else {
            if !commands::is_neutral(function) {
                self.planned.elsewhere.insert(function.to_owned());
            } else if when_false_args(&args) {
                self.planned.not_needed.insert(function.to_owned());
            } else {
                let job = self.neutral(function, &without_advisory(&args)).await?;
                if self.planned.jobs.iter().all(|other| other.inputs != job.inputs) {
                    self.planned.jobs.push(job);
                }
            }
            json!({"skipped": true, "conclusion": "neutral", "title": "Skipped"})
        };
        self.values.push(value);
        Ok(JobId::try_from(self.values.len().saturating_sub(1)).unwrap_or(JobId::MAX))
    }

    /// What `plan` gives the program: which checks the change needs. With `reach`, every crate: what it reaches isn't
    /// worked out here, and a job too many is one the push may not ask for.
    async fn plan_value(&self, args: &Value) -> Result<Value, String> {
        let config = plan_config(args)?;
        let changed = self.files.mirror.changed(&self.files.base, &self.files.merge).await.map_err(|e| e.to_string())?;
        let (mut value, mut why) = (Map::new(), Map::new());
        for (name, check) in &config.plan(&changed).checks {
            value.insert(name.clone(), json!(check.run));
            why.insert(name.clone(), json!(check.why));
        }
        value.insert("why".to_owned(), Value::Object(why));
        if plan_reach(args) {
            let mut all = Vec::new();
            for manifest in workspace_manifests(&self.entries).into_iter().take(MAX_MANIFESTS) {
                let text = self.files.text(&manifest.path, MAX_TEXT).await?.unwrap_or_default();
                repo_toml::check(&text).map_err(|why| format!("{} can't be read: {why}", manifest.path))?;
                all.extend(package_name(&text));
            }
            all.sort();
            all.dedup();
            let why = "mek check doesn't work out what a change reaches".to_owned();
            let (mut reach, _) = reach_value(&one_unit::reach::Reach::Everything(why.clone()), &all);
            reach["platforms"] = platforms_value(&one_unit::platforms::Platforms::Everything(why), &BTreeMap::new(), &all).0;
            value.insert("reach".to_owned(), reach);
        }
        Ok(Value::Object(value))
    }

    async fn neutral(&self, function: &str, args: &Value) -> Result<Neutral, String> {
        let command = commands::command(function, options_of(args))?;
        let workspace = workspace(args)?;
        let on_mek = place(args)?.is_none();
        let entries = if function == "shellLint" && on_mek && !self.shell_widens().await? {
            shell_kept(self.entries.clone())
        } else {
            self.entries.clone()
        };
        let files: Vec<(String, Kind, String)> = entries.iter().map(|e| (e.path.clone(), e.kind, e.sha.clone())).collect();
        let inputs = digest(function, args, &self.facts, &files).digest();
        let (needs, refused) = match self.needs(function, args, &workspace).await {
            Ok(needs) => (needs, self.folded()),
            Err(why) => (Vec::new(), Some(why)),
        };
        let options = options_of(args).map_or_default(|fields| format!(" {}", Value::Object(fields.clone())));
        let name = format!("{function}{options}");
        Ok(Neutral { function: function.to_owned(), name, workspace, argv: command.argv, env: command.env, needs, refused, inputs })
    }

    /// Whether `shellLint` reads every file, as `Context::shell_inputs` decides it.
    async fn shell_widens(&self) -> Result<bool, String> {
        if self.entries.iter().any(|entry| entry.kind == Kind::Link && shell_inputs::link_widens(&entry.path)) {
            return Ok(true);
        }
        for config in shell_inputs::YAMLLINT_CONFIGS {
            if self.has(config) {
                match self.files.mirror.file(&self.files.merge, config, shell_inputs::MAX_CONFIG).await.map_err(|e| e.to_string())? {
                    crate::api::File::Bytes(text) if !shell_inputs::config_widens(&text) => {}
                    _ => return Ok(true),
                }
            }
        }
        Ok(false)
    }

    fn has(&self, path: &str) -> bool {
        self.entries.iter().any(|entry| entry.path == path)
    }

    /// Two paths that a Mac's disk takes for one: the files there wouldn't be the merge's.
    fn folded(&self) -> Option<String> {
        let mut seen = BTreeSet::new();
        let twice = self.entries.iter().find(|entry| !seen.insert(entry.path.to_lowercase()))?;
        Some(format!("{} has the name of another file but for its capitals", twice.path))
    }

    /// The programs behind a neutral job's answer, or why they can't be told.
    async fn needs(&self, function: &str, args: &Value, workspace: &str) -> Result<Vec<Need>, String> {
        let named: Vec<&str> = options_of(args)
            .and_then(|fields| fields.get("tools"))
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |tools| tools.iter().filter_map(Value::as_str).collect());
        let all: &[&'static str] = match function {
            "format" => return Ok(vec![Need::Rust(self.rust(workspace).await?)]),
            "goFormat" => &["go"],
            "textLint" => &["typos", "lychee"],
            "shellLint" => &["shellcheck", "shfmt", "actionlint", "zizmor", "yamllint"],
            other => return Err(format!("mek check doesn't know {other}'s tools")),
        };
        let workflows = self.entries.iter().any(|entry| entry.path.starts_with(".github/workflows/"));
        let yaml = shell_inputs::YAMLLINT_CONFIGS.iter().any(|config| self.has(config));
        // As `mek tool` picks them.
        let wanted = |tool: &str| match tool {
            _ if !named.is_empty() => named.contains(&tool),
            "actionlint" | "zizmor" => workflows,
            "yamllint" => yaml,
            _ => true,
        };
        let mut tools: Vec<&'static str> = all.iter().copied().filter(|tool| wanted(tool)).collect();
        // actionlint runs shellcheck on the steps' scripts, where there is one, and shfmt finds shellcheck's files.
        for (tool, beside) in [("actionlint", "shellcheck"), ("shellcheck", "shfmt")] {
            if tools.contains(&tool) && !tools.contains(&beside) {
                tools.push(beside);
            }
        }
        tools.into_iter().map(pinned).collect()
    }

    /// The Rust version the files pin for `workspace`, as rustup looks for it: in the directory, then each above it, a
    /// `rust-toolchain` before a `rust-toolchain.toml`.
    async fn rust(&self, workspace: &str) -> Result<String, String> {
        let mut dir = workspace;
        loop {
            for file in ["rust-toolchain", "rust-toolchain.toml"] {
                let path = super::join(dir, file);
                if let Some(text) = self.files.text(&path, MAX_TEXT).await? {
                    return pinned_rust(&text).ok_or_else(|| {
                        format!("{path} names no exact Rust version, such as 1.101.0: another rustfmt could answer otherwise")
                    });
                }
            }
            if dir.is_empty() {
                return Err("no rust-toolchain.toml says which Rust's rustfmt answers".to_owned());
            }
            dir = dir.rsplit_once('/').map_or("", |(above, _)| above);
        }
    }
}

/// The exact version a toolchain file names. `None` for a channel that moves, and for a toolchain by its `path`, whose
/// programs can be the repository's own.
fn pinned_rust(text: &str) -> Option<String> {
    let channel = match repo_toml::parse::<toml::Table>(text) {
        Ok(table) => {
            let toolchain = table.get("toolchain")?;
            if toolchain.get("path").is_some() {
                return None;
            }
            toolchain.get("channel")?.as_str()?.to_owned()
        }
        Err(repo_toml::Unread::Limit) => return None,
        // The old form: the channel alone.
        Err(repo_toml::Unread::Toml) => text.trim().to_owned(),
    };
    let parts: Vec<&str> = channel.split('.').collect();
    let exact = parts.len() == 3 && parts.iter().all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    exact.then_some(channel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_exact_rust_version_is_pinned() {
        let toml = |line: &str| format!("[toolchain]\n{line}\n");
        assert_eq!(pinned_rust(&toml("channel = \"1.101.0\"")).as_deref(), Some("1.101.0"));
        assert_eq!(pinned_rust("1.99.1\n").as_deref(), Some("1.99.1"));
        for moving in ["channel = \"stable\"", "channel = \"1.101\"", "channel = \"nightly-2026-12-01\"", "path = \"tools/rust\""] {
            assert_eq!(pinned_rust(&toml(moving)), None, "{moving}");
        }
        assert_eq!(pinned_rust(&toml("channel = \"1.101.0\"\npath = \"tools/rust\"")), None);
        assert_eq!(pinned_rust("stable\n"), None);
        assert_eq!(pinned_rust(""), None);
        let over = format!("x = {}{}", "[".repeat(repo_toml::MAX_LEVELS), "]".repeat(repo_toml::MAX_LEVELS));
        assert_eq!(pinned_rust(&format!("{over}\n{}", toml("channel = \"1.101.0\""))), None, "over a limit");
    }

    /// Each tool of a neutral function is one that `ci/tools.txt` pins.
    #[test]
    fn every_neutral_tool_has_a_version() {
        for tool in ["actionlint", "go", "lychee", "shellcheck", "shfmt", "typos", "yamllint", "zizmor"] {
            let Ok(Need::Tool { version, .. }) = pinned(tool) else { panic!("{tool}") };
            assert!(version.starts_with(|c: char| c.is_ascii_digit()), "{tool} {version}");
        }
        assert!(pinned("bash").is_err());
    }
}
