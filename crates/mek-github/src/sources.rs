//! `reach.platforms` of `plan({ reach: true })`: which crates can behave differently on macOS than on Linux, by one-unit's
//! `platforms` on the merge's Rust, C and C++ files.
//!
//! It runs in a process of its own within [`LIMITS`], as a parse does (`parser.rs`). The server sends the lockfile, the
//! manifests and the names of the files, then the sources as it reads them from the mirror, and holds only some of them at
//! a time. Past a limit of the process, or of one-unit's for all the files together, the answer is every crate. A file past
//! one-unit's limits for one file puts its crate in.

use crate::parser::{Limits, Running, Stopped, Unjudged, receive, receive_json, receive_within, send, send_json, with_process, wrong};
use one_unit::limits::Run;
use one_unit::platforms::{Crate, Platforms, Source};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

/// What one process may take. The memory adds to a parse's, which may run beside it, and not to `repoRules()`'s (`turns.rs`).
/// simee's 2,813 sources (52 MiB) take 17 MiB and 0.34 s (`mek __parse` given its main's files, release build on a Mac, 2027-01-02).
pub const LIMITS: Limits = Limits { mib: 128, work: Duration::from_secs(10), wait: Duration::from_mins(1) };

/// The longest answer. One that is longer doesn't fit in a job's. simee's has 26 KB.
const MAX_SAID: u64 = 48 << 10;

/// The extensions `platforms` asks a [`Source`] for.
const SCANNED: [&str; 6] = ["rs", "c", "h", "cc", "cpp", "hpp"];

/// What differs: the crates by name, each with its reasons, and the tests of each as a nextest filterset.
pub(crate) type Differing = (Platforms, BTreeMap<String, String>);

/// A workspace, as `platforms` needs it.
#[derive(Debug, Default)]
pub(crate) struct Workspace {
    /// The text of `Cargo.lock`.
    pub(crate) lock: String,
    /// Each package's name, directory and manifest.
    pub(crate) packages: Vec<(String, String, String)>,
    /// Every file of the repository, each ended by a NUL.
    pub(crate) listing: String,
}

/// Some files, each with its path; an empty list after the last. A file that can't be read isn't there, and its crate counts.
type Batch = Vec<(String, Vec<u8>)>;

/// Gives the next of the sources.
pub(crate) type Next<'a> = dyn FnMut() -> Result<Batch, String> + 'a;

/// The files of `paths` (each with its blob id) that `platforms` will scan: a Rust, C or C++ file whose crate is
/// one of `packages`' directories. A file belongs to the deepest directory with a `Cargo.toml` above it, as in
/// one-unit, so a separate workspace's files are never read.
pub(crate) fn wanted<'a>(paths: &[(&'a str, &'a str)], packages: &[&str]) -> Vec<(&'a str, &'a str)> {
    let mut dirs = Dirs::default();
    for dir in paths.iter().filter_map(|(path, _)| path.strip_suffix("Cargo.toml")) {
        dirs.put(dir, false);
    }
    for dir in packages {
        dirs.put(dir, true);
    }
    let source = |path: &str| path.rsplit_once('.').is_some_and(|(_, ext)| SCANNED.contains(&ext));
    paths.iter().filter(|(path, _)| source(path) && dirs.in_package(path)).copied().collect()
}

/// The directories with a manifest, name by name from the root, so that a path is walked once however deep it is.
#[derive(Default)]
struct Dirs<'a> {
    /// Each directory by the one it is in, which is 0 for the root, and its name.
    within: HashMap<(usize, &'a str), usize>,
    /// Whether the directory is a package's, for those with a manifest.
    package: HashMap<usize, bool>,
}

impl<'a> Dirs<'a> {
    fn put(&mut self, dir: &'a str, package: bool) {
        let mut at = 0;
        for name in dir.split('/').filter(|name| !name.is_empty()) {
            let new = self.within.len().saturating_add(1);
            at = *self.within.entry((at, name)).or_insert(new);
        }
        self.package.insert(at, package);
    }

    /// Whether the deepest directory with a manifest above `path` is a package's.
    fn in_package(&self, path: &str) -> bool {
        let (mut at, mut package) = (0, self.package.get(&0));
        for name in path.rsplit_once('/').map_or("", |(dir, _)| dir).split('/') {
            let Some(&dir) = self.within.get(&(at, name)) else { break };
            at = dir;
            package = self.package.get(&at).or(package);
        }
        package == Some(&true)
    }
}

/// one-unit's answer on `workspace`, with each source scanned as it comes, while all of them are within `read`.
fn differing(workspace: &Workspace, next: &mut Next<'_>, read: &Run) -> Result<Differing, String> {
    let mut scans: HashMap<String, Source> = HashMap::new();
    let mut over = None;
    loop {
        let some = next()?;
        if some.is_empty() {
            break;
        }
        let bytes = some.iter().fold(0, |sum: usize, (_, bytes)| sum.saturating_add(bytes.len()));
        if let Err(why) = read.take(bytes) {
            // The rest is still taken, as the server sends all of it before it reads the answer.
            over = Some(why);
            continue;
        }
        let scanned = scan_all(&some);
        scans.extend(some.into_iter().map(|(path, _)| path).zip(scanned));
    }
    if let Some(over) = over {
        return Ok((Platforms::Everything(format!("the workspace's sources: a file {over}")), BTreeMap::new()));
    }
    let crates: Vec<Crate<'_>> = workspace.packages.iter().map(|(name, dir, manifest)| Crate { name, dir, manifest }).collect();
    let paths: Vec<&str> = workspace.listing.split_terminator('\0').collect();
    // A file it can't read, or one over a limit (`Source::over`), puts its crate in.
    let mut source = |path: &str| scans.get(path).cloned();
    let (on, against) = (&one_unit::cfg::AARCH64_MACOS, &one_unit::cfg::X86_64_LINUX);
    let platforms = one_unit::platforms::platforms(&workspace.lock, &crates, &paths, &mut source, on, against);
    let tests = one_unit::platforms::tests(&workspace.lock, &crates, &paths, &mut source, on, against).unwrap_or_default();
    Ok((platforms, tests))
}

/// [`Source::read`] of each file, on as many threads as there are cores, in order. A thread that panics ends the scan.
fn scan_all(files: &[(String, Vec<u8>)]) -> Vec<Source> {
    let one = |(path, bytes): &(String, Vec<u8>)| Source::read(path, &String::from_utf8_lossy(bytes));
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    if threads < 2 || files.len() < 4 {
        return files.iter().map(one).collect();
    }
    let chunk = files.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let workers: Vec<_> = files.chunks(chunk).map(|part| scope.spawn(move || part.iter().map(one).collect::<Vec<_>>())).collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
    })
}

fn said((platforms, tests): &Differing) -> Value {
    match platforms {
        Platforms::Crates(crates) => json!({"crates": crates, "tests": tests}),
        Platforms::Everything(why) => json!({"everything": why}),
    }
}

fn heard(mut said: Value) -> Result<Differing, Stopped> {
    if let Some(why) = said["refused"].as_str() {
        return Err(Stopped::Said(why.to_owned()));
    }
    if let Some(why) = said["everything"].as_str() {
        return Ok((Platforms::Everything(why.to_owned()), BTreeMap::new()));
    }
    let crates = serde_json::from_value(said["crates"].take()).map_err(io::Error::from)?;
    Ok((Platforms::Crates(crates), serde_json::from_value(said["tests"].take()).map_err(io::Error::from)?))
}

/// The process's side: `question` has the packages, and the lockfile, the listing and the sources follow it.
pub(crate) fn serve(question: &Value, from: &mut impl Read, out: &mut impl Write) -> io::Result<()> {
    let mut text = || String::from_utf8(receive(from)?).map_err(|_| wrong("not UTF-8"));
    let (lock, listing) = (text()?, text()?);
    let packages = serde_json::from_value(question["platforms"].clone())?;
    let mut next = || {
        let mut some = || -> io::Result<Batch> {
            let paths: Vec<String> = serde_json::from_value(receive_json(from)?)?;
            paths.into_iter().map(|path| Ok((path, receive(from)?))).collect()
        };
        some().map_err(|error| format!("mek's scan lost the server: {error}"))
    };
    let found = differing(&Workspace { lock, packages, listing }, &mut next, &Run::bytes());
    send_json(out, &found.as_ref().map_or_else(|why| json!({"refused": why}), said))?;
    out.flush()
}

/// The server's side of a question.
fn ask(
    workspace: &Workspace,
    next: &mut Next<'_>,
    sent: &std::cell::Cell<usize>,
    from: &mut impl Read,
    out: &mut impl Write,
) -> Result<Differing, Stopped> {
    send_json(out, &json!({"platforms": workspace.packages}))?;
    send(out, workspace.lock.as_bytes())?;
    send(out, workspace.listing.as_bytes())?;
    loop {
        let some = next().map_err(Stopped::Said)?;
        let paths: Vec<&String> = some.iter().map(|(path, _)| path).collect();
        send_json(out, &json!(paths))?;
        for (_, bytes) in &some {
            sent.set(sent.get().saturating_add(bytes.len()));
            send(out, bytes)?;
        }
        out.flush()?;
        if some.is_empty() {
            break;
        }
    }
    let length = receive_within(from, MAX_SAID);
    if length.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::InvalidData) {
        return Err(Stopped::Said("there is more that differs than mek keeps".to_owned()));
    }
    heard(serde_json::from_slice(&length?).map_err(io::Error::from)?)
}

/// What differs in `workspace`, by a process of `program`, or in this one without. Blocks.
pub(crate) fn platforms(
    program: Option<&Path>,
    limits: Limits,
    running: &Running,
    workspace: &Workspace,
    next: &mut Next<'_>,
) -> Result<Differing, Unjudged> {
    match program {
        Some(program) => with_process((program, limits, running), |from, out, sent| ask(workspace, next, sent, from, out)),
        None => differing(workspace, next, &Run::bytes()).map_err(Unjudged::Files),
    }
}

/// How many crates differ in a workspace of one, by a process of `program` with `limits`, for the e2e suite, which has the
/// binary: `files` times `some` of sources, each `text`.
#[cfg(any(test, feature = "fake"))]
pub fn platforms_by(program: &Path, limits: Limits, text: &str, (files, some): (usize, usize)) -> Result<usize, Unjudged> {
    let path = |n: usize| format!("a/src/f{n}.rs");
    let count = files.saturating_mul(some);
    let workspace = Workspace {
        lock: "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n".to_owned(),
        packages: vec![("a".to_owned(), "a".to_owned(), "[package]\nname = \"a\"\n".to_owned())],
        listing: (0..count).map(|n| path(n) + "\0").chain(["a/Cargo.toml\0".to_owned()]).collect(),
    };
    let mut given = 0usize;
    let mut next = || {
        let from = given;
        given = given.saturating_add(some).min(count);
        Ok((from..given).map(|n| (path(n), text.as_bytes().to_vec())).collect())
    };
    let (found, _) = platforms(Some(program), limits, &Running::default(), &workspace, &mut next)?;
    Ok(match found {
        Platforms::Crates(crates) => crates.len(),
        Platforms::Everything(_) => usize::MAX,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wanted_is_what_platforms_reads() {
        let paths = [
            ("Cargo.toml", "1"),
            ("crates/a/Cargo.toml", "2"),
            ("crates/a/src/lib.rs", "3"),
            ("crates/a/src/shim.c", "4"),
            ("crates/a/README.md", "5"),
            ("desktop/Cargo.toml", "6"),
            ("desktop/src/main.rs", "7"),
            ("scripts/x.rs", "8"),
        ];
        // The root is a virtual manifest: not a package, so `scripts/x.rs` belongs to no crate.
        assert_eq!(wanted(&paths, &["crates/a"]), [("crates/a/src/lib.rs", "3"), ("crates/a/src/shim.c", "4")]);
        assert_eq!(wanted(&paths, &["", "crates/a"]).len(), 3, "a root package has the files no other manifest has");
        let inside = [("a/Cargo.toml", "1"), ("a/b/c/Cargo.toml", "2"), ("a/b/x.rs", "3"), ("a/b/c/d/y.rs", "4"), ("ab/z.rs", "5")];
        assert_eq!(wanted(&inside, &["a"]), [("a/b/x.rs", "3")]);
        assert_eq!(wanted(&inside, &["a/b/c"]), [("a/b/c/d/y.rs", "4")]);
    }

    fn workspace() -> Workspace {
        let package = |name: &str, uses: &str| format!("[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n{uses}\n");
        let placed = |name: &str| (name.to_owned(), name.to_owned(), format!("[package]\nname = \"{name}\"\n"));
        Workspace {
            lock: format!("version = 4\n\n{}{}", package("a", "dependencies = [\n \"b\",\n]\n"), package("b", "")),
            packages: vec![placed("a"), placed("b")],
            listing: "a/Cargo.toml\0a/src/lib.rs\0b/Cargo.toml\0b/src/lib.rs\0".to_owned(),
        }
    }

    /// The sources one at a time.
    fn sources() -> impl FnMut() -> Result<Batch, String> {
        let mac = "#[cfg(target_os = \"macos\")]\nfn f() {}\n";
        let mut left = vec![("b/src/lib.rs", mac), ("a/src/lib.rs", "fn f() {}\n")];
        move || Ok(left.pop().map(|(path, text)| (path.to_owned(), text.into())).into_iter().collect())
    }

    /// What [`ask`] gets when the process is at the other end, on a thread.
    fn asked(next: &mut Next<'_>) -> Result<Differing, Stopped> {
        let ((mut theirs, mut out), (mut from, mut back)) = (io::pipe().expect("a pipe"), io::pipe().expect("a pipe"));
        std::thread::scope(|scope| {
            scope.spawn(move || serve(&receive_json(&mut theirs)?, &mut theirs, &mut back));
            let got = ask(&workspace(), next, &std::cell::Cell::new(0), &mut from, &mut out);
            drop(out);
            got
        })
    }

    #[test]
    fn the_answer_through_the_frames_is_the_one_without_them() {
        let here = differing(&workspace(), &mut sources(), &Run::bytes()).expect("an answer");
        let Ok(there) = asked(&mut sources()) else { panic!("no answer") };
        assert_eq!(there, here);
        let Platforms::Crates(crates) = here.0 else { panic!("{here:?}") };
        assert_eq!(crates.keys().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!((crates["a"][0].as_str(), here.1["a"].as_str()), ("uses b", "package(=a)"));
    }

    /// A process that doesn't start, or ends before its answer, gives none.
    #[test]
    fn without_a_process_there_is_no_answer() {
        let running = Running::default();
        let none = platforms(Some(Path::new("/nonexistent/mek")), LIMITS, &running, &workspace(), &mut sources());
        assert!(matches!(none, Err(Unjudged::Stopped(_))), "{none:?}");
        let early = ask(&workspace(), &mut sources(), &std::cell::Cell::new(0), &mut io::empty(), &mut io::sink());
        assert!(matches!(early, Err(Stopped::Broke(_))));
    }

    /// A source that isn't given puts its crate in, and one that can't be read ends the scan.
    #[test]
    fn a_source_that_is_missing_counts() {
        let (found, _) = differing(&workspace(), &mut || Ok(Vec::new()), &Run::bytes()).expect("an answer");
        assert!(matches!(&found, Platforms::Crates(crates) if crates.len() == 2), "{found:?}");
        let lost = asked(&mut || Err("the mirror is gone".to_owned()));
        assert!(matches!(lost, Err(Stopped::Said(why)) if why == "the mirror is gone"));
    }

    /// A source that one-unit doesn't scan for its size or depth can differ, whatever it says.
    #[test]
    fn a_source_over_a_limit_counts() {
        // Its one cfg says nothing of macOS; without any, one-unit doesn't look at the brackets.
        let deep = format!("#[cfg(target_os = \"linux\")]\nfn g() {{}}\n{}{}\n", "mod a { ".repeat(200), "}".repeat(200));
        let long = "//\n".repeat(6 << 20);
        for text in [deep, long] {
            let mut left = vec![("b/src/lib.rs", text), ("a/src/lib.rs", "fn f() {}\n".to_owned())];
            let mut next = || Ok(left.pop().map(|(path, text)| (path.to_owned(), text.into_bytes())).into_iter().collect());
            let (found, tests) = differing(&workspace(), &mut next, &Run::bytes()).expect("an answer");
            let Platforms::Crates(crates) = found else { panic!("{found:?}") };
            assert_eq!(crates.keys().collect::<Vec<_>>(), ["a", "b"]);
            assert!(crates["b"][0].contains("to scan"), "{crates:?}");
            assert_eq!(tests["b"], "package(=b)");
        }
    }

    /// Past the limit for all the sources together, every crate can differ, and every source is still taken.
    #[test]
    fn sources_over_the_limit_of_a_run_are_every_crate() {
        let read = Run::bytes();
        assert!(read.take(usize::MAX).is_err());
        let (mut given, mut sources) = (0, sources());
        let mut next = || {
            given += 1;
            sources()
        };
        let (found, tests) = differing(&workspace(), &mut next, &read).expect("an answer");
        assert!(matches!(&found, Platforms::Everything(why) if why.contains("too much to scan")), "{found:?}");
        assert_eq!((given, tests.len()), (3, 0));
    }
}
