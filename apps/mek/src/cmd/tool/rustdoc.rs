//! `mek tool rustdoc`: the lints `cargo doc` reports, without its output.
//!
//! `cargo doc --no-deps` renders every crate's HTML into one directory, and rustdoc takes a lock on it
//! (`target/doc/.lock`) for each crate: on a large workspace the crates wait for each other with the CPU idle
//! (auto-mobile-oss/simee: 1632 to 2056 s a pass). The check needs only the lints, so each `cargo doc` here runs
//! with [`WRAP_ENV`] set and `RUSTDOC` naming this binary, and for each crate [`wrap`] runs rustdoc itself:
//!
//! - **No output, no lock.** `--output-format json --emit=dep-info=<file>`: rustdoc resolves every link and checks
//!   every doc comment, the lints run, and nothing is rendered or written to a shared directory.
//! - **Both lint sets.** Once as cargo asked, once more with `--document-private-items`, the two at the same time:
//!   private items' docs are linted only by the second, and the first words some lints differently (the
//!   `private_intra_doc_links` note). A diagnostic both report is printed once.
//! - **Reuse.** A crate that passed is recorded, one record for each set of rustdoc's arguments (the target, the
//!   features, the `--cfg`s), under a state of the toolchain, those arguments, the contents of the crates it was given
//!   and of every file of its package ([`package_files`]), with every file and environment variable it read (rustdoc's
//!   dep-info). It answers at once while all of them are as they were, even when a checkout has made every mtime
//!   new, which is all cargo looks at. The package's files are in the state because a proc macro can read a file
//!   without telling rustdoc, and then dep-info doesn't name it.
//! - **Only the record answers for a crate.** cargo calls a crate fresh when its sources' mtimes and
//!   `RUSTDOCFLAGS` are those of the last `cargo doc` there, whichever program that ran: after `docs()` it would
//!   start no rustdoc here, and nobody would have read the private items. So each run's flags hold an id of its own
//!   ([`RUN_FLAG`]), no crate is fresh to cargo, and [`wrap`] decides for every one.
//!
//! cargo runs the crates in parallel, as its jobs allow, and runs only the crates `-p` names.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::SystemTime;

use anyhow::{Context as _, bail, ensure};
use mek_core::idgen::IdGen as _;
use serde_json::Value;

use super::{exit_of, process};

/// The environment variable that makes `mek` act as `rustdoc` for cargo, set only on the command of each `mek tool
/// rustdoc` run. With a `cfg` that command is `mek tool with-cfg`, which hands it on to cargo ([`wrapper`]).
pub(crate) const WRAP_ENV: &str = "MEK_RUSTDOC_WRAPPER";

/// The start of the flag that differs in each run, `--cfg=mek_rustdoc_run="<id>"`, so cargo asks the wrapper about
/// every crate. [`wrap`] takes it out: rustdoc never sees it and a record's key doesn't hold it.
const RUN_FLAG: &str = "--cfg=mek_rustdoc_run=";

/// Bumped when what a record means changes, so older ones are never read.
const RECORD_VERSION: &str = "3";

/// `mek tool rustdoc --run`: for each, `{"label": "...", "argv": ["cargo", "doc", ...], "env": {"NAME": "value"},
/// "cfg": ["name"]}`, the last the `--cfg`s that rustdoc gets (cargo gives them to the compiler and not to rustdoc).
/// All run, one after another, and any that fails fails the command.
pub(super) fn lint(runs: &[String]) -> anyhow::Result<i32> {
    let exe = std::env::current_exe().context("finding mek's own path")?;
    let ids = mek_core::idgen::Random::default();
    let mut failed = Vec::new();
    for run in runs {
        let run: Value = serde_json::from_str(run).with_context(|| format!("--run {run:.200} is not JSON"))?;
        let label = run.get("label").and_then(Value::as_str).context("a run's `label`")?;
        let argv = strings(run.get("argv")).context("a run's `argv` is a list of strings")?;
        let (program, args) = argv.split_first().context("a run's `argv` is empty")?;
        println!("mek tool rustdoc: {label}");
        let mut cargo = process(program);
        cargo.args(args);
        if let Some(env) = run.get("env").and_then(Value::as_object) {
            for (name, value) in env {
                cargo.env(name, value.as_str().context("a run's `env` values are strings")?);
            }
        }
        // Last, so nothing in `env` replaces them.
        // cargo reads the encoded form before any other, and it can't be split on a space.
        let cfg = run.get("cfg").map_or_else(|| Some(Vec::new()), |cfg| strings(Some(cfg)));
        let cfg = cfg.context("a run's `cfg` is a list of strings")?;
        let mut flags = vec!["-D".to_owned(), "warnings".to_owned()];
        flags.extend(cfg.into_iter().flat_map(|c| ["--cfg".to_owned(), c]));
        flags.push(format!("{RUN_FLAG}\"{}\"", ids.next_id()));
        let flags = flags.join("\u{1f}");
        cargo.env("RUSTDOC", &exe).env(WRAP_ENV, "1").env("CARGO_ENCODED_RUSTDOCFLAGS", flags);
        let status = cargo.stdin(Stdio::null()).status().with_context(|| format!("running {program}"))?;
        if exit_of(status) != 0 {
            println!("mek tool rustdoc: {label}: the documentation has errors above");
            failed.push(label.to_owned());
        }
    }
    if failed.is_empty() {
        println!("mek tool rustdoc: {} {} clean", runs.len(), if runs.len() == 1 { "run" } else { "runs" });
        return Ok(0);
    }
    println!("mek tool rustdoc: failed: {}", failed.join("; "));
    Ok(1)
}

fn strings(value: Option<&Value>) -> Option<Vec<String>> {
    value?.as_array()?.iter().map(|v| v.as_str().map(str::to_owned)).collect()
}

/// What `mek` does when cargo runs it as `rustdoc`; `None` when it isn't: no [`WRAP_ENV`], or a command of mek's own
/// with it (`mek tool with-cfg`), told apart by `tool`, which cargo never gives `rustdoc`.
pub(crate) fn wrapper() -> Option<u8> {
    std::env::var_os(WRAP_ENV)?;
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "tool") {
        return None;
    }
    let code = match asked(&args) {
        Asked::Crate(args) => wrap(&args),
        Asked::Version => real(&args).status().map(exit_of).map_err(anyhow::Error::from),
        Asked::Unknown => Err(anyhow::anyhow!("cargo ran rustdoc in a way mek doesn't know, so nothing was checked: {args:.500?}")),
    };
    Some(match code {
        Ok(code) => u8::try_from(code).unwrap_or(1),
        Err(error) => {
            eprintln!("mek tool rustdoc: {error:#}");
            2
        }
    })
}

/// What cargo wants of rustdoc.
#[derive(Debug, PartialEq, Eq)]
enum Asked {
    /// A crate's documentation, with the arguments but for [`RUN_FLAG`]'s.
    Crate(Vec<String>),
    /// `rustdoc -vV`.
    Version,
    /// Anything else, such as arguments in a file (`@path`, which cargo falls back to when they are too long): passing
    /// it on would document a crate without its lints in both sets, and pass.
    Unknown,
}

fn asked(args: &[OsString]) -> Asked {
    let Some(text) = args.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<String>>>() else {
        return Asked::Unknown;
    };
    if text.iter().any(|a| a == "--crate-name") {
        return Asked::Crate(text.into_iter().filter(|a| !a.starts_with(RUN_FLAG)).collect());
    }
    let version = |a: &String| matches!(a.as_str(), "-vV" | "-V" | "--version" | "-v" | "--verbose");
    if !text.is_empty() && text.iter().all(version) { Asked::Version } else { Asked::Unknown }
}

/// The real rustdoc, without this wrapper's variable so nothing it starts is a wrapper too.
fn real(args: &[OsString]) -> std::process::Command {
    let mut rustdoc = process("rustdoc");
    rustdoc.args(args).env_remove(WRAP_ENV).stdin(Stdio::null());
    rustdoc
}

/// How one `rustdoc` ended.
struct Pass {
    code: i32,
    stdout: String,
    stderr: String,
}

/// One crate: its lints in both sets, or the record that it passed.
fn wrap(args: &[String]) -> anyhow::Result<i32> {
    let out = out_dir(args);
    let version = {
        let out = real(&[OsString::from("-vV")]).output().context("running rustdoc")?;
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // Without the package's files there is no telling what a file changed, so nothing is reused or recorded.
    let package = std::env::var_os("CARGO_MANIFEST_DIR").and_then(|dir| package_files(Path::new(&dir), out.as_deref()));
    let cache = out.as_deref().and_then(Path::parent).map(|dir| dir.join("mek-rustdoc")).filter(|_| package.is_some());
    let slot = fingerprint(args, &version, false);
    let state = package.as_ref().map(|package| state(&fingerprint(args, &version, true), package));
    if let (Some(cache), Some(state)) = (&cache, &state)
        && fresh(&cache.join(&slot), state)
    {
        return Ok(0);
    }
    let scratch = |name: &str| cache.as_ref().map(|dir| dir.join(format!("scratch-{slot}-{name}")));
    let depfile = scratch("plain.d");
    if let Some(dir) = &cache {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    // Made new before rustdoc reads anything: no earlier run's is taken for this one's, and its mtime is when the
    // reading began, by the file system's own clock.
    let started = depfile.as_deref().and_then(|file| {
        std::fs::write(file, "").ok()?;
        std::fs::metadata(file).ok()?.modified().ok()
    });
    let private = args.iter().any(|a| a == "--document-private-items");
    let (plain, with_private) = std::thread::scope(|scope| {
        let one = scope.spawn(|| pass(args, scratch("plain").as_deref(), depfile.as_deref(), false));
        let two = (!private).then(|| scope.spawn(|| pass(args, scratch("private").as_deref(), None, true)));
        let one = one.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a rustdoc thread panicked")));
        let two = two.map(|t| t.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a rustdoc thread panicked"))));
        (one, two)
    });
    for dir in ["plain", "private"] {
        if let Some(dir) = scratch(dir) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    let done = plain.and_then(|plain| Ok((plain, with_private.transpose()?))).map(|(plain, with_private)| {
        let passes: Vec<&Pass> = std::iter::once(&plain).chain(with_private.as_ref()).collect();
        let (stdout, stderr) = merge(&passes);
        print!("{stdout}");
        eprint!("{stderr}");
        let code = passes.iter().map(|p| p.code).find(|c| *c != 0).unwrap_or(0);
        if code == 0
            && let (Some(cache), Some(depfile), Some(started), Some(state), Some(package)) = (&cache, &depfile, started, &state, &package)
        {
            // A record that can't be written only means the next run lints this crate again.
            let _ = record(&cache.join(&slot), depfile, started, state, &package.files);
        }
        code
    });
    if let Some(depfile) = &depfile {
        // Whatever happened: a crate that failed would leave it until its slot is used again.
        let _ = std::fs::remove_file(depfile);
    }
    done
}

/// The directory cargo gave rustdoc for its HTML.
fn out_dir(args: &[String]) -> Option<PathBuf> {
    let at = args.iter().position(|a| a == "-o" || a == "--out-dir")?;
    args.get(at.checked_add(1)?).map(PathBuf::from)
}

/// rustdoc's arguments for one pass: cargo's, with the output elsewhere and nothing rendered.
fn pass_args(args: &[String], out: Option<&Path>, depfile: Option<&Path>, private: bool) -> Vec<String> {
    let mut given = Vec::with_capacity(args.len().saturating_add(8));
    let mut skip = false;
    for arg in args {
        if std::mem::take(&mut skip) {
            continue;
        }
        if arg == "-o" || arg == "--out-dir" {
            skip = true;
        } else {
            given.push(arg.clone());
        }
    }
    given.extend(["-Zunstable-options", "--output-format", "json"].map(str::to_owned));
    // With only dep-info to emit, rustdoc still checks everything and writes nothing else.
    given.push(match depfile {
        Some(file) => format!("--emit=dep-info={}", file.display()),
        None => "--emit=dep-info=/dev/null".to_owned(),
    });
    if let Some(out) = out {
        given.extend(["-o".to_owned(), out.display().to_string()]);
    }
    if private {
        given.push("--document-private-items".to_owned());
    }
    given
}

fn pass(args: &[String], out: Option<&Path>, depfile: Option<&Path>, private: bool) -> anyhow::Result<Pass> {
    let argv: Vec<OsString> = pass_args(args, out, depfile, private).into_iter().map(OsString::from).collect();
    // Flags that aren't stable, on the stable toolchain the repository pins.
    let out = real(&argv).env("RUSTC_BOOTSTRAP", "1").output().context("running rustdoc")?;
    Ok(Pass {
        code: exit_of(out.status),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// What a diagnostic is, for printing it once: its lint (or message) and where it points.
fn identity(line: &str) -> Option<(String, String)> {
    let diagnostic: Value = serde_json::from_str(line).ok()?;
    let message = diagnostic.get("message")?.as_str()?;
    diagnostic.get("level")?;
    let code = diagnostic.pointer("/code/code").and_then(Value::as_str).unwrap_or(message);
    let spans = diagnostic.get("spans").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let primary: Vec<String> = spans
        .iter()
        .filter(|s| s.get("is_primary").and_then(Value::as_bool).unwrap_or(false))
        .map(|s| format!("{}:{}:{}", s["file_name"].as_str().unwrap_or(""), s["byte_start"], s["byte_end"]))
        .collect();
    Some((code.to_owned(), primary.join(",")))
}

/// Whether `line` is rustc's closing count (`aborting due to 3 previous errors`, `5 warnings emitted`), which the
/// merged output says once.
fn is_count(line: &str) -> bool {
    let Ok(diagnostic) = serde_json::from_str::<Value>(line) else { return false };
    let spans = diagnostic.get("spans").and_then(Value::as_array).is_some_and(Vec::is_empty);
    let message = diagnostic.get("message").and_then(Value::as_str).unwrap_or("");
    spans
        && diagnostic.pointer("/code/code").is_none_or(Value::is_null)
        && (message.starts_with("aborting due to ") || message.ends_with(" emitted"))
}

/// The passes' output as one: each line once (a diagnostic once however each pass worded it), the first pass's
/// first, and one count of the errors at the end.
fn merge(passes: &[&Pass]) -> (String, String) {
    let mut seen = std::collections::BTreeSet::new();
    let mut stdout = String::new();
    for line in passes.iter().flat_map(|p| p.stdout.lines()) {
        if seen.insert(line.to_owned()) {
            stdout.push_str(line);
            stdout.push('\n');
        }
    }
    let mut stderr = String::new();
    let mut errors = 0usize;
    for line in passes.iter().flat_map(|p| p.stderr.lines()) {
        if is_count(line) {
            continue;
        }
        let new = match identity(line) {
            Some(who) => seen.insert(format!("{}\0{}", who.0, who.1)),
            None => seen.insert(line.to_owned()),
        };
        if new {
            if serde_json::from_str::<Value>(line).is_ok_and(|d| d.get("level").and_then(Value::as_str) == Some("error")) {
                errors = errors.saturating_add(1);
            }
            stderr.push_str(line);
            stderr.push('\n');
        }
    }
    if errors > 0 {
        let message = format!("aborting due to {errors} previous error{}", if errors == 1 { "" } else { "s" });
        let count = serde_json::json!({
            "$message_type": "diagnostic",
            "message": message,
            "code": null,
            "level": "error",
            "spans": [],
            "children": [],
            "rendered": format!("error: {message}\n\n"),
        });
        stderr.push_str(&count.to_string());
        stderr.push('\n');
    }
    (stdout, stderr)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The SHA-256 of a regular file's bytes, or `None` when it isn't one or can't be read.
fn hash_file(path: &Path) -> Option<String> {
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(hex(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref()))
}

/// What names a crate's record: the toolchain and mek's own version, and rustdoc's arguments but where it writes and
/// where it looks (`-o`, `-L`), with the name of each `--extern` and, when `contents`, the bytes of the file it names,
/// since cargo's file names say which build it is, not what it holds. A crate has one record for each set of
/// arguments, so the host's and a target's are both kept, and a new state replaces the old one.
fn fingerprint(args: &[String], toolchain: &str, contents: bool) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut part = |text: &str| {
        ctx.update(text.as_bytes());
        ctx.update(b"\0");
    };
    part(RECORD_VERSION);
    part(env!("CARGO_PKG_VERSION"));
    part(toolchain);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-o" | "--out-dir" | "-L" => {
                rest.next();
            }
            "--extern" => {
                let given = rest.next().map_or("", String::as_str);
                match given.split_once('=') {
                    Some((name, path)) => {
                        part(name);
                        if contents {
                            part(&hash_file(Path::new(path)).unwrap_or_else(|| "missing".to_owned()));
                        }
                    }
                    None => part(given),
                }
            }
            joined if joined.starts_with("-L") || (joined.starts_with("-o") && joined.len() > 2) => {}
            other => part(other),
        }
    }
    hex(ctx.finish().as_ref())
}

/// What a record answers for: the arguments with what the dependencies hold, and the package's files.
fn state(fingerprint: &str, package: &Package) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(fingerprint.as_bytes());
    ctx.update(b"\0");
    ctx.update(package.digest.as_bytes());
    hex(ctx.finish().as_ref())
}

/// The files of a package, and what they hold.
struct Package {
    /// Each entry that is there, as a path (a link too).
    files: Vec<PathBuf>,
    /// The SHA-256 over every file's path and bytes.
    digest: String,
}

/// The files of the package in `dir`, the ones cargo and git say it has: those git tracks and those it doesn't but
/// would not ignore (`git ls-files --cached --others --exclude-standard`), or, with no repository to ask, every file but
/// `.git` and the package's own `target/`. Never the cargo target directory (`target`'s root: where `CACHEDIR.TAG` is,
/// above `out`, unless it holds the package) nor a nested package's, as cargo says: a directory below `dir` with a
/// `Cargo.toml` of its own. `None`, so no record and a run again, when anything can't be listed and hashed file by file
/// (see `digest_entry`), or the list lacks the package's `Cargo.toml`.
fn package_files(dir: &Path, out: Option<&Path>) -> Option<Package> {
    let dir = std::fs::canonicalize(dir).ok()?;
    let target = out.and_then(|out| out.ancestors().find(|a| a.join("CACHEDIR.TAG").is_file())).and_then(|t| std::fs::canonicalize(t).ok());
    // A tag above the package is not the target directory's: cargo adds none to a directory that existed.
    let target = target.filter(|t| !dir.starts_with(t));
    let walked = || {
        let mut found = Vec::new();
        walk(&dir, Path::new(""), &mut found).ok()?;
        Some(found)
    };
    // git's list is trusted when it names the package's own `Cargo.toml`: an empty one is a directory an outer
    // repository ignores. A submodule is a directory in it, and its files are walked.
    let listed = match git_files(&dir) {
        Some(listed) if listed.iter().any(|f| f == Path::new("Cargo.toml")) => {
            let mut all = Vec::new();
            for relative in listed {
                if std::fs::symlink_metadata(dir.join(&relative)).is_ok_and(|m| m.is_dir()) {
                    walk(&dir, &relative, &mut all).ok()?;
                } else {
                    all.push(relative);
                }
            }
            all
        }
        _ => walked()?,
    };
    let mut nested: BTreeMap<PathBuf, bool> = BTreeMap::new();
    let mut files = BTreeSet::new();
    for relative in listed {
        let owned = relative.parent().is_some_and(|parent| {
            parent
                .ancestors()
                .filter(|a| !a.as_os_str().is_empty())
                .any(|a| *nested.entry(a.to_owned()).or_insert_with(|| dir.join(a).join("Cargo.toml").exists()))
        });
        let path = dir.join(&relative);
        if !owned && !target.as_ref().is_some_and(|t| path.starts_with(t)) && std::fs::symlink_metadata(&path).is_ok() {
            files.insert(relative);
        }
    }
    // Whatever can't be listed and hashed file by file, here and in `digest_entry`, is `None`: no record, run again.
    if !files.contains(Path::new("Cargo.toml")) {
        return None;
    }
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for relative in &files {
        ctx.update(relative.to_string_lossy().as_bytes());
        ctx.update(b"\0");
        digest_entry(&mut ctx, &dir, &files, &dir.join(relative))?;
        ctx.update(b"\0");
    }
    let files = files.into_iter().map(|f| dir.join(f)).collect();
    Some(Package { files, digest: hex(ctx.finish().as_ref()) })
}

/// Adds what an entry of the package holds to `ctx`: a regular file's bytes. A symlink is its own text, where it leads
/// to (inside the package, as a path) and what it leads to: a file's bytes, or a directory's files, every one of them
/// in `files`, so that a directory with a nested package's, an ignored or a target's files is `None`, as is one outside
/// the package. A link that is dangling or loops is its text alone. A pipe, a device or a socket, a read that fails:
/// `None`, since they can't be hashed (and reading some would never end).
fn digest_entry(ctx: &mut ring::digest::Context, dir: &Path, files: &BTreeSet<PathBuf>, path: &Path) -> Option<()> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.is_file() {
        return digest_bytes(ctx, path);
    }
    if !meta.file_type().is_symlink() {
        return None;
    }
    ctx.update(b"link:");
    ctx.update(std::fs::read_link(path).ok()?.to_string_lossy().as_bytes());
    ctx.update(b"\0");
    let Ok(real) = std::fs::canonicalize(path) else {
        ctx.update(b"unresolved");
        return Some(());
    };
    let metadata = std::fs::metadata(&real).ok()?;
    if metadata.is_dir() {
        let inside = real.strip_prefix(dir).ok()?;
        ctx.update(inside.to_string_lossy().as_bytes());
        ctx.update(b"\0");
        return listed(dir, files, &real).then_some(());
    }
    if let Ok(inside) = real.strip_prefix(dir) {
        ctx.update(inside.to_string_lossy().as_bytes());
        ctx.update(b"\0");
    }
    digest_bytes(ctx, &real)
}

/// Whether every entry below `directory` (links are entries, not followed) is one of the package's `files`.
fn listed(dir: &Path, files: &BTreeSet<PathBuf>, directory: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else { return false };
    entries.into_iter().all(|entry| {
        let Ok(entry) = entry else { return false };
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => listed(dir, files, &path),
            Ok(_) => path.strip_prefix(dir).is_ok_and(|relative| files.contains(relative)),
            Err(_) => false,
        }
    })
}

/// A regular file's bytes into `ctx`; `None` for anything else, which `open` could wait on for ever.
fn digest_bytes(ctx: &mut ring::digest::Context, path: &Path) -> Option<()> {
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut buffer = vec![0u8; 64 << 10];
    loop {
        match std::io::Read::read(&mut file, &mut buffer).ok()? {
            0 => return Some(()),
            n => ctx.update(buffer.get(..n)?),
        }
    }
}

/// Paths below `dir`, relative to it, that git tracks or would not ignore; `None` outside a repository or without git.
fn git_files(dir: &Path) -> Option<Vec<PathBuf>> {
    let out = process("git")
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    Some(text.split('\0').filter(|p| !p.is_empty()).map(PathBuf::from).collect())
}

/// Every file below `dir/relative` but `.git` and a top-level `target`, with no repository to ask what is ignored.
fn walk(dir: &Path, relative: &Path, found: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if entry.file_name() == ".git" || (relative.as_os_str().is_empty() && entry.file_name() == "target") {
                continue;
            }
            walk(dir, &path, found)?;
        } else {
            found.push(path);
        }
    }
    Ok(())
}

/// The files and environment variables a record says the crate read, with what they held. None is kept when that isn't
/// known: rustdoc named no file, or one was written since `started`, perhaps after rustdoc read it.
/// Nor is one kept when a file of the package was written then, as `state` was made before.
fn record(path: &Path, depfile: &Path, started: SystemTime, state: &str, package: &[PathBuf]) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(depfile).context("reading rustdoc's dep-info")?;
    let (files, env) = parse_depfile(&text);
    ensure!(!files.is_empty(), "rustdoc's dep-info names no file");
    let mut hashes = BTreeMap::new();
    for file in files {
        // The bytes first, then the mtime: a write between the two is seen, and a write after the bytes were read
        // can't be taken for the ones rustdoc read.
        let Some(hash) = hash_file(Path::new(&file)) else { bail!("{file} was read and can't be hashed") };
        let written = std::fs::metadata(&file).and_then(|m| m.modified()).with_context(|| format!("reading {file}"))?;
        ensure!(written < started, "{file} was written while rustdoc ran");
        hashes.insert(file, Value::from(hash));
    }
    for file in package {
        // A link's own time, and its target's when that is a file: both are read.
        let own = std::fs::symlink_metadata(file).with_context(|| format!("reading {}", file.display()))?;
        let mut times = vec![own.modified().with_context(|| format!("reading {}", file.display()))?];
        if own.file_type().is_symlink() {
            times.extend(std::fs::metadata(file).ok().filter(std::fs::Metadata::is_file).and_then(|m| m.modified().ok()));
        }
        ensure!(times.iter().all(|t| *t < started), "{} was written while rustdoc ran", file.display());
    }
    let record = serde_json::json!({ "state": state, "files": hashes, "env": env });
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temp, record.to_string()).context("writing the record")?;
    std::fs::rename(&temp, path).inspect_err(|_| drop(std::fs::remove_file(&temp))).context("keeping the record")?;
    Ok(())
}

/// Whether a record exists for `state` and everything it names is as it was.
fn fresh(path: &Path, state: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    let Ok(record) = serde_json::from_str::<Value>(&text) else { return false };
    if record.get("state").and_then(Value::as_str) != Some(state) {
        return false;
    }
    let files = record.get("files").and_then(Value::as_object);
    let env = record.get("env").and_then(Value::as_object);
    let (Some(files), Some(env)) = (files, env) else { return false };
    files.iter().all(|(file, hash)| hash.as_str().is_some_and(|hash| hash_file(Path::new(file)).as_deref() == Some(hash)))
        && env.iter().all(|(name, value)| std::env::var(name).ok().as_deref() == value.as_str())
}

/// A Makefile dep-info as rustc writes it: `target: file file ...` (a space in a name as `\ `), a line `file:` for
/// each, and `# env-dep:NAME=value` for each variable the crate read (without `=value` when it was not set).
fn parse_depfile(text: &str) -> (Vec<String>, BTreeMap<String, Value>) {
    let mut files = Vec::new();
    let mut env = BTreeMap::new();
    for line in text.lines() {
        if let Some(var) = line.strip_prefix("# env-dep:") {
            match var.split_once('=') {
                Some((name, value)) => env.insert(name.to_owned(), Value::from(value)),
                None => env.insert(var.to_owned(), Value::Null),
            };
        } else if files.is_empty()
            && let Some((_, deps)) = line.split_once(": ")
        {
            let mut current = String::new();
            let mut chars = deps.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '\\' if chars.peek() == Some(&' ') => {
                        current.push(' ');
                        chars.next();
                    }
                    ' ' => {
                        if !current.is_empty() {
                            files.push(std::mem::take(&mut current));
                        }
                    }
                    c => current.push(c),
                }
            }
            if !current.is_empty() {
                files.push(current);
            }
        }
    }
    (files, env)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostic(level: &str, code: &str, start: u32, message: &str) -> String {
        serde_json::json!({
            "message": message,
            "code": {"code": code, "explanation": null},
            "level": level,
            "spans": [{"file_name": "src/lib.rs", "byte_start": start, "byte_end": start + 3, "is_primary": true}],
            "children": [],
            "rendered": format!("{level}: {message}\n"),
        })
        .to_string()
    }

    fn pass_with(code: i32, lines: &[String]) -> Pass {
        Pass { code, stdout: String::new(), stderr: lines.iter().map(|l| format!("{l}\n")).collect() }
    }

    #[test]
    fn a_diagnostic_both_passes_report_is_printed_once_and_a_private_only_one_is_kept() {
        let link = diagnostic("error", "rustdoc::private_intra_doc_links", 10, "links to private item `A`");
        let link_private = diagnostic("error", "rustdoc::private_intra_doc_links", 10, "links to private item `A` (worded again)");
        let html = diagnostic("error", "rustdoc::invalid_html_tags", 40, "unclosed HTML tag `b`");
        let count = r#"{"message":"aborting due to 1 previous error","code":null,"level":"error","spans":[],"children":[],"rendered":"x"}"#;
        let plain = pass_with(1, &[link.clone(), count.to_owned()]);
        let private = pass_with(1, &[link_private, html.clone(), count.to_owned()]);
        let (_, stderr) = merge(&[&plain, &private]);
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 3, "{stderr}");
        assert_eq!(lines[0], link, "the first pass's wording stays");
        assert_eq!(lines[1], html);
        assert!(lines[2].contains("aborting due to 2 previous errors"), "{}", lines[2]);
    }

    #[test]
    fn two_lints_at_one_place_or_one_lint_in_two_places_are_two_diagnostics() {
        let a = diagnostic("error", "rustdoc::bare_urls", 1, "a");
        let b = diagnostic("error", "rustdoc::bare_urls", 9, "a");
        let c = diagnostic("error", "rustdoc::invalid_html_tags", 1, "a");
        let (_, stderr) = merge(&[&pass_with(1, &[a, b, c])]);
        assert_eq!(stderr.lines().count(), 4, "{stderr}");
    }

    #[test]
    fn a_clean_run_says_nothing_and_lines_that_are_not_diagnostics_pass_once() {
        let note = r#"{"artifact":"a.json","emit":"metadata"}"#.to_owned();
        let (_, stderr) = merge(&[&pass_with(0, std::slice::from_ref(&note)), &pass_with(0, std::slice::from_ref(&note))]);
        assert_eq!(stderr, format!("{note}\n"));
        assert_eq!(merge(&[&pass_with(0, &[])]), (String::new(), String::new()));
    }

    #[test]
    fn a_pass_writes_nothing_and_checks_everything() {
        let args: Vec<String> =
            ["--edition=2024", "--crate-name", "a", "src/lib.rs", "-o", "/t/doc", "-L", "dependency=/t/deps", "--cfg", "x"]
                .map(str::to_owned)
                .to_vec();
        let plain = pass_args(&args, Some(Path::new("/t/mek-rustdoc/s")), Some(Path::new("/t/s.d")), false);
        assert_eq!(plain.iter().filter(|a| *a == "-o").count(), 1);
        assert!(!plain.contains(&"/t/doc".to_owned()), "{plain:?}");
        assert!(plain.contains(&"--emit=dep-info=/t/s.d".to_owned()) && plain.contains(&"json".to_owned()), "{plain:?}");
        assert!(!plain.contains(&"--document-private-items".to_owned()));
        assert!(plain.contains(&"dependency=/t/deps".to_owned()), "-L stays, the dependencies are looked for there");
        let private = pass_args(&args, None, None, true);
        assert!(private.contains(&"--document-private-items".to_owned()) && !private.contains(&"-o".to_owned()), "{private:?}");
    }

    #[test]
    fn the_fingerprint_follows_what_rustdoc_reads_not_where_it_writes_or_looks() {
        let scratch = mek_testkit::Scratch::new("rustdoc-key");
        let lib = scratch.join("libb.rmeta");
        std::fs::write(&lib, b"one").expect("write");
        let extern_arg = format!("b={}", lib.display());
        let args = |out: &str, deps: &str, extern_arg: &str| -> Vec<String> {
            ["--crate-name", "a", "-o", out, "-L", deps, "--extern", extern_arg, "--cfg", "x"].map(str::to_owned).to_vec()
        };
        let key = |args: &[String], toolchain: &str| fingerprint(args, toolchain, true);
        let base = key(&args("/t/doc", "dependency=/t/deps", &extern_arg), "rustdoc 1");
        assert_eq!(base, key(&args("/u/doc", "dependency=/u/deps", &extern_arg), "rustdoc 1"));
        assert_ne!(base, key(&args("/t/doc", "dependency=/t/deps", &extern_arg), "rustdoc 2"), "the toolchain");
        let mut cfg = args("/t/doc", "dependency=/t/deps", &extern_arg);
        cfg.pop();
        cfg.push("y".to_owned());
        assert_ne!(base, key(&cfg, "rustdoc 1"), "a flag, such as a --cfg");
        assert_ne!(
            fingerprint(&cfg, "rustdoc 1", false),
            fingerprint(&args("/t/doc", "x", &extern_arg), "rustdoc 1", false),
            "a record of its own"
        );
        std::fs::write(&lib, b"two").expect("write");
        assert_ne!(base, key(&args("/t/doc", "dependency=/t/deps", &extern_arg), "rustdoc 1"), "what a dependency holds");
        let (one, two) = (args("/t/doc", "dependency=/t/deps", &extern_arg), args("/t/doc", "dependency=/t/deps", "b=/elsewhere"));
        assert_eq!(fingerprint(&one, "rustdoc 1", false), fingerprint(&two, "rustdoc 1", false), "the slot holds no bytes");
    }

    #[test]
    fn dep_info_names_the_files_and_variables_a_crate_read() {
        let text =
            "/t/a.json: src/lib.rs src/my\\ mod.rs\n\nsrc/lib.rs:\nsrc/my\\ mod.rs:\n# env-dep:CARGO_PKG_NAME=a\n# env-dep:UNSET_ONE\n";
        let (files, env) = parse_depfile(text);
        assert_eq!(files, ["src/lib.rs", "src/my mod.rs"]);
        assert_eq!(env.get("CARGO_PKG_NAME"), Some(&Value::from("a")));
        assert_eq!(env.get("UNSET_ONE"), Some(&Value::Null));
    }

    #[test]
    fn a_record_holds_until_a_file_or_a_variable_it_read_changes() {
        let scratch = mek_testkit::Scratch::new("rustdoc-record");
        let source = scratch.join("lib.rs");
        std::fs::write(&source, "//! one").expect("write");
        let depfile = scratch.join("a.d");
        std::fs::write(&depfile, format!("x: {0}\n\n{0}:\n# env-dep:MEK_RUSTDOC_TEST_UNSET\n", source.display())).expect("write");
        let written = std::fs::metadata(&source).and_then(|m| m.modified()).expect("mtime");
        let after = written + std::time::Duration::from_secs(1);
        let at = scratch.join("record");
        assert!(!fresh(&at, "s"), "no record");
        assert!(record(&at, &depfile, written, "s", &[]).is_err() && !fresh(&at, "s"), "written as rustdoc ran: what it read isn't known");
        let other = scratch.join("other.rs");
        std::fs::write(&other, "x").expect("write");
        let other_written = std::fs::metadata(&other).and_then(|m| m.modified()).expect("mtime");
        assert!(
            record(&at, &depfile, other_written, "s", std::slice::from_ref(&other)).is_err(),
            "a file of the package written as it ran"
        );
        // A link's own time counts, not only its target's.
        let old = scratch.join("old");
        std::fs::write(&old, "x").expect("write");
        let long_ago = written - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&old).and_then(|f| f.set_modified(long_ago)).expect("set mtime");
        let link = scratch.join("link");
        std::os::unix::fs::symlink(&old, &link).expect("symlink");
        let link_written = std::fs::symlink_metadata(&link).and_then(|m| m.modified()).expect("mtime");
        assert!(
            record(&at, &depfile, link_written, "s", std::slice::from_ref(&link)).is_err(),
            "a link written as it ran, its target long before"
        );
        record(&at, &depfile, after, "s", &[other]).expect("record");
        assert!(fresh(&at, "s"));
        assert!(!fresh(&at, "t"), "another state");
        std::fs::write(&source, "//! two").expect("write");
        assert!(!fresh(&at, "s"), "a file changed");
        std::fs::write(&source, "//! one").expect("write");
        assert!(fresh(&at, "s"), "and changed back");
        std::fs::remove_file(&source).expect("remove");
        assert!(!fresh(&at, "s"), "a file is gone");

        // Dep-info that names nothing would hold for ever.
        std::fs::write(&depfile, "").expect("write");
        let empty = scratch.join("empty");
        assert!(record(&empty, &depfile, after, "s", &[]).is_err() && !fresh(&empty, "s"));
    }

    #[test]
    fn a_package_is_every_file_below_its_manifest_but_a_nested_package_and_the_target() {
        let scratch = mek_testkit::Scratch::new("rustdoc-package");
        let dir = scratch.join("a");
        let write = |name: &str, text: &str| {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            std::fs::write(path, text).expect("write");
        };
        for file in [
            "Cargo.toml",
            "src/lib.rs",
            "data/words.txt",
            "inner/Cargo.toml",
            "inner/src/lib.rs",
            "target/doc/x",
            "target/CACHEDIR.TAG",
            ".git/HEAD",
        ] {
            write(file, "one");
        }
        let out = dir.join("target/doc");
        let of = |package: &Package| -> Vec<String> {
            let root = std::fs::canonicalize(&dir).expect("root");
            package.files.iter().map(|f| f.strip_prefix(&root).expect("inside").display().to_string()).collect()
        };
        let before = package_files(&dir, Some(&out)).expect("package");
        assert_eq!(of(&before), ["Cargo.toml", "data/words.txt", "src/lib.rs"]);
        write("data/words.txt", "two");
        assert_ne!(before.digest, package_files(&dir, Some(&out)).expect("package").digest, "a file nothing declared");
        let changed = package_files(&dir, Some(&out)).expect("package").digest;
        write("inner/src/lib.rs", "two");
        write("target/doc/y", "two");
        assert_eq!(changed, package_files(&dir, Some(&out)).expect("package").digest, "a nested package's file, and the target's");
        write("data/new.txt", "x");
        assert_ne!(changed, package_files(&dir, Some(&out)).expect("package").digest, "a new file");
        std::fs::remove_file(dir.join("data/new.txt")).expect("remove");
        assert_eq!(changed, package_files(&dir, Some(&out)).expect("package").digest, "and a file that is gone again");
        assert!(package_files(&scratch.join("none"), None).is_none(), "no directory, nothing is known");
    }

    #[test]
    fn only_a_crate_is_linted_only_a_version_is_passed_on_and_the_rest_is_refused() {
        let of = |args: &[&str]| asked(&args.iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!(
            of(&["--crate-name", "a", "src/lib.rs", "-D", "warnings", "--cfg=mek_rustdoc_run=\"1f\""]),
            Asked::Crate(["--crate-name", "a", "src/lib.rs", "-D", "warnings"].map(str::to_owned).to_vec()),
            "the run's flag is cargo's alone"
        );
        assert_eq!(of(&["-vV"]), Asked::Version);
        for unknown in [&["@/tmp/cargo-argfile.x"][..], &["src/lib.rs"], &["-vV", "src/lib.rs"], &[]] {
            assert_eq!(of(unknown), Asked::Unknown, "{unknown:?}");
        }
    }
}
