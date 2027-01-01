//! `a11yLint({ root })`: [rune-a11y-lint](https://github.com/tinkworks/rune-a11y-lint) on the Rune views of the merge,
//! read from mek's mirror, with no machine and no checkout (#471).
//!
//! A finding fails the job. Where the tool's command would have no answer (its exit 2: no view, a file that can't be
//! parsed), and where mek won't or can't run it, the job is neutral and says why.
//!
//! A fork's files aren't given to the rules. They have no budget and can't be stopped, and a few KiB of code can keep
//! them busy for a very long time: in one function, `if a { c = c.child(row().on_press(x)); }` 250 times (10 KiB) took
//! 3.7 s and 1,000 times (39 KiB) over 30 s (release build of b530e694 on a Mac, 2027-01-01, `rune-a11y-lint` on that
//! one file).

use crate::lock::findings;
use crate::mirrored::Mirror;
use crate::parser::Running;
use crate::pipeline::{Context, digest, options_of};
use mek_runs::{Answer, Inputs, Job, Kind, Outcome};
use rune_a11y_lint::{Names, read_files, rules};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::{Semaphore, SemaphorePermit, oneshot};

/// The linter mek links, one of a job's inputs: it has no release, so the commit says which. A test compares it with
/// `Cargo.lock`'s.
const RUNE_A11Y: &str = "rune-a11y-lint 0.1.0 b530e694da4a7293e065baf666b47d4e0f35004d";

/// What this file reads and how it judges, one of a job's inputs: move it with a change to either.
const READS: &str = "1";

/// The most files, the largest file and the most bytes mek reads for one call. mek's app is 44 files, 0.85 MB.
///
/// The total keeps the peak of densely written code near nagz's (`MAX_PARSED`), as the server has 1 GB: 622 MB at the
/// worst of the shapes measured with 1.5 MiB (2 files of `a;a;a;`; 798 MB with 2 MiB). Release build of b530e694 on a
/// Mac, 2027-01-01, `/usr/bin/time -l rune-a11y-lint`. It doesn't bound code whose cost grows faster than its length:
/// the limit on a parse does that for memory (`parser.rs`), and for time only that a fork's isn't read (above).
const MAX_FILES: usize = 1_000;
const MAX_FILE: usize = 1 << 20;
const MAX_TOTAL: usize = 3 << 19;

/// How many files one pass of the mirror reads, so that the total is checked before much more than it is held.
const AT_ONCE: usize = 16;

const MAX_LISTED: usize = 200;
const MAX_ROOT: usize = 200;

/// How long a call waits for its turn, and then for the rules.
const TIME_LIMIT: Duration = Duration::from_mins(1);

/// The rules' stack: the reader lets through code nested 2,000 levels deep. Only what is used takes memory.
const STACK: usize = 1 << 26;

/// The process's limit on parsing and judging, here and in `nagz()`, so that their memory peaks don't add: one at a
/// time, whatever the number of runs. Held while the work runs, also after mek gave up on it.
static PARSING: Semaphore = Semaphore::const_new(1);

/// `nagz()`'s turn at [`PARSING`], to hold while it parses. A run of these rules can't be stopped, and nagz's check
/// mustn't wait for one that doesn't end: after [`TIME_LIMIT`] it goes without.
pub(crate) async fn turn() -> Option<SemaphorePermit<'static>> {
    turn_of(&PARSING, TIME_LIMIT).await
}

async fn turn_of(limit: &'static Semaphore, wait: Duration) -> Option<SemaphorePermit<'static>> {
    let permit = tokio::time::timeout(wait, limit.acquire()).await.ok().and_then(Result::ok);
    if permit.is_none() {
        tracing::warn!("nagz parses beside another parse that didn't end in time");
    }
    permit
}

/// The `root` option: a directory's path from the repository's root, or "" for all of it.
pub(crate) fn root_option(fields: Option<&Map<String, Value>>) -> Result<String, String> {
    let Some(value) = fields.and_then(|fields| fields.get("root")) else { return Ok(String::new()) };
    let plain = |path: &&str| {
        path.len() <= MAX_ROOT
            && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
            && path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    };
    match value.as_str().filter(plain) {
        Some(path) => Ok(path.to_owned()),
        None => Err("a11yLint: `root` is a directory's path in the repository, such as `app`".to_owned()),
    }
}

/// `path` from `root`, when the linter's command would read it there: a `.rs` file that isn't in a hidden directory,
/// nor, outside `src`, in `target`, `vendor` or `node_modules`.
fn read_at<'a>(root: &str, path: &'a str) -> Option<&'a str> {
    let below = if root.is_empty() { path } else { path.strip_prefix(root)?.strip_prefix('/')? };
    let (dirs, name) = below.rsplit_once('/').unwrap_or(("", below));
    let mut in_src = false;
    for dir in dirs.split('/') {
        if dir.starts_with('.') || (!in_src && matches!(dir, "target" | "vendor" | "node_modules")) {
            return None;
        }
        in_src |= dir == "src";
    }
    name.strip_suffix(".rs").is_some_and(|stem| !stem.is_empty()).then_some(below)
}

/// A job that passes or fails nothing, and why.
fn neutral(title: &str, why: &[String]) -> Result<Answer, mek_runs::Error> {
    let value = json!({"skipped": true, "conclusion": "neutral", "title": title});
    // A NUL, which no store keeps, could come from the repository's files.
    Answer::new(Outcome::Skipped, value, &findings(&[("Why", why)]).replace('\0', "\u{fffd}"))
}

fn unchecked(why: impl Into<String>) -> Result<Answer, mek_runs::Error> {
    neutral("Not checked", &[why.into()])
}

/// The rules' answer on `files`, each with its path from `root`.
pub(crate) fn lint(root: &str, files: Vec<(PathBuf, String)>) -> Result<Answer, mek_runs::Error> {
    let under = if root.is_empty() { String::new() } else { format!("{root}/") };
    if files.is_empty() {
        return neutral("No .rs file", &[format!("there is no `.rs` file under `{under}`")]);
    }
    let tree = match read_files(files, &Names::default()) {
        Ok(tree) => tree,
        Err(failure) => {
            let causes: Vec<String> = failure.causes.iter().map(|cause| format!("{under}{cause}")).collect();
            return neutral("Not checked", &causes);
        }
    };
    if tree.chains.iter().all(|chain| chain.test) {
        return neutral("No view", &[format!("no view in the {} `.rs` files under `{under}`", tree.files.len())]);
    }
    let found = rules::check(&tree);
    let count = found.len();
    let mut notes = vec![format!("Files read: {}.", tree.files.len())];
    if !tree.unread.is_empty() {
        notes.push(format!("Macros whose arguments aren't expressions, not read: {}.", tree.unread.len()));
    }
    if count > MAX_LISTED {
        notes.push(format!("Only the first {MAX_LISTED} findings are listed."));
    }
    let lines: Vec<String> = found
        .iter()
        .take(MAX_LISTED)
        .map(|f| format!("{under}{}: {} (WCAG {}): {}", tree.show(&f.place), f.rule, f.wcag, f.message))
        .collect();
    let (outcome, conclusion, title) = match count {
        0 => (Outcome::Passed, "success", "No findings".to_owned()),
        1 => (Outcome::Failed, "failure", "1 finding".to_owned()),
        n => (Outcome::Failed, "failure", format!("{n} findings")),
    };
    let value = json!({"ok": count == 0, "conclusion": conclusion, "title": title, "findings": count});
    // The findings come last: they may take all the room that the notes leave.
    Answer::new(outcome, value, &findings(&[("Notes", &notes), ("Findings", &lines)]))
}

/// The files at `wanted` (path from the root, blob id) read from the mirror, then [`lint`] within the limits on a parse
/// ([`crate::parser`]). Blocks.
fn read_and_lint(running: &Running, mirror: &Mirror, root: &str, wanted: &[(String, String)]) -> Result<Answer, mek_runs::Error> {
    let mut files = Vec::with_capacity(wanted.len());
    let mut total = 0usize;
    for some in wanted.chunks(AT_ONCE) {
        let ids: Vec<&str> = some.iter().map(|(_, id)| id.as_str()).collect();
        let blobs = match mirror.blobs(&ids, MAX_FILE) {
            Ok(blobs) => blobs,
            Err(error) => return unchecked(format!("the mirror couldn't read the files: {error}")),
        };
        for ((path, _), blob) in some.iter().zip(blobs) {
            let bytes = match blob {
                mek_git::Blob::Bytes(bytes) => bytes,
                mek_git::Blob::TooLarge(_) => {
                    return unchecked(format!("`{path}` is over {} KiB, the most mek reads of it", MAX_FILE >> 10));
                }
                mek_git::Blob::Missing => return unchecked(format!("the mirror has no `{path}` at the merge")),
            };
            total = total.saturating_add(bytes.len());
            if total > MAX_TOTAL {
                return unchecked(format!("the `.rs` files are over {} KiB, the most mek reads for one call", MAX_TOTAL >> 10));
            }
            files.push((path.clone(), bytes));
        }
    }
    crate::parser::a11y(running, root, files).or_else(|unjudged| unchecked(unjudged.why()))
}

/// Runs `work` on a thread of its own, as one of at most the permits of `limit`, and waits at most `wait` for a permit
/// and then for the work. The permit goes with the work, so it is held until the work ends, also when nobody waits.
async fn limited<T: Send + 'static>(
    limit: &'static Semaphore,
    wait: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, &'static str> {
    let Ok(Ok(permit)) = tokio::time::timeout(wait, limit.acquire()).await else {
        return Err("mek is still busy with another call's files");
    };
    let (answer, answered) = oneshot::channel();
    // Not tokio's blocking threads: at shutdown it waits for those, and this one may have long to go.
    let started = std::thread::Builder::new().name("rune-lint".to_owned()).stack_size(STACK).spawn(move || {
        let _permit = permit;
        let _ = answer.send(work());
    });
    if started.is_err() {
        return Err("mek had no thread for the rules");
    }
    match tokio::time::timeout(wait, answered).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(_)) => Err("mek's lint run stopped"),
        Err(_) => {
            tracing::warn!("a11yLint's rules passed the time limit: they keep the parsing slot until they end");
            Err("the rules took too long on these files")
        }
    }
}

impl Context<'_> {
    /// `a11yLint` inputs: every `.rs` file under `root` that is read, by path, kind and blob id. Without a mirror there
    /// is no answer to reuse: the job is skipped.
    pub(crate) async fn a11y_inputs(&self, arguments: &Value) -> Result<Option<Inputs>, crate::api::Error> {
        let Ok(root) = root_option(options_of(arguments)) else { return Ok(None) };
        if self.mirror.is_none() {
            return Ok(None);
        }
        let named = [
            ("mek".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
            ("rune-a11y-lint".to_owned(), RUNE_A11Y.to_owned()),
            ("reads".to_owned(), READS.to_owned()),
        ];
        let slots: Vec<(String, Kind, String)> = self
            .tree_entries(self.merge)
            .await?
            .into_iter()
            .filter(|entry| read_at(&root, &entry.path).is_some())
            .map(|entry| (entry.path, entry.kind, entry.sha))
            .collect();
        Ok(Some(digest("a11yLint", arguments, &named, &slots)))
    }

    pub(crate) async fn a11y_lint(&self, job: &Job) -> Result<Answer, crate::api::Error> {
        let refused = |why: String| crate::api::Error::Runs(mek_runs::Error::Refused(why));
        let root = root_option(options_of(&job.arguments)).map_err(refused)?;
        let answer = if !self.own {
            neutral("Not run on a fork", &["mek doesn't run these rules on a fork's files: they can't be stopped.".to_owned()])
        } else if let Some(mirror) = self.mirror.clone() {
            let mut wanted = Vec::new();
            let mut link = None;
            for entry in self.tree_entries(self.merge).await? {
                let Some(below) = read_at(&root, &entry.path) else { continue };
                match entry.kind {
                    Kind::File | Kind::Executable => wanted.push((below.to_owned(), entry.sha)),
                    Kind::Link => link = Some(entry.path),
                    Kind::Submodule => {}
                }
            }
            if let Some(path) = link {
                unchecked(format!("`{path}` is a symbolic link, which mek doesn't follow"))
            } else if wanted.len() > MAX_FILES {
                unchecked(format!("there are over {MAX_FILES} `.rs` files, the most mek reads for one call"))
            } else {
                let running = Running::default();
                let _ends = running.ends_with_run();
                limited(&PARSING, TIME_LIMIT, move || read_and_lint(&running, &mirror, &root, &wanted)).await.unwrap_or_else(unchecked)
            }
        } else {
            neutral("No mirror", &["mek keeps no mirror of this repository, and doesn't read its files one by one.".to_owned()])
        };
        answer.map_err(crate::api::Error::Runs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(root: &str, files: &[(&str, &str)]) -> Answer {
        lint(root, files.iter().map(|(path, text)| (PathBuf::from(path), (*text).to_owned())).collect()).expect("an answer")
    }

    fn said(answer: &Answer) -> (Outcome, &str) {
        (answer.outcome, answer.value["title"].as_str().expect("a title"))
    }

    const UNNAMED: &str = "fn view() -> El {\n    col().child(row().on_press(save))\n}\n";
    const NAMED: &str = "fn view() -> El {\n    col().child(row().role(\"button\").focusable(true).label(\"Save\").on_press(save))\n}\n";

    #[test]
    fn the_inputs_name_the_linked_linter() {
        let lock = include_str!("../workspace-Cargo.lock");
        let (name, rest) = RUNE_A11Y.split_once(' ').expect("a name");
        let (version, rev) = rest.split_once(' ').expect("a version and a commit");
        assert!(
            lock.contains(&format!(
                "name = \"{name}\"\nversion = \"{version}\"\nsource = \"git+https://github.com/tinkworks/{name}?rev={rev}#{rev}\"\n"
            )),
            "update RUNE_A11Y"
        );
    }

    #[test]
    fn a_finding_fails_and_names_its_place_from_the_repository() {
        let bad = of("app", &[("src/ui.rs", UNNAMED)]);
        assert_eq!(said(&bad).0, Outcome::Failed, "{}", bad.summary);
        assert!(bad.summary.contains("app/src/ui.rs:2:17: unnamed-control (WCAG 4.1.2)"), "{}", bad.summary);
        let good = of("app", &[("src/ui.rs", NAMED)]);
        assert_eq!(said(&good), (Outcome::Passed, "No findings"), "{}", good.summary);
    }

    /// What the tool's command answers with its exit 2.
    #[test]
    fn what_the_tool_cannot_answer_is_neutral() {
        assert_eq!(said(&of("app", &[])), (Outcome::Skipped, "No .rs file"));
        assert_eq!(said(&of("", &[("a.rs", "fn a() {}")])), (Outcome::Skipped, "No view"));
        let broken = of("app", &[("a.rs", "fn a() {"), ("b.rs", UNNAMED)]);
        assert_eq!(said(&broken), (Outcome::Skipped, "Not checked"));
        assert_eq!(broken.value["conclusion"], "neutral");
        assert!(broken.summary.contains("app/a.rs:"), "{}", broken.summary);
    }

    #[test]
    fn the_files_read_are_those_the_command_reads() {
        for (root, path, below) in [
            ("app", "app/src/ui.rs", Some("src/ui.rs")),
            ("", "app/src/ui.rs", Some("app/src/ui.rs")),
            ("app", "app/src/target/x.rs", Some("src/target/x.rs")),
            ("app", "app/target/x.rs", None),
            ("app", "app/.hidden/x.rs", None),
            ("app", "apps/x.rs", None),
            ("app", "app.rs", None),
            ("app", "app/README.md", None),
            ("app", "app/.rs", None),
        ] {
            assert_eq!(read_at(root, path), below, "{root} {path}");
        }
    }

    #[test]
    fn a_root_is_a_directory_in_the_repository() {
        let option = |value: Value| {
            let Value::Object(fields) = json!({"root": value}) else { unreachable!() };
            root_option(Some(&fields))
        };
        assert_eq!(root_option(None), Ok(String::new()));
        assert_eq!(option(json!("crates/app")), Ok("crates/app".to_owned()));
        for bad in [json!(""), json!("/app"), json!("../x"), json!("app/"), json!("a b"), json!(1)] {
            assert!(option(bad.clone()).is_err(), "{bad}");
        }
    }

    /// Paused time passes while nothing else can run, so the waits end at once and in order.
    #[tokio::test(start_paused = true)]
    async fn the_limit_holds_while_the_work_runs_even_after_mek_gave_up() {
        static ONE: Semaphore = Semaphore::const_new(1);
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let slow = limited(&ONE, TIME_LIMIT, move || ended.recv().is_ok()).await;
        assert_eq!(slow, Err("the rules took too long on these files"));
        assert_eq!(limited(&ONE, TIME_LIMIT, || true).await, Err("mek is still busy with another call's files"));
        assert!(turn_of(&ONE, TIME_LIMIT).await.is_none(), "nagz goes without");
        end.send(()).expect("the work still waits");
        let permit = ONE.acquire().await.expect("the work ends and gives it back");
        drop(permit);
    }
}
