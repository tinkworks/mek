//! The checks one machine runs for several jobs (a pipeline's `together`, `Spec::parts`): first what each fetches, one
//! after another, then the commands side by side, a stage at a time ([`Part::stage`]).
//!
//! Each part's output is kept apart and goes to the log whole, after a line only `mek job` can write
//! ([`part_line`]), so mek gives each job its own log. A part that fails, or can't start, says nothing of the others.

use std::collections::{BTreeMap, BTreeSet};

use mek_machines::job::{ALL_PARTS, MAX_PART_LOG, Part, PartReport, Parts, part_line};

use super::*;

/// How long a command's output is waited for once it ended: a process it left behind can hold its pipes open.
const PIPES_WAIT: Duration = Duration::from_secs(5);

/// A part's output, up to [`MAX_PART_LOG`], and what past it was dropped: the end, as in any job's log, because what
/// masks secrets must see where one begins.
#[derive(Default)]
struct Output {
    kept: Vec<u8>,
    dropped: u64,
}

impl Output {
    fn add(&mut self, bytes: &[u8]) {
        let take = MAX_PART_LOG.saturating_sub(self.kept.len()).min(bytes.len());
        self.kept.extend_from_slice(bytes.get(..take).unwrap_or_default());
        self.dropped = self.dropped.saturating_add(u64::try_from(bytes.len().saturating_sub(take)).unwrap_or(u64::MAX));
    }

    /// Whole lines: a cut output's last line may end within a secret, where what masks secrets doesn't know it, and
    /// nothing shows that it was cut once more text follows.
    fn lines(mut self) -> Self {
        if self.dropped > 0 {
            let whole = self.kept.iter().rposition(|b| *b == b'\n').map_or(0, |at| at.saturating_add(1));
            self.dropped = self.dropped.saturating_add(u64::try_from(self.kept.len().saturating_sub(whole)).unwrap_or(u64::MAX));
            self.kept.truncate(whole);
        }
        self
    }
}

/// How a command of a part ended.
struct Ended {
    exit: Option<i32>,
    timed_out: bool,
    took: Duration,
}

/// What the parts run with.
struct With<'a> {
    src: &'a Path,
    home: &'a Path,
    host: &'a Host,
    slot: Option<PathBuf>,
    deadline: Instant,
}

/// Runs `spec`'s parts and leaves their logs in `mek`'s: how the job ended as a whole, and each part. The job is
/// `Passed` when every part did.
pub(super) async fn run(spec: &Spec, src: &Path, home: &Path, host: &Host, mek: &Mek) -> anyhow::Result<(Ending, String, Parts)> {
    let mark = mark()?;
    let limit = Duration::from_secs(spec.time_limit_secs);
    let now = Instant::now();
    let with = With { src, home, host, slot: slot_for(spec), deadline: now.checked_add(limit).unwrap_or(now) };
    let mut outputs: Vec<Output> = spec.parts.iter().map(|_| Output::default()).collect();
    let mut reports: Vec<Option<PartReport>> = spec.parts.iter().map(|_| None).collect();
    let mut prepared = BTreeMap::new();
    for stage in spec.parts.iter().map(|part| part.stage).collect::<BTreeSet<u8>>() {
        for ((part, output), report) in spec.parts.iter().zip(&mut outputs).zip(&mut reports).filter(|((part, _), _)| part.stage == stage) {
            *report = prepare(part, &with, output, &mut prepared).await;
        }
        // One that couldn't be prepared has its report already.
        let running =
            spec.parts.iter().zip(&mut outputs).zip(&mut reports).filter(|((part, _), report)| part.stage == stage && report.is_none());
        futures_util::future::join_all(running.map(|((part, output), report)| async {
            *report = Some(command(part, &with, output).await);
        }))
        .await;
        // Nothing one stage left running is there for the next.
        host.end_job_processes();
    }
    let mut held = mek_core::clock::lock(&mek.held);
    let mut ended = Vec::new();
    for (at, (output, report)) in outputs.into_iter().map(Output::lines).zip(reports).enumerate() {
        held.extend_from_slice(part_line(&mark, &at.to_string()).as_bytes());
        held.extend_from_slice(&output.kept);
        if !held.ends_with(b"\n") {
            held.push(b'\n');
        }
        let never = || PartReport { ending: Ending::Broken, exit: None, summary: "it never ran".to_owned(), run_ms: 0, dropped: 0 };
        ended.push(PartReport { dropped: output.dropped, ..report.unwrap_or_else(never) });
    }
    held.extend_from_slice(part_line(&mark, ALL_PARTS).as_bytes());
    drop(held);
    let passed = ended.iter().filter(|p| p.ending == Ending::Passed).count();
    let ending = if passed == ended.len() { Ending::Passed } else { Ending::Failed };
    Ok((ending, format!("{passed} of {} checks passed", ended.len()), Parts { mark, ended }))
}

/// What the job's report says of [`run`]'s end.
pub(super) fn ended(ran: anyhow::Result<(Ending, String, Parts)>) -> ((Ending, Option<i32>, String), Option<Parts>) {
    match ran {
        Ok((ending, summary, parts)) => ((ending, None, summary), Some(parts)),
        Err(e) => ((Ending::Broken, None, format!("the checks didn't start: {e:#}")), None),
    }
}

/// A mark no part can guess ([`Parts::mark`]).
fn mark() -> anyhow::Result<String> {
    let bytes: [u8; 16] = ring::rand::generate(&ring::rand::SystemRandom::new()).map_err(|_| anyhow::anyhow!("no random bytes"))?.expose();
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The `prepare` commands that ran, by workspace and command, and why one failed.
type Prepared<'a> = BTreeMap<(&'a str, &'a [String]), Option<String>>;

/// Runs what `part` fetches, with the network. What several parts of a workspace name runs once, with the first one's
/// variables (no download depends on them), and one that fails fails each part that needs it: the report it then has.
async fn prepare<'a>(part: &'a Part, with: &With<'_>, output: &mut Output, ran: &mut Prepared<'a>) -> Option<PartReport> {
    for argv in &part.prepare {
        let key = (part.workspace.as_str(), argv.as_slice());
        let why = if let Some(known) = ran.get(&key) {
            known.clone()
        } else {
            let why = match one(&with.host.as_job(argv), argv, part, with, output).await {
                Ok(Ended { exit: Some(0), .. }) => None,
                Ok(Ended { timed_out: true, .. }) => Some("the time ran out".to_owned()),
                Ok(Ended { exit, .. }) => Some(exit.map_or_else(|| "it ended by a signal".to_owned(), |code| format!("exit code {code}"))),
                Err(e) => Some(format!("{e:#}")),
            };
            ran.insert(key, why.clone());
            why
        };
        if let Some(why) = why {
            let summary = format!("preparing with `{}` failed: {why}", argv.join(" "));
            return Some(PartReport { ending: Ending::Broken, exit: None, summary, run_ms: 0, dropped: 0 });
        }
    }
    None
}

/// Runs a part's command, cut off from the network as a job's is.
async fn command(part: &Part, with: &With<'_>, output: &mut Output) -> PartReport {
    let (argv, note) = with.host.jailed(&part.argv);
    output.add(note.as_bytes());
    let function = &part.function;
    let (ending, exit, summary, took) = match one(&argv, &part.argv, part, with, output).await {
        Ok(Ended { exit: Some(0), took, .. }) => (Ending::Passed, Some(0), format!("{function} passed"), took),
        Ok(Ended { timed_out: true, took, .. }) => (
            Ending::TimedOut,
            None,
            format!("{function} was still running at the end of the time these checks share, and was killed"),
            took,
        ),
        Ok(Ended { exit: Some(code), took, .. }) => (Ending::Failed, Some(code), format!("{function} failed with exit code {code}"), took),
        Ok(Ended { exit: None, took, .. }) => (Ending::Failed, None, format!("{function} ended by a signal"), took),
        Err(e) => (Ending::Broken, None, format!("{function} didn't start: {e:#}"), Duration::ZERO),
    };
    PartReport { ending, exit, summary, run_ms: ms(took), dropped: 0 }
}

/// Runs one command of `part` to its end or the deadline, its output into `output`.
#[expect(clippy::disallowed_methods, reason = "the job's commands: the children this program is for")]
async fn one(argv: &[String], shown: &[String], part: &Part, with: &With<'_>, output: &mut Output) -> anyhow::Result<Ended> {
    let began = Instant::now();
    let argv: Vec<String> = argv.iter().map(|a| expand(a, with.home)).collect();
    let (program, args) = argv.split_first().context("an empty command")?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(with.src.join(&part.workspace))
        .env_clear()
        .envs(environment(&part.env, with.home, with.slot.as_deref()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {program}"))?;
    let shared = Arc::new(Mutex::new(std::mem::take(output)));
    let readers: Vec<_> =
        [child.stdout.take().map(|pipe| read(pipe, shared.clone())), child.stderr.take().map(|pipe| read(pipe, shared.clone()))]
            .into_iter()
            .flatten()
            .collect();
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            // Another part that saw the deadline first may have stopped this one's processes.
            timed_out |= !status.success() && Instant::now() >= with.deadline;
            break status;
        }
        if Instant::now() >= with.deadline && !timed_out {
            timed_out = true;
            kill(&mut child);
            // What it started, too. The other parts still running are at the same deadline.
            with.host.end_job_processes();
        }
        tokio::time::sleep(EXIT_POLL).await;
    };
    let closing = Instant::now();
    while readers.iter().any(|r| !r.is_finished()) && closing.elapsed() < PIPES_WAIT {
        tokio::time::sleep(EXIT_POLL).await;
    }
    *output = std::mem::take(&mut *mek_core::clock::lock(&shared));
    let took = began.elapsed();
    output.add(format!("mek job: `{}` took {:.2} s\n", shown.join(" "), took.as_secs_f64()).as_bytes());
    Ok(Ended { exit: if timed_out { None } else { status.code() }, timed_out, took })
}

/// Reads `pipe` to its end into `output`.
fn read(mut pipe: impl Read + Send + 'static, output: Arc<Mutex<Output>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 16 << 10];
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            mek_core::clock::lock(&output).add(buf.get(..n).unwrap_or_default());
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_output_keeps_its_start_and_says_how_much_is_gone() {
        let mut output = Output::default();
        output.add(&vec![b'a'; MAX_PART_LOG - 1]);
        output.add(b"bcd");
        assert_eq!((output.kept.len(), output.kept.last(), output.dropped), (MAX_PART_LOG, Some(&b'b'), 2));
        output.add(b"e");
        assert_eq!((output.kept.len(), output.dropped), (MAX_PART_LOG, 3));
    }

    #[test]
    fn a_cut_output_ends_with_its_last_whole_line() {
        let mut output = Output::default();
        output.add(b"whole\n");
        output.add(&vec![b'k'; MAX_PART_LOG]);
        let output = output.lines();
        assert_eq!((output.kept.as_slice(), output.dropped), (&b"whole\n"[..], u64::try_from(MAX_PART_LOG).expect("small")));
        let mut whole = Output::default();
        whole.add(b"no line's end");
        assert_eq!(whole.lines().kept, b"no line's end", "nothing was cut");
    }
}
