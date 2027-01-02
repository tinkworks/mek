//! `pgmigLint()` (#570): whether a change's new SQL migrations load and keep to pgmig's lint rules, on a machine and never
//! here: pgmig runs the change's SQL in an embedded Postgres model, whose `COPY` reads and writes the process's files and
//! which has no limit of its own.
//!
//! A machine has the merge's files and nothing of the base. So mek names what differs ([`Base`]) from the two trees' blob
//! ids, and sends the base's `pgmig.toml`: a change can't turn off a rule for itself. `mek tool pgmig-lint` does the rest,
//! its exit code alone decides, and its last log line ([`Said`]) makes the check's title.

use std::collections::{BTreeMap, BTreeSet};

use mek_machines::dispatch::Done;
use mek_machines::job::{Ending, Spec};
use mek_runs::{Answer, Inputs, Kind, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{Error, File};
use crate::commands;
use crate::pipeline::{Context, MEK_VERSION, SOURCE_RULES, digest, machine_tools, options_of, place};
use crate::scrub::scrub;
use crate::summary::small;
use crate::trees::{Listing, TreeEntry};

pub(crate) const NAME: &str = "pgmigLint";

/// pgmig's own configuration, at the repository's root.
pub const CONFIG: &str = "pgmig.toml";

/// The most of it that mek reads.
const MAX_CONFIG: usize = 32 << 10;

/// The most of [`Base`] as JSON: Linux takes at most 128 KiB in one argument.
const MAX_BASE: usize = 96 << 10;

/// The version of what decides an answer here and in `commands`, a part of its inputs as mek's own version stays 0.1.0: raise
/// it with any change to [`Base`], [`is_migration`], a limit or what fails.
const RULES: &str = "1";

/// How the last line of the machine's log starts; [`Said`] as JSON follows.
const MARK: &str = "mek pgmig-lint: ";

/// The longest title and warning that a check shows.
const MAX_SAID: usize = 300;

/// What the base has that the merge's files don't say. The names are of files directly in the directory.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Base {
    /// The base's `pgmig.toml`; `None` when it has none.
    pub config: Option<String>,
    /// Git's id of each of the merge's migrations, by name: the machine lints these and no others.
    pub files: BTreeMap<String, String>,
    /// The migrations only the merge has, those whose contents differ, and those only the base has.
    pub new: Vec<String>,
    pub edited: Vec<String>,
    pub gone: Vec<String>,
    /// The merge's `.sql` files that pgmig passes over, by their path below the directory.
    pub ignored: Vec<String>,
}

impl Base {
    fn between(base: &[(&str, TreeEntry<'_>)], merge: &[(&str, TreeEntry<'_>)], ignored: Vec<String>, config: Option<String>) -> Base {
        let at = |entries: &[(&str, TreeEntry<'_>)]| -> BTreeMap<String, String> {
            entries.iter().map(|(name, entry)| ((*name).to_owned(), entry.sha.to_owned())).collect()
        };
        let (old, now) = (at(base), at(merge));
        Base {
            config,
            new: now.keys().filter(|name| !old.contains_key(*name)).cloned().collect(),
            edited: now.iter().filter(|(name, id)| old.get(*name).is_some_and(|was| was != *id)).map(|(name, _)| name.clone()).collect(),
            gone: old.keys().filter(|name| !now.contains_key(*name)).cloned().collect(),
            files: now,
            ignored,
        }
    }
}

/// Whether pgmig reads a file of this name as a migration: it passes over the `.down.sql` beside an `.up.sql`, a name that
/// starts with a dot, and `.SQL`.
#[must_use]
pub fn is_migration(name: &str) -> bool {
    // pgmig compares both endings by case.
    name.strip_suffix(".sql").is_some() && name.strip_suffix(".down.sql").is_none() && !name.starts_with('.')
}

/// Git's id of a file with these bytes.
#[must_use]
pub fn git_id(bytes: &[u8]) -> String {
    let mut context = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    context.update(format!("blob {}\0", bytes.len()).as_bytes());
    context.update(bytes);
    context.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The migrations directly in `dir`, by name.
fn migrations<'a>(entries: &'a Listing, dir: &str) -> Vec<(&'a str, TreeEntry<'a>)> {
    under(entries, dir).filter(|(path, _)| !path.contains('/') && is_migration(path)).collect()
}

/// The `.sql` files, in any case, in and below `dir` that pgmig passes over: every one in a subdirectory, and of those
/// directly in it the ones that are no migration, but not a `.down.sql` beside its `.up.sql`, or beside the `.sql` that
/// `pgmig migrate import` makes of that.
fn passed_over<'a>(entries: &'a Listing, dir: &str) -> Vec<(&'a str, TreeEntry<'a>)> {
    let read: BTreeSet<&str> = migrations(entries, dir).into_iter().map(|(name, _)| name).collect();
    let has_migration = |down: &str| {
        let stem = down.strip_suffix(".down.sql");
        stem.is_some_and(|stem| ["sql", "up.sql"].iter().any(|end| read.contains(format!("{stem}.{end}").as_str())))
    };
    let sql = |path: &str| path.to_ascii_lowercase().ends_with(".sql");
    under(entries, dir).filter(|(path, _)| sql(path) && !read.contains(path) && !has_migration(path)).collect()
}

/// The entries in and below `dir`, by their path below it.
fn under<'a>(entries: &'a Listing, dir: &str) -> impl Iterator<Item = (&'a str, TreeEntry<'a>)> {
    entries.iter().filter_map(move |entry| Some((entry.path.strip_prefix(dir)?.strip_prefix('/')?, entry)))
}

/// What `mek tool pgmig-lint` got to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
    pub title: String,
    /// What a check that passed still warns of.
    #[serde(default)]
    pub warning: Option<String>,
    /// How many of the new and edited migrations have a `-- pgmig:nolint`: a title with a warning says it too.
    #[serde(default)]
    pub nolint: usize,
}

impl Said {
    /// The last line of the machine's log.
    #[must_use]
    pub fn line(&self) -> String {
        format!("{MARK}{}", json!(self))
    }

    /// What a job's log ends with. `mek job` may add lines of its own after the command's.
    fn read(log: &[u8]) -> Option<Said> {
        let end = log.get(log.len().saturating_sub(16 << 10)..).unwrap_or(log);
        let end = String::from_utf8_lossy(end);
        let said: Said = serde_json::from_str(end.lines().rev().find_map(|line| line.strip_prefix(MARK))?).ok()?;
        let shown = |text: &str| scrub(&plain(text)).ok().map(|text| small(text.trim(), MAX_SAID)).filter(|text| !text.is_empty());
        Some(Said { title: shown(&said.title)?, warning: said.warning.as_deref().and_then(shown), nolint: said.nolint })
    }
}

/// `text` of a stranger's, such as a file's name, for a check's title: no control character, and nothing that Markdown,
/// HTML or a mention is made of.
#[must_use]
pub fn plain(text: &str) -> String {
    let kept = |c: char| c.is_ascii_alphanumeric() || " .,:;/_-()'".contains(c);
    text.chars().map(|c| if kept(c) { c } else { '?' }).collect()
}

/// What the machine said, before [`Done`] is turned into an answer. A log that lost its end has no last line of the tool's:
/// what is last there may be the SQL's own.
pub(crate) fn said(done: &Result<Done, String>) -> (Option<Ending>, Option<Said>) {
    let whole = |done: &Done| if done.dropped == 0 { Said::read(&done.log) } else { None };
    done.as_ref().map_or((None, None), |done| (done.report.as_ref().map(|r| r.ending), whole(done)))
}

/// The title of a pass that doesn't say what it warns of.
const UNSAID: &str = "Couldn't check: the end of the machine's log is missing";

/// `answer`, the machine's, with what the tool `said` in its title and value. A pass without that fails: the change may have
/// written so much that its warnings, or how many `-- pgmig:nolint` it has, were cut off.
pub(crate) fn told(mut answer: Answer, (ending, said): (Option<Ending>, Option<Said>)) -> Answer {
    // Out of time, or no answer: the machine's own words say so.
    if !matches!(ending, Some(Ending::Passed | Ending::Failed)) || !matches!(answer.outcome, Outcome::Passed | Outcome::Failed) {
        return answer;
    }
    let Some(said) = said else {
        if answer.outcome == Outcome::Passed {
            answer.outcome = Outcome::Failed;
            answer.value["conclusion"] = "failure".into();
            answer.value["title"] = UNSAID.into();
        }
        return answer;
    };
    answer.value["title"] = said.title.into();
    if let Some(warning) = said.warning.filter(|_| answer.outcome == Outcome::Passed) {
        // Before the warning's words: a long title is cut at its end.
        let nolint = match said.nolint {
            0 => String::new(),
            n => format!(", {n} with pgmig:nolint"),
        };
        answer.value["title"] = format!("Passed with warnings{nolint}: {warning}").into();
        answer.value["warning"] = warning.into();
    }
    answer
}

fn is_file(kind: Kind) -> bool {
    matches!(kind, Kind::File | Kind::Executable)
}

/// The call's `dir`, which `commands` has checked.
fn dir_of(arguments: &Value) -> &str {
    options_of(arguments).and_then(|options| options.get("dir")?.as_str()).unwrap_or_default()
}

impl Context<'_> {
    /// The spec of a `pgmigLint()`: its command with what differs from the base. The inner error is a refusal, which the
    /// verdict shows: a directory without migrations is no pass, and a base mek can't pass on is none either.
    pub(crate) async fn pgmig_spec(&self, arguments: &Value) -> Result<Result<Spec, String>, Error> {
        if place(arguments).is_ok_and(|on| on.is_some()) {
            return Ok(Err(format!("{NAME}: runs on mek's own machines only, as it runs the change's SQL")));
        }
        let mut command = match commands::command(NAME, options_of(arguments)) {
            Ok(command) => command,
            Err(refused) => return Ok(Err(refused)),
        };
        let dir = dir_of(arguments);
        let (old, now) = (self.tree_entries(self.base).await?, self.tree_entries(self.merge).await?);
        let merge = migrations(&now, dir);
        if merge.is_empty() {
            return Ok(Err(format!("{NAME}: `{dir}` has no `.sql` migration, or isn't there")));
        }
        let odd = |(name, entry): &&(&str, TreeEntry<'_>)| {
            !is_file(entry.kind) || name.contains(|c: char| c == char::REPLACEMENT_CHARACTER || c.is_control())
        };
        if let Some((name, _)) = merge.iter().find(odd) {
            return Ok(Err(format!("{NAME}: `{}` in `{dir}` is no regular file with a UTF-8 name", plain(name))));
        }
        if old.iter().any(|entry| entry.path == CONFIG && !is_file(entry.kind)) {
            return Ok(Err(format!("{NAME}: the base's {CONFIG} is no regular file")));
        }
        let config = match self.file("reading the base's pgmig.toml", self.base, CONFIG, MAX_CONFIG).await? {
            File::Missing => None,
            File::TooLarge => return Ok(Err(format!("{NAME}: the base's {CONFIG} is over {} KiB", MAX_CONFIG >> 10))),
            File::Bytes(bytes) => match String::from_utf8(bytes.into()) {
                Ok(text) => Some(text),
                Err(_) => return Ok(Err(format!("{NAME}: the base's {CONFIG} isn't UTF-8"))),
            },
        };
        let ignored = passed_over(&now, dir).into_iter().map(|(name, _)| name.to_owned()).collect();
        let base = json!(Base::between(&migrations(&old, dir), &merge, ignored, config)).to_string();
        if base.len() > MAX_BASE {
            return Ok(Err(format!("{NAME}: too many migrations to name them in {} KiB", MAX_BASE >> 10)));
        }
        command.argv.extend(["--base".to_owned(), base]);
        Ok(Ok(self.spec(NAME, arguments, command)))
    }

    /// What a `pgmigLint()`'s answer depends on: the migrations at the base and at the merge, the base's configuration, and
    /// the tools. Not the base's commit: a merge of something else changes nothing here.
    pub(crate) async fn pgmig_inputs(&self, arguments: &Value) -> Result<Option<Inputs>, Error> {
        let dir = dir_of(arguments);
        let mut facts = vec![
            ("mek".to_owned(), MEK_VERSION.to_owned()),
            ("rules".to_owned(), RULES.to_owned()),
            ("source".to_owned(), SOURCE_RULES.to_owned()),
            ("tools".to_owned(), machine_tools()),
        ];
        let mut slots: Vec<(String, Kind, String)> = Vec::new();
        for (slot, at) in [("base", self.base), ("merge", self.merge)] {
            let entries = self.tree_entries(at).await?;
            let sql = migrations(&entries, dir).into_iter().chain(passed_over(&entries, dir));
            slots.extend(sql.map(|(_, e)| (format!("{slot}:{}", e.path), e.kind, e.sha.to_owned())));
            if slot == "base" {
                match entries.iter().find(|entry| entry.path == CONFIG) {
                    Some(entry) => slots.push((format!("base:{CONFIG}"), entry.kind, entry.sha.to_owned())),
                    None => facts.push((format!("base:{CONFIG}"), "missing".to_owned())),
                }
            }
        }
        Ok(Some(digest(NAME, arguments, &facts, &slots)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> Listing {
        files.iter().map(|&(path, sha)| TreeEntry { path, kind: Kind::File, sha }).collect()
    }

    #[test]
    fn the_base_is_what_differs_directly_in_the_directory() {
        let base = tree(&[("m/1_a.up.sql", "1"), ("m/1_a.down.sql", "2"), ("m/2_b.sql", "3"), ("m/3_c.sql", "4")]);
        let merge = tree(&[
            ("m/1_a.up.sql", "1"),
            ("m/1_a.down.sql", "9"),
            ("m/2_b.sql", "8"),
            ("m/4_d.sql", "5"),
            ("m/x/5_e.sql", "6"),
            ("mm/6_f.sql", "7"),
            ("m/README.md", "8"),
        ]);
        let differs = Base::between(&migrations(&base, "m"), &migrations(&merge, "m"), Vec::new(), None);
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let files = [("1_a.up.sql", "1"), ("2_b.sql", "8"), ("4_d.sql", "5")].map(|(name, id)| (name.to_owned(), id.to_owned())).into();
        assert_eq!(
            differs,
            Base { files, new: names(&["4_d.sql"]), edited: names(&["2_b.sql"]), gone: names(&["3_c.sql"]), ..Base::default() }
        );
    }

    #[test]
    fn what_pgmig_passes_over_is_known() {
        let tree = tree(
            &[
                "m/1_a.sql",
                "m/1_a.down.sql",
                "m/2_b.up.sql",
                "m/2_b.down.sql",
                "m/3_c.down.sql",
                "m/.4_d.sql",
                "m/.4_d.down.sql",
                "m/5_e.SQL",
                "m/README.md",
                "m/x/6_f.sql",
                "m/x/y/7_g.down.sql",
                "mm/8_h.SQL",
            ]
            .map(|path| (path, "1")),
        );
        let names = |found: Vec<(&str, TreeEntry<'_>)>| found.into_iter().map(|(name, _)| name.to_owned()).collect::<Vec<_>>();
        assert_eq!(names(migrations(&tree, "m")), ["1_a.sql", "2_b.up.sql"]);
        assert_eq!(
            names(passed_over(&tree, "m")),
            ["3_c.down.sql", ".4_d.sql", ".4_d.down.sql", "5_e.SQL", "x/6_f.sql", "x/y/7_g.down.sql"]
        );
    }

    #[test]
    fn a_files_id_is_gits() {
        assert_eq!(git_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(git_id(b"hello\n"), "ce013625030ba8dba906f756967f9e9ca394464a");
    }

    #[test]
    fn what_a_log_says_is_cleaned_before_it_is_shown() {
        let said = Said { title: "a `b`\n@c <i>[x](y)".to_owned(), warning: Some("w".repeat(1_000)), nolint: 2 };
        let log = format!("{MARK}{{}}\n{}\nmek job: disk after the command\n", said.line());
        let read = Said::read(log.as_bytes()).expect("the line");
        assert_eq!((read.title.as_str(), read.nolint), ("a ?b???c ?i??x?(y)", 2));
        assert_eq!(read.warning.map(|w| w.len()), Some(MAX_SAID));
        for none in ["", "mek pgmig-lint: {", "x mek pgmig-lint: {\"title\":\"a\"}", "mek pgmig-lint: {\"title\":\" \"}"] {
            assert_eq!(Said::read(none.as_bytes()), None, "{none}");
        }
    }

    #[test]
    fn a_title_never_changes_what_the_exit_code_decided() {
        let answer = |outcome| Answer::new(outcome, json!({"title": "machine's"}), "said").expect("an answer");
        let said = || Said { title: "Passed: 1 new migration".to_owned(), warning: Some("2 warnings".to_owned()), nolint: 0 };
        let passed = told(answer(Outcome::Passed), (Some(Ending::Passed), Some(said())));
        assert_eq!(passed.value, json!({"title": "Passed with warnings: 2 warnings", "warning": "2 warnings"}));
        let silenced = told(answer(Outcome::Passed), (Some(Ending::Passed), Some(Said { nolint: 3, ..said() })));
        assert_eq!(silenced.value["title"], "Passed with warnings, 3 with pgmig:nolint: 2 warnings");
        let failed = told(answer(Outcome::Failed), (Some(Ending::Failed), Some(said())));
        assert_eq!((failed.outcome, failed.value), (Outcome::Failed, json!({"title": "Passed: 1 new migration"})));
        for (ending, said) in [(Some(Ending::TimedOut), Some(said())), (None, Some(said())), (Some(Ending::Failed), None)] {
            assert_eq!(told(answer(Outcome::Failed), (ending, said)).value["title"], "machine's");
        }
        let earlier = told(answer(Outcome::NoAnswer), (Some(Ending::Passed), Some(said())));
        assert_eq!((earlier.outcome, &earlier.value["title"]), (Outcome::NoAnswer, &json!("machine's")));
    }

    /// The SQL may write until the log is full, and end it with a line like the tool's: that hides no warning.
    #[test]
    fn a_pass_whose_log_lost_its_end_fails() {
        let ended = |log: String, dropped| {
            let report = mek_machines::job::Report {
                ending: Ending::Passed,
                exit: Some(0),
                summary: "ended".to_owned(),
                phases: mek_machines::job::Phases::default(),
                parts: None,
                output_base: None,
                compared: true,
            };
            let done = Done {
                id: "job00001".to_owned(),
                machine: mek_machines::MachineId("m1".to_owned()),
                report: Some(report),
                log: log.into_bytes(),
                dropped,
                cost: mek_machines::Cents(0),
                over: None,
                timing: mek_machines::dispatch::Timing::default(),
            };
            let machines = Answer::new(Outcome::Passed, json!({"title": "Passed", "conclusion": "success"}), "said").expect("an answer");
            told(machines, said(&Ok(done)))
        };
        let line = Said { title: "Passed: 1 new migration".to_owned(), ..Said::default() }.line();
        assert_eq!(ended(line.clone(), 0).outcome, Outcome::Passed);
        for (log, dropped) in [(line, 1), ("no line of the tool's".to_owned(), 0)] {
            let answer = ended(log, dropped);
            assert_eq!((answer.outcome, answer.value), (Outcome::Failed, json!({"title": UNSAID, "conclusion": "failure"})));
        }
    }
}
