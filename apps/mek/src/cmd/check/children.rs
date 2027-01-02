//! The programs that run now, each in a process group of its own, so that the user can stop them all.

use std::collections::BTreeSet;
use std::io::Read;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::tree::process;

/// How a program is asked to end.
#[derive(Clone, Copy, Debug)]
pub(super) enum End {
    /// As by Ctrl+C: it may clean up first.
    Asked,
    AtOnce,
}

/// How often a program that still runs is looked at.
const LOOK: Duration = Duration::from_millis(5);

/// How long an output may stay open after its program ended.
const LEFT_OVER: Duration = Duration::from_millis(500);

/// What was read of one output so far.
struct Said(Arc<Mutex<Vec<u8>>>);

impl Said {
    /// Reads `from` on a thread of its own, which holds `reading` until the end.
    fn read(mut from: impl Read + Send + 'static, reading: Sender<()>) -> Said {
        let said = Arc::new(Mutex::new(Vec::new()));
        let into = said.clone();
        std::thread::spawn(move || {
            let _reading = reading;
            let mut part = [0; 8 << 10];
            while let Ok(n @ 1..) = from.read(&mut part) {
                into.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(part.iter().take(n));
            }
        });
        Said(said)
    }

    fn taken(said: Option<Said>) -> Vec<u8> {
        said.map_or_else(Vec::new, |said| std::mem::take(&mut *said.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)))
    }
}

/// Ends the programs at once when this is dropped.
pub(super) struct EndsAll(pub(super) Arc<Children>);

impl Drop for EndsAll {
    fn drop(&mut self) {
        self.0.stop(End::AtOnce);
    }
}

#[derive(Default)]
struct State {
    /// Once it is set, no program starts.
    stopped: bool,
    groups: BTreeSet<u32>,
}

pub(super) struct Children {
    state: Mutex<State>,
    running: tokio::sync::watch::Sender<usize>,
}

impl Children {
    pub(super) fn new() -> Children {
        Children { state: Mutex::default(), running: tokio::sync::watch::Sender::new(0) }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs `command` to its end. What it started and left behind is ended too, if it still holds the output.
    pub(super) fn output(&self, command: &mut Command) -> std::io::Result<Output> {
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(command, 0);
        let mut child = {
            // Started under the lock: what `stop` doesn't find here isn't started later.
            let mut state = self.state();
            if state.stopped {
                return Err(std::io::Error::other("stopped"));
            }
            let child = command.spawn()?;
            state.groups.insert(child.id());
            self.running.send_replace(state.groups.len());
            child
        };
        let (reading, read) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().map(|out| Said::read(out, reading.clone()));
        let stderr = child.stderr.take().map(|err| Said::read(err, reading));
        let (status, stopped) = self.end_of(&mut child, &read);
        // Nothing is sent: it ends when both are read.
        let all_read = |cap| matches!(read.recv_timeout(cap), Err(RecvTimeoutError::Disconnected));
        if stopped || !all_read(LEFT_OVER) {
            // A group keeps its number as long as it has a member.
            tell(child.id(), End::AtOnce);
            // One that left the group too keeps its pipe, and nobody waits for it.
            all_read(LEFT_OVER);
        }
        self.running.send_replace(self.state().groups.len());
        Ok(Output { status: status?, stdout: Said::taken(stdout), stderr: Said::taken(stderr) })
    }

    /// Waits for `child`, and says whether the user stopped it. Its end is taken under the lock, so `stop` never signals a
    /// number that is another program's by then.
    fn end_of(&self, child: &mut Child, read: &Receiver<()>) -> (std::io::Result<ExitStatus>, bool) {
        let mut open = true;
        loop {
            let mut state = self.state();
            if let Some(end) = child.try_wait().transpose() {
                state.groups.remove(&child.id());
                return (end, state.stopped);
            }
            drop(state);
            // Most programs close their output as they end, which wakes this.
            if open {
                open = !matches!(read.recv_timeout(LOOK), Err(RecvTimeoutError::Disconnected));
            } else {
                std::thread::park_timeout(LOOK);
            }
        }
    }

    /// Lets no program start, and ends those that run.
    pub(super) fn stop(&self, how: End) {
        let mut state = self.state();
        state.stopped = true;
        for group in &state.groups {
            tell(*group, how);
        }
    }

    /// Returns once no program runs.
    pub(super) async fn none_left(&self) {
        // It can't fail: the sender is here.
        let _ = self.running.subscribe().wait_for(|running| *running == 0).await;
    }
}

/// Signals a process group.
fn tell(group: u32, how: End) {
    let signal = match how {
        End::Asked => "INT",
        End::AtOnce => "KILL",
    };
    // The shell's own `kill`: the program of that name isn't on every system.
    let told = process("sh").args(["-c", "kill -s \"$1\" -- \"-$2\" 2>/dev/null", "sh", signal, &group.to_string()]).status();
    if let Err(error) = told {
        tracing::warn!(%error, "couldn't tell a tool to end");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn what_a_program_says_is_read_and_none_starts_after_the_stop() {
        let children = Children::new();
        let out = children.output(process("sh").args(["-c", "echo out; echo err >&2; exit 3"])).expect("ran");
        assert_eq!((out.status.code(), &*out.stdout, &*out.stderr), (Some(3), &b"out\n"[..], &b"err\n"[..]));
        children.stop(End::Asked);
        assert!(children.output(&mut process("sh")).is_err());
    }

    /// A program that was left behind holds the output open: one in the group is ended, and one out of it isn't waited for.
    #[test]
    fn a_program_left_behind_doesnt_keep_the_output() {
        use std::io::Write as _;
        let scratch = mek_testkit::Scratch::new("check-children");
        let go = scratch.join("go");
        assert!(process("mkfifo").arg(&go).status().expect("mkfifo").success());
        // Both ends, so that neither side waits for the other to open it.
        let mut pipe = std::fs::OpenOptions::new().read(true).write(true).open(&go).expect("the pipe");
        for group in ["", "set -m 2>/dev/null; "] {
            let left = format!("{group}{{ read -r _ < '{}'; }} & echo out", go.display());
            let out = Children::new().output(process("sh").args(["-c", &left])).expect("it ended, though the other still waits");
            assert_eq!((out.status.success(), &*out.stdout), (true, &b"out\n"[..]), "{group}");
        }
        pipe.write_all(b"go\n").expect("the one that is left ends");
    }
}
