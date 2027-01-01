//! Running a neutral job here, and telling whether its tools are the ones of mek's machines.

use super::tree::{Scratch, Tree, process};
use anyhow::Context as _;
use mek_github::local::{Need, Neutral};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Where jobs run: the merge's files, and an empty home, so that no setting of the user's changes an answer.
pub(super) struct Place {
    files: PathBuf,
    home: PathBuf,
    /// The absolute directories of `PATH`: another would be looked up in the files.
    path: OsString,
    rustup: Option<PathBuf>,
}

impl Place {
    pub(super) fn new(tree: &Tree) -> anyhow::Result<Place> {
        let scratch: &Scratch = &tree.scratch;
        let (files, home) = (scratch.path().join("files"), scratch.path().join("home"));
        tree.unpack(&files)?;
        std::fs::create_dir_all(home.join("tmp"))?;
        let path = std::env::join_paths(absolute(&std::env::var_os("PATH").unwrap_or_default())).context("PATH")?;
        let set = |name| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        let rustup = set("RUSTUP_HOME").or_else(|| set("HOME").map(|home| home.join(".rustup")));
        Ok(Place { files, home, path, rustup })
    }

    /// `program` with nothing of the user's environment but `PATH` and where rustup has its toolchains.
    fn command(&self, program: &str, dir: &Path) -> Command {
        let mut command = process(program);
        command.current_dir(dir).stdin(Stdio::null()).env_clear();
        command.env("PATH", &self.path).env("HOME", &self.home).env("CARGO_HOME", self.home.join(".cargo"));
        // `mek tool` has scratch directories of its own: a job that is stopped leaves none behind.
        command.env("TMPDIR", self.home.join("tmp")).env("GOTOOLCHAIN", "local");
        command.envs(self.rustup.as_ref().map(|dir| ("RUSTUP_HOME", dir)));
        command
    }
}

fn absolute(path: &OsString) -> Vec<PathBuf> {
    std::env::split_paths(path).filter(|dir| dir.is_absolute()).collect()
}

/// How a job ended.
pub(super) struct Ended {
    pub(super) passed: bool,
    pub(super) log: String,
    pub(super) started_ns: u64,
    pub(super) took: Duration,
}

pub(super) fn now_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Runs `job` to its end.
pub(super) fn run_job(place: &Place, job: &Neutral) -> anyhow::Result<Ended> {
    let (program, args) = job.argv.split_first().context("an empty command")?;
    let mut command = if program == "mek" {
        let mek = std::env::current_exe().context("finding mek itself")?;
        place.command(mek.to_str().context("mek's own path isn't UTF-8")?, &place.files.join(&job.workspace))
    } else {
        place.command(program, &place.files.join(&job.workspace))
    };
    command.args(args).envs(&job.env);
    for need in &job.needs {
        if let Need::Rust(version) = need {
            command.env("RUSTUP_TOOLCHAIN", version);
        }
    }
    let (started_ns, began) = (now_ns(), Instant::now());
    let out = command.output().with_context(|| format!("running {program}"))?;
    let mut log = String::from_utf8_lossy(&out.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(Ended { passed: out.status.success(), log, started_ns, took: began.elapsed() })
}

/// `None` when `job`'s tools are those of mek's machines, and else which differ. The error names what isn't here.
pub(super) fn tools_of(place: &Place, job: &Neutral) -> Result<Option<String>, String> {
    let (mut missing, mut other) = (Vec::new(), Vec::new());
    for need in &job.needs {
        match need {
            Need::Rust(version) => {
                // rustup runs a toolchain that is there, and never fetches one for this.
                let out = place.command("rustup", &place.home).args(["run", version, "rustfmt", "--version"]).output();
                if !out.is_ok_and(|out| out.status.success()) {
                    missing.push(format!("Rust {version} (`rustup toolchain install {version} --component rustfmt`)"));
                }
            }
            Need::Tool { name, version } => {
                let asks = if *name == "go" { "version" } else { "--version" };
                match place.command(name, &place.home).arg(asks).output() {
                    Ok(out) if out.status.success() => match version_in(&String::from_utf8_lossy(&out.stdout)) {
                        Some(here) if here == *version => {}
                        Some(here) => other.push(format!("{name} {here}, mek has {version}")),
                        None => other.push(format!("{name} doesn't say its version, mek has {version}")),
                    },
                    _ => missing.push(format!("{name} {version}")),
                }
            }
        }
    }
    if missing.is_empty() { Ok((!other.is_empty()).then(|| other.join("; "))) } else { Err(format!("needs {}", missing.join(", "))) }
}

/// The first version a tool names: numbers with dots, also right after a word, as in `go1.27.5` and `v3.14.1`.
fn version_in(said: &str) -> Option<&str> {
    said.split(|c: char| !(c.is_ascii_digit() || c == '.')).map(|word| word.trim_matches('.')).find(|word| word.contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tools_own_way_to_say_its_version_is_read() {
        for (said, version) in [
            ("ShellCheck - shell script analysis tool\nversion: 0.12.0\nlicense: GNU\n", "0.12.0"),
            ("v3.14.1\n", "3.14.1"),
            ("1.7.12\ninstalled by downloading from release page\nbuilt with go1.25.0", "1.7.12"),
            ("typos-cli 1.53.0\n", "1.53.0"),
            ("go version go1.27.5 darwin/arm64\n", "1.27.5"),
        ] {
            assert_eq!(version_in(said), Some(version), "{said}");
        }
        assert_eq!(version_in("unknown"), None);
    }

    #[test]
    fn a_program_is_never_looked_up_in_the_files() {
        let path = std::env::join_paths(["/usr/bin", ".", "", "bin", "/opt/bin"]).expect("a PATH");
        assert_eq!(absolute(&path), [PathBuf::from("/usr/bin"), PathBuf::from("/opt/bin")]);
    }
}
