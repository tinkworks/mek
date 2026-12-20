//! `nagz()`: [nagz](https://github.com/tinkworks/nagz), the clippy-parity linter, on the merge's Rust files read
//! from mek's mirror, with no machine and no checkout (#367). Its answer is clippy's for the lints nagz ports,
//! at the levels the repository's `Cargo.toml`s set; the rest of clippy stays the machine's `lint()`.

use crate::lock::findings;
use mek_runs::{Answer, Kind, Outcome};
use serde_json::{Map, Value, json};

/// The nagz mek links, one of a job's inputs: its findings are fixed by it. Keep in step with `Cargo.toml`'s rev.
pub(crate) const NAGZ: &str = "nagz 0.1.0";

/// The most findings an answer lists; the count is always whole.
const MAX_LISTED: usize = 200;

/// Is `path` a file nagz reads: a `.rs` file, a `Cargo.toml` or a `clippy.toml` (its thresholds and
/// `allow-*-in-tests`), outside `target/`, `vendor/`, `node_modules/`
/// and hidden directories (nagz drops those itself; not reading them saves the read).
pub(crate) fn wanted(path: &str, kind: Kind) -> bool {
    if kind == Kind::Submodule || kind == Kind::Link {
        return false;
    }
    let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path));
    let skipped = dirs.split('/').any(|d| d.starts_with('.') || matches!(d, "target" | "vendor" | "node_modules"));
    (std::path::Path::new(name).extension().is_some_and(|e| e == "rs") || matches!(name, "Cargo.toml" | "clippy.toml" | ".clippy.toml"))
        && !skipped
}

/// `nagz({ allowWarnings })`: whether a warning passes. By default it fails, as clippy's `-D warnings`.
pub(crate) fn allow_warnings(fields: Option<&Map<String, Value>>) -> Result<bool, String> {
    match fields.and_then(|f| f.get("allowWarnings")) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err("nagz: `allowWarnings` is true or false".to_owned()),
    }
}

/// The answer for nagz's report: failed when a finding is an error, or a warning that `allow_warnings` doesn't let pass.
pub(crate) fn answer(report: &nagz::Report, allow_warnings: bool) -> Result<Answer, mek_runs::Error> {
    let failing = |f: &nagz::Finding| f.level >= nagz::Level::Deny || (!allow_warnings && f.level >= nagz::Level::Warn);
    let failed = report.findings.iter().filter(|(_, f)| failing(f)).count();
    let lines: Vec<String> = report
        .findings
        .iter()
        .take(MAX_LISTED)
        .map(|(path, f)| format!("`{path}:{}:{}` {}: {} (`{}`)", f.line, f.column, f.level.word(), f.message, f.lint.name()))
        .collect();
    let mut notes = vec![format!("{} files read, {} findings.", report.files, report.findings.len())];
    if report.findings.len() > MAX_LISTED {
        notes.push(format!("Only the first {MAX_LISTED} findings are listed."));
    }
    if report.unreadable > 0 {
        notes.push(format!("{} files aren't UTF-8 text and weren't linted.", report.unreadable));
    }
    let count = report.findings.len();
    let s = if count == 1 { "" } else { "s" };
    let (outcome, conclusion, title) = if failed > 0 {
        (Outcome::Failed, "failure", format!("{count} finding{s}"))
    } else if count > 0 {
        (Outcome::Passed, "success", format!("{count} warning{s}, allowed"))
    } else {
        (Outcome::Passed, "success", "No findings".to_owned())
    };
    let value = json!({"ok": failed == 0, "conclusion": conclusion, "title": title, "findings": count, "files": report.files});
    Answer::new(outcome, value, &findings(&[("Findings", &lines), ("Notes", &notes)]))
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
    }

    #[test]
    fn allow_warnings_is_a_bool_and_false_by_default() {
        assert_eq!(allow_warnings(None), Ok(false));
        let fields: Map<String, Value> = serde_json::from_str(r#"{"allowWarnings": true}"#).expect("json");
        assert_eq!(allow_warnings(Some(&fields)), Ok(true));
        let wrong: Map<String, Value> = serde_json::from_str(r#"{"allowWarnings": "yes"}"#).expect("json");
        assert!(allow_warnings(Some(&wrong)).is_err());
    }

    fn report(text: &str) -> nagz::Report {
        let files = nagz::Memory::new([
            ("Cargo.toml".into(), b"[package]\nname = \"a\"\n".to_vec()),
            ("src/lib.rs".into(), text.as_bytes().to_vec()),
        ]);
        nagz::lint_files(&files, &nagz::Config::default(), &mut nagz::Cache::default(), 1)
    }

    #[test]
    fn a_warning_fails_unless_allowed_and_a_clean_tree_passes() {
        let warned = report("pub fn f() -> u8 {\n    return 1;\n}\n");
        assert_eq!(warned.findings.len(), 1);
        let strict = answer(&warned, false).expect("an answer");
        assert_eq!(strict.outcome, Outcome::Failed);
        assert!(
            strict.summary.contains("`src/lib.rs:2:5` warning: unneeded `return` statement (`clippy::needless_return`)"),
            "{}",
            strict.summary
        );
        assert_eq!(answer(&warned, true).expect("an answer").outcome, Outcome::Passed);
        let clean = answer(&report("pub fn f() -> u8 {\n    1\n}\n"), false).expect("an answer");
        assert_eq!((clean.outcome, clean.value["title"].as_str()), (Outcome::Passed, Some("No findings")));
    }
}
