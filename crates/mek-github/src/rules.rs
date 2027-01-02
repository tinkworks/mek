//! `repoRules()`: [repo-rules](https://github.com/tinkworks/repo-rules) on the merge's files.
//!
//! It runs in a process of its own within [`LIMITS`], as a parse does (`parser.rs`): one process names a job's inputs,
//! and one checks. The process gets the rules and the merge's paths, and asks for each file and link it comes to. The
//! server reads them, from the mirror or from GitHub's API: the process has no token, and none of the server's
//! environment.

use crate::api::{File, InstallationApi, Sha};
use crate::lock::{findings, findings_and_more};
use crate::parser::{Limits, Running, Stopped, Unjudged, heard, receive, receive_within, said, send, send_json, with_process, wrong};
use crate::pipeline::{
    Context, MAX_API_READS, MAX_MIRROR_FILES, MAX_REPO_FILES, MAX_REPO_TEXT, MAX_TEXT, RulesFile, unanswered as no_answer,
};
use crate::repo_toml;
use crate::trees::{Listing, Tree};
use crate::turns::{BUSY, PATIENCE, RULES, with_run};
use mek_runs::{Answer, Inputs, Kind, Outcome};
use repo_rules::{Entry, Found, Rules};
use serde::Deserialize;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// What one process for the rules may take. The memory adds to a parse's, which may run beside it (`turns.rs`).
pub const LIMITS: Limits = Limits { mib: 256, work: Duration::from_secs(20), wait: Duration::from_mins(2) };

/// How much longer than its process may run the server waits for a call, whose read may be one that doesn't end.
const SLACK: Duration = Duration::from_secs(10);

/// How long naming a job's inputs waits for its turn: the run waits with it. Without them no earlier answer is reused.
const NAMING_PATIENCE: Duration = Duration::from_secs(20);

/// The longest message from the process: an answer's value and summary, and a path, are shorter (`mek_runs::Answer`).
const MAX_SAID: u64 = 2 << 20;

/// The most bytes of notes in a job's value, which holds 64 KiB in all (`mek_runs::Answer`). The rest are counted.
const MAX_NOTES_VALUE: usize = 32 << 10;

/// The most text that one call reads from GitHub's API. It is kept while the call lasts.
const MAX_API_TEXT: usize = 32 << 20;

/// The longest path that is asked for.
const MAX_PATH: usize = 64 << 10;

/// The longest target of a symbolic link that mek follows, in bytes: the longest path Linux takes.
const MAX_TARGET: usize = 4096;
/// The most names in one target.
const MAX_TARGET_NAMES: usize = 64;
/// The most symbolic links that the rules of one call may come to.
const MAX_RULE_LINKS: usize = 10_000;
/// Stands for a target over [`MAX_TARGET`] or [`MAX_TARGET_NAMES`]. No path has a NUL, so the link leads nowhere.
const TARGET_TOO_LONG: &str = "\0(a target too long to follow)";

/// Where a file that repo-rules asks for is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ReadFrom {
    Merge,
    /// The base a ratchet compares with.
    Base,
    /// The target of the symbolic link at this path of the merge.
    Target,
}

impl ReadFrom {
    const ALL: [(ReadFrom, &str); 3] = [(ReadFrom::Merge, "merge"), (ReadFrom::Base, "base"), (ReadFrom::Target, "target")];

    fn name(self) -> &'static str {
        ReadFrom::ALL.iter().find(|(from, _)| *from == self).map_or("", |(_, name)| name)
    }
}

/// Gives a file's text; `None` when it isn't there.
type Fetch<'a> = dyn FnMut(ReadFrom, &str) -> Result<Option<String>, String> + 'a;

/// What a process is asked about.
struct Question {
    /// The text of `repo-rules.toml`.
    rules: Arc<str>,
    /// The merge's tree, as [`listing`] writes it.
    listing: String,
    /// The commit a ratchet compares with.
    base: String,
    /// Whether the files come from the mirror, which bounds how many there may be.
    mirrored: bool,
}

/// A tree's entries as one text: each one's kind and path, ended by a NUL, which no path has.
fn listing(entries: &Listing) -> String {
    let mut out = String::with_capacity(entries.iter().map(|entry| entry.path.len().saturating_add(2)).fold(0, usize::saturating_add));
    for entry in entries.iter() {
        out.push(match entry.kind {
            Kind::File | Kind::Executable => 'f',
            Kind::Link => 'l',
            Kind::Submodule => 's',
        });
        out.push_str(entry.path);
        out.push('\0');
    }
    out
}

/// The kind, as [`listing`] has it, and path of each entry.
fn listed(listing: &str) -> impl Iterator<Item = (u8, &str)> {
    listing.split_terminator('\0').filter_map(|entry| Some((*entry.as_bytes().first()?, entry.get(1..)?)))
}

/// The files an `agree` rule reads, named in the rules text. `Rules::scope` does not select them (they are
/// read by name, whenever the check runs), so a job's inputs must name them another way: they are what the
/// answer depends on besides the scoped files. A text this cannot read gives no inputs, and nothing is reused.
fn agree_files(text: &str) -> Option<HashSet<String>> {
    #[derive(Deserialize)]
    struct At {
        file: String,
    }
    #[derive(Deserialize)]
    struct Agree {
        #[serde(default)]
        at: Vec<At>,
    }
    #[derive(Deserialize)]
    struct Rules {
        #[serde(default)]
        agree: Vec<Agree>,
    }
    let rules: Rules = repo_toml::parse(text).ok()?;
    Some(rules.agree.into_iter().flat_map(|agree| agree.at.into_iter().map(|at| at.file)).collect())
}

/// For each entry, whether the check's answer depends on it (`Context::repo_inputs`); `None` for rules that can't be read.
fn reads(question: &Question) -> Option<Vec<bool>> {
    repo_toml::check(&question.rules).ok()?;
    let rules = Rules::parse(&question.rules).ok()?;
    let scope = rules.scope(&[]).ok()?;
    let agree = agree_files(&question.rules)?;
    let mut missing: HashSet<&str> = agree.iter().map(String::as_str).collect();
    let mut follows = false;
    let mut out = Vec::new();
    for (kind, path) in listed(&question.listing) {
        missing.remove(path);
        let read = path == "repo-rules.toml" || scope.has(path) || agree.contains(path);
        follows |= read && kind == b'l';
        out.push(read);
    }
    if follows || !missing.is_empty() {
        out.fill(true);
    }
    Some(out)
}

fn failed(title: &str, lines: &[String]) -> Result<Answer, mek_runs::Error> {
    let value = json!({"ok": false, "conclusion": "failure", "title": title});
    Answer::new(Outcome::Failed, value, &findings(&[("Why", lines)]))
}

fn unanswered(why: &str) -> Result<Answer, crate::api::Error> {
    no_answer("Rules not checked", why)
}

/// The tree that repo-rules follows links by. `read` gives the target of the link at a path, and is asked for each link
/// once, when a rule comes to it.
fn links_followed<'a>(
    entries: Vec<(String, Entry)>,
    links: &'a BTreeSet<String>,
    mut read: impl FnMut(&str) -> Result<Option<String>, String> + 'a,
) -> repo_rules::Tree<'a> {
    let mut followed = 0usize;
    repo_rules::Tree::new(entries).asking(move |path| {
        // The link there, or one below: a folder that holds only links is a folder too.
        let below = format!("{path}/");
        let first_below = || links.range(below.clone()..).next().filter(|link| link.starts_with(&below));
        let Some(link) = links.get(path).or_else(first_below) else { return Ok(Vec::new()) };
        followed = followed.saturating_add(1);
        anyhow::ensure!(followed <= MAX_RULE_LINKS, "the rules come to over {MAX_RULE_LINKS} symbolic links, more than mek follows");
        let target = read(link).map_err(anyhow::Error::msg)?.ok_or_else(|| anyhow::anyhow!("no target of the symbolic link {link}"))?;
        let long = target.len() > MAX_TARGET || target.split('/').count() > MAX_TARGET_NAMES;
        let target = if long { TARGET_TOO_LONG.to_owned() } else { target };
        Ok(vec![(link.clone(), Entry::Symlink(target))])
    })
}

/// [`TARGET_TOO_LONG`] in a message, without its NUL.
fn readable(text: &str) -> String {
    text.replace(TARGET_TOO_LONG, TARGET_TOO_LONG.trim_start_matches('\0'))
}

/// The job's answer. `fetch` is asked for each file as repo-rules comes to it.
fn judge(question: &Question, fetch: &mut Fetch<'_>) -> Result<Answer, mek_runs::Error> {
    if let Err(why) = repo_toml::check(&question.rules) {
        return failed("Couldn't check", &[format!("mek doesn't read `repo-rules.toml`: {why}")]);
    }
    let mut rules = match Rules::parse(&question.rules) {
        Ok(rules) => rules,
        Err(error) => return failed("Rules can't be parsed", &[format!("{error:#}")]),
    };
    // As the command line without `--external`: mek visits no other site, so their links aren't kept.
    rules.only_count_links();
    let scope = match rules.scope(&[]) {
        Ok(scope) => scope,
        Err(error) => return failed("Rules can't be checked", &[format!("{error:#}")]),
    };
    let (mut paths, mut entries, mut links) = (Vec::new(), Vec::new(), BTreeSet::new());
    for (kind, path) in listed(&question.listing) {
        if kind != b's' && scope.has(path) {
            paths.push(path.to_owned());
        }
        match kind {
            b'l' => {
                links.insert(path.to_owned());
            }
            b's' => entries.push((path.to_owned(), Entry::Submodule)),
            _ => entries.push((path.to_owned(), Entry::File)),
        }
    }
    let most = if question.mirrored { MAX_MIRROR_FILES } else { MAX_REPO_FILES };
    if paths.len() > most {
        if paths.len() <= MAX_MIRROR_FILES {
            let why = format!("mek has no mirror now, and the rules look at over {most} files, more than it reads from GitHub.");
            let value = json!({"ok": false, "conclusion": "failure", "title": "Rules not checked"});
            return Answer::new(Outcome::NoAnswer, value, &findings(&[("Why", &[why])]));
        }
        return failed("Too many files to check", &[format!("The rules look at over {most} files, more than mek checks.")]);
    }
    let checked = match check(&rules, paths, entries, &links, &question.base, fetch) {
        Ok(checked) => checked,
        Err(error) => return failed("Rules can't be checked", &[readable(&format!("{error:#}"))]),
    };
    report(&checked)
}

/// The answer for what was checked. Of very many problems or notes repo-rules keeps only the first, and counts the rest.
fn report(checked: &repo_rules::Checked) -> Result<Answer, mek_runs::Error> {
    let problems: Vec<String> = checked.problems.iter().map(|problem| readable(&problem.to_string())).collect();
    let (notes, notes_left_out) = (&checked.notes, checked.notes_left_out);
    let count = problems.len().saturating_add(checked.problems_left_out);
    let (outcome, ok, conclusion, title) = if count == 0 {
        (Outcome::Passed, true, "success", "Rules hold".to_owned())
    } else {
        (Outcome::Failed, false, "failure", format!("{count} problem{}", if count == 1 { "" } else { "s" }))
    };
    let mut room = MAX_NOTES_VALUE;
    let kept: Vec<&String> = notes
        .iter()
        .take_while(|note| {
            let left = room.checked_sub(Value::from(note.as_str()).to_string().len().saturating_add(1));
            room = left.unwrap_or(0);
            left.is_some()
        })
        .collect();
    let mut value = json!({"ok": ok, "conclusion": conclusion, "title": title, "notes": kept});
    let dropped = notes.len().saturating_sub(kept.len()).saturating_add(notes_left_out);
    if dropped > 0 {
        value["notesLeftOut"] = dropped.into();
    }
    let summary = if count == 0 && notes.is_empty() {
        "Every rule in `repo-rules.toml` holds.".to_owned()
    } else {
        findings_and_more(&[("Problems", &problems, checked.problems_left_out), ("Notes", notes, notes_left_out)])
    };
    Answer::new(outcome, value, &summary)
}

/// repo-rules' check. It follows symbolic links as the command line does, by the merge's tree.
fn check(
    rules: &Rules,
    paths: Vec<String>,
    entries: Vec<(String, Entry)>,
    links: &BTreeSet<String>,
    base: &str,
    fetch: &mut Fetch<'_>,
) -> anyhow::Result<repo_rules::Checked> {
    // Three readers, one at a time.
    let fetch = RefCell::new(fetch);
    let ask = |from: ReadFrom, path: &str| -> Result<Option<String>, String> {
        if path.len() > MAX_PATH {
            return Err(format!("{path:.100}… is no path: it has over {MAX_PATH} bytes"));
        }
        (fetch.borrow_mut())(from, path)
    };
    let mut read = |path: &str| {
        let text = ask(ReadFrom::Merge, path).map_err(anyhow::Error::msg)?.ok_or_else(|| anyhow::anyhow!("no {path}"))?;
        // A boundary rule parses the manifest.
        if path.ends_with("Cargo.toml") {
            repo_toml::check(&text).map_err(|why| anyhow::anyhow!("mek doesn't read {path}: {why}"))?;
        }
        Ok(text)
    };
    let mut at_base = |path: &str| ask(ReadFrom::Base, path).map_err(anyhow::Error::msg);
    // mek has no list of what differs from the base, so a `may = "not-grow"` rule can't be checked, and fails.
    let mut changes = |_: &dyn Fn(&str) -> bool| Err(anyhow::anyhow!("mek can't check `may = \"not-grow\"` yet"));
    let tree = links_followed(entries, links, |link| ask(ReadFrom::Target, link));
    // As the command line: a link to a folder is no file, and no `files` pattern reads it.
    let (mut files, mut notes) = (Vec::with_capacity(paths.len()), Vec::new());
    for path in paths {
        if links.contains(&path) && matches!(tree.resolve(&path)?, Found::Dir(_)) {
            notes.push(format!("{path} is a symlink to a folder, so no `files` pattern reads it"));
        } else {
            files.push(path);
        }
    }
    let mut checked =
        rules.check(&[], &files, &tree, &mut read, Some(repo_rules::Base { rev: base, read: &mut at_base, changes: &mut changes }))?;
    checked.notes_before(notes);
    Ok(checked)
}

/// The process's side: `question` says what is asked, and the rules and the listing follow it.
pub(crate) fn serve(question: &Value, from: &mut impl Read, out: &mut impl Write) -> io::Result<()> {
    let mut text = || String::from_utf8(receive(from)?).map_err(|_| wrong("not UTF-8"));
    let (rules, listing) = (text()?, text()?);
    let base = question["base"].as_str().unwrap_or_default().to_owned();
    let asked = Question { rules: rules.into(), listing, base, mirrored: question["mirrored"] == true };
    if question["repoRules"] == "reads" {
        send(out, &reads(&asked).map_or_default(|reads| reads.into_iter().map(u8::from).collect::<Vec<u8>>()))?;
        return out.flush();
    }
    let mut fetch = |at: ReadFrom, path: &str| {
        ask_for(at, path, from, out).unwrap_or_else(|error| Err(format!("mek's checker lost the server: {error}")))
    };
    let judged = judge(&asked, &mut fetch).map_err(|error| error.to_string());
    send_json(out, &said(&judged))?;
    out.flush()
}

/// What the server's answer about a file begins with: its text, or why there is none, follows.
const TEXT: &[u8] = b"text";
const MISSING: &[u8] = b"missing";

/// Asks the server for a file's text.
fn ask_for(at: ReadFrom, path: &str, from: &mut impl Read, out: &mut impl Write) -> io::Result<Result<Option<String>, String>> {
    send_json(out, &json!({"read": at.name(), "path": path}))?;
    out.flush()?;
    let (what, text) = (receive(from)?, receive(from)?);
    let text = String::from_utf8(text).map_err(|_| wrong("not UTF-8"))?;
    Ok(match what.as_slice() {
        TEXT => Ok(Some(text)),
        MISSING => Ok(None),
        _ => Err(text),
    })
}

/// The server's side of a question's start.
fn put(what: &str, question: &Question, out: &mut impl Write) -> io::Result<()> {
    send_json(out, &json!({"repoRules": what, "base": question.base, "mirrored": question.mirrored}))?;
    send(out, question.rules.as_bytes())?;
    send(out, question.listing.as_bytes())?;
    out.flush()
}

/// The server's side of [`judge`]: gives each file that is asked for, until the answer comes.
fn answer(
    question: &Question,
    fetch: &mut Fetch<'_>,
    sent: &Cell<usize>,
    from: &mut impl Read,
    out: &mut impl Write,
) -> Result<Answer, Stopped> {
    put("check", question, out)?;
    loop {
        let said: Value = serde_json::from_slice(&receive_within(from, MAX_SAID)?).map_err(io::Error::from)?;
        let Some(name) = said["read"].as_str() else { return heard(&said) };
        let at = ReadFrom::ALL.iter().find(|(_, known)| *known == name).map(|(at, _)| *at);
        let (Some(at), Some(path)) = (at, said["path"].as_str()) else { return Err(wrong("no file is asked for").into()) };
        let (what, text) = match fetch(at, path) {
            Ok(Some(text)) => (TEXT, text),
            Ok(None) => (MISSING, String::new()),
            Err(why) => (&b"error"[..], why),
        };
        sent.set(sent.get().saturating_add(text.len()));
        send(out, what)?;
        send(out, text.as_bytes())?;
        out.flush()?;
    }
}

/// [`reads`] from a process of `program`. Blocks.
fn reads_by(program: &Path, limits: Limits, running: &Running, question: &Question) -> Result<Option<Vec<bool>>, Unjudged> {
    with_process((program, limits, running), |from, out, _| {
        put("reads", question, out)?;
        let most = u64::try_from(question.listing.len()).map_err(io::Error::other)?;
        let read = receive_within(from, most)?;
        Ok((!read.is_empty()).then(|| read.into_iter().map(|read| read == 1).collect()))
    })
}

/// [`judge`] by a process of `program`. Blocks.
fn judge_by(program: &Path, limits: Limits, running: &Running, question: &Question, fetch: &mut Fetch<'_>) -> Result<Answer, Unjudged> {
    with_process((program, limits, running), |from, out, sent| answer(question, fetch, sent, from, out))
}

/// Does `work`, which starts a process with `limits` and what it is given, in the turn of `repository`'s call. The process
/// ends with the run, and the turn when the call's time is over, also when `work` is at a read that doesn't end.
pub(crate) async fn in_turn<T: Send + 'static>(
    limits: Limits,
    repository: String,
    first: bool,
    patience: Duration,
    work: impl FnOnce(&Running) -> T + Send + 'static,
) -> Result<T, &'static str> {
    let stopped = "mek's checker stopped";
    let call = async move {
        let Some(_turn) = RULES.turn(&repository, first, patience).await else { return Err(BUSY) };
        let running = Running::of(&repository);
        // Dropped before the turn is, so that no two processes run.
        let _ends = running.ends_with_run();
        let done = tokio::task::spawn_blocking(move || work(&running));
        if let Ok(done) = tokio::time::timeout(limits.wait.saturating_add(SLACK), done).await {
            done.map_err(|_| stopped)
        } else {
            tracing::warn!(repository, "a read for a process didn't end: its call goes on without it");
            Err("mek couldn't read the files in time")
        }
    };
    with_run(call).await.unwrap_or(Err(stopped))
}

/// What the thread that talks with the process asks of the run, which has the token for GitHub's API.
enum Asked {
    /// The merge's tree, which the mirror couldn't list.
    Tree(std::sync::mpsc::SyncSender<Tree>),
    File(Wanted),
}

/// One file that is read from GitHub's API.
struct Wanted {
    from: ReadFrom,
    /// The file's path, or the id of the blob that holds a link's target: asked for by its path, GitHub answers with the
    /// file the link leads to.
    name: String,
    reply: std::sync::mpsc::SyncSender<Result<Option<String>, String>>,
}

/// The server's reads for one call, on its blocking thread: the mirror's, and for what that can't answer the API's, once
/// per file.
struct Files {
    mirrored: Mirrored,
    base: String,
    merge: String,
    tree: Tree,
    /// The places in `tree` of the merge's symbolic links, by their paths.
    links: Vec<usize>,
    api: mpsc::UnboundedSender<Asked>,
    fetched: BTreeMap<(ReadFrom, String), Result<Option<String>, String>>,
}

/// The places in `tree` of its symbolic links, sorted by path.
fn links_of(tree: &Listing) -> Vec<usize> {
    let mut links: Vec<usize> = tree.iter().enumerate().filter(|(_, entry)| entry.kind == Kind::Link).map(|(at, _)| at).collect();
    links.sort_unstable_by_key(|at| tree.get(*at).map(|entry| entry.path));
    links
}

/// The blob that holds the target of the symbolic link at `path`, one of `links`.
fn link_at<'a>(tree: &'a Listing, links: &[usize], path: &str) -> Option<&'a str> {
    let at = links.binary_search_by_key(&Some(path), |at| tree.get(*at).map(|entry| entry.path)).ok()?;
    Some(tree.get(*links.get(at)?)?.sha)
}

impl Files {
    fn fetch(&mut self, from: ReadFrom, path: &str) -> Result<Option<String>, String> {
        let (name, found) = match from {
            ReadFrom::Merge => (path, self.mirrored.read(&self.merge, path)),
            ReadFrom::Base => (path, self.mirrored.read(&self.base, path)),
            ReadFrom::Target => {
                let Some(id) = link_at(&self.tree, &self.links, path) else { return Ok(None) };
                (id, self.mirrored.target(id))
            }
        };
        if let Some(found) = found {
            return found;
        }
        let key = (from, name.to_owned());
        if let Some(fetched) = self.fetched.get(&key) {
            return fetched.clone();
        }
        let gone = |()| "mek stopped reading files".to_owned();
        let (reply, answered) = std::sync::mpsc::sync_channel(1);
        self.api.send(Asked::File(Wanted { from, name: name.to_owned(), reply })).map_err(|_| gone(()))?;
        let fetched = answered.recv().map_err(|_| gone(()))?;
        self.fetched.insert(key, fetched.clone());
        fetched
    }
}

/// `repoRules()`' reads from the mirror, within the same limits as the API's.
struct Mirrored {
    mirror: Option<crate::mirrored::Mirror>,
    total: usize,
}

impl Mirrored {
    /// The file at `path` in `rev`; `None` when there is no mirror or it failed, for the caller to ask GitHub.
    fn read(&mut self, rev: &str, path: &str) -> Option<Result<Option<String>, String>> {
        let read = self.mirror.as_ref()?.read(rev, path, MAX_TEXT);
        self.text(path, read)
    }

    /// The target of the symbolic link whose blob has this id, as [`Mirrored::read`].
    fn target(&mut self, id: &str) -> Option<Result<Option<String>, String>> {
        match self.mirror.as_ref()?.blobs(&[id], MAX_TARGET, MAX_TARGET).map(|blobs| blobs.into_iter().next()) {
            Ok(Some(mek_git::Blob::TooLarge(_))) => Some(Ok(Some(TARGET_TOO_LONG.to_owned()))),
            blob => self.text(id, blob.map(|blob| blob.unwrap_or(mek_git::Blob::Missing))),
        }
    }

    fn text(&mut self, path: &str, read: Result<mek_git::Blob, mek_git::Error>) -> Option<Result<Option<String>, String>> {
        match read {
            Ok(mek_git::Blob::Missing) => Some(Ok(None)),
            Ok(mek_git::Blob::TooLarge(_)) => Some(Err(format!("`{path}` is over {} KiB, the most mek reads of it.", MAX_TEXT >> 10))),
            Ok(mek_git::Blob::Bytes(bytes)) => {
                self.total = self.total.saturating_add(bytes.len());
                if self.total > MAX_REPO_TEXT {
                    return Some(Err(format!("mek read over {} MiB of files for this call, the most it checks", MAX_REPO_TEXT >> 20)));
                }
                Some(Ok(Some(String::from_utf8_lossy(&bytes).into_owned())))
            }
            Err(error) => {
                tracing::warn!(%error, "the mirror couldn't read a file for repo-rules; asking GitHub");
                None
            }
        }
    }
}

/// The reads of one call from GitHub's API.
struct FromApi<'a> {
    github: &'a InstallationApi<'a>,
    base: &'a Sha,
    merge: &'a Sha,
    total: usize,
    calls: usize,
    /// Why a file couldn't be read, which says nothing of the code.
    unread: Option<String>,
}

impl FromApi<'_> {
    async fn read(&mut self, wanted: &Wanted) -> Result<Option<String>, String> {
        self.calls = self.calls.saturating_add(1);
        if self.calls > MAX_API_READS {
            let why = format!(
                "mek's mirror couldn't answer, and reading over {MAX_API_READS} files from GitHub's API one call each is more than mek does for one check"
            );
            self.unread.get_or_insert_with(|| why.clone());
            return Err(why);
        }
        let what = "reading a file for repo-rules";
        let file = match wanted.from {
            ReadFrom::Merge => self.github.file(what, self.merge, &wanted.name, MAX_TEXT).await,
            ReadFrom::Base => self.github.file(what, self.base, &wanted.name, MAX_TEXT).await,
            ReadFrom::Target => self.github.blob(what, &wanted.name, MAX_TARGET).await,
        };
        match file {
            Ok(File::Bytes(bytes)) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                self.total = self.total.saturating_add(text.len());
                if self.total > MAX_API_TEXT {
                    let why = format!(
                        "mek's mirror couldn't answer, and the files are over {} MiB, the most mek reads from GitHub's API for one check",
                        MAX_API_TEXT >> 20
                    );
                    return Err(self.unread.get_or_insert(why).clone());
                }
                Ok(Some(text))
            }
            Ok(File::Missing) => Ok(None),
            Ok(File::TooLarge) if wanted.from == ReadFrom::Target => Ok(Some(TARGET_TOO_LONG.to_owned())),
            Ok(File::TooLarge) => Err(format!("`{}` is over {} KiB, the most mek reads of it.", wanted.name, MAX_TEXT >> 10)),
            Err(error) => Err(self.unread.get_or_insert_with(|| error.to_string()).clone()),
        }
    }
}

impl Context<'_> {
    /// The reads of one call from GitHub's API.
    fn api_reads(&self) -> FromApi<'_> {
        FromApi { github: self.github, base: self.base, merge: self.merge, total: 0, calls: 0, unread: None }
    }

    /// Does `work` in its turn with the merge's tree, which it gets only then: many calls wait for theirs, and a tree is
    /// large. What `work` asks for is read by `api`.
    async fn with_tree<T: Send + 'static>(
        &self,
        patience: Duration,
        api: &mut FromApi<'_>,
        work: impl FnOnce(&Running, Tree, mpsc::UnboundedSender<Asked>) -> T + Send + 'static,
    ) -> Result<Result<T, &'static str>, crate::api::Error> {
        // What is wrong with the tree needs no turn.
        drop(self.tree_entries(self.merge).await?);
        let (ask, mut asked) = mpsc::unbounded_channel();
        let (trees, mirror) = (Arc::clone(&self.trees), self.mirror.clone());
        let (repository, merge) = (self.repository.clone(), self.merge.as_str().to_owned());
        let call = move |running: &Running| {
            // Without the run where it can: it may be at another job.
            let here = trees.get(&repository, &merge).or_else(|| trees.listed(mirror.as_ref()?, &repository, &merge).ok());
            let tree = if let Some(tree) = here {
                tree
            } else {
                let (reply, answered) = std::sync::mpsc::sync_channel(1);
                ask.send(Asked::Tree(reply)).ok()?;
                answered.recv().ok()?
            };
            Some(work(running, tree, ask))
        };
        let mut calling = std::pin::pin!(in_turn(LIMITS, self.github.repository_name(), self.goes_first(), patience, call));
        let mut unlisted = None;
        let done = loop {
            tokio::select! {
                done = &mut calling => break done,
                Some(asked) = asked.recv() => match asked {
                    Asked::Tree(reply) => match self.tree_entries(self.merge).await {
                        Ok(tree) => drop(reply.send(tree)),
                        Err(error) => unlisted = Some(error),
                    },
                    Asked::File(wanted) => drop(wanted.reply.send(api.read(&wanted).await)),
                },
            }
        };
        match (done, unlisted) {
            (Ok(Some(done)), _) => Ok(Ok(done)),
            (_, Some(error)) => Err(error),
            (Ok(None), None) => Ok(Err("mek couldn't list the files")),
            (Err(why), None) => Ok(Err(why)),
        }
    }

    /// The inputs of an answer on the rules `text`, as `named` makes them of the tree and, for each of its entries, whether
    /// the answer depends on it. `None` when that can't be told.
    pub(crate) async fn rules_read(
        &self,
        text: Arc<str>,
        named: impl FnOnce(&Listing, Vec<bool>) -> Inputs + Send + 'static,
    ) -> Result<Option<Inputs>, crate::api::Error> {
        let work = move |running: &Running, tree: Tree, _| {
            let question = Question { rules: text, listing: listing(&tree), base: String::new(), mirrored: false };
            let read = match crate::parser::program() {
                Some(program) => reads_by(program, LIMITS, running, &question).ok()?,
                None => reads(&question),
            };
            drop(question);
            read.filter(|read| read.len() == tree.len()).map(|read| named(&tree, read))
        };
        Ok(self.with_tree(NAMING_PATIENCE, &mut self.api_reads(), work).await?.ok().flatten())
    }

    /// `repo-rules.toml` at the merge, checked by repo-rules on the merge's files; the base a ratchet
    /// compares with is the target's newest commit. No such file: nothing to check, so the job is
    /// skipped (neutral) and the run can still be green.
    pub(crate) async fn repo_rules(&self) -> Result<Answer, crate::api::Error> {
        let failed = |title: &str, why: String| failed(title, &[why]).map_err(crate::api::Error::Runs);
        let rules = match self.rules_file().await? {
            RulesFile::Missing => {
                let value = json!({"skipped": true, "conclusion": "neutral", "title": "No repo-rules.toml"});
                return Answer::new(Outcome::Skipped, value, "There is no `repo-rules.toml`, so there are no rules to check.")
                    .map_err(crate::api::Error::Runs);
            }
            RulesFile::TooLarge => {
                return failed(
                    "Couldn't check",
                    format!(
                        "`repo-rules.toml` is over what mek reads of it: {} KiB, with at most {} keys and brackets inside each other, and {} keys, values and signs in all.",
                        repo_toml::MAX_BYTES >> 10,
                        repo_toml::MAX_LEVELS,
                        repo_toml::MAX_SIZE.tokens
                    ),
                );
            }
            RulesFile::Text(text) => text,
            RulesFile::NotText => return failed("Not text", "`repo-rules.toml` isn't UTF-8 text.".to_owned()),
        };
        let (base, merge) = (self.base.as_str().to_owned(), self.merge.as_str().to_owned());
        let mirrored = Mirrored { mirror: self.mirror.clone(), total: 0 };
        let work = move |running: &Running, tree: Tree, api| {
            let question = Question { rules, listing: listing(&tree), base: base.clone(), mirrored: mirrored.mirror.is_some() };
            let links = links_of(&tree);
            let mut files = Files { mirrored, base, merge, tree, links, api, fetched: BTreeMap::new() };
            let fetch: &mut Fetch<'_> = &mut |from, path| files.fetch(from, path);
            match crate::parser::program() {
                Some(program) => judge_by(program, LIMITS, running, &question, fetch),
                None => judge(&question, fetch).map_err(|error| Unjudged::Files(error.to_string())),
            }
        };
        let mut api = self.api_reads();
        let done = self.with_tree(PATIENCE, &mut api, work).await?;
        // First: the checker takes a file it couldn't get for a rule that is broken.
        if let Some(why) = api.unread {
            return unanswered(&why);
        }
        match done {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(Unjudged::Files(why))) => failed("Rules not checked", why),
            Ok(Err(Unjudged::Stopped(why))) => unanswered(&why),
            Err(why) => unanswered(why),
        }
    }
}

/// `repoRules()`' answer from a process of `program` with `limits`, for the e2e suite, which has the binary: on `files`, and
/// on `links` with their targets. Each file's text is made as it is asked for.
#[cfg(any(test, feature = "fake"))]
pub fn rules_by(
    program: &Path,
    limits: Limits,
    rules: &str,
    files: &[String],
    links: &[(&str, String)],
    text: &mut dyn FnMut(&str) -> String,
) -> Result<Answer, Unjudged> {
    let files = files.iter().map(|path| (path.as_str(), Kind::File));
    let entries = files.chain(links.iter().map(|(path, _)| (*path, Kind::Link)));
    let entries: Listing = entries.map(|(path, kind)| crate::trees::TreeEntry { path, kind, sha: "" }).collect();
    let question = Question { rules: rules.into(), listing: listing(&entries), base: String::new(), mirrored: true };
    let mut fetch = |from: ReadFrom, path: &str| {
        let target = links.iter().find(|(link, _)| *link == path).map(|(_, target)| target.clone());
        Ok(if from == ReadFrom::Target { target } else { Some(text(path)) })
    };
    judge_by(program, limits, &Running::default(), &question, &mut fetch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trees::TreeEntry;

    /// Every link leads to `loops`, whose target is `target`: what each of `links` links says, how many targets were
    /// read, and the most names that the tree got in one.
    fn many_to_one(links: usize, target: &str) -> (Vec<Result<Found, String>>, usize, usize) {
        let listed: BTreeSet<String> = (0..links).map(|n| format!("l{n}")).chain(["loops".to_owned()]).collect();
        let (reads, names) = (Cell::new(0), Cell::new(0));
        let tree = links_followed(Vec::new(), &listed, |link| {
            reads.update(|n: usize| n.saturating_add(1));
            Ok(Some(if link == "loops" { target.to_owned() } else { "loops".to_owned() }))
        });
        let found = (0..links).map(|n| tree.resolve(&format!("l{n}")).map_err(|e| e.to_string())).collect();
        if let Ok(Found::Loop(shown)) = tree.resolve("loops") {
            names.set(shown.split('/').count());
        }
        (found, reads.get(), names.get())
    }

    fn judged(rules: &str, text: &str) -> Answer {
        let listing = "frepo-rules.toml\0fsrc/a.rs\0".to_owned();
        let question = Question { rules: rules.into(), listing, base: "base".to_owned(), mirrored: false };
        judge(&question, &mut |_, _| Ok(Some(text.to_owned()))).expect("an answer")
    }

    #[test]
    fn problems_that_were_left_out_are_counted() {
        let rules = "[[forbid]]\nid = \"calls\"\nwhy = \"no\"\nfiles = [\"src/**\"]\npattern = 'x'\n";
        let answer = judged(rules, &"x\n".repeat(100_003));
        assert_eq!((answer.outcome, &answer.value["title"]), (Outcome::Failed, &json!("100003 problems")), "{}", answer.summary);
        let shown = answer.summary.lines().filter(|line| line.contains("[calls]")).count();
        assert!(answer.summary.contains(&format!("And {} more.", 100_003 - shown)), "{shown} shown");
    }

    #[test]
    fn notes_over_the_values_room_are_counted() {
        let mut checked = repo_rules::Checked::default();
        for n in 0..2_000 {
            checked.note(&format!("{n} {}", "y".repeat(100)));
        }
        let answer = report(&checked).expect("an answer");
        let kept = answer.value["notes"].as_array().expect("notes").len();
        assert_eq!((answer.outcome, &answer.value["notesLeftOut"]), (Outcome::Passed, &json!(2_000 - kept)));
    }

    #[test]
    fn a_rule_that_may_not_grow_cannot_be_checked() {
        let rules = "[[forbid]]\nid = \"calls\"\nwhy = \"no\"\nfiles = [\"src/**\"]\npattern = 'x'\nmay = \"not-grow\"\n";
        let answer = judged(rules, "fine\n");
        assert_eq!(answer.outcome, Outcome::Failed);
        assert!(answer.summary.contains("mek can't check"), "{}", answer.summary);
    }

    #[test]
    fn a_links_target_has_a_longest_length_and_a_most_names() {
        let loops = |names: usize| format!("loops{}", "/x".repeat(names - 1));
        let (found, _, names) = many_to_one(1, &loops(MAX_TARGET_NAMES));
        assert!(matches!(&found[0], Ok(Found::Loop(_))), "{found:?}");
        assert_eq!(names, MAX_TARGET_NAMES);
        for long in [loops(MAX_TARGET_NAMES + 1), loops(1 << 20), "y".repeat(MAX_TARGET + 1)] {
            let (found, _, names) = many_to_one(1, &long);
            let says = format!("loops -> {TARGET_TOO_LONG}");
            assert_eq!((&found[0], names), (&Ok(Found::Missing(Some(says))), 0));
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        #[expect(clippy::disallowed_methods, reason = "a real repository for the mirror to fetch")]
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args);
        let output = command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().expect("git");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[test]
    fn a_link_is_found_by_its_path_in_any_order() {
        let entry = |path, kind, sha| TreeEntry { path, kind, sha };
        let entries =
            [entry("z", Kind::Link, "1"), entry("m", Kind::File, "2"), entry("a/b", Kind::Link, "3"), entry("k", Kind::Link, "4")];
        let tree: Listing = entries.into_iter().collect();
        let links = links_of(&tree);
        assert_eq!(["z", "m", "a/b", "k", "a"].map(|path| link_at(&tree, &links, path)), [Some("1"), None, Some("3"), Some("4"), None]);
    }

    /// From the mirror, a target over the limit isn't read whole. A target is a blob like a file's, so files stand for links.
    #[test]
    fn a_target_from_the_mirror_has_the_same_longest_length() {
        let scratch = mek_testkit::Scratch::new("link-target");
        let source = scratch.join("remote");
        std::fs::create_dir(&source).expect("dir");
        git(&source, &["init", "--quiet", "--initial-branch=main"]);
        let (most, over) = ("y".repeat(MAX_TARGET), "y".repeat(MAX_TARGET + 1));
        std::fs::write(source.join("most"), &most).expect("write");
        std::fs::write(source.join("over"), over).expect("write");
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "two targets"]);
        let store = mek_git::Store::new(scratch.join("mirror"));
        let name = mek_git::Name::parse(crate::fake::REPOSITORY).expect("a name");
        store.fetch(&mek_core::clock::System, &name, source.to_str().expect("UTF-8"), None).expect("mirror");
        let mirror = Some(crate::mirrored::Mirror::new(std::sync::Arc::new(store), name));
        let mut mirrored = Mirrored { mirror, total: 0 };
        assert_eq!(mirrored.target(&git(&source, &["rev-parse", "HEAD:most"])), Some(Ok(Some(most))));
        assert_eq!(mirrored.target(&git(&source, &["rev-parse", "HEAD:over"])), Some(Ok(Some(TARGET_TOO_LONG.to_owned()))));
    }

    /// Each link is read once, and no more links than the limit.
    #[test]
    fn a_link_is_read_once_and_no_more_links_than_the_limit() {
        let target = format!("loops{}", "/x".repeat(MAX_TARGET_NAMES - 1));
        let (found, reads, names) = many_to_one(200, &target);
        assert!(found.iter().all(|found| matches!(found, Ok(Found::Loop(_)))), "{found:?}");
        assert_eq!((reads, names), (201, MAX_TARGET_NAMES));

        let (found, reads, _) = many_to_one(MAX_RULE_LINKS + 50, "gone");
        assert_eq!(reads, MAX_RULE_LINKS);
        assert!(found.last().is_some_and(|found| found.as_ref().is_err_and(|why| why.contains("symbolic links"))), "{:?}", found.last());
    }

    const RULES_FILE: &str = "[[link]]\nid = \"links\"\nwhy = \"w\"\nfiles = [\"*.md\"]\n\n\
        [[agree]]\nid = \"same\"\nwhy = \"w\"\nat = [{ file = \"a\", pattern = '(.*)' }, { file = \"b\", pattern = '(.*)' }]\n\n\
        [[ratchet]]\nid = \"floor\"\nwhy = \"w\"\nfile = \"n\"\npattern = '(.*)'\nmay = \"rise\"\n";

    fn question(rules: &str, entries: &[(&str, Kind)]) -> Question {
        let entries: Listing = entries.iter().map(|&(path, kind)| TreeEntry { path, kind, sha: "" }).collect();
        Question { rules: rules.into(), listing: listing(&entries), base: "main".to_owned(), mirrored: true }
    }

    fn asked() -> Question {
        question(RULES_FILE, &[("a", Kind::File), ("b", Kind::File), ("l", Kind::Link), ("n", Kind::File), ("r.md", Kind::File)])
    }

    /// A repository where the link is broken, by a target that is too long, and the number fell.
    fn files(from: ReadFrom, path: &str) -> Result<Option<String>, String> {
        Ok(Some(match (from, path) {
            (ReadFrom::Base, "n") => "3".to_owned(),
            (ReadFrom::Merge, "n") => "2".to_owned(),
            (ReadFrom::Merge, "a" | "b") => "x".to_owned(),
            (ReadFrom::Merge, "r.md") => "[l](l)\n".to_owned(),
            (ReadFrom::Target, "l") => "y".repeat(MAX_TARGET + 1),
            _ => return Ok(None),
        }))
    }

    /// What `talk` gets when [`crate::parser`]'s process is at the other end, on a thread.
    fn with_serve<T>(talk: impl FnOnce(&mut io::PipeReader, &mut io::PipeWriter) -> T) -> T {
        let ((mut theirs, mut out), (mut from, mut back)) = (io::pipe().expect("a pipe"), io::pipe().expect("a pipe"));
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let said: Value = serde_json::from_slice(&receive(&mut theirs).expect("a question")).expect("JSON");
                serve(&said, &mut theirs, &mut back)
            });
            let got = talk(&mut from, &mut out);
            drop(out);
            got
        })
    }

    #[test]
    fn the_answer_through_the_frames_is_the_one_without_them() {
        let here = judge(&asked(), &mut files).expect("an answer");
        let sent = Cell::new(0);
        let Ok(there) = with_serve(|from, out| answer(&asked(), &mut files, &sent, from, out)) else { panic!("no answer") };
        assert_eq!((there.outcome, &there.value, &there.summary), (here.outcome, &here.value, &here.summary));
        assert_eq!((here.outcome, &here.value["title"]), (Outcome::Failed, &json!("2 problems")), "{}", here.summary);
        assert!(here.summary.contains("l -> (a target too long to follow)"), "{}", here.summary);
        assert!(sent.get() > MAX_TARGET);
    }

    /// A file that can't be read is no pass, whoever says so.
    #[test]
    fn a_file_that_cannot_be_read_says_why() {
        let lost = &mut |_: ReadFrom, _: &str| Err("the mirror is gone".to_owned());
        let Ok(there) = with_serve(|from, out| answer(&asked(), lost, &Cell::new(0), from, out)) else { panic!("no answer") };
        assert_eq!(there.outcome, Outcome::Failed);
        assert!(there.summary.contains("the mirror is gone"), "{}", there.summary);
        let nonsense = answer(&asked(), &mut files, &Cell::new(0), &mut &[255; 9][..], &mut io::sink());
        assert!(matches!(nonsense, Err(Stopped::Broke(_))));
    }

    /// What an answer depends on: the files in scope and those an `agree` names; everything where a link is among them or
    /// one isn't there.
    #[test]
    fn the_files_an_answer_depends_on() {
        let agree = "[[agree]]\nid = \"s\"\nwhy = \"w\"\nat = [{ file = \"a\", pattern = '(.*)' }, { file = \"b\", pattern = '(.*)' }]\n";
        let tree = |a: Kind, b: &'static str| [("a", a), (b, Kind::File), ("c", Kind::File), ("repo-rules.toml", Kind::File)];
        let of = |rules: &str, entries: &[(&str, Kind)]| reads(&question(rules, entries));
        assert_eq!(of(agree, &tree(Kind::File, "b")), Some(vec![true, true, false, true]));
        assert_eq!(of(agree, &tree(Kind::Link, "b")), Some(vec![true; 4]));
        assert_eq!(of(agree, &tree(Kind::File, "d")), Some(vec![true; 4]), "`b` may be below a link");
        assert_eq!(of("nonsense", &tree(Kind::File, "b")), None);
        let framed = with_serve(|from, out| {
            put("reads", &question(agree, &tree(Kind::File, "b")), out).expect("sent");
            receive(from).expect("an answer")
        });
        assert_eq!(framed, [1, 1, 0, 1]);
    }

    /// The process ends with the run that waits for it, as when a newer push comes, and the turn goes on.
    #[tokio::test]
    async fn a_run_that_is_dropped_ends_its_process() {
        let (started, mut is_started) = mpsc::unbounded_channel();
        let (ended, mut is_ended) = mpsc::unbounded_channel();
        // `yes` writes until it is ended.
        let work = move |running: &Running| {
            let done = with_process((Path::new("/usr/bin/yes"), LIMITS, running), |from, _, _| {
                let _ = started.send(());
                Ok(io::copy(from, &mut io::sink())?)
            });
            let _ = ended.send(done.is_ok());
        };
        let run = tokio::spawn(in_turn(LIMITS, "o/dropped".to_owned(), true, PATIENCE, work));
        is_started.recv().await.expect("it runs");
        run.abort();
        assert_eq!(is_ended.recv().await, Some(true), "what it writes has an end");
        in_turn(LIMITS, "o/next".to_owned(), true, PATIENCE, |_: &Running| ()).await.expect("its turn");
    }
}
