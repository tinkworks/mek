//! `nagz()`: [nagz](https://github.com/tinkworks/nagz), the clippy-parity linter, on the merge's Rust files read
//! from mek's mirror, with no machine and no checkout (#367). Its answer is clippy's for the lints nagz ports,
//! at the levels the repository's `Cargo.toml`s set; the rest of clippy stays the machine's `lint()`.
//!
//! It passes only what nagz checked: whatever is in nagz's [`nagz::Report::unchecked`] fails the job (the command's
//! exit 4), such as a `mod` with no file on every target, a manifest that cargo refuses or code that nests too deep. A
//! `mod` that only some targets lack is a warning, shown and not failed. A merge with no Rust file is neutral (exit 2).

use crate::lock::findings;
use mek_runs::{Answer, Kind, Outcome};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The nagz mek links, one of a job's inputs: its findings are fixed by it, so an answer of another nagz isn't reused.
/// The version alone doesn't say which, as nagz has no release yet. A test compares the commit with `Cargo.lock`'s.
pub(crate) const NAGZ: &str = "nagz 0.1.1 cbb49872b9a75525baf3c9cb0b85cb6e1f372f2a";

/// The rules of this file, one of a job's inputs beside [`NAGZ`]: what mek gives nagz and how it judges the report. Move
/// it with a change to either, so that an answer by the old rules isn't reused. mek's version rarely moves.
pub(crate) const RULES: &str = "8";

/// The most findings an answer lists; the count is always whole.
const MAX_LISTED: usize = 200;

/// The most files an answer names of each kind, and the most characters of each name and of each reason. A stranger
/// chooses the names, and a manifest's text is in a reason: with these the findings still have room.
const MAX_NAMED: usize = 20;
const MAX_PATH: usize = 200;
const MAX_WHY: usize = 300;

/// The most symbolic links and submodules a merge may have. nagz compares each submodule with the `mod`s that have no
/// file, so the work grows with both; a link is followed by its path, and each is one more read.
pub(crate) const MAX_LINKS: usize = 10_000;
pub(crate) const MAX_SUBMODULES: usize = 1_000;

/// The largest Rust file nagz parses, and the most Rust it parses for one job; what is over either isn't parsed, and the
/// check passes with a warning on its title (the owner, 2026-12-20). nagz keeps what it parsed until the run ends, and the
/// server has 1 GB: with these caps the worst shape measured peaks at 794 MB. Release build of nagz cbb49872, one thread,
/// on a Mac, 2026-12-23, `/usr/bin/time -l` on [`lint`] in this crate's test binary, the files as modules of one crate, the
/// highest of two runs or more: two 4 MiB chains of `else if` 794 MB, four 2 MiB ones 773 MB, one 4 MiB `println!` with
/// an argument every three bytes 664 MB, two 697 MB; mek's own 6.1 MiB of Rust 76 MB. Three `else if` chains of 3.9 MiB
/// peaked at 1,317 MB, more than the server has: hence 8 MiB in all, where nagz 06c7d635 had 12.
pub(crate) const MAX_RUST: usize = 4 << 20;
pub(crate) const MAX_PARSED: usize = 8 << 20;

/// How many times nagz runs at most: again when it asked for files that mek hadn't read, in `target/`, `vendor/`,
/// `node_modules/` or a hidden directory, such as for a `mod target;`.
const MAX_PASSES: usize = 4;

/// Is `path` in a directory that nagz lists only when a crate needs it?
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

/// Is `path` a file nagz may read: a `.rs` file, a `Cargo.toml` or a `clippy.toml` (its thresholds and
/// `allow-*-in-tests`), anywhere in the tree.
pub(crate) fn wanted(path: &str, kind: Kind) -> bool {
    matches!(kind, Kind::File | Kind::Executable) && (is_rust(path) || is_config(path))
}

/// Is `path`, one of the [`wanted`], read before nagz runs? Those in `target/`, `vendor/`, `node_modules/` and hidden
/// directories are read only when nagz asks for them: such a directory may hold a hundred thousand files.
pub(crate) fn read_first(path: &str) -> bool {
    !left_out(path)
}

/// Is the tree entry one of a job's inputs: a file nagz may read, a symbolic link (nagz follows it) or a submodule (it
/// says whether a crate needs one)?
pub(crate) fn is_input(path: &str, kind: Kind) -> bool {
    wanted(path, kind) || matches!(kind, Kind::Link | Kind::Submodule)
}

/// `nagz({ allowWarnings })`: whether a warning passes. By default it fails, as clippy's `-D warnings`.
pub(crate) fn allow_warnings(fields: Option<&Map<String, Value>>) -> Result<bool, String> {
    match fields.and_then(|f| f.get("allowWarnings")) {
        None => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err("nagz: `allowWarnings` is true or false".to_owned()),
    }
}

/// The merge as mek gives it to nagz.
#[derive(Default)]
pub(crate) struct Merge {
    /// The [`wanted`] files that are [`read_first`], with their bytes.
    pub(crate) files: Vec<(String, Vec<u8>)>,
    /// The other [`wanted`] files, by path: read when nagz asks for one.
    pub(crate) held: Vec<String>,
    /// Each symbolic link, and the path that it holds.
    pub(crate) links: Vec<(String, String)>,
    /// Each submodule: nagz can't list it, and says whether a crate may need it.
    pub(crate) submodules: Vec<String>,
}

/// Reads the bytes of held files by their paths, in that order.
pub(crate) type Load<'a> = dyn FnMut(&[String]) -> Result<Vec<Vec<u8>>, String> + 'a;

/// The merge's files as nagz sees them: those in `memory`, with their links, and those read or held beside them.
struct Tree<'a> {
    memory: &'a nagz::Memory,
    /// Held files that were read since, by their path without links.
    read: &'a BTreeMap<PathBuf, Vec<u8>>,
    /// Held files not yet read.
    held: &'a BTreeSet<PathBuf>,
    /// The held files nagz asked for.
    asked: Mutex<BTreeSet<PathBuf>>,
    /// Every file nagz read, by its path without links: what it lints, it reads.
    seen: Mutex<BTreeSet<PathBuf>>,
    unlisted: &'a [PathBuf],
    /// The Rust files over [`MAX_RUST`]: there, and never read.
    big: &'a BTreeSet<PathBuf>,
    /// The memory's paths, with the targets in left-out directories that the manifests name: nagz lints from these.
    paths: &'a [PathBuf],
}

/// Whether `rel`, a path below a directory, is one that a listing of it has: nothing in a left-out directory below it.
fn listed_below(rel: &Path) -> bool {
    rel.to_str().is_some_and(|rel| is_rust(rel) || is_config(rel)) && rel.to_str().is_some_and(|rel| !left_out(rel))
}

impl Tree<'_> {
    /// Whether the file `real` leads to is beside the memory.
    fn beside(&self, real: &Path) -> bool {
        self.read.contains_key(real) || self.held.contains(real) || self.big.contains(real)
    }

    /// The paths beside the memory below `real`, from `real`.
    fn below_beside<'s>(&'s self, real: &'s Path) -> impl Iterator<Item = &'s Path> + 's {
        let from = || (Bound::Included(real), Bound::Unbounded);
        let read = self.read.range::<Path, _>(from()).map(|(p, _)| p.as_path());
        let held = self.held.range::<Path, _>(from()).map(PathBuf::as_path);
        let inside = move |p: &'s Path| p.strip_prefix(real).ok().filter(|rel| !rel.as_os_str().is_empty());
        read.take_while(move |p| p.starts_with(real)).chain(held.take_while(move |p| p.starts_with(real))).filter_map(inside)
    }
}

impl nagz::Files for Tree<'_> {
    fn root(&self) -> &Path {
        self.memory.root()
    }
    fn paths(&self) -> &[PathBuf] {
        self.paths
    }
    fn has(&self, path: &Path) -> bool {
        self.memory.has(path) || self.beside(&self.memory.real(path))
    }
    fn links(&self) -> &[PathBuf] {
        self.memory.links()
    }
    fn real(&self, path: &Path) -> PathBuf {
        self.memory.real(path)
    }
    fn dirs_in(&self, dir: &Path) -> Vec<PathBuf> {
        let mut dirs = self.memory.dirs_in(dir);
        let real = self.memory.real(dir);
        let deeper = self.below_beside(&real).filter(|rel| rel.components().count() > 1);
        dirs.extend(deeper.filter_map(|rel| rel.components().next()).map(|first| dir.join(first)));
        dirs.sort();
        dirs.dedup();
        dirs
    }
    fn below(&self, dir: &Path) -> nagz::Listing {
        let mut listing = self.memory.below(dir);
        if listing.outside.is_empty() {
            let real = self.memory.real(dir);
            listing.paths.extend(self.below_beside(&real).filter(|rel| listed_below(rel)).map(|rel| dir.join(rel)));
            listing.paths.sort();
            listing.paths.dedup();
        }
        listing
    }
    fn unlisted(&self) -> &[PathBuf] {
        self.unlisted
    }
    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        let real = self.memory.real(path);
        let bytes = self.memory.read(path).or_else(|| self.read.get(&real).cloned());
        if bytes.is_some() {
            self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(real);
        } else if self.held.contains(&real) {
            self.asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(real);
        }
        bytes
    }
}

/// nagz's report, and what mek counts beside it.
pub(crate) struct Linted {
    report: nagz::Report,
    /// The merge's Rust files that mek read, and those it wouldn't parse.
    given: usize,
    /// The Rust files nagz lints from.
    listed: usize,
    /// The Rust files in left-out directories that nagz never asked for.
    unasked: usize,
    /// The Rust files that mek doesn't parse, their sizes and why: too large, alone or in all. The owner's rule
    /// (2026-12-20): over a size cap is a warning, shown on the check, not a failure.
    big: BTreeMap<String, (usize, String)>,
    /// What an `include!` loads that nagz doesn't read, why, and the file that has it.
    included: Vec<(String, String, String)>,
}

/// `path` with its `.` and `..` taken out, as text; `None` when it leaves the root or is absolute.
fn normalize(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::Normal(name) => out.push(name),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

/// The target files that the manifest `text` in `dir` names by `path` (`[lib]`, `[[bin]]`, `[[test]]`, `[[example]]`,
/// `[[bench]]`) and its build script: nagz starts from these, and has nothing to start from when all are held.
fn targets(dir: &Path, text: &str) -> Vec<PathBuf> {
    let Ok(doc) = text.parse::<toml::Table>() else { return Vec::new() };
    let path_of = |table: &toml::Value| table.get("path").and_then(toml::Value::as_str).map(str::to_owned);
    let mut paths: Vec<String> = doc.get("lib").and_then(path_of).into_iter().collect();
    for kind in ["bin", "test", "example", "bench"] {
        paths.extend(doc.get(kind).and_then(toml::Value::as_array).into_iter().flatten().filter_map(path_of));
    }
    paths.extend(doc.get("package").and_then(|p| p.get("build")).and_then(toml::Value::as_str).map(str::to_owned));
    paths.iter().filter_map(|path| normalize(&dir.join(path))).collect()
}

/// What an `include!` loads.
#[derive(Debug, PartialEq, Eq)]
enum Include {
    /// The path of a plain string literal, from the root.
    Path(PathBuf),
    /// Something mek can't tell the path of: a `concat!`, a raw string, an escape, a macro's argument.
    Other,
}

/// The `include!`s of `text`, the Rust file `file`, by rust-analyzer's lexer: so none in a comment or a literal counts, and
/// the whitespace and comments between its tokens don't hide one.
fn includes(file: &Path, text: &str) -> Vec<Include> {
    use ra_ap_rustc_lexer::{FrontmatterAllowed, LiteralKind, TokenKind, tokenize};
    let dir = file.parent().unwrap_or(Path::new(""));
    let mut tokens: Vec<(TokenKind, &str)> = Vec::new();
    let mut at = 0usize;
    for token in tokenize(text, FrontmatterAllowed::No) {
        let end = at.saturating_add(usize::try_from(token.len).unwrap_or(usize::MAX)).min(text.len());
        let piece = text.get(at..end).unwrap_or_default();
        at = end;
        if !matches!(token.kind, TokenKind::Whitespace | TokenKind::LineComment { .. } | TokenKind::BlockComment { .. }) {
            tokens.push((token.kind, piece));
        }
    }
    let mut out = Vec::new();
    for (i, (kind, piece)) in tokens.iter().enumerate() {
        let named = match kind {
            TokenKind::Ident => *piece == "include",
            TokenKind::RawIdent => *piece == "r#include",
            _ => false,
        };
        let after = |n: usize| tokens.get(i.saturating_add(n));
        if !named || !matches!(after(1), Some((TokenKind::Bang, _))) {
            continue;
        }
        let close = match after(2) {
            Some((TokenKind::OpenParen, _)) => TokenKind::CloseParen,
            Some((TokenKind::OpenBrace, _)) => TokenKind::CloseBrace,
            Some((TokenKind::OpenBracket, _)) => TokenKind::CloseBracket,
            _ => {
                out.push(Include::Other);
                continue;
            }
        };
        let literal = match after(3) {
            Some((TokenKind::Literal { kind: LiteralKind::Str { terminated: true }, suffix_start }, text)) => {
                text.get(..usize::try_from(*suffix_start).unwrap_or(usize::MAX)).filter(|t| t.len() == text.len())
            }
            _ => None,
        };
        let path = literal
            .filter(|_| after(4).is_some_and(|(kind, _)| *kind == close))
            .and_then(|t| t.strip_prefix('"')?.strip_suffix('"'))
            .filter(|t| !t.contains('\\'))
            .and_then(|t| normalize(&dir.join(t)));
        out.push(path.map_or(Include::Other, Include::Path));
    }
    out
}

/// The held files below `real`, `real` among them.
fn held_below<'h>(held: &'h BTreeSet<PathBuf>, real: &'h Path) -> impl Iterator<Item = &'h PathBuf> + 'h {
    held.range::<Path, _>((Bound::Included(real), Bound::Unbounded)).take_while(move |p| p.starts_with(real))
}

/// The Rust files that aren't parsed, and why: over [`MAX_RUST`], or past [`MAX_PARSED`] in all.
#[derive(Default)]
struct Sizes {
    parsed: usize,
    big: BTreeMap<PathBuf, (usize, String)>,
}

impl Sizes {
    /// Of `files`, those that would be too much go to `big`, and the rest are kept.
    fn keep(&mut self, files: Vec<(PathBuf, Vec<u8>)>) -> Vec<(PathBuf, Vec<u8>)> {
        let mut kept = Vec::with_capacity(files.len());
        for (path, bytes) in files {
            if !is_rust(&path.to_string_lossy()) {
                kept.push((path, bytes));
                continue;
            }
            let shown = size(bytes.len());
            if bytes.len() > MAX_RUST {
                let why = format!("it is {shown}, over the {} MiB that mek parses of one Rust file", MAX_RUST >> 20);
                self.big.insert(path, (bytes.len(), why));
            } else if self.parsed.saturating_add(bytes.len()) > MAX_PARSED {
                let why = format!("it is {shown}, past the {} MiB of Rust that mek parses for one job", MAX_PARSED >> 20);
                self.big.insert(path, (bytes.len(), why));
            } else {
                self.parsed = self.parsed.saturating_add(bytes.len());
                kept.push((path, bytes));
            }
        }
        kept
    }
}

/// Reads `paths` of `held` with `load`, and takes them out of it.
fn load_held(paths: Vec<PathBuf>, held: &mut BTreeSet<PathBuf>, load: &mut Load<'_>) -> Result<Vec<(PathBuf, Vec<u8>)>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let names: Vec<String> = paths.iter().map(|path| path.to_string_lossy().into_owned()).collect();
    let bytes = load(&names)?;
    for path in &paths {
        held.remove(path);
    }
    Ok(paths.into_iter().zip(bytes).collect())
}

/// Where `path` leads through `links`, as text: `None` out of the tree or past 40 links.
fn resolve(path: &Path, links: &BTreeMap<PathBuf, PathBuf>) -> Option<PathBuf> {
    let mut at = path.to_path_buf();
    for _ in 0..40 {
        let Some(link) = at.ancestors().find(|dir| links.contains_key(*dir)).map(Path::to_path_buf) else { return Some(at) };
        let rest = at.strip_prefix(&link).ok()?.to_path_buf();
        at = normalize(&link.parent().unwrap_or(Path::new("")).join(&links[&link]).join(rest))?;
    }
    None
}

/// The targets of the manifests among `files`, by the paths they are written with: those a `path` names, and `src/lib.rs`,
/// `src/main.rs` and `build.rs` beside each, which cargo takes when they are there.
fn manifest_targets(files: &[(PathBuf, Vec<u8>)]) -> BTreeSet<PathBuf> {
    let manifests = files.iter().filter(|(path, _)| path.ends_with("Cargo.toml"));
    let mut out = BTreeSet::new();
    for (path, bytes) in manifests {
        let dir = path.parent().unwrap_or(Path::new(""));
        out.extend(targets(dir, &String::from_utf8_lossy(bytes)));
        out.extend(["src/lib.rs", "src/main.rs", "build.rs"].into_iter().map(|name| dir.join(name)));
    }
    out
}

/// Of the targets that the manifests among `files` name, those that lead into a held file, by link or not: each with where
/// it leads. nagz never asks for one when it has no other file to start from, nor for one behind a link.
fn held_targets(files: &[(PathBuf, Vec<u8>)], links: &BTreeMap<PathBuf, PathBuf>, held: &BTreeSet<PathBuf>) -> Vec<(PathBuf, PathBuf)> {
    let found = manifest_targets(files).into_iter().filter_map(|target| resolve(&target, links).map(|real| (target, real)));
    found.filter(|(_, real)| held.contains(real)).collect()
}

/// What the `include!`s of the Rust files `rust` load that nagz didn't read in its last run, as nagz reads every file it
/// lints: from a link, a left-out directory, a submodule, a directory that the root's `Cargo.toml` excludes, another
/// workspace or nothing, or by a path that isn't a plain string literal. Each with why, and the file that has it.
fn unfollowed_includes(
    rust: &BTreeSet<PathBuf>,
    memory: &nagz::Memory,
    read: &BTreeMap<PathBuf, Vec<u8>>,
    links: &BTreeMap<PathBuf, PathBuf>,
    seen: &BTreeSet<PathBuf>,
) -> Vec<(String, String, String)> {
    let mut included = Vec::new();
    for file in rust {
        let text = nagz::Files::text(memory, file).or_else(|| read.get(file).and_then(|b| String::from_utf8(b.clone()).ok()));
        let Some(text) = text else { continue };
        let shown = file.to_string_lossy().into_owned();
        for found in includes(file, &text) {
            let Include::Path(target) = found else {
                let why = "it has an `include!` whose path isn't a plain string literal, and nagz doesn't read what that loads";
                included.push((shown.clone(), why.to_owned(), shown.clone()));
                continue;
            };
            let real = resolve(&target, links).unwrap_or_else(|| target.clone());
            if !seen.contains(&target) && !seen.contains(&real) {
                let why = format!("an `include!` in `{}` loads it, and nagz didn't lint it", cut(&shown, MAX_PATH));
                included.push((target.to_string_lossy().into_owned(), why, shown.clone()));
            }
        }
    }
    included
}

/// Lints `merge`, reading its held files with `load` when nagz asks for them. A warning is an error unless
/// `allow_warnings`, as with clippy's `-D warnings`. An error when the merge has more links or submodules than mek
/// follows, or when `load` fails.
pub(crate) fn lint(merge: Merge, load: &mut Load<'_>, allow_warnings: bool, threads: usize) -> Result<Linted, String> {
    let Merge { files, held, links, submodules } = merge;
    if links.len() > MAX_LINKS {
        return Err(format!("the merge has over {MAX_LINKS} symbolic links, more than mek follows"));
    }
    if submodules.len() > MAX_SUBMODULES {
        return Err(format!("the merge has over {MAX_SUBMODULES} submodules, more than mek compares with its crates"));
    }
    let links: BTreeMap<PathBuf, PathBuf> = links.into_iter().map(|(path, to)| (PathBuf::from(path), PathBuf::from(to))).collect();
    let mut held: BTreeSet<PathBuf> = held.into_iter().map(PathBuf::from).collect();
    let everything: BTreeSet<PathBuf> = files.iter().map(|(path, _)| PathBuf::from(path)).chain(held.iter().cloned()).collect();
    let mut sizes = Sizes::default();
    // The budget goes to what crates are built from first: their targets, then what is in a `src/`, then the rest, so that
    // files no crate uses can't push a crate's own code past it.
    let mut files: Vec<(PathBuf, Vec<u8>)> = files.into_iter().map(|(path, bytes)| (PathBuf::from(path), bytes)).collect();
    let roots = manifest_targets(&files);
    let in_src = |path: &Path| path.components().any(|part| part.as_os_str() == "src");
    files.sort_by_key(|(path, _)| (!roots.contains(path), !in_src(path)));
    let mut files = sizes.keep(files);
    // What the links lead to in held directories, and the targets in them: nagz finds neither by itself.
    let mut first: BTreeSet<PathBuf> = BTreeSet::new();
    for (link, to) in &links {
        if let Some(real) = normalize(&link.parent().unwrap_or(Path::new("")).join(to)) {
            first.extend(held_below(&held, &real).cloned());
        }
    }
    let targets = held_targets(&files, &links, &held);
    first.extend(targets.iter().map(|(_, real)| real.clone()));
    let loaded = sizes.keep(load_held(first.into_iter().collect(), &mut held, load)?);
    // Their manifests' targets too, when a link led to them.
    let more = held_targets(&[files.as_slice(), &loaded].concat(), &links, &held);
    let loaded = [loaded, sizes.keep(load_held(more.iter().map(|(_, real)| real.clone()).collect(), &mut held, load)?)].concat();
    let present: BTreeSet<PathBuf> = files.iter().chain(&loaded).map(|(path, _)| path.clone()).collect();
    // nagz lints from the files it lists: a target in a held directory, or behind a link, is one more.
    let roots: Vec<PathBuf> = held_targets(&[files.as_slice(), &loaded].concat(), &links, &everything)
        .into_iter()
        .chain(manifest_targets(&files).into_iter().filter_map(|target| resolve(&target, &links).map(|real| (target, real))))
        .filter(|(target, real)| present.contains(real) && (target != real || !read_first(&target.to_string_lossy())))
        .map(|(target, _)| target)
        .filter(|target| is_rust(&target.to_string_lossy()))
        .collect();
    let mut rust_given: BTreeSet<PathBuf> = present.iter().filter(|path| is_rust(&path.to_string_lossy())).cloned().collect();
    files.extend(loaded);
    let memory = nagz::Memory::with_links(files, links.clone());
    let mut paths: Vec<PathBuf> = nagz::Files::paths(&memory).iter().cloned().chain(roots).collect();
    paths.sort();
    paths.dedup();
    let unlisted: Vec<PathBuf> = submodules.into_iter().map(PathBuf::from).collect();
    let mut read: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    let mut config = nagz::Config::default();
    config.deny_warnings = !allow_warnings;
    let mut cache = nagz::Cache::default();
    let mut pass = 1;
    let mut seen;
    let report = loop {
        let big: BTreeSet<PathBuf> = sizes.big.keys().cloned().collect();
        let tree = Tree {
            memory: &memory,
            read: &read,
            held: &held,
            asked: Mutex::new(BTreeSet::new()),
            seen: Mutex::new(BTreeSet::new()),
            unlisted: &unlisted,
            big: &big,
            paths: &paths,
        };
        let report = nagz::lint_files(&tree, &config, &mut cache, threads);
        let asked = tree.asked.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
        seen = tree.seen.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
        if asked.is_empty() || pass == MAX_PASSES {
            // What the last run still asks for is in its `unreadable` or `skipped`: not checked.
            break report;
        }
        pass = MAX_PASSES.min(pass.saturating_add(1));
        // The rest of their directories too: their `mod`s are likely there, and so one more run is saved.
        let dirs: BTreeSet<&Path> = asked.iter().filter_map(|path| path.parent()).collect();
        let next: Vec<PathBuf> = held.iter().filter(|path| path.parent().is_some_and(|dir| dirs.contains(dir))).cloned().collect();
        let loaded = sizes.keep(load_held(next, &mut held, load)?);
        // And the targets that a member's manifest among them names: nagz lints from them too.
        let named = held_targets(&loaded, &BTreeMap::new(), &held);
        let more = sizes.keep(load_held(named.into_iter().map(|(_, real)| real).collect(), &mut held, load)?);
        let rust = loaded.iter().chain(&more).map(|(path, _)| path).filter(|path| is_rust(&path.to_string_lossy()));
        rust_given.extend(rust.cloned());
        paths.extend(
            more.iter()
                .map(|(path, _)| path.clone())
                .filter(|path| is_rust(&path.to_string_lossy()) && !read_first(&path.to_string_lossy())),
        );
        paths.sort();
        paths.dedup();
        read.extend([loaded, more].concat());
    };
    let included = unfollowed_includes(&rust_given, &memory, &read, &links, &seen);
    let big: BTreeMap<String, (usize, String)> =
        sizes.big.into_iter().map(|(path, big)| (path.to_string_lossy().into_owned(), big)).collect();
    let given = rust_given.len().saturating_add(big.len());
    let listed = paths.iter().filter(|path| is_rust(&path.to_string_lossy())).count();
    let unasked = held.iter().filter(|path| is_rust(&path.to_string_lossy())).count();
    Ok(Linted { report, given, listed, unasked, big, included })
}

/// `bytes` as people read it: `3.4 MiB`, or `120 KiB` under a MiB.
fn size(bytes: usize) -> String {
    if bytes < 1 << 20 { format!("{} KiB", bytes.div_ceil(1 << 10)) } else { format!("{:.1} MiB", bytes as f64 / f64::from(1u32 << 20)) }
}

/// `text`, cut at `most` characters.
fn cut(text: &str, most: usize) -> String {
    let more = if text.chars().count() > most { "…" } else { "" };
    format!("{}{more}", text.chars().take(most).collect::<String>())
}

/// The first [`MAX_NAMED`] of `paths`, each with why, and how many more there are.
fn named<'a>(paths: impl ExactSizeIterator<Item = (&'a str, &'a str)>) -> Vec<String> {
    let all = paths.len();
    let mut lines: Vec<String> =
        paths.take(MAX_NAMED).map(|(path, why)| format!("`{}`: {}", cut(path, MAX_PATH), cut(why, MAX_WHY))).collect();
    if all > MAX_NAMED {
        lines.push(format!("And {} more.", all.saturating_sub(MAX_NAMED)));
    }
    lines
}

/// `1 file`, `2 files`.
fn count_of(count: usize, what: &str) -> String {
    format!("{count} {what}{}", if count == 1 { "" } else { "s" })
}

/// The answer for what nagz found: failed when a finding is an error or when anything wasn't checked, and neutral when
/// the merge has no Rust file.
pub(crate) fn answer(linted: &Linted) -> Result<Answer, mek_runs::Error> {
    let Linted { report, given, listed, unasked, big, included } = linted;
    let failed = report.findings.iter().filter(|(_, f)| f.level >= nagz::Level::Deny).count();
    let count = report.findings.len();
    // A file over a size cap is a warning wherever it is, also where nagz says a crate needs it or an `include!` loads it.
    let mut unchecked: Vec<(String, String)> = report.unchecked().into_iter().filter(|(path, _)| !big.contains_key(path)).collect();
    let used = |file: &String| !report.skipped.contains(file) && !report.unreadable.contains(file);
    let unlinted = included.iter().filter(|(target, _, file)| used(file) && !big.contains_key(target));
    unchecked.extend(unlinted.map(|(target, why, _)| (target.clone(), why.clone())));
    let capped = named(big.iter().map(|(path, (_, why))| (path.as_str(), why.as_str())));
    let capped_bytes = big.values().fold(0usize, |sum, (bytes, _)| sum.saturating_add(*bytes));
    let over_cap = (!big.is_empty())
        .then(|| format!("{} of Rust in {} not checked (over the size cap)", size(capped_bytes), count_of(big.len(), "file")));
    let skipped_rust = report.skipped.iter().filter(|path| is_rust(path)).count();
    let unread = report.unreadable.len().saturating_add(report.too_deep.len()).saturating_add(skipped_rust);
    let checked = report.files.saturating_sub(unread);

    let holes = named(unchecked.iter().map(|(path, why)| (path.as_str(), why.as_str())));
    let warnings = named(report.warnings.iter().map(|(path, why)| (path.as_str(), why.as_str())));
    let mut notes = vec![format!("{} linted, {}.", count_of(checked, "file"), count_of(count, "finding"))];
    let elsewhere = listed.saturating_sub(report.files);
    if elsewhere > 0 {
        let files = count_of(elsewhere, "Rust file");
        notes.push(format!("{files} not linted: in another workspace, or excluded by the root's Cargo.toml."));
    }
    if *unasked > 0 {
        let files = count_of(*unasked, "Rust file");
        notes.push(format!("{files} in `target/`, `vendor/`, `node_modules/` or hidden directories not read: no crate asks for them."));
    }
    let skipped: Vec<&String> = report.skipped.iter().filter(|path| !big.contains_key(*path)).collect();
    let skipped = skipped.into_iter().map(|path| (path.as_str(), "wasn't read, and nagz found no crate that uses it"));
    notes.extend(named(skipped));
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
    let sections = [
        ("Not checked (over the size cap)", &capped),
        ("Not checked", &holes),
        ("Warnings", &warnings),
        ("Notes", &notes),
        ("Findings", &lines),
    ];
    let mut summary = findings(&sections.map(|(heading, lines)| (heading, lines.as_slice())));

    let (outcome, conclusion, title) = if failed > 0 && !unchecked.is_empty() {
        (Outcome::Failed, "failure", format!("{}, and not all was checked", count_of(count, "finding")))
    } else if failed > 0 {
        (Outcome::Failed, "failure", count_of(count, "finding"))
    } else if !unchecked.is_empty() {
        (Outcome::Failed, "failure", "Not all was checked".to_owned())
    } else if *given == 0 && *unasked == 0 && report.files == 0 {
        // Only when the merge has no Rust file: files that went missing can't look like an empty repository.
        (Outcome::Skipped, "neutral", "No Rust file to lint".to_owned())
    } else if let Some(over) = &over_cap {
        (Outcome::Passed, "success", format!("Passed with warnings: {over}"))
    } else if count > 0 {
        (Outcome::Passed, "success", format!("{}, allowed", count_of(count, "warning")))
    } else {
        (Outcome::Passed, "success", "No findings".to_owned())
    };
    if let Some(over) = &over_cap {
        // First, outside of the blocks: the check's page shows it above all else, and a failure is said first.
        let head = if outcome == Outcome::Failed {
            format!("**Failed: {title}.** Also {over}.")
        } else {
            format!("**Passed with warnings: {over}.** These files weren't linted.")
        };
        summary = format!("{head}\n\n{summary}");
    }
    let mut value = json!({
        "ok": failed == 0 && unchecked.is_empty() && big.is_empty(),
        "conclusion": conclusion,
        "title": title,
        "findings": count,
        "files": checked,
        "unchecked": unchecked.len(),
        "warnings": report.warnings.len(),
        "capped": big.len(),
        "cappedBytes": capped_bytes,
    });
    if over_cap.is_some() && outcome == Outcome::Passed {
        // What the `mek` check on GitHub says in its own title.
        let what = format!("{} of Rust in {}", size(capped_bytes), count_of(big.len(), "file"));
        value["warning"] = json!(format!("nagz didn't check {what} (over the size cap)"));
    }
    if outcome == Outcome::Skipped {
        value = json!({"skipped": true, "conclusion": conclusion, "title": title});
    }
    Answer::new(outcome, value, &summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_rust_files_and_manifests_and_holds_those_built_or_hidden() {
        assert!(wanted("crates/a/src/lib.rs", Kind::File));
        assert!(wanted("Cargo.toml", Kind::File));
        assert!(wanted("clippy.toml", Kind::File));
        assert!(wanted("crates/a/.clippy.toml", Kind::File));
        assert!(!wanted("crates/a/README.md", Kind::File));
        assert!(!wanted("sub/lib.rs", Kind::Submodule));
        assert!(!wanted("src/lib.rs", Kind::Link));
        assert!(read_first("crates/a/src/lib.rs") && read_first("crates/a/.clippy.toml"));
        for held in ["target/debug/build/x.rs", ".github/x.rs", "vendor/y/lib.rs", "src/target/mod.rs", "a/node_modules/b.rs"] {
            assert!(wanted(held, Kind::File) && !read_first(held), "{held}");
        }
    }

    #[test]
    fn links_and_submodules_are_inputs_wherever_they_are() {
        assert!(is_input("src/a.rs", Kind::Link));
        assert!(is_input("crates/a/src", Kind::Link));
        assert!(is_input("crates/a", Kind::Submodule));
        assert!(is_input("vendor/a", Kind::Submodule));
        assert!(is_input("src/target/a.rs", Kind::File));
        assert!(!is_input("README.md", Kind::File));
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
    const MANIFEST: &str = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

    /// A merge of `files`, `links` and `submodules`, split as the pipeline splits a tree: what is held is read when asked.
    struct Fixture<'a> {
        files: &'a [(&'a str, &'a [u8])],
        links: &'a [(&'a str, &'a str)],
        submodules: &'a [&'a str],
    }

    impl Fixture<'_> {
        fn lint(&self, allow_warnings: bool) -> Result<Linted, String> {
            let all: BTreeMap<String, Vec<u8>> = self.files.iter().map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec())).collect();
            let (first, held): (Vec<_>, Vec<_>) = all.iter().partition(|(path, _)| read_first(path));
            let merge = Merge {
                files: first.into_iter().map(|(path, bytes)| (path.clone(), bytes.clone())).collect(),
                held: held.into_iter().map(|(path, _)| path.clone()).collect(),
                links: self.links.iter().map(|(path, to)| ((*path).to_owned(), (*to).to_owned())).collect(),
                submodules: self.submodules.iter().map(|path| (*path).to_owned()).collect(),
            };
            let mut load = |paths: &[String]| Ok(paths.iter().map(|path| all[path].clone()).collect());
            lint(merge, &mut load, allow_warnings, 1)
        }

        fn answer(&self) -> Answer {
            answer(&self.lint(false).expect("linted")).expect("an answer")
        }
    }

    fn answer_of(files: &[(&str, &[u8])]) -> Answer {
        Fixture { files, links: &[], submodules: &[] }.answer()
    }

    /// The answer for a crate with `text` in its `src/lib.rs`, beside `more`.
    fn of(text: &str, more: &[(&str, &[u8])]) -> Answer {
        answer_of(&[&[("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", text.as_bytes())], more].concat())
    }

    fn title(answer: &Answer) -> &str {
        answer.value["title"].as_str().expect("a title")
    }

    /// nagz's exit 4: a `mod` with no file on every target fails the job, and the check names the file that wants it and
    /// the files it looked for.
    #[test]
    fn a_missing_module_file_fails_and_is_named() {
        let missing = of(&format!("mod gone;\n{CLEAN}"), &[]);
        assert_eq!((missing.outcome, title(&missing)), (Outcome::Failed, "Not all was checked"), "{}", missing.summary);
        assert_eq!((&missing.value["ok"], &missing.value["unchecked"]), (&json!(false), &json!(1)));
        assert!(missing.summary.contains("**Not checked**"), "{}", missing.summary);
        assert!(missing.summary.contains("`src/lib.rs`: rustc refuses its crate"), "{}", missing.summary);
        assert!(missing.summary.contains("`src/gone.rs`"), "{}", missing.summary);
    }

    /// A `mod` that only some targets lack is a warning, as cargo has it on those targets: shown, and the job passes.
    #[test]
    fn a_module_missing_only_on_windows_passes_with_the_warning_shown() {
        let windows = of(&format!("#[cfg(windows)]\nmod win;\n{CLEAN}"), &[]);
        assert_eq!((windows.outcome, title(&windows)), (Outcome::Passed, "No findings"), "{}", windows.summary);
        assert_eq!((&windows.value["warnings"], &windows.value["unchecked"]), (&json!(1), &json!(0)));
        assert!(windows.summary.contains("**Warnings**"), "{}", windows.summary);
        assert!(windows.summary.contains("`src/lib.rs`: on ") && windows.summary.contains("mod win"), "{}", windows.summary);
        assert!(!windows.summary.contains("Not checked"), "{}", windows.summary);
    }

    #[test]
    fn a_clean_crate_passes_with_nothing_unchecked_or_warned() {
        let clean = of(&format!("mod b;\n{CLEAN}"), &[("src/b.rs", CLEAN.as_bytes())]);
        assert_eq!((clean.outcome, title(&clean)), (Outcome::Passed, "No findings"), "{}", clean.summary);
        assert!(clean.summary.contains("2 files linted, 0 findings."), "{}", clean.summary);
        assert!(!clean.summary.contains("Not checked") && !clean.summary.contains("Warnings"), "{}", clean.summary);
    }

    #[test]
    fn a_warning_fails_unless_allowed() {
        let files = [("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", WARNED.as_bytes())];
        let strict = answer_of(&files);
        assert_eq!((strict.outcome, title(&strict)), (Outcome::Failed, "1 finding"));
        assert!(
            strict.summary.contains("`src/lib.rs:2:5` error: unneeded `return` statement (`clippy::needless_return`)"),
            "{}",
            strict.summary
        );
        let fixture = Fixture { files: &files, links: &[], submodules: &[] };
        let allowed = answer(&fixture.lint(true).expect("linted")).expect("an answer");
        assert_eq!((allowed.outcome, title(&allowed)), (Outcome::Passed, "1 warning, allowed"));
    }

    /// `warnings` acts as with clippy's `-D warnings`: the crate may allow them, and a lint at deny fails whatever
    /// `allowWarnings` says.
    #[test]
    fn warnings_are_judged_as_clippy_does_with_deny_warnings() {
        let allowed = of(&format!("#![allow(warnings)]\n{WARNED}"), &[]);
        assert_eq!((allowed.outcome, title(&allowed)), (Outcome::Passed, "No findings"));
        let denied = format!("#![deny(clippy::needless_return)]\n{WARNED}");
        let files = [("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", denied.as_bytes())];
        let fixture = Fixture { files: &files, links: &[], submodules: &[] };
        assert_eq!(answer(&fixture.lint(true).expect("linted")).expect("an answer").outcome, Outcome::Failed);
    }

    #[test]
    fn a_crates_file_that_is_not_text_fails_the_job_and_is_named() {
        let holed = of(&format!("mod b;\n{CLEAN}"), &[("src/b.rs", b"\xff")]);
        assert_eq!((holed.outcome, title(&holed)), (Outcome::Failed, "Not all was checked"));
        assert_eq!((&holed.value["ok"], &holed.value["unchecked"], &holed.value["files"]), (&json!(false), &json!(1), &json!(1)));
        assert!(holed.summary.contains("`src/b.rs`: it can't be read as UTF-8 text"), "{}", holed.summary);
        let both = of(&format!("mod b;\n{WARNED}"), &[("src/b.rs", b"\xff")]);
        assert_eq!((both.outcome, title(&both)), (Outcome::Failed, "1 finding, and not all was checked"));
    }

    #[test]
    fn a_file_no_crate_uses_passes_and_is_named_as_skipped() {
        let data = of(CLEAN, &[("tests/data/latin1.rs", b"\xff")]);
        assert_eq!((data.outcome, title(&data)), (Outcome::Passed, "No findings"), "{}", data.summary);
        assert!(data.summary.contains("1 file linted, 0 findings."), "{}", data.summary);
        assert!(data.summary.contains("`tests/data/latin1.rs`: wasn't read, and nagz found no crate that uses it"), "{}", data.summary);
    }

    /// Review of #513, finding 1: a cut-off line made the check green, or neutral with one thread. nagz no longer panics on
    /// it; whatever the threads, the defect beside it is found.
    #[test]
    fn a_cut_off_file_does_not_hide_the_findings_of_the_others() {
        let cut_off = "pub fn g(a: &[u8]) {\n    for i in 0..3 { let _ = matches!(a[i],";
        let lib = format!("mod cut;\n{WARNED}");
        let files: [(&str, &[u8]); 3] =
            [("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", lib.as_bytes()), ("src/cut.rs", cut_off.as_bytes())];
        for threads in [1, 2, 4] {
            let merge = Merge { files: files.iter().map(|(p, b)| ((*p).to_owned(), b.to_vec())).collect(), ..Merge::default() };
            let linted = lint(merge, &mut |_: &[String]| Ok(Vec::new()), false, threads).expect("linted");
            let answer = answer(&linted).expect("an answer");
            assert_eq!(answer.outcome, Outcome::Failed, "{threads} threads: {}", answer.summary);
            assert!(answer.summary.contains("`src/lib.rs:3:5` error: unneeded `return`"), "{threads} threads: {}", answer.summary);
        }
    }

    /// Review of #513, finding 2: a manifest or `clippy.toml` that cargo or clippy refuses isn't read with the default
    /// levels and passed.
    #[test]
    fn a_manifest_or_clippy_toml_that_does_not_parse_fails() {
        let unwrap = "pub fn f(a: Option<u8>) -> u8 {\n    a.unwrap()\n}\n";
        let denied = format!("{MANIFEST}[lints.clippy]\nunwrap_used = \"deny\"\n");
        assert_eq!(answer_of(&[("Cargo.toml", denied.as_bytes()), ("src/lib.rs", unwrap.as_bytes())]).outcome, Outcome::Failed);
        for (path, text) in [
            ("Cargo.toml", format!("{denied}this is not = = toml\n")),
            ("Cargo.toml", format!("{MANIFEST}[lints.clippy]\nunwrap_used = \"denny\"\n")),
            ("Cargo.toml", "\u{ff}".to_owned()),
            ("clippy.toml", "too-many-lines-threshold = = 1\n".to_owned()),
        ] {
            let mut files: Vec<(&str, &[u8])> = vec![("src/lib.rs", unwrap.as_bytes()), (path, text.as_bytes())];
            if path != "Cargo.toml" {
                files.push(("Cargo.toml", MANIFEST.as_bytes()));
            }
            let broken = answer_of(&files);
            assert_eq!(broken.outcome, Outcome::Failed, "{path}: {text}: {}", broken.summary);
            assert!(broken.summary.contains(&format!("`{path}`: ")), "{path}: {}", broken.summary);
        }
        let member = of(CLEAN, &[("b/Cargo.toml", b"[package\n"), ("b/src/lib.rs", CLEAN.as_bytes())]);
        assert_eq!(member.outcome, Outcome::Passed, "not a member of the root's workspace: {}", member.summary);
    }

    /// Review of #513, finding 3: a crate's module in `src/target/` is read when nagz asks for it, linted, and in the
    /// inputs; one it can't read fails.
    #[test]
    fn a_module_in_a_left_out_directory_is_read_when_a_crate_needs_it() {
        let found = of(
            &format!("mod target;\n{CLEAN}"),
            &[("src/target/mod.rs", format!("mod a;\n{CLEAN}").as_bytes()), ("src/target/a.rs", WARNED.as_bytes())],
        );
        assert_eq!((found.outcome, title(&found)), (Outcome::Failed, "1 finding"), "{}", found.summary);
        assert!(found.summary.contains("`src/target/a.rs:2:5` error"), "{}", found.summary);
        let deeper = of(
            &format!("mod vendor;\n{CLEAN}"),
            &[("src/vendor/mod.rs", b"mod x;\n"), ("src/vendor/x/mod.rs", b"mod y;\n"), ("src/vendor/x/y.rs", WARNED.as_bytes())],
        );
        assert!(deeper.summary.contains("`src/vendor/x/y.rs:2:5` error"), "{}", deeper.summary);
        let unread = of(&format!("mod target;\n{CLEAN}"), &[("src/target/mod.rs", b"\xff")]);
        assert_eq!(unread.outcome, Outcome::Failed, "{}", unread.summary);
        assert!(unread.summary.contains("`src/target/mod.rs`"), "{}", unread.summary);
        let member = answer_of(&[
            ("Cargo.toml", b"[workspace]\nmembers = [\"vendor/b\"]\n"),
            ("vendor/b/Cargo.toml", MANIFEST.as_bytes()),
            ("vendor/b/src/lib.rs", WARNED.as_bytes()),
        ]);
        assert!(member.summary.contains("`vendor/b/src/lib.rs:2:5` error"), "a member in vendor/: {}", member.summary);
        let aside = of(CLEAN, &[("vendor/c/src/lib.rs", WARNED.as_bytes()), ("target/debug/build/x.rs", WARNED.as_bytes())]);
        assert_eq!((aside.outcome, title(&aside)), (Outcome::Passed, "No findings"), "no crate needs them: {}", aside.summary);
    }

    /// Review of #513, finding 4 and its p3: nagz follows links in the tree, and a submodule that a crate may need fails,
    /// a path dependency's too.
    #[test]
    fn links_are_followed_and_a_submodule_a_crate_needs_fails() {
        let linked = Fixture {
            files: &[("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", b"mod b;\n"), ("shared/b.rs", WARNED.as_bytes())],
            links: &[("src/b.rs", "../shared/b.rs")],
            submodules: &[],
        }
        .answer();
        assert_eq!(linked.outcome, Outcome::Failed, "{}", linked.summary);
        assert!(linked.summary.contains("`src/b.rs:2:5` error"), "the module through the link: {}", linked.summary);
        let dir = Fixture {
            files: &[("Cargo.toml", MANIFEST.as_bytes()), ("real/lib.rs", WARNED.as_bytes())],
            links: &[("src", "real")],
            submodules: &[],
        }
        .answer();
        assert!(dir.summary.contains("`src/lib.rs:2:5` error"), "a linked src: {}", dir.summary);
        let nowhere = Fixture {
            files: &[("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", b"mod b;\n")],
            links: &[("src/b.rs", "../../out.rs")],
            submodules: &[],
        }
        .answer();
        assert_eq!(nowhere.outcome, Outcome::Failed, "a link out of the tree: {}", nowhere.summary);
        assert!(nowhere.summary.contains("`src/b.rs`"), "{}", nowhere.summary);
        let path_dependency = Fixture {
            files: &[
                ("Cargo.toml", format!("{MANIFEST}[workspace]\n[dependencies]\nb = {{ path = \"crates/b\" }}\n").as_bytes()),
                ("src/lib.rs", CLEAN.as_bytes()),
            ],
            links: &[],
            submodules: &["crates/b"],
        }
        .answer();
        assert_eq!(path_dependency.outcome, Outcome::Failed, "{}", path_dependency.summary);
        assert!(path_dependency.summary.contains("`crates/b`"), "{}", path_dependency.summary);
        let aside = Fixture {
            files: &[("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", CLEAN.as_bytes())],
            links: &[("LICENSE", "../LICENSE")],
            submodules: &["third-party"],
        }
        .answer();
        assert_eq!(aside.outcome, Outcome::Passed, "{}", aside.summary);
        assert!(aside.summary.contains("`third-party`: wasn't read, and nagz found no crate that uses it"), "{}", aside.summary);
        assert!(!aside.summary.contains("LICENSE"), "a link to a text is no news: {}", aside.summary);
    }

    /// Review of #513, finding 6: deep nesting is unchecked, and fails, instead of overflowing the stack of the server.
    #[test]
    fn deep_nesting_fails_and_does_not_overflow_the_stack() {
        for text in ["fn f() { let _ = ".to_owned() + &"(".repeat(3000), "fn f() ".to_owned() + &"{".repeat(2000), "mod a {".repeat(3000)] {
            let deep = of(&format!("mod deep;\n{CLEAN}"), &[("src/deep.rs", text.as_bytes())]);
            assert_eq!(deep.outcome, Outcome::Failed, "{}", deep.summary);
            assert!(deep.summary.contains("`src/deep.rs`: its code nests too deep"), "{}", deep.summary);
        }
    }

    #[test]
    fn a_merge_with_no_rust_file_is_neutral() {
        let empty = answer_of(&[("Cargo.toml", MANIFEST.as_bytes())]);
        assert_eq!((empty.outcome, title(&empty)), (Outcome::Skipped, "No Rust file to lint"));
        assert_eq!(empty.value["conclusion"], "neutral");
        let only = Fixture { files: &[], links: &[("LICENSE", "../LICENSE")], submodules: &[] }.answer();
        assert_eq!(only.outcome, Outcome::Skipped, "no crate, and a link to a text");
        let module = Fixture { files: &[], links: &[], submodules: &["crates/a"] }.answer();
        assert_eq!(module.outcome, Outcome::Failed, "the crates may be there: {}", module.summary);
    }

    #[test]
    fn the_files_of_another_workspace_are_counted() {
        let nested = of(CLEAN, &[("app/Cargo.toml", b"[workspace]\n[package]\nname = \"b\"\n"), ("app/src/lib.rs", WARNED.as_bytes())]);
        assert_eq!(nested.outcome, Outcome::Passed, "{}", nested.summary);
        assert!(nested.summary.contains("1 Rust file not linted: in another workspace"), "{}", nested.summary);
    }

    /// Review of #513, finding 5: links and submodules are bounded.
    #[test]
    fn too_many_links_or_submodules_are_refused() {
        let files = vec![("Cargo.toml".to_owned(), MANIFEST.into()), ("src/lib.rs".to_owned(), CLEAN.into())];
        let links = (0..=MAX_LINKS).map(|n| (format!("l{n}"), "x".to_owned())).collect();
        let merge = Merge { files: files.clone(), links, ..Merge::default() };
        assert!(lint(merge, &mut |_: &[String]| Ok(Vec::new()), false, 1).is_err_and(|why| why.contains("symbolic links")));
        let submodules = (0..=MAX_SUBMODULES).map(|n| format!("s{n}")).collect();
        let merge = Merge { files, submodules, ..Merge::default() };
        assert!(lint(merge, &mut |_: &[String]| Ok(Vec::new()), false, 1).is_err_and(|why| why.contains("submodules")));
    }

    /// A stranger chooses the names: however many and long, the text stays bounded, is only text, and keeps the findings.
    #[test]
    fn names_from_strangers_are_bounded_and_only_text() {
        let long = "x".repeat(5_000);
        let names: Vec<String> = (0..500).map(|n| format!("tests/{n:03}```\n@everyone {long}.rs")).collect();
        let more: Vec<(&str, &[u8])> = names.iter().map(|name| (name.as_str(), b"\xff".as_slice())).collect();
        let many = of(WARNED, &more);
        assert_eq!((many.outcome, title(&many)), (Outcome::Failed, "1 finding, and not all was checked"), "tests: {}", many.summary);
        assert_eq!(many.value["unchecked"], 500);
        assert!(many.summary.contains("And 480 more"), "{}", many.summary);
        assert!(many.summary.chars().count() < 20_000, "{}", many.summary.chars().count());
        assert!(!many.summary.contains("\n@everyone"), "{}", many.summary);
        assert!(many.summary.contains("error: unneeded `return`"), "{}", many.summary);
    }

    /// Review b of #513, its blocker: a crate whose only targets are in a left-out directory is linted, not neutral.
    #[test]
    fn a_crate_whose_targets_are_in_left_out_directories_is_linted() {
        for (manifest, path) in [
            (format!("{MANIFEST}[lib]\npath = \"vendor/lib.rs\"\n"), "vendor/lib.rs"),
            (format!("{MANIFEST}[[bin]]\nname = \"x\"\npath = \".gen/x.rs\"\n"), ".gen/x.rs"),
            (format!("{MANIFEST}[[test]]\nname = \"t\"\npath = \"target/t.rs\"\n[lib]\npath = \"vendor/lib.rs\"\n"), "target/t.rs"),
        ] {
            let mut files: Vec<(&str, &[u8])> = vec![("Cargo.toml", manifest.as_bytes()), (path, WARNED.as_bytes())];
            if path != "vendor/lib.rs" && manifest.contains("vendor/lib.rs") {
                files.push(("vendor/lib.rs", CLEAN.as_bytes()));
            }
            let linted = answer_of(&files);
            assert_eq!(linted.outcome, Outcome::Failed, "{path}: {}", linted.summary);
            assert!(linted.summary.contains(&format!("`{path}:2:5` error")), "{path}: {}", linted.summary);
        }
        let junk = answer_of(&[("Cargo.toml", b"[workspace]\n"), ("vendor/c/src/lib.rs", WARNED.as_bytes())]);
        assert_ne!(junk.outcome, Outcome::Failed, "no crate uses it: {}", junk.summary);
        assert!(junk.summary.contains("1 Rust file in `target/`, `vendor/`"), "{}", junk.summary);
    }

    /// Review b of #513, p3: a link into a left-out directory is read as the files there are, not taken for one that leads
    /// out of the tree.
    #[test]
    fn a_link_into_a_left_out_directory_is_followed() {
        for (link, to, module) in [("src/b.rs", "../vendor/b.rs", "vendor/b.rs"), ("src/g", "../target/gen", "target/gen/mod.rs")] {
            let lib = format!("mod {};\n", if link == "src/b.rs" { "b" } else { "g" });
            let files: [(&str, &[u8]); 3] =
                [("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", lib.as_bytes()), (module, WARNED.as_bytes())];
            let linked = Fixture { files: &files, links: &[(link, to)], submodules: &[] }.answer();
            assert_eq!((linked.outcome, title(&linked)), (Outcome::Failed, "1 finding"), "{link}: {}", linked.summary);
        }
    }

    /// Review b of #513, p3: nagz doesn't follow `include!`, so one of a link or of a left-out file isn't checked; and a link
    /// isn't counted as a file of another workspace.
    #[test]
    fn an_include_of_a_link_or_a_left_out_file_is_not_checked() {
        for (text, more, links) in [
            ("include!(\"gen.rs\");\n", vec![], vec![("src/gen.rs", "../../out.rs")]),
            ("include!( \"../target/gen.rs\" );\n", vec![("target/gen.rs", WARNED.as_bytes())], vec![]),
        ] {
            let files = [&[("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", text.as_bytes())], more.as_slice()].concat();
            let included = Fixture { files: &files, links: &links, submodules: &[] }.answer();
            assert_eq!((included.outcome, title(&included)), (Outcome::Failed, "Not all was checked"), "{text}: {}", included.summary);
            assert!(included.summary.contains("`include!` in `src/lib.rs`"), "{}", included.summary);
            assert!(!included.summary.contains("another workspace"), "{}", included.summary);
        }
        let plain = of("include!(\"gen.rs\");\n", &[("src/gen.rs", CLEAN.as_bytes())]);
        assert_eq!(plain.outcome, Outcome::Passed, "an include in the tree: {}", plain.summary);
    }

    /// The owner's rule (2026-12-20): a Rust file over a size cap isn't parsed, and the check passes with a warning on its
    /// title and at the head of its summary, naming the file and its size, wherever the file is.
    #[test]
    fn a_rust_file_over_the_size_cap_passes_with_the_warning_shown() {
        let big = format!("{WARNED}// {}\n", "x".repeat(9 << 20));
        let warned = |answer: &Answer, what: &str| {
            assert_eq!(answer.outcome, Outcome::Passed, "{what}: {}", answer.summary);
            assert!(
                title(answer).starts_with("Passed with warnings: 9.0 MiB of Rust in 1 file not checked (over the size cap)"),
                "{what}: {}",
                title(answer)
            );
            assert!(
                answer.summary.starts_with("**Passed with warnings: 9.0 MiB of Rust in 1 file not checked"),
                "{what}: {}",
                answer.summary
            );
            assert!(
                answer.summary.contains("it is 9.0 MiB, over the 4 MiB that mek parses of one Rust file"),
                "{what}: {}",
                answer.summary
            );
            assert_eq!((&answer.value["ok"], &answer.value["capped"]), (&json!(false), &json!(1)), "{what}: never read as all clean");
            assert_eq!(
                answer.value["warning"], "nagz didn't check 9.0 MiB of Rust in 1 file (over the size cap)",
                "{what}: for the `mek` check"
            );
        };
        let alone = answer_of(&[("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", big.as_bytes())]);
        warned(&alone, "the only file");
        assert!(alone.summary.contains("`src/lib.rs`"), "{}", alone.summary);
        warned(&of(&format!("mod big;\n{CLEAN}"), &[("src/big.rs", big.as_bytes())]), "a module");
        warned(&of("include!(\"big.rs\");\n", &[("src/big.rs", big.as_bytes())]), "included");
        warned(&of(CLEAN, &[("src/unused.rs", big.as_bytes())]), "unused");
        let mixed = of(&format!("mod gone;\nmod big;\n{CLEAN}"), &[("src/big.rs", big.as_bytes())]);
        assert_eq!((mixed.outcome, title(&mixed)), (Outcome::Failed, "Not all was checked"), "the rest still fails: {}", mixed.summary);
        assert!(mixed.summary.contains("**Not checked (over the size cap)**"), "{}", mixed.summary);
        assert!(mixed.summary.starts_with("**Failed: Not all was checked.** Also 9.0 MiB"), "the failure first: {}", mixed.summary);
    }

    /// Review e of #513: files that no crate uses can't push a crate's own code past the job's budget, and a failure with a
    /// file over the cap says that it failed first.
    #[test]
    fn unused_files_do_not_push_a_crate_past_the_budget() {
        let junk = format!("// {}\n", "x".repeat((4 << 20) - 100));
        for text in [WARNED.to_owned(), format!("mod gone;\n{CLEAN}")] {
            let files: Vec<(&str, &[u8])> = vec![
                ("Cargo.toml", MANIFEST.as_bytes()),
                ("aaa/a.rs", junk.as_bytes()),
                ("aaa/b.rs", junk.as_bytes()),
                ("aaa/c.rs", junk.as_bytes()),
                ("aaa/d.rs", junk.as_bytes()),
                ("src/lib.rs", text.as_bytes()),
            ];
            let answer = answer_of(&files);
            assert_eq!(answer.outcome, Outcome::Failed, "{text}: {}", answer.summary);
            assert!(answer.summary.starts_with("**Failed: "), "the failure first: {}", answer.summary);
            assert!(
                answer.summary.contains("`aaa/d.rs`: it is 4.0 MiB, past the 8 MiB"),
                "the junk is what is past it: {}",
                answer.summary
            );
            assert!(answer.value.get("warning").is_none(), "a failure has no warning for the `mek` check's title");
        }
    }

    /// Past [`MAX_PARSED`] of Rust in all, the files past it pass with the warning too.
    #[test]
    fn rust_past_the_jobs_size_cap_passes_with_the_warning_shown() {
        // One line each: cheap to lex.
        let one = format!("// {}\n", "x".repeat(7 << 19));
        let names: Vec<String> = (0..4).map(|n| format!("src/m{n:02}.rs")).collect();
        let lib: String = (0..4).map(|n| format!("mod m{n:02};\n")).collect();
        let mut files: Vec<(&str, &[u8])> = vec![("Cargo.toml", MANIFEST.as_bytes()), ("src/lib.rs", lib.as_bytes())];
        files.extend(names.iter().map(|name| (name.as_str(), one.as_bytes())));
        let total = answer_of(&files);
        assert_eq!(total.outcome, Outcome::Passed, "14 MiB in all: {}", total.summary);
        assert!(
            title(&total).starts_with("Passed with warnings: ") && title(&total).ends_with("not checked (over the size cap)"),
            "{}",
            title(&total)
        );
        assert!(total.summary.contains("past the 8 MiB of Rust that mek parses for one job"), "{}", total.summary);
    }

    /// Review c of #513, blocker 2: a member read later whose only target is in a left-out directory is linted.
    #[test]
    fn a_member_read_later_is_linted_from_its_targets() {
        for (lib, at) in [("target/l.rs", "vendor/c/target/l.rs"), ("../../target/l.rs", "target/l.rs"), ("../../.gen/l.rs", ".gen/l.rs")] {
            let member = format!("{MANIFEST}[lib]\npath = \"{lib}\"\n");
            let linted = answer_of(&[
                ("Cargo.toml", b"[workspace]\nmembers = [\"vendor/c\"]\n"),
                ("vendor/c/Cargo.toml", member.as_bytes()),
                (at, WARNED.as_bytes()),
            ]);
            assert_eq!(linted.outcome, Outcome::Failed, "{lib}: {}", linted.summary);
            assert!(linted.summary.contains(&format!("`{at}:2:5` error")), "{lib}: {}", linted.summary);
            assert!(!linted.summary.contains("another workspace"), "{lib}: {}", linted.summary);
        }
    }

    /// Review c of #513, blocker 3: a crate reached only through a directory link into a left-out directory is linted.
    #[test]
    fn a_crate_behind_a_directory_link_into_a_left_out_directory_is_linted() {
        let gen_lib = format!("{MANIFEST}[lib]\npath = \"gen/lib.rs\"\n");
        for (manifest, link, to, file) in
            [(gen_lib.as_str(), "gen", "vendor/gen", "vendor/gen/lib.rs"), (MANIFEST, "src", "vendor/a/src", "vendor/a/src/lib.rs")]
        {
            let files: [(&str, &[u8]); 2] = [("Cargo.toml", manifest.as_bytes()), (file, WARNED.as_bytes())];
            let linked = Fixture { files: &files, links: &[(link, to)], submodules: &[] }.answer();
            assert_eq!(linked.outcome, Outcome::Failed, "{link}: {}", linked.summary);
            assert!(linked.summary.contains("error: unneeded `return`"), "{link}: {}", linked.summary);
        }
    }

    /// Review c of #513, p3: an `include!` whose path isn't a plain string literal, or of a file that isn't there, is
    /// unchecked; one in a comment or a string is no `include!`.
    #[test]
    fn an_include_that_mek_cannot_follow_is_unchecked() {
        for text in [
            "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/vendor/gen.rs\"));\n",
            "include!(r\"../target/gen.rs\");\n",
            "include! {\"../target/gen.rs\"}\n",
            "macro_rules! from {\n    ($p:literal) => {\n        include!($p);\n    };\n}\nfrom!(\"../target/gen.rs\");\n",
            "include!(\"missing.rs\");\n",
        ] {
            let included = of(text, &[("target/gen.rs", WARNED.as_bytes()), ("vendor/gen.rs", WARNED.as_bytes())]);
            assert_eq!((included.outcome, title(&included)), (Outcome::Failed, "Not all was checked"), "{text}: {}", included.summary);
        }
        let quiet = of(
            "// include!(\"x.rs\");\n/* include!(y) */\npub const S: &str = \"include!(z)\";\npub const R: &str = r#\"include!(w)\"#;\n",
            &[],
        );
        assert_eq!((quiet.outcome, title(&quiet)), (Outcome::Passed, "No findings"), "{}", quiet.summary);
    }

    /// Review d of #513, its blocker: an `include!` of a file that nagz doesn't lint, as the root's `Cargo.toml` excludes its
    /// directory or it is in another workspace, is unchecked.
    #[test]
    fn an_include_of_a_file_nagz_does_not_lint_is_unchecked() {
        let excluded = format!("{MANIFEST}[workspace]\nexclude = [\"gen\"]\n");
        for (manifest, text, more) in [
            (excluded.as_str(), "include!(\"../gen/x.rs\");\n", vec![("gen/x.rs", WARNED.as_bytes())]),
            (
                MANIFEST,
                "include!(\"../other/src/x.rs\");\n",
                vec![("other/Cargo.toml", b"[workspace]\n".as_slice()), ("other/src/x.rs", WARNED.as_bytes())],
            ),
        ] {
            let files = [&[("Cargo.toml", manifest.as_bytes()), ("src/lib.rs", text.as_bytes())], more.as_slice()].concat();
            let included = answer_of(&files);
            assert_eq!((included.outcome, title(&included)), (Outcome::Failed, "Not all was checked"), "{text}: {}", included.summary);
            assert!(included.summary.contains("`include!` in `src/lib.rs` loads it, and nagz didn't lint it"), "{}", included.summary);
        }
        let linted = of("include!(\"gen.rs\");\n", &[("src/gen.rs", CLEAN.as_bytes())]);
        assert_eq!(linted.outcome, Outcome::Passed, "nagz lints `src/gen.rs`: {}", linted.summary);
    }

    /// Review d of #513, p3: the shapes the scanner before the lexer missed.
    #[test]
    fn includes_are_found_past_odd_literals_and_spacing() {
        let found = |text: &str| includes(Path::new("src/lib.rs"), text);
        let wanted = vec![Include::Path(PathBuf::from("src/x.rs"))];
        for text in [
            "const C: [char; 2] = ['\\'','\"'];\ninclude!(\"x.rs\");\n",
            "const C: [char; 2] = ['é','\"'];\ninclude!(\"x.rs\");\n",
            "const C: &core::ffi::CStr = cr\"\\\";\ninclude!(\"x.rs\");\n",
            "include !(\"x.rs\");\n",
            "include/**/!(\"x.rs\");\n",
            "::std::include! [ \"x.rs\" ];\n",
            "r#include!(\"x.rs\");\n",
        ] {
            assert_eq!(found(text), wanted, "{text}");
        }
        assert_eq!(found("my_include!(\"x.rs\");\nfn include() {}\n"), vec![], "not an include");
    }

    mod props {
        use super::*;
        use tear_pbt::prelude::*;
        use tear_pbt::property;

        /// Pieces of Rust that hold no `include!`, many of them tricky to lex: comments, literals of every kind, lifetimes. No
        /// piece is a bare `include`: before a `!` it would be one.
        const NOISE: &[&str] = &[
            "fn f() {}",
            "// include!(\"a.rs\")\n",
            "/* include!(\"b.rs\") /* nested */ */",
            "/// a doc \"quote\n",
            "\"include!(\\\"c.rs\\\")\"",
            "r\"include!(d)\"",
            "r#\"\" include!(e) \"#",
            "br##\"x\"#y\"##",
            "b\"\\\"\"",
            "c\"\\\"\"",
            "cr\"\\\"",
            "'a'",
            "'\\''",
            "'\"'",
            "b'\"'",
            "'\\u{22}'",
            "'é'",
            "'static",
            "'label: loop {}",
            "<'a>",
            "x",
            "fn include() {}",
            "include_str!(\"f.rs\")",
            "my_include!(\"g.rs\")",
            "[",
            "]",
            "(",
            ")",
            "{",
            "}",
            ";",
            ",",
            "!",
            "#[cfg(test)]",
            "1.0e3",
            "0x_ff_u8",
            " ",
            "\n",
            "\t",
        ];

        /// What follows the noise: an `include!` of `x.rs` in one of the ways rustc takes it.
        const INCLUDE: &[&str] = &[
            "include!(\"x.rs\");",
            "include! (\"x.rs\");",
            "include !(\"x.rs\");",
            "include/**/!(\"x.rs\");",
            "std::include!{\"x.rs\"}",
            "include![\n\"x.rs\"\n];",
            "r#include!(\"x.rs\");",
        ];

        fn piece(pool: &'static [&'static str]) -> Gen<&'static str> {
            let last = u32::try_from(pool.len().saturating_sub(1)).unwrap_or(0);
            gens::u32_range(0..=last).map(move |n| pool.get(usize::try_from(n).unwrap_or(0)).copied().unwrap_or(""))
        }

        /// After any noise, an `include!` is found, and the noise adds none.
        #[test]
        fn every_include_after_any_noise_is_found_and_only_it() {
            property((gens::vec(piece(NOISE), 0..=24), piece(INCLUDE)), |_cx, (noise, include): (Vec<&str>, &str)| {
                let text = format!("{}\n{include}\n", noise.join(" "));
                prop_assert_eq!(includes(Path::new("src/lib.rs"), &text), vec![Include::Path(PathBuf::from("src/x.rs"))], "{text}");
            })
            .check();
        }

        /// Any text ends, and gives no more `include!`s than it has words `include`.
        #[test]
        fn any_text_is_scanned() {
            let char_piece = gens::u32_range(0..=0x0011_0000).map(|n| char::from_u32(n).unwrap_or('"').to_string());
            let text =
                gens::vec(gens::one_of(vec![char_piece, piece(NOISE).map(str::to_owned), piece(INCLUDE).map(str::to_owned)]), 0..=40);
            property(text, |_cx, parts: Vec<String>| {
                let text = parts.concat();
                prop_assert!(includes(Path::new("a/b.rs"), &text).len() <= text.matches("include").count(), "{text}");
            })
            .check();
        }
    }
}
