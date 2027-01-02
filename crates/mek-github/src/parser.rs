//! The size and time limits of a parse. A syntax tree is many times larger than its text, by a factor that depends on the text,
//! so a limit on bytes doesn't bound what a parse takes. `nagz()` and `a11yLint()` therefore parse in a process of their
//! own, this same binary started as `mek __parse`, which ends itself once it is past one of its [`Limits`]. What was being
//! judged then has no answer, and its job says so and doesn't pass. `repoRules()` has such a process too, with limits and
//! messages of its own (`rules.rs`), and so has `plan()`'s scan of the sources (`sources.rs`). The server ends it too when the run is dropped.
//!
//! The server sends the files and the process sends back the answer, with one question in between when nagz asks for a
//! file that mek holds back. Each message is a frame: eight bytes of length, then the bytes. The process gets none of the
//! server's environment, so none of its secrets.

use crate::nagz::{Load, Merge};
use crate::turns::{BUSY, PARSING, PATIENCE, with_run};
use mek_core::clock::lock;
use mek_runs::{Answer, Outcome};
use mek_telemetry::metrics::{Metrics, Parsed};
use serde_json::{Value, json};
use std::cell::Cell;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The first argument that makes `mek` the process that parses. It is no command of `mek`'s: only the server starts it.
const ARGUMENT: &str = "__parse";

/// What one parse may take.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Memory, in MiB.
    pub mib: u64,
    /// Processor time, of all its threads together. What says that the files are too much is this and not the time on the
    /// clock: the server's one shared core may be busy or slowed down, and that is no fault of the files.
    pub work: Duration,
    /// Time on the clock. Past it the process ends so that the next parse gets its turn, and nobody knows of the files.
    pub wait: Duration,
}

/// Half the memory of the server's machine (fly.toml), and times that the others wait for their turn (`turns.rs`). mek's own 8.2 MiB of
/// Rust takes 70 MB on one thread (peak resident size of an example that calls `nagz::lint` on this repository's files,
/// release build on a Mac, 2027-01-01).
pub const LIMITS: Limits = Limits { mib: 512, work: Duration::from_secs(45), wait: Duration::from_secs(55) };

/// How often the process looks at what it took. It may pass a limit by what it takes between two looks.
const EVERY: Duration = Duration::from_millis(if cfg!(target_os = "linux") { 5 } else { 50 });

/// The codes the process exits with when it held too much, when it couldn't tell, when it worked too long and when the
/// clock ran out.
const OVER: u8 = 86;
const UNWATCHED: u8 = 87;
const LONG: u8 = 88;
const LATE: u8 = 89;

/// The stack of the thread that judges: a11yLint's reader lets through code nested 2,000 levels deep. Only what is used
/// takes memory.
const STACK: usize = 1 << 26;

/// The longest frame either side takes: more than all the text that mek reads for one call.
const MAX_FRAME: u64 = 256 << 20;

/// The program to start; without one the parse runs in this process, as in the tests.
static PROGRAM: OnceLock<PathBuf> = OnceLock::new();

/// Where each parse is counted, with the time it took.
static METRICS: OnceLock<Arc<Metrics>> = OnceLock::new();

/// Parses in a process of `program`, which is this binary, from now on, and counts each in `metrics`. The server calls it as it
/// starts.
pub fn use_program(program: PathBuf, metrics: Arc<Metrics>) {
    // A second call changes nothing: the binary is the same.
    let _ = (PROGRAM.set(program), METRICS.set(metrics));
}

/// The exit code of the process that parses, once it is done; `None` at once when this process was started as anything
/// else. To be called before the command line is read.
pub fn child() -> Option<u8> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != ARGUMENT {
        return None;
    }
    let began = Instant::now();
    let Some(limits) = limits_of(args) else { return Some(UNWATCHED) };
    // Should the machine itself run out first, the system ends this process and not the server.
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
    if let Err(code) = look(limits, began) {
        return Some(code);
    }
    let watching = std::thread::Builder::new().name("parse-limits".to_owned()).spawn(move || watch(limits, began));
    if watching.is_err() {
        return Some(UNWATCHED);
    }
    let judge = || serve(&mut io::stdin().lock(), &mut BufWriter::new(io::stdout()));
    let judged = std::thread::Builder::new().stack_size(STACK).spawn(judge).map(std::thread::JoinHandle::join);
    Some(u8::from(!matches!(judged, Ok(Ok(Ok(()))))))
}

/// [`Limits`] as the arguments of the process, and back.
fn arguments(limits: Limits) -> [String; 3] {
    [limits.mib.to_string(), limits.work.as_millis().to_string(), limits.wait.as_millis().to_string()]
}

fn limits_of(args: impl Iterator<Item = std::ffi::OsString>) -> Option<Limits> {
    let numbers: Vec<u64> = args.map(|arg| arg.to_str()?.parse().ok()).collect::<Option<_>>()?;
    let [mib, work, wait] = numbers[..] else { return None };
    Some(Limits { mib, work: Duration::from_millis(work), wait: Duration::from_millis(wait) })
}

/// Ends the process once it is past one of `limits`, or when the server that started it is gone.
fn watch(limits: Limits, began: Instant) -> ! {
    let parent = std::os::unix::process::parent_id();
    loop {
        if let Err(code) = look(limits, began) {
            std::process::exit(i32::from(code));
        }
        if std::os::unix::process::parent_id() != parent {
            std::process::exit(i32::from(UNWATCHED));
        }
        #[expect(clippy::disallowed_methods, reason = "nothing signals that a process grew, and this one lives for one parse")]
        std::thread::sleep(EVERY);
    }
}

/// The code to exit with when the process, which `began` then, is past one of `limits` or can't tell.
fn look(limits: Limits, began: Instant) -> Result<(), u8> {
    let (held, worked) = taken().ok_or(UNWATCHED)?;
    if held > limits.mib.saturating_mul(1 << 20) {
        Err(OVER)
    } else if worked > limits.work {
        Err(LONG)
    } else if began.elapsed() > limits.wait {
        Err(LATE)
    } else {
        Ok(())
    }
}

/// The most bytes of memory this process has held, and the processor time it has used.
#[cfg(target_os = "linux")]
fn taken() -> Option<(u64, Duration)> {
    let held = peak_of(&std::fs::read_to_string("/proc/self/status").ok()?)?;
    Some((held, worked_of(&std::fs::read_to_string("/proc/self/stat").ok()?)?))
}

/// The bytes of memory this process holds, and the processor time it has used. For a server on a developer's Mac.
#[cfg(not(target_os = "linux"))]
fn taken() -> Option<(u64, Duration)> {
    #[expect(clippy::disallowed_methods, reason = "no safe call says it here, and only a developer's server runs this")]
    let out = Command::new("/bin/ps").args(["-o", "rss=", "-o", "time=", "-p", &std::process::id().to_string()]).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let (held, worked) = text.trim().split_once(' ')?;
    // `12:03.45`: minutes and seconds.
    let (minutes, seconds) = worked.trim().split_once(':')?;
    let worked = minutes.parse::<u32>().ok().and_then(|n| Duration::from_mins(1).checked_mul(n))?;
    let worked = worked.checked_add(Duration::try_from_secs_f64(seconds.parse().ok()?).ok()?)?;
    Some((held.parse::<u64>().ok()?.checked_mul(1 << 10)?, worked))
}

/// The processor time, in the program and in the system, in the text of `/proc/self/stat`: its 14th and 15th fields, in
/// hundredths of a second. The second field is the program's name, in parentheses, and may hold any character.
fn worked_of(stat: &str) -> Option<Duration> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let mut ticks = || fields.next()?.parse::<u64>().ok();
    Some(Duration::from_millis(ticks()?.checked_add(ticks()?)?.checked_mul(10)?))
}

/// The peak in the text of `/proc/self/status`, in bytes.
#[cfg(any(test, target_os = "linux"))]
fn peak_of(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"))?;
    line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?.checked_mul(1 << 10)
}

/// Why nothing was judged.
#[derive(Debug)]
pub enum Unjudged {
    /// The files: over a limit, or refused. Another attempt ends the same.
    Files(String),
    /// The process didn't start, or stopped by itself: it says nothing of the files.
    Stopped(String),
}

impl Unjudged {
    /// Why, for people.
    pub fn why(self) -> String {
        let (Unjudged::Files(why) | Unjudged::Stopped(why)) = self;
        why
    }
}

/// What mek refuses to read or parse is about the files.
impl From<String> for Unjudged {
    fn from(why: String) -> Self {
        Unjudged::Files(why)
    }
}

/// Does `work` for `repository` once it has its turn to parse, which it holds until the work ends; calls that go `first` have
/// theirs before the repository's others.
pub(crate) async fn in_turn(
    repository: String,
    first: bool,
    work: impl FnOnce(&Running) -> Result<Answer, Unjudged> + Send + 'static,
) -> Result<Answer, Unjudged> {
    let stopped = |why: &str| Err(Unjudged::Stopped(why.to_owned()));
    let parse = async move {
        let running = Running::of(&repository);
        let _ends = running.ends_with_run();
        let Some(turn) = PARSING.turn(&repository, first, PATIENCE).await else { return stopped(BUSY) };
        let done = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            work(&running)
        });
        done.await.unwrap_or_else(|_| stopped("mek's parse stopped"))
    };
    with_run(parse).await.unwrap_or_else(|| stopped("mek's parse stopped"))
}

/// Why a parse gave no answer.
pub(crate) enum Stopped {
    /// It said why itself.
    Said(String),
    /// It is gone, or what it sent makes no sense.
    Broke(io::Error),
}

impl From<io::Error> for Stopped {
    fn from(error: io::Error) -> Self {
        Stopped::Broke(error)
    }
}

pub(crate) fn wrong(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

pub(crate) fn send(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    out.write_all(&u64::try_from(bytes.len()).map_err(io::Error::other)?.to_le_bytes())?;
    out.write_all(bytes)
}

pub(crate) fn receive(from: &mut impl Read) -> io::Result<Vec<u8>> {
    receive_within(from, MAX_FRAME)
}

pub(crate) fn receive_within(from: &mut impl Read, most: u64) -> io::Result<Vec<u8>> {
    let mut length = [0; 8];
    from.read_exact(&mut length)?;
    let length = u64::from_le_bytes(length);
    if length > most {
        return Err(wrong("a frame is too long"));
    }
    let mut bytes = Vec::new();
    from.take(length).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).ok() == Some(length) { Ok(bytes) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
}

pub(crate) fn send_json(out: &mut impl Write, value: &Value) -> io::Result<()> {
    send(out, value.to_string().as_bytes())
}

pub(crate) fn receive_json(from: &mut impl Read) -> io::Result<Value> {
    Ok(serde_json::from_slice(&receive(from)?)?)
}

/// The list of `T` in `value`'s field `name`.
fn list<T: serde::de::DeserializeOwned>(value: &Value, name: &str) -> io::Result<Vec<T>> {
    Ok(serde_json::from_value(value[name].clone())?)
}

/// The process's side: reads one question, answers it, and is done.
fn serve(from: &mut impl Read, out: &mut impl Write) -> io::Result<()> {
    let question = receive_json(from)?;
    if question["repoRules"].is_string() {
        return crate::rules::serve(&question, from, out);
    }
    if question["platforms"].is_array() {
        return crate::sources::serve(&question, from, out);
    }
    let paths: Vec<String> = list(&question, "files")?;
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        files.push((path, receive(from)?));
    }
    let mut cache = Vec::new();
    let judged = if let Some(root) = question["root"].as_str() {
        rune(root, files)
    } else {
        if question["cache"] == true {
            cache = receive(from)?;
        }
        let merge =
            Merge { files, held: list(&question, "held")?, links: list(&question, "links")?, submodules: list(&question, "submodules")? };
        let mut load = |paths: &[String]| ask_for(paths, from, out).map_err(|error| format!("mek's parse lost the server: {error}"));
        nagz_here(merge, &mut load, question["allowWarnings"] == true, &mut cache)
    };
    send_json(out, &said(&judged))?;
    if question["keep"] == true && judged.is_ok() {
        send(out, &cache)?;
    }
    out.flush()
}

/// What was judged, as the process says it; [`heard`] is the server's side.
pub(crate) fn said(judged: &Result<Answer, String>) -> Value {
    match judged {
        Ok(answer) => json!({"outcome": answer.outcome.as_str(), "value": answer.value, "summary": answer.summary}),
        Err(why) => json!({"refused": why}),
    }
}

pub(crate) fn heard(said: &Value) -> Result<Answer, Stopped> {
    if let Some(why) = said["refused"].as_str() {
        return Err(Stopped::Said(why.to_owned()));
    }
    let outcome = Outcome::ALL.iter().find(|outcome| said["outcome"] == outcome.as_str());
    let (Some(outcome), Some(summary)) = (outcome, said["summary"].as_str()) else { return Err(wrong("no answer").into()) };
    Answer::new(*outcome, said["value"].clone(), summary).map_err(|error| Stopped::Said(error.to_string()))
}

/// Asks the server for the bytes of the held files at `paths`.
fn ask_for(paths: &[String], from: &mut impl Read, out: &mut impl Write) -> io::Result<Vec<Vec<u8>>> {
    send_json(out, &json!({"load": paths}))?;
    out.flush()?;
    paths.iter().map(|_| receive(from)).collect()
}

/// The server's side: sends `question` with its `files`, and gives `load` what is asked for until the answer comes. A
/// `cache`, when there is one, goes with the files, and when the question says `keep` the answer's takes its place.
fn ask(
    from: &mut impl Read,
    out: &mut impl Write,
    question: &Value,
    files: impl Iterator<Item = Vec<u8>>,
    load: &mut Load<'_>,
    cache: Option<&mut Vec<u8>>,
) -> Result<Answer, Stopped> {
    send_json(out, question)?;
    // Each file is dropped here once the process has it.
    files.into_iter().try_for_each(|bytes| send(out, &bytes))?;
    if let Some(cache) = &cache {
        send(out, cache)?;
    }
    out.flush()?;
    loop {
        let said = receive_json(from)?;
        if said.get("load").is_some() {
            let wanted: Vec<String> = list(&said, "load")?;
            let loaded = load(&wanted).map_err(Stopped::Said)?;
            if loaded.len() != wanted.len() {
                return Err(wrong("a file that was asked for is missing").into());
            }
            loaded.into_iter().try_for_each(|bytes| send(out, &bytes))?;
            out.flush()?;
            continue;
        }
        let answer = heard(&said)?;
        if let Some(cache) = cache.filter(|_| question["keep"] == true) {
            // The answer stands without it: the next call has the cache this one had.
            match receive_within(from, crate::nagz_cache::MAX_CACHE as u64) {
                Ok(kept) => *cache = kept,
                Err(error) => tracing::warn!(%error, "nagz's cache didn't come back with its answer"),
            }
        }
        return Ok(answer);
    }
}

/// The process of one call, for the run that waits for it: the run may be dropped while the parse goes on.
#[derive(Clone, Default)]
pub(crate) struct Running {
    process: Arc<Mutex<Process>>,
    /// Whose files they are, for the log.
    repository: String,
}

#[derive(Default)]
struct Process {
    child: Option<Child>,
    /// The run was dropped: nothing starts any more.
    dropped: bool,
}

/// Ends the process of [`Running`] when it is dropped, with the run that holds it.
pub(crate) struct EndsWithRun(Running);

impl Drop for EndsWithRun {
    fn drop(&mut self) {
        let mut process = lock(&self.0.process);
        process.dropped = true;
        // Whoever reads from it waits for it.
        if let Some(child) = &mut process.child {
            let _ = child.kill();
        }
    }
}

impl Running {
    pub(crate) fn of(repository: &str) -> Running {
        Running { process: Arc::default(), repository: repository.to_owned() }
    }

    pub(crate) fn ends_with_run(&self) -> EndsWithRun {
        EndsWithRun(self.clone())
    }

    fn start(&self, command: &mut Command) -> io::Result<Started<'_>> {
        let mut process = lock(&self.process);
        if process.dropped {
            return Err(io::Error::other("nobody waits for its answer"));
        }
        let mut child = command.spawn()?;
        let pipes = (child.stdin.take(), child.stdout.take());
        process.child = Some(child);
        let ends = Ends(self);
        drop(process);
        let (Some(input), Some(output)) = pipes else { return Err(io::Error::other("it has no pipes")) };
        Ok((input, output, ends))
    }
}

/// What a started process reads from and writes to, and what ends it.
type Started<'a> = (ChildStdin, ChildStdout, Ends<'a>);

/// A started process, ended and waited for when it is dropped.
struct Ends<'a>(&'a Running);

impl Ends<'_> {
    /// Ends it if it still runs, and gives how it ended and the processor time it used.
    fn end(&self) -> (Option<std::process::ExitStatus>, Option<Duration>) {
        let Some(mut child) = lock(&self.0.process).child.take() else { return (None, None) };
        let _ = child.kill();
        // The system keeps its account until it is waited for.
        let worked = worked_by(child.id());
        (child.wait().ok(), worked)
    }
}

impl Drop for Ends<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

/// The processor time that the process `id` has used. Only Linux says it without another process.
fn worked_by(id: u32) -> Option<Duration> {
    worked_of(&std::fs::read_to_string(format!("/proc/{id}/stat")).ok()?)
}

/// The processor time that the machine's host gave to others while this machine had work, since its start.
fn stolen() -> Option<Duration> {
    stolen_of(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// The same from the text of `/proc/stat`: the eighth number of its first line, in hundredths of a second.
fn stolen_of(stat: &str) -> Option<Duration> {
    let mut fields = stat.lines().next()?.split_whitespace();
    let ticks = (fields.next()? == "cpu").then(|| fields.nth(7))??;
    Some(Duration::from_millis(ticks.parse::<u64>().ok()?.checked_mul(10)?))
}

/// What a process that exited with `code` before its answer counts as.
fn parsed(code: Option<i32>) -> Parsed {
    let is = |known: u8| code == Some(i32::from(known));
    if is(OVER) {
        Parsed::Size
    } else if is(LONG) {
        Parsed::Work
    } else if is(LATE) {
        Parsed::Wait
    } else {
        Parsed::Stopped
    }
}

/// Counts a call whose turn to parse didn't come.
pub(crate) fn count_busy() {
    count(Parsed::Busy, None);
}

fn count(outcome: Parsed, worked: Option<Duration>) {
    if let Some(metrics) = METRICS.get() {
        metrics.observe_parse(outcome, worked);
    }
}

/// Why nothing was judged when the process exited with `code` within `limits`. Only its own word says that it is the files:
/// the system may end a process that holds little.
fn unjudged(code: Option<i32>, limits: Limits) -> Unjudged {
    match parsed(code) {
        Parsed::Size => Unjudged::Files(format!(
            "nothing was judged: parsing these files takes more than {} MiB of memory, the most mek gives one run",
            limits.mib
        )),
        Parsed::Work => Unjudged::Files(format!(
            "nothing was judged: checking these files takes more than {} s of processor time, the most mek gives one run",
            limits.work.as_secs_f64()
        )),
        Parsed::Wait => Unjudged::Stopped("nothing was judged: mek was too busy to check these files in time".to_owned()),
        _ => Unjudged::Stopped("nothing was judged: the process that parses stopped before its answer".to_owned()),
    }
}

/// The program that parses, when the server has one.
pub(crate) fn program() -> Option<&'static Path> {
    PROGRAM.get().map(PathBuf::as_path)
}

/// [`ask`]s a process of `program`, which has `limits`.
fn ask_process(
    (program, limits, running): (&Path, Limits, &Running),
    question: &Value,
    files: impl Iterator<Item = Vec<u8>>,
    load: &mut Load<'_>,
    cache: Option<&mut Vec<u8>>,
) -> Result<Answer, Unjudged> {
    with_process((program, limits, running), |from, out, bytes| {
        let sent = |file: &Vec<u8>| bytes.set(bytes.get().saturating_add(file.len()));
        let mut load = |paths: &[String]| load(paths).inspect(|files| files.iter().for_each(sent));
        ask(from, out, question, files.inspect(sent), &mut load, cache)
    })
}

/// What `talk` gets from a process of `program`, which has `limits`. `talk` reads from it, writes to it, and counts the
/// files' bytes it sent, for the log.
pub(crate) fn with_process<T>(
    (program, limits, running): (&Path, Limits, &Running),
    talk: impl FnOnce(&mut BufReader<ChildStdout>, &mut BufWriter<ChildStdin>, &Cell<usize>) -> Result<T, Stopped>,
) -> Result<T, Unjudged> {
    #[expect(clippy::disallowed_methods, reason = "only a process can be bounded and ended, whatever it parses")]
    let mut command = Command::new(program);
    command.arg(ARGUMENT).args(arguments(limits)).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped());
    let (began, stolen_before) = (Instant::now(), stolen());
    let (input, output, process) = running.start(&mut command).map_err(|error| {
        tracing::error!(%error, "the process that parses didn't start");
        count(Parsed::Stopped, None);
        Unjudged::Stopped("nothing was judged: mek couldn't start the process that parses".to_owned())
    })?;
    let bytes = Cell::new(0usize);
    let asked = talk(&mut BufReader::new(output), &mut BufWriter::new(input), &bytes);
    let (status, worked) = process.end();
    match asked {
        Ok(answer) => {
            count(Parsed::Judged, worked);
            Ok(answer)
        }
        Err(Stopped::Said(why)) => {
            count(Parsed::Refused, worked);
            Err(Unjudged::Files(why))
        }
        Err(Stopped::Broke(error)) => {
            let code = status.and_then(|status| status.code());
            count(parsed(code), worked);
            // `worked_ms` near `took_ms` with much of `stolen_ms`, or far below it, is a slow machine and not much work.
            let took = began.elapsed();
            let stolen = stolen().zip(stolen_before).map(|(after, before)| after.saturating_sub(before));
            tracing::warn!(
                repository = running.repository,
                outcome = parsed(code).as_str(),
                bytes = bytes.get(),
                worked_ms = worked.map(|time| time.as_millis()),
                took_ms = took.as_millis(),
                stolen_ms = stolen.map(|time| time.as_millis()),
                ?status,
                %error,
                "the process that parses stopped before its answer"
            );
            Err(unjudged(code, limits))
        }
    }
}

/// `cache` is replaced by what nagz kept this time, or emptied when that is over its size: the next call starts it again.
fn nagz_here(merge: Merge, load: &mut Load<'_>, allow_warnings: bool, cache: &mut Vec<u8>) -> Result<Answer, String> {
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let mut kept = nagz::Cache::from_bytes(cache);
    let linted = crate::nagz::lint_with(merge, load, allow_warnings, threads, &mut kept)?;
    *cache = Some(kept.to_bytes()).filter(|kept| kept.len() <= crate::nagz_cache::MAX_CACHE).unwrap_or_default();
    crate::nagz::answer(&linted).map_err(|error| error.to_string())
}

fn rune(root: &str, files: Vec<(String, Vec<u8>)>) -> Result<Answer, String> {
    let text =
        |(path, bytes)| String::from_utf8(bytes).map(|text| (PathBuf::from(&path), text)).map_err(|_| format!("`{path}` isn't UTF-8 text"));
    let files = files.into_iter().map(text).collect::<Result<_, _>>()?;
    crate::rune_lint::lint(root, files).map_err(|error| error.to_string())
}

/// nagz's question about `merge`, and the bytes of its files.
fn nagz_question(merge: Merge, allow_warnings: bool) -> (Value, impl Iterator<Item = Vec<u8>>) {
    let Merge { files, held, links, submodules } = merge;
    let (paths, bytes): (Vec<String>, Vec<Vec<u8>>) = files.into_iter().unzip();
    let question = json!({"files": paths, "held": held, "links": links, "submodules": submodules, "allowWarnings": allow_warnings});
    (question, bytes.into_iter())
}

/// `nagz()`'s answer for `merge`, within the limits. What `cache` has isn't parsed again, and with `keep` an answer leaves in it
/// what the next call needs. Blocks.
pub(crate) fn nagz(
    running: &Running,
    merge: Merge,
    load: &mut Load<'_>,
    allow_warnings: bool,
    (cache, keep): (&mut Vec<u8>, bool),
) -> Result<Answer, Unjudged> {
    let Some(program) = PROGRAM.get() else { return nagz_here(merge, load, allow_warnings, cache).map_err(Unjudged::Files) };
    let (mut question, files) = nagz_question(merge, allow_warnings);
    question["cache"] = json!(true);
    question["keep"] = json!(keep);
    ask_process((program, LIMITS, running), &question, files, load, Some(cache))
}

/// `a11yLint()`'s answer for `files`, each with its path from `root`, within the limits. Blocks.
pub(crate) fn a11y(running: &Running, root: &str, files: Vec<(String, Vec<u8>)>) -> Result<Answer, Unjudged> {
    let Some(program) = PROGRAM.get() else { return rune(root, files).map_err(Unjudged::Files) };
    let (paths, bytes): (Vec<String>, Vec<Vec<u8>>) = files.into_iter().unzip();
    let none = &mut |_: &[String]| Err("a11yLint asks for no file".to_owned());
    ask_process((program, LIMITS, running), &json!({"root": root, "files": paths}), bytes.into_iter(), none, None)
}

/// `nagz()`'s answer for `files` from a process of `program` with `limits`, for the e2e suite, which has the binary.
#[cfg(any(test, feature = "fake"))]
pub fn nagz_by(program: &Path, limits: Limits, files: Vec<(String, Vec<u8>)>) -> Result<Answer, Unjudged> {
    let (paths, bytes): (Vec<String>, Vec<Vec<u8>>) = files.into_iter().unzip();
    nagz_sent(program, limits, &paths, bytes.into_iter())
}

/// [`nagz_by`], with the files' `bytes` made as they are sent.
#[cfg(any(test, feature = "fake"))]
pub fn nagz_sent(program: &Path, limits: Limits, paths: &[String], bytes: impl Iterator<Item = Vec<u8>>) -> Result<Answer, Unjudged> {
    let question = json!({"files": paths, "held": [], "links": [], "submodules": [], "allowWarnings": false});
    let none = &mut |_: &[String]| Err("nothing is held".to_owned());
    ask_process((program, limits, &Running::default()), &question, bytes, none, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

    fn merge() -> Merge {
        let files = [("Cargo.toml", MANIFEST), ("src/lib.rs", "mod target;\npub fn f() -> u8 {\n    return 1;\n}\n")];
        Merge {
            files: files.map(|(path, text)| (path.to_owned(), text.as_bytes().to_vec())).to_vec(),
            held: vec!["src/target/mod.rs".to_owned()],
            links: vec![("docs/a".to_owned(), "b".to_owned())],
            submodules: vec!["third".to_owned()],
        }
    }

    fn held(paths: &[String]) -> Vec<Vec<u8>> {
        assert_eq!(paths, ["src/target/mod.rs"]);
        vec![b"pub fn g() {\n    return;\n}\n".to_vec()]
    }

    /// What [`ask`] gives when [`serve`] is at the other end, on a thread.
    fn asked(question: &Value, files: Vec<Vec<u8>>, load: &mut Load<'_>) -> Result<Answer, Stopped> {
        let ((mut theirs, mut out), (mut from, mut back)) = (io::pipe().expect("a pipe"), io::pipe().expect("a pipe"));
        std::thread::scope(|scope| {
            scope.spawn(move || serve(&mut theirs, &mut back));
            let answer = ask(&mut from, &mut out, question, files.into_iter(), load, None);
            drop(out);
            answer
        })
    }

    #[test]
    fn the_answer_through_the_frames_is_the_one_without_them() {
        let (question, files) = nagz_question(merge(), false);
        let Ok(there) = asked(&question, files.collect(), &mut |paths: &[String]| Ok(held(paths))) else { panic!("no answer") };
        let here = nagz_here(merge(), &mut |paths: &[String]| Ok(held(paths)), false, &mut Vec::new()).expect("an answer");
        assert_eq!((there.outcome, &there.value, &there.summary), (here.outcome, &here.value, &here.summary));
        assert_eq!((there.outcome, &there.value["findings"]), (Outcome::Failed, &json!(2)), "{}", there.summary);
    }

    #[test]
    fn the_cache_comes_back_with_the_answer_and_spares_the_next_parse() {
        let lint_to = |cache: &mut Vec<u8>, keep: bool| {
            let (mut question, files) = nagz_question(merge(), false);
            question["cache"] = json!(true);
            question["keep"] = json!(keep);
            let ((mut theirs, mut out), (mut from, mut back)) = (io::pipe().expect("a pipe"), io::pipe().expect("a pipe"));
            std::thread::scope(|scope| {
                scope.spawn(move || serve(&mut theirs, &mut back));
                let answer = ask(&mut from, &mut out, &question, files, &mut |paths: &[String]| Ok(held(paths)), Some(cache));
                drop(out);
                let Ok(answer) = answer else { panic!("no answer") };
                let mut more = Vec::new();
                from.read_to_end(&mut more).expect("the end");
                assert!(more.is_empty(), "nothing is sent that nobody reads");
                (answer.outcome, answer.value, answer.summary)
            })
        };
        let lint = |cache: &mut Vec<u8>| lint_to(cache, true);
        let mut cache = Vec::new();
        let cold = lint_to(&mut cache, false);
        assert!(cache.is_empty(), "a fork's isn't asked for");
        assert_eq!(lint(&mut cache), cold);
        assert_eq!(nagz::Cache::from_bytes(&cache).len(), 2, "both files' findings");
        let kept = cache.clone();
        assert_eq!(lint(&mut cache), cold);
        assert_eq!(cache, kept);
        let mut nonsense = b"{".to_vec();
        assert_eq!(lint(&mut nonsense), cold, "what isn't a cache is none");
        assert_eq!(nonsense, kept);
        let mut large = nagz::Cache::default();
        large.insert("k".repeat(crate::nagz_cache::MAX_CACHE), Vec::new());
        let mut large = large.to_bytes();
        assert_eq!(lint(&mut large), cold);
        assert!(large.is_empty(), "one over its size comes back empty");
    }

    #[test]
    fn an_answer_whose_cache_does_not_come_stands() {
        let question = json!({"cache": true, "keep": true});
        let mut answer = Vec::new();
        send_json(&mut answer, &json!({"outcome": "passed", "value": {}, "summary": "fine"})).expect("sent");
        let too_long = u64::try_from(crate::nagz_cache::MAX_CACHE).expect("a length").saturating_add(1).to_le_bytes();
        for rest in [&b""[..], &[9, 0], &[9, 0, 0, 0, 0, 0, 0, 0, b'{'], &too_long] {
            let said = [&answer[..], rest].concat();
            let mut cache = b"before".to_vec();
            let none = &mut |_: &[String]| Err("nothing is held".to_owned());
            let got = ask(&mut &said[..], &mut io::sink(), &question, std::iter::empty(), none, Some(&mut cache));
            assert!(matches!(got, Ok(answer) if answer.summary == "fine"), "{rest:?}");
            assert_eq!(cache, b"before", "{rest:?}");
        }
    }

    #[test]
    fn a_rune_lint_goes_through_the_frames_too() {
        let question = json!({"root": "app", "files": ["a.rs"]});
        let Ok(there) = asked(&question, vec![b"fn a() {}".to_vec()], &mut |paths: &[String]| Ok(held(paths))) else { panic!("no answer") };
        assert_eq!((there.outcome, &there.value["title"]), (Outcome::Skipped, &json!("No view")));
    }

    #[test]
    fn a_held_file_that_cannot_be_read_says_why() {
        let (question, files) = nagz_question(merge(), false);
        let answer = asked(&question, files.collect(), &mut |_: &[String]| Err("the mirror is gone".to_owned()));
        assert!(matches!(answer, Err(Stopped::Said(why)) if why == "the mirror is gone"));
    }

    #[test]
    fn a_process_that_ends_early_or_sends_nonsense_has_no_answer() {
        let nonsense = |bytes: &[u8]| {
            let said = ask(&mut &bytes[..], &mut io::sink(), &json!({}), std::iter::empty(), &mut |paths: &[String]| Ok(held(paths)), None);
            assert!(matches!(said, Err(Stopped::Broke(_))), "{bytes:?}");
        };
        let frame = |text: &str| {
            let mut out = Vec::new();
            send(&mut out, text.as_bytes()).expect("sent");
            out
        };
        nonsense(b"");
        nonsense(&[9, 0, 0, 0, 0, 0, 0, 0, b'{']);
        nonsense(&[255; 9]);
        nonsense(&frame("{"));
        nonsense(&frame(r#"{"outcome": "passed"}"#));
        nonsense(&frame(r#"{"outcome": "fine", "value": {}, "summary": ""}"#));
    }

    #[test]
    fn a_program_that_cannot_start_judges_nothing() {
        let why = nagz_by(Path::new("/nonexistent/mek"), LIMITS, Vec::new()).expect_err("no program");
        assert!(matches!(&why, Unjudged::Stopped(why) if why.contains("couldn't start")), "{why:?}");
    }

    /// Only an end that the files caused is one that another attempt can't change.
    #[test]
    fn over_a_limit_is_told_from_a_process_that_stopped() {
        let files = |code: Option<i32>| matches!(unjudged(code, LIMITS), Unjudged::Files(_));
        assert!(files(Some(i32::from(OVER))) && files(Some(i32::from(LONG))));
        // `None`: a signal ended it, the server's or the system's.
        for code in [None, Some(1), Some(i32::from(UNWATCHED)), Some(i32::from(LATE))] {
            assert!(!files(code), "{code:?}");
        }
        assert_eq!([OVER, LONG, LATE, UNWATCHED].map(|code| parsed(Some(i32::from(code))).as_str()), ["size", "work", "wait", "stopped"]);
        assert!(unjudged(Some(i32::from(LONG)), LIMITS).why().contains("more than 45 s"));
    }

    #[test]
    fn the_limits_go_through_the_arguments() {
        let back = limits_of(arguments(LIMITS).into_iter().map(Into::into)).expect("limits");
        assert_eq!((back.mib, back.work, back.wait), (LIMITS.mib, LIMITS.work, LIMITS.wait));
        assert!(limits_of(["1", "2"].into_iter().map(Into::into)).is_none());
        assert!(limits_of(["1", "2", "x"].into_iter().map(Into::into)).is_none());
    }

    /// A program that says nothing and waits, as a long parse does, ends with the run.
    #[test]
    fn the_process_ends_when_its_run_is_dropped() {
        let running = Running::default();
        let run = running.ends_with_run();
        #[expect(clippy::disallowed_methods, reason = "a process to end")]
        let mut waits = Command::new("/bin/cat");
        waits.stdin(Stdio::piped()).stdout(Stdio::piped());
        let (input, mut output, process) = running.start(&mut waits).expect("started");
        drop(run);
        // The end of what it writes, with its input still open.
        assert_eq!(output.read_to_end(&mut Vec::new()).expect("its end"), 0);
        let (status, worked) = process.end();
        assert_eq!(status.expect("waited for").code(), None, "a signal ended it");
        assert_eq!(worked.is_some(), cfg!(target_os = "linux"), "its time is read before it is forgotten");
        drop(input);
        assert!(running.start(&mut waits).is_err(), "nothing starts for a run that is gone");
    }

    #[test]
    fn the_time_is_read_from_the_stat_file() {
        assert_eq!(worked_of("7 (a) b) S 1 2 3 4 5 6 7 8 9 10 150 25 9 9"), Some(Duration::from_millis(1_750)));
        assert_eq!(worked_of("7 (mek) S 1 2"), None);
        assert_eq!(stolen_of("cpu  1 2 3 4 5 6 7 250 9 10\ncpu0 1 2 3 4 5 6 7 8 9 10\n"), Some(Duration::from_millis(2_500)));
        assert_eq!(stolen_of("intr 1"), None);
    }

    /// Of this process, on whatever system the test runs.
    #[test]
    fn a_process_can_tell_what_it_took() {
        let (held, _) = taken().expect("what it took");
        assert!(held > 1 << 20, "{held}");
    }

    #[test]
    fn the_peak_is_read_from_the_status_file() {
        assert_eq!(peak_of("Name:\tmek\nVmPeak:\t  99 kB\nVmHWM:\t    2048 kB\nVmRSS:\t 10 kB\n"), Some(2 << 20));
        assert_eq!(peak_of("Name:\tmek\n"), None);
    }
}
