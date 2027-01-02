//! The programs that run now, each in a process group of its own, so that the user can stop them all.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;

use super::tree::process;

/// How a program is asked to end.
#[derive(Clone, Copy, Debug)]
pub(super) enum End {
    /// As by Ctrl+C: it may clean up first.
    Asked,
    AtOnce,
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

    /// Runs `command` to its end, and until every program it started has closed its output.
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
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let (out, err) = (child.stdout.take(), child.stderr.take());
        let read = std::thread::scope(|scope| {
            let other = scope.spawn(|| err.map_or(Ok(0), |mut err| err.read_to_end(&mut stderr)));
            let read = out.map_or(Ok(0), |mut out| out.read_to_end(&mut stdout));
            read.and(other.join().unwrap_or_else(|_| Err(std::io::Error::other("reading what it said"))))
        });
        // Before its end is taken: until then no other program can get its number.
        let mut state = self.state();
        state.groups.remove(&child.id());
        if state.stopped {
            // It has ended. What it started and left, such as a tool that ignores Ctrl+C, would read files that go now.
            tell(child.id(), End::AtOnce);
        }
        drop(state);
        let waited = child.wait();
        self.running.send_replace(self.state().groups.len());
        read?;
        Ok(Output { status: waited?, stdout, stderr })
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
}
