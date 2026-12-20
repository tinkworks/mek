//! `nagz()`: [nagz](https://github.com/tinkworks/nagz), the clippy-parity linter, on the merge's Rust files read
//! from mek's mirror, with no machine and no checkout (#367). Its answer is clippy's for the lints nagz ports,
//! at the levels the repository's `Cargo.toml`s set; the rest of clippy stays the machine's `lint()`.
//!
//! It passes only what nagz checked: a file of a crate that nagz couldn't read, or not in every way its crates have it,
//! fails the job (`nagz`'s exit 4), and a merge with no Rust file to lint is neutral (its exit 2).

use crate::lock::findings;
use mek_runs::{Answer, Kind, Outcome};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

/// The nagz mek links, one of a job's inputs: its findings are fixed by it, so an answer of another nagz isn't reused.
/// The version alone doesn't say which, as nagz has no release yet. A test compares the commit with `Cargo.lock`'s.
pub(crate) const NAGZ: &str = "nagz 0.1.0 e7a331a0f53765bc79aec5f22a372a4a16f1bf09";

/// The most findings an answer lists; the count is always whole.
const MAX_LISTED: usize = 200;

/// The most files an answer names as not checked, and as skipped, and the most characters of each name. A stranger
/// chooses the names: with these the findings still have room.
const MAX_NAMED: usize = 20;
const MAX_PATH: usize = 200;

/// The most bytes of manifests nagz may read to say which links and submodules a crate needs: it reads every
/// `Cargo.toml` again for each of them.
const MAX_MANIFEST_READS: usize = 256 << 20;

/// What stands for a symbolic link named `x.rs`: not UTF-8, so nagz says whether a crate uses the file.
const NOT_TEXT: &[u8] = &[0xff];

/// Is `path` in a directory that nagz leaves out?
fn left_out(path: &str) -> bool {
    let dirs = path.rsplit_once('/').map_or("", |(dirs, _)| dirs);
    dirs.split('/').any(|d| d.starts_with('.') || matches!(d, "target" | "vendor" | "node_modules"))
}

fn is_rust(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|e| e == "rs")
}

fn is_config(path: &str) -> bool {
    matches!(path.rsplit('/').next(), Some("Cargo.toml" | "clippy.toml" | ".clippy.toml"))
}

/// Is `path` a file nagz reads: a `.rs` file, a `Cargo.toml` or a `clippy.toml` (its thresholds and
/// `allow-*-in-tests`), outside `target/`, `vendor/`, `node_modules/`
/// and hidden directories (nagz drops those itself; not reading them saves the read).
pub(crate) fn wanted(path: &str, kind: Kind) -> bool {
    matches!(kind, Kind::File | Kind::Executable) && (is_rust(path) || is_config(path)) && !left_out(path)
}

/// Is `path` a symbolic link or a submodule where nagz would look? What it stands for isn't read, so it is an input too:
/// a crate may need it.
pub(crate) fn unfollowed(path: &str, kind: Kind) -> bool {
    matches!(kind, Kind::Link | Kind::Submodule) && !left_out(path)
}

/// `nagz({ allowWarnings })`: whether a warning passes. By default it fails, as clippy's `-D warnings`.
pub(crate) fn allow_warnings(fields: Option<&Map<String, Value>>) -> Result<bool, String> {
    match fields.and_then(|f| f.get("allowWarnings")) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err("nagz: `allowWarnings` is true or false".to_owned()),
    }
}

/// The merge's files as nagz sees them.
struct Tree {
    files: nagz::Memory,
    /// The submodules and the links that may stand for a directory: nagz says which of them may hold a crate's files.
    unlisted: Vec<PathBuf>,
}

impl nagz::Files for Tree {
    fn root(&self) -> &Path {
        self.files.root()
    }
    fn paths(&self) -> &[PathBuf] {
        self.files.paths()
    }
    fn has(&self, path: &Path) -> bool {
        self.files.has(path)
    }
    fn unlisted(&self) -> &[PathBuf] {
        &self.unlisted
    }
    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        self.files.read(path)
    }
}

/// nagz's report, and what of the merge it doesn't say.
pub(crate) struct Linted {
    report: nagz::Report,
    /// The `Cargo.toml`s and `clippy.toml`s above a Rust file that aren't text or are links: nagz takes them for absent,
    /// and lints with other levels than the repository's.
    configs: Vec<String>,
    /// The Rust files of another workspace, or that the root's manifest excludes.
    elsewhere: usize,
}

/// Lints `files`, the [`wanted`] ones with their bytes, beside `unfollowed`. A warning is an error unless
/// `allow_warnings`, as with clippy's `-D warnings`. An error when the merge has too many links for its manifests.
pub(crate) fn lint(
    mut files: Vec<(String, Vec<u8>)>,
    unfollowed: Vec<(String, Kind)>,
    allow_warnings: bool,
    threads: usize,
) -> Result<Linted, String> {
    let manifests = files.iter().filter(|(path, _)| is_config(path)).fold(0usize, |sum, (_, bytes)| sum.saturating_add(bytes.len()));
    if manifests.saturating_mul(unfollowed.len()) > MAX_MANIFEST_READS {
        return Err("the merge has too many symbolic links and submodules, for the size of its manifests".to_owned());
    }
    let (mut unlisted, mut quiet) = (Vec::new(), BTreeSet::new());
    for (path, kind) in unfollowed {
        if kind == Kind::Link && (is_rust(&path) || is_config(&path)) {
            files.push((path, NOT_TEXT.to_vec()));
            continue;
        }
        if kind == Kind::Link {
            // Most are to a text, such as a license: only one that a crate may need is worth a word.
            quiet.insert(path.clone());
        }
        unlisted.push(PathBuf::from(path));
    }
    let given = files.iter().filter(|(path, _)| is_rust(path)).count();
    let mut above: HashSet<&Path> = HashSet::new();
    for (path, _) in files.iter().filter(|(path, _)| is_rust(path)) {
        // A directory already there has all of those above it there too.
        let _ = Path::new(path).ancestors().skip(1).find(|dir| !above.insert(dir));
    }
    let above_rust = |config: &str| Path::new(config).parent().is_some_and(|dir| above.contains(dir));
    let unread = files.iter().filter(|(path, bytes)| is_config(path) && std::str::from_utf8(bytes).is_err() && above_rust(path));
    let configs = unread.map(|(path, _)| path.clone()).collect();
    if !files.iter().any(|(path, _)| path.ends_with("Cargo.toml")) {
        // nagz can't rule any directory out where it finds no crate: a link to a text would fail the job.
        unlisted.retain(|path| !quiet.contains(&*path.to_string_lossy()));
    }
    let tree = Tree { files: nagz::Memory::new(files.into_iter().map(|(path, bytes)| (path.into(), bytes))), unlisted };
    let mut config = nagz::Config::default();
    config.deny_warnings = !allow_warnings;
    let mut report = nagz::lint_files(&tree, &config, &mut nagz::Cache::default(), threads);
    report.skipped.retain(|path| !quiet.contains(path));
    let elsewhere = given.saturating_sub(report.files);
    Ok(Linted { report, configs, elsewhere })
}

/// The first [`MAX_NAMED`] of `paths` with `what` is said of them, and how many more there are.
fn named(paths: &[String], what: &str) -> Vec<String> {
    let mut lines: Vec<String> = paths
        .iter()
        .take(MAX_NAMED)
        .map(|path| {
            let cut = if path.chars().count() > MAX_PATH { "…" } else { "" };
            format!("`{}{cut}` {what}", path.chars().take(MAX_PATH).collect::<String>())
        })
        .collect();
    if paths.len() > MAX_NAMED {
        lines.push(format!("And {} more.", paths.len().saturating_sub(MAX_NAMED)));
    }
    lines
}

/// `1 file`, `2 files`.
fn count_of(count: usize, what: &str) -> String {
    format!("{count} {what}{}", if count == 1 { "" } else { "s" })
}

/// The answer for what nagz found: failed when a finding is an error or when a crate's file wasn't checked, and neutral
/// when there was no file to check.
pub(crate) fn answer(linted: &Linted) -> Result<Answer, mek_runs::Error> {
    let Linted { report, configs, elsewhere } = linted;
    let failed = report.findings.iter().filter(|(_, f)| f.level >= nagz::Level::Deny).count();
    let count = report.findings.len();
    let unchecked: usize = [&report.unreadable, &report.unlisted, &report.cut, configs].iter().map(|paths| paths.len()).sum();
    let unread = report.unreadable.len().saturating_add(report.skipped.iter().filter(|path| is_rust(path)).count());
    let checked = report.files.saturating_sub(unread);

    let holes: Vec<String> = [
        named(&report.unreadable, "isn't UTF-8 text, or is a symbolic link, which nagz doesn't follow"),
        named(&report.unlisted, "is a submodule or a symbolic link, and may hold a crate's files"),
        named(&report.cut, "is in its crates in more ways than nagz follows"),
        named(configs, "isn't UTF-8 text, or is a symbolic link, so the lint levels aren't known"),
    ]
    .concat();
    let mut notes = vec![format!("{} linted, {}.", count_of(checked, "file"), count_of(count, "finding"))];
    if *elsewhere > 0 {
        let files = count_of(*elsewhere, "Rust file");
        notes.push(format!("{files} not linted: in another workspace, or excluded by the root's Cargo.toml."));
    }
    notes.extend(named(&report.skipped, "wasn't read, and no crate uses it"));
    if count > MAX_LISTED {
        notes.push(format!("Only the first {MAX_LISTED} findings are listed."));
    }
    let lines: Vec<String> = report
        .findings
        .iter()
        .take(MAX_LISTED)
        .map(|(path, f)| format!("`{path}:{}:{}` {}: {} (`{}`)", f.line, f.column, f.level.word(), f.message, f.lint.name()))
        .collect();
    // The findings come last: they may take all the room that the others leave.
    let summary = findings(&[("Not checked", &holes), ("Notes", &notes), ("Findings", &lines)]);

    let (outcome, conclusion, title) = if failed > 0 && unchecked > 0 {
        (Outcome::Failed, "failure", format!("{}, and not all was checked", count_of(count, "finding")))
    } else if failed > 0 {
        (Outcome::Failed, "failure", count_of(count, "finding"))
    } else if unchecked > 0 {
        (Outcome::Failed, "failure", "Not all was checked".to_owned())
    } else if checked == 0 {
        (Outcome::Skipped, "neutral", "No Rust file to lint".to_owned())
    } else if count > 0 {
        (Outcome::Passed, "success", format!("{}, allowed", count_of(count, "warning")))
    } else {
        (Outcome::Passed, "success", "No findings".to_owned())
    };
    let mut value = json!({
        "ok": failed == 0 && unchecked == 0,
        "conclusion": conclusion,
        "title": title,
        "findings": count,
        "files": checked,
        "unchecked": unchecked,
    });
    if outcome == Outcome::Skipped {
        value = json!({"skipped": true, "conclusion": conclusion, "title": title});
    }
    Answer::new(outcome, value, &summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_rust_files_and_manifests_and_nothing_built_or_hidden() {
        assert!(wanted("crates/a/src/lib.rs", Kind::File));
        assert!(wanted("Cargo.toml", Kind::File));
        assert!(wanted("clippy.toml", Kind::File));
        assert!(wanted("crates/a/.clippy.toml", Kind::File));
        assert!(!wanted("crates/a/README.md", Kind::File));
        assert!(!wanted("target/debug/build/x.rs", Kind::File));
        assert!(!wanted(".github/x.rs", Kind::File));
        assert!(!wanted("vendor/y/lib.rs", Kind::File));
        assert!(!wanted("sub/lib.rs", Kind::Submodule));
        assert!(!wanted("src/lib.rs", Kind::Link));
    }

    #[test]
    fn links_and_submodules_are_not_followed_where_nagz_would_look() {
        assert!(unfollowed("src/a.rs", Kind::Link));
        assert!(unfollowed("crates/a/src", Kind::Link));
        assert!(unfollowed("crates/a", Kind::Submodule));
        assert!(!unfollowed("src/a.rs", Kind::File));
        assert!(!unfollowed("vendor/a", Kind::Submodule));
        assert!(!unfollowed(".github/a.rs", Kind::Link));
    }

    /// The commit in [`NAGZ`] is the one linked: an answer of another nagz isn't reused.
    #[test]
    fn nagz_is_named_by_the_commit_in_the_lockfile() {
        let lock: toml::Table = include_str!("../workspace-Cargo.lock").parse().expect("toml");
        let packages = lock["package"].as_array().expect("packages");
        let linked = packages.iter().find(|p| p["name"].as_str() == Some("nagz")).expect("nagz is linked");
        let (_, commit) = linked["source"].as_str().and_then(|s| s.rsplit_once('#')).expect("from git");
        assert_eq!(NAGZ, format!("nagz {} {commit}", linked["version"].as_str().expect("a version")));
    }

    #[test]
    fn allow_warnings_is_a_bool_and_false_by_default() {
        assert_eq!(allow_warnings(None), Ok(false));
        let fields: Map<String, Value> = serde_json::from_str(r#"{"allowWarnings": true}"#).expect("json");
        assert_eq!(allow_warnings(Some(&fields)), Ok(true));
        let wrong: Map<String, Value> = serde_json::from_str(r#"{"allowWarnings": "yes"}"#).expect("json");
        assert!(allow_warnings(Some(&wrong)).is_err());
    }

    const CLEAN: &str = "pub fn f() -> u8 {\n    1\n}\n";
    const WARNED: &str = "pub fn f() -> u8 {\n    return 1;\n}\n";
    const MANIFEST: &str = "[package]\nname = \"a\"\n";

    fn answer_of(files: &[(&str, &[u8])], unfollowed: &[(&str, Kind)], allow_warnings: bool) -> Answer {
        let files = files.iter().map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec())).collect();
        let unfollowed = unfollowed.iter().map(|(path, kind)| ((*path).to_owned(), *kind)).collect();
        answer(&lint(files, unfollowed, allow_warnings, 1).expect("linted")).expect("an answer")
    }

    /// The answer for a crate with `text` in its `src/lib.rs`, beside `more`.
    fn of(text: &str, more: &[(&str, &[u8])], unfollowed: &[(&str, Kind)]) -> Answer {
        let files = [&[("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", text.as_bytes())], more].concat();
        answer_of(&files, unfollowed, false)
    }

    fn title(answer: &Answer) -> &str {
        answer.value["title"].as_str().expect("a title")
    }

    #[test]
    fn a_warning_fails_unless_allowed_and_a_clean_tree_passes() {
        let files = [("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", WARNED.as_bytes())];
        let strict = answer_of(&files, &[], false);
        assert_eq!((strict.outcome, title(&strict)), (Outcome::Failed, "1 finding"));
        assert!(
            strict.summary.contains("`src/lib.rs:2:5` error: unneeded `return` statement (`clippy::needless_return`)"),
            "{}",
            strict.summary
        );
        let allowed = answer_of(&files, &[], true);
        assert_eq!((allowed.outcome, title(&allowed)), (Outcome::Passed, "1 warning, allowed"));
        let clean = of(CLEAN, &[], &[]);
        assert_eq!((clean.outcome, title(&clean)), (Outcome::Passed, "No findings"));
        assert!(!clean.summary.contains("Not checked"), "{}", clean.summary);
    }

    /// `warnings` acts as with clippy's `-D warnings`: the crate may allow them, and a lint at deny fails whatever
    /// `allowWarnings` says.
    #[test]
    fn warnings_are_judged_as_clippy_does_with_deny_warnings() {
        let allowed = of(&format!("#![allow(warnings)]\n{WARNED}"), &[], &[]);
        assert_eq!((allowed.outcome, title(&allowed)), (Outcome::Passed, "No findings"));
        let denied = format!("#![deny(clippy::needless_return)]\n{WARNED}");
        let files = [("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", denied.as_bytes())];
        assert_eq!(answer_of(&files, &[], true).outcome, Outcome::Failed);
    }

    #[test]
    fn a_crates_file_that_is_not_text_fails_the_job_and_is_named() {
        let holed = of(&format!("mod b;\n{CLEAN}"), &[("src/b.rs", b"\xff")], &[]);
        assert_eq!((holed.outcome, title(&holed)), (Outcome::Failed, "Not all was checked"));
        assert_eq!((&holed.value["ok"], &holed.value["unchecked"], &holed.value["files"]), (&json!(false), &json!(1), &json!(1)));
        assert!(holed.summary.contains("**Not checked**") && holed.summary.contains("`src/b.rs` isn't UTF-8 text"), "{}", holed.summary);
        let both = of(&format!("mod b;\n{WARNED}"), &[("src/b.rs", b"\xff")], &[]);
        assert_eq!((both.outcome, title(&both)), (Outcome::Failed, "1 finding, and not all was checked"));
    }

    #[test]
    fn a_file_no_crate_uses_passes_and_is_named_as_skipped() {
        let data = of(CLEAN, &[("tests/data/latin1.rs", b"\xff")], &[("crates/gone.rs", Kind::Link), ("LICENSE", Kind::Link)]);
        assert_eq!((data.outcome, title(&data)), (Outcome::Passed, "No findings"), "{}", data.summary);
        assert!(data.summary.contains("1 file linted, 0 findings."), "{}", data.summary);
        assert!(data.summary.contains("`tests/data/latin1.rs` wasn't read, and no crate uses it"), "{}", data.summary);
        assert!(data.summary.contains("`crates/gone.rs` wasn't read"), "{}", data.summary);
        assert!(!data.summary.contains("LICENSE"), "a link to a text is no news: {}", data.summary);
    }

    /// cargo follows a link and checks out a submodule; nagz has neither, so a crate that needs one isn't checked.
    #[test]
    fn a_link_or_a_submodule_that_a_crate_needs_fails_the_job() {
        let module = format!("mod b;\n{CLEAN}");
        for (text, path, kind) in [
            (module.as_str(), "src/b.rs", Kind::Link),
            (module.as_str(), "src/b", Kind::Link),
            (CLEAN, "tests", Kind::Link),
            (CLEAN, "tests", Kind::Submodule),
            (CLEAN, "clippy.toml", Kind::Link),
        ] {
            let holed = of(text, &[], &[(path, kind)]);
            assert_eq!((holed.outcome, title(&holed)), (Outcome::Failed, "Not all was checked"), "{path}: {}", holed.summary);
            assert!(holed.summary.contains(&format!("`{path}` ")), "{path}: {}", holed.summary);
        }
        let aside = of(CLEAN, &[], &[("third-party", Kind::Submodule)]);
        assert_eq!(aside.outcome, Outcome::Passed, "{}", aside.summary);
        assert!(aside.summary.contains("`third-party` wasn't read"), "{}", aside.summary);
    }

    #[test]
    fn a_manifest_that_is_not_text_fails_only_above_a_rust_file() {
        let member = of(CLEAN, &[("b/Cargo.toml", b"\xff"), ("b/src/lib.rs", CLEAN.as_bytes())], &[]);
        assert_eq!(member.outcome, Outcome::Failed);
        assert!(member.summary.contains("`b/Cargo.toml` isn't UTF-8 text"), "{}", member.summary);
        assert_eq!(of(CLEAN, &[("tests/data/Cargo.toml", b"\xff")], &[]).outcome, Outcome::Passed);
    }

    #[test]
    fn a_merge_with_no_rust_file_is_neutral() {
        let empty = answer_of(&[("Cargo.toml", MANIFEST.as_bytes())], &[], false);
        assert_eq!((empty.outcome, title(&empty)), (Outcome::Skipped, "No Rust file to lint"));
        assert_eq!(empty.value["conclusion"], "neutral");
        assert_eq!(answer_of(&[], &[("LICENSE", Kind::Link)], false).outcome, Outcome::Skipped, "no crate, and a link to a text");
        assert_eq!(answer_of(&[], &[("crates/a", Kind::Submodule)], false).outcome, Outcome::Failed, "the crates may be there");
    }

    #[test]
    fn the_files_of_another_workspace_are_counted() {
        let nested =
            of(CLEAN, &[("app/Cargo.toml", b"[workspace]\n[package]\nname = \"b\"\n"), ("app/src/lib.rs", WARNED.as_bytes())], &[]);
        assert_eq!(nested.outcome, Outcome::Passed);
        assert!(nested.summary.contains("1 Rust file not linted: in another workspace"), "{}", nested.summary);
    }

    #[test]
    fn too_many_links_for_the_manifests_are_refused() {
        let files = vec![("Cargo.toml".to_owned(), vec![b'#'; 1 << 20]), ("src/lib.rs".to_owned(), CLEAN.into())];
        let links = |count: usize| (0..count).map(|n| (format!("l{n}"), Kind::Link)).collect();
        assert!(lint(files, links(257), false, 1).is_err_and(|why| why.contains("too many symbolic links")));
        let small = vec![("Cargo.toml".to_owned(), MANIFEST.into()), ("src/lib.rs".to_owned(), CLEAN.into())];
        assert!(lint(small, links(257), false, 1).is_ok());
    }

    /// A stranger chooses the names: however many and long, the text stays bounded, is only text, and keeps the findings.
    #[test]
    fn names_from_strangers_are_bounded_and_only_text() {
        let long = "x".repeat(5_000);
        let names: Vec<String> = (0..500).map(|n| format!("tests/{n:03}```\n@everyone {long}.rs")).collect();
        let more: Vec<(&str, &[u8])> = names.iter().map(|name| (name.as_str(), b"\xff".as_slice())).collect();
        let many = of(WARNED, &more, &[]);
        assert_eq!((many.outcome, title(&many)), (Outcome::Failed, "1 finding, and not all was checked"));
        assert_eq!(many.value["unchecked"], 500);
        assert!(many.summary.contains("And 480 more"), "{}", many.summary);
        assert!(many.summary.chars().count() < 20_000, "{}", many.summary.chars().count());
        assert!(many.summary.contains("````") && !many.summary.contains("\n@everyone"), "{}", many.summary);
        assert!(many.summary.contains("`src/lib.rs:2:5` error"), "{}", many.summary);
    }
}
