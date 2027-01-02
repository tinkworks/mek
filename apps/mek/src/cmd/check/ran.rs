//! Running a neutral job here, and telling whether its tools are the ones of mek's machines.
//!
//! Each tool is looked up once. Its file is asked for its version, in the directory the job runs in, and the job finds that
//! same file: another program of its name can't answer for it.

use super::tree::{Scratch, Tree, process};
use anyhow::Context as _;
use mek_github::local::{Need, Neutral};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Files and directories that a tool looks for in each directory above the one it reads.
const LOOKED_FOR_ABOVE: &[&str] = &[
    ".cargo/config",
    ".cargo/config.toml",
    ".editorconfig",
    ".git",
    ".github",
    ".ignore",
    ".rustfmt.toml",
    ".shellcheckrc",
    ".typos.toml",
    ".yamllint",
    ".yamllint.yaml",
    ".yamllint.yml",
    "Cargo.toml",
    "_typos.toml",
    "go.mod",
    "go.work",
    "pyproject.toml",
    "rustfmt.toml",
    "shellcheckrc",
    "typos.toml",
    "zizmor.yaml",
    "zizmor.yml",
];

/// Where jobs run: the merge's files, and an empty home, so that no setting of the user's changes an answer.
pub(super) struct Place {
    files: PathBuf,
    home: PathBuf,
    /// Has a directory for each job, of links to its tools.
    tools: PathBuf,
    /// The absolute directories of `PATH`: another would be looked up in the files.
    path: Vec<PathBuf>,
    rustup: Option<PathBuf>,
    /// Set once the user stops `mek check`: no job starts a program after that.
    stopped: Arc<AtomicBool>,
    /// Last, and held by each running job: the files are removed only when no job's program is left.
    scratch: Arc<Scratch>,
}

/// The programs of one job.
pub(super) struct Kit {
    /// The directory they are in.
    dir: PathBuf,
    env: Vec<(&'static str, OsString)>,
    /// How they differ from those of mek's machines.
    pub(super) other: Option<String>,
}

impl Kit {
    fn path(&self) -> OsString {
        // The system's own after it, for a tool that is a script. Each tool that a job runs is in `dir`.
        let mut path = self.dir.clone().into_os_string();
        path.push(if cfg!(windows) { "" } else { ":/usr/bin:/bin" });
        path
    }
}

impl Place {
    pub(super) fn new(tree: &Tree, stopped: Arc<AtomicBool>) -> anyhow::Result<Place> {
        let scratch = tree.scratch.clone();
        let at = |name: &str| scratch.path().join(name);
        let (files, home, tools) = (at("files"), at("home"), at("tools"));
        tree.unpack(&files)?;
        std::fs::create_dir_all(home.join("tmp"))?;
        let set = |name| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        let rustup = set("RUSTUP_HOME").or_else(|| set("HOME").map(|home| home.join(".rustup")));
        let path = absolute(&std::env::var_os("PATH").unwrap_or_default());
        Ok(Place { files, home, tools, path, rustup, stopped, scratch })
    }

    /// `program` in `dir`, with nothing of the user's environment but `path` and where rustup has its toolchains.
    fn command(&self, program: &Path, dir: &Path, path: &OsStr) -> Command {
        let mut command = process(program);
        command.current_dir(dir).stdin(Stdio::null()).env_clear();
        command.env("PATH", path).env("HOME", &self.home).env("CARGO_HOME", self.home.join(".cargo"));
        // `mek tool` has scratch directories of its own: a job that is stopped leaves none behind.
        command.env("TMPDIR", self.home.join("tmp")).env("GOTOOLCHAIN", "local");
        command.envs(self.rustup.as_ref().map(|dir| ("RUSTUP_HOME", dir)));
        command
    }

    /// Runs `command` to its end, unless the user stopped `mek check`.
    fn output(&self, command: &mut Command) -> anyhow::Result<Output> {
        anyhow::ensure!(!self.stopped.load(Ordering::SeqCst), "stopped");
        Ok(command.output()?)
    }

    /// The file that `PATH` has for `name`.
    fn look_up(&self, name: &str) -> Option<PathBuf> {
        let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        self.path.iter().map(|dir| dir.join(&name)).find(|file| runs(file))
    }

    /// What the program `file` prints for `args`, run as the job runs it.
    fn says(&self, file: &Path, args: &[&str], job: &Neutral, kit: &Kit) -> Option<String> {
        let mut command = self.command(file, &self.files.join(&job.workspace), &kit.path());
        let out = self.output(command.args(args).envs(kit.env.iter().cloned())).ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// An error when a directory above the files has a configuration that a tool would read there.
    pub(super) fn nothing_above(&self) -> Result<(), String> {
        let real = self.scratch.path().canonicalize().map_err(|e| format!("reading the scratch directory: {e}"))?;
        match above(&real) {
            None => Ok(()),
            Some(found) => {
                Err(format!("{} would change what the tools say: set TMPDIR to a directory with none above it", found.display()))
            }
        }
    }
}

/// The first of [`LOOKED_FOR_ABOVE`] in a directory above `dir`.
fn above(dir: &Path) -> Option<PathBuf> {
    let all = dir.ancestors().skip(1).flat_map(|dir| LOOKED_FOR_ABOVE.iter().map(|name| dir.join(name)));
    all.into_iter().find(|file| std::fs::symlink_metadata(file).is_ok())
}

fn absolute(path: &OsStr) -> Vec<PathBuf> {
    std::env::split_paths(path).filter(|dir| dir.is_absolute()).collect()
}

#[cfg(unix)]
fn runs(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(file).is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runs(file: &Path) -> bool {
    file.is_file()
}

#[cfg(unix)]
fn link(file: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(file, at)
}

/// A link needs a right that most users of Windows lack.
#[cfg(not(unix))]
fn link(file: &Path, at: &Path) -> std::io::Result<()> {
    std::fs::copy(file, at).map(|_| ())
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

/// Runs `job` to its end with the programs of `kit`.
pub(super) fn run_job(place: &Place, job: &Neutral, kit: &Kit) -> anyhow::Result<Ended> {
    let (program, args) = job.argv.split_first().context("an empty command")?;
    let file = if program == "mek" {
        std::env::current_exe().context("finding mek itself")?
    } else {
        kit.dir.join(format!("{program}{}", std::env::consts::EXE_SUFFIX))
    };
    let mut command = place.command(&file, &place.files.join(&job.workspace), &kit.path());
    command.args(args).envs(&job.env).envs(kit.env.iter().cloned());
    let (started_ns, began) = (now_ns(), Instant::now());
    let out = place.output(&mut command).with_context(|| format!("running {program}"))?;
    let mut log = String::from_utf8_lossy(&out.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(Ended { passed: out.status.success(), log, started_ns, took: began.elapsed() })
}

/// The programs `job` needs, each looked up once. The error names what isn't here.
pub(super) fn kit_of(place: &Place, job: &Neutral) -> Result<Kit, String> {
    let dir = place.tools.join(mek_cli::daemon::hex(&job.inputs));
    std::fs::create_dir_all(&dir).map_err(|e| format!("making {}: {e}", dir.display()))?;
    let mut kit = Kit { dir, env: Vec::new(), other: None };
    let (mut missing, mut other) = (Vec::new(), Vec::new());
    for need in &job.needs {
        match need {
            Need::Rust(version) => match toolchain(place, version) {
                Some(dir) => {
                    // No wrapper that a cargo configuration names: it could be a script of the repository.
                    kit.env = vec![
                        ("RUSTC", dir.join(format!("rustc{}", std::env::consts::EXE_SUFFIX)).into_os_string()),
                        ("RUSTC_WRAPPER", OsString::new()),
                        ("RUSTC_WORKSPACE_WRAPPER", OsString::new()),
                    ];
                    kit.dir = dir;
                    other.extend(other_rust(place, job, &kit, version));
                }
                None => missing.push(format!("Rust {version} (`rustup toolchain install {version} --component rustfmt`)")),
            },
            Need::Tool { name, version } => {
                // What a job runs of Go's is gofmt, which needn't be the one of the `go` beside it.
                let program = if *name == "go" { "gofmt" } else { *name };
                let found = place.look_up(program).and_then(|file| file.canonicalize().ok());
                let Some(file) = found else {
                    missing.push(format!("{program} {version}"));
                    continue;
                };
                let at = kit.dir.join(format!("{program}{}", std::env::consts::EXE_SUFFIX));
                link(&file, &at).map_err(|e| format!("linking {}: {e}", file.display()))?;
                let here = if program == "gofmt" {
                    gofmt_version(place, job, &kit, &file)
                } else if let Some(said) = place.says(&at, &["--version"], job, &kit) {
                    version_in(&said).map(str::to_owned)
                } else {
                    missing.push(format!("{program} {version}"));
                    continue;
                };
                match here {
                    Some(here) if here == *version => {}
                    Some(here) => other.push(format!("{program} {here}, mek has {version}")),
                    None => other.push(format!("{program} doesn't say its version, mek has {version}")),
                }
            }
        }
    }
    if !missing.is_empty() {
        return Err(format!("needs {}", missing.join(", ")));
    }
    kit.other = (!other.is_empty()).then(|| other.join("; "));
    Ok(kit)
}

/// The directory of the programs of the toolchain `version`, which has a rustfmt. They are run from there and not through
/// rustup's stand-ins, which choose one by directory, nor from `PATH`, whose rustfmt needn't be rustup's.
fn toolchain(place: &Place, version: &str) -> Option<PathBuf> {
    let path = std::env::join_paths(&place.path).ok()?;
    let mut rustup = place.command(&place.look_up("rustup")?, &place.home, &path);
    // Never fetched for this.
    rustup.env("RUSTUP_AUTO_INSTALL", "0").args(["which", "--toolchain", version, "rustfmt"]);
    let out = place.output(&mut rustup).ok().filter(|out| out.status.success())?;
    let rustfmt = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim());
    (rustfmt.is_absolute() && runs(&rustfmt)).then(|| rustfmt.parent().map(Path::to_owned)).flatten()
}

/// How the programs in `kit` aren't Rust `version`'s. rustfmt has versions of its own, but names the commit that the
/// toolchain's rustc was built from.
fn other_rust(place: &Place, job: &Neutral, kit: &Kit, version: &str) -> Option<String> {
    let says = |name: &str| {
        let file = kit.dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        place.says(&file, &["--version"], job, kit).unwrap_or_default()
    };
    let (rustc, cargo, rustfmt) = (says("rustc"), says("cargo"), says("rustfmt"));
    for (name, said) in [("rustc", &rustc), ("cargo", &cargo)] {
        match version_in(said) {
            Some(here) if here == version => {}
            here => return Some(format!("{name} {}, mek has {version}", here.unwrap_or("of no known version"))),
        }
    }
    (!same_build(&rustc, &rustfmt)).then(|| format!("rustfmt isn't the one of Rust {version}"))
}

/// Whether two programs name the same commit and day, as in `(4fe83d837 2026-12-22)`. One may write more of the commit.
fn same_build(one: &str, other: &str) -> bool {
    let build = |said: &str| {
        let (commit, day) = said.split_once('(')?.1.split_once(')')?.0.split_once(' ')?;
        (commit.len() >= 7).then(|| (commit.to_owned(), day.to_owned()))
    };
    match (build(one), build(other)) {
        (Some((a, day)), Some((b, other_day))) => day == other_day && (a.starts_with(&b) || b.starts_with(&a)),
        _ => false,
    }
}

/// The version of Go that `file` is the gofmt of. gofmt doesn't say, but any `go` reads it in the file.
fn gofmt_version(place: &Place, job: &Neutral, kit: &Kit, file: &Path) -> Option<String> {
    built_as_gofmt(&place.says(&place.look_up("go")?, &["version", "-m", file.to_str()?], job, kit)?).map(str::to_owned)
}

/// The version in what `go version -m` says of a gofmt: `PATH: go1.27.5`, then a line for each fact of its build.
fn built_as_gofmt(said: &str) -> Option<&str> {
    let (first, facts) = said.split_once('\n')?;
    let gofmt = facts.lines().any(|line| line.split_whitespace().eq(["path", "cmd/gofmt"]));
    version_in(first.rsplit_once(": ")?.1).filter(|_| gofmt)
}

/// The first version a tool names, whole: a word of numbers with dots, also right after letters, as in `go1.27.5` and
/// `v3.14.1`.
fn version_in(said: &str) -> Option<&str> {
    let words = said.split_whitespace().map(|word| word.trim_start_matches(|c: char| c.is_ascii_alphabetic()));
    words.into_iter().find(|word| word.starts_with(|c: char| c.is_ascii_digit()) && word.contains('.'))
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
        assert_eq!(version_in("typos-cli 1.53.0-rc.1"), Some("1.53.0-rc.1"), "another version than 1.53.0");
    }

    #[test]
    fn a_program_is_never_looked_up_in_the_files() {
        let path = std::env::join_paths(["/usr/bin", ".", "", "bin", "/opt/bin"]).expect("a PATH");
        assert_eq!(absolute(&path), [PathBuf::from("/usr/bin"), PathBuf::from("/opt/bin")]);
    }

    #[test]
    fn gofmt_is_known_by_its_own_build() {
        let said = "/opt/go 1.27.5/bin/gofmt: go1.26.1\n\tpath\tcmd/gofmt\n\tbuild\t-compiler=gc\n";
        assert_eq!(built_as_gofmt(said), Some("1.26.1"));
        assert_eq!(built_as_gofmt("/bin/gofmt: go1.27.5\n\tpath\texample.com/shim\n"), None, "another Go program");
        assert_eq!(built_as_gofmt("could not read Go build info from /bin/gofmt: not a Go executable\n"), None);
    }

    #[test]
    fn rustfmt_is_the_toolchains_when_both_name_one_commit() {
        let rustc = "rustc 1.101.0 (4fe83d837 2026-12-22)\n";
        assert!(same_build(rustc, "rustfmt 1.12.0-stable (4fe83d837d 2026-12-22)\n"));
        for other in
            ["rustfmt 1.12.0-stable (5fe83d837d 2026-12-22)", "rustfmt 1.12.0-stable (4fe83d837d 2026-12-23)", "rustfmt 1.12.0", ""]
        {
            assert!(!same_build(rustc, other), "{other}");
        }
    }

    #[test]
    fn a_configuration_above_is_found() {
        let scratch = mek_testkit::Scratch::new("check-above");
        let dir = scratch.join("a/b");
        std::fs::create_dir_all(&dir).expect("dirs");
        let inside = |found: Option<PathBuf>| found.filter(|file| file.starts_with(scratch.path()));
        std::fs::write(dir.join("rustfmt.toml"), "").expect("write");
        assert_eq!(inside(above(&dir)), None, "one among the files is the repository's");
        std::fs::write(scratch.join("a/rustfmt.toml"), "").expect("write");
        assert_eq!(inside(above(&dir)), Some(scratch.join("a/rustfmt.toml")));
    }
}
