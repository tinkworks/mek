//! `mek tool`: what a machine function runs when one command isn't enough (`mek_github`'s `commands`). Each
//! runs in the job's directory, with no network, and runs only the tools mek's image pins, never a
//! script of the repository's (but `shell-test`'s and `python-test`'s tests, which are what they test).
//!
//! Exit codes, as every check of mek's: 0 passed, 1 failed, 2 couldn't check (a tool is missing, nothing
//! matched). A tool's own output goes to the log as it comes.

use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitStatus, Stdio};

use anyhow::{Context as _, bail};

mod cfgflags;
mod clippy;
mod go;
mod python_lint;
mod rustdoc;

pub(crate) use rustdoc::wrapper as rustdoc_wrapper;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// The shell scripts and workflows: shellcheck and shfmt over the scripts `shfmt -f` finds, actionlint
    /// and zizmor over `.github/workflows`, yamllint where the repository configures it.
    ShellLint {
        /// Run only these, in this order (default: each that applies).
        #[arg(long = "tool")]
        tools: Vec<String>,
    },
    /// Spelling and links: `typos`, and `lychee --offline` (links within the repository; its `lychee.toml`, or
    /// else the Markdown files). `--tool` picks some.
    TextLint {
        #[arg(long = "tool")]
        tools: Vec<String>,
    },
    /// Run each script the globs match with `bash`, from the repository's root (default `scripts/*.test.sh`),
    /// except those an `--exclude` glob matches.
    ShellTest {
        patterns: Vec<String>,
        #[arg(long = "exclude")]
        exclude: Vec<String>,
    },
    /// `python3 -I -m unittest discover -s <dir>` for each directory.
    PythonTest {
        #[arg(required = true)]
        dirs: Vec<String>,
    },
    /// ruff, `ruff format --check` and mypy over the project in the current directory, each from its `.venv`. `--tool`
    /// picks some.
    PythonLint {
        #[arg(long = "tool")]
        tools: Vec<String>,
    },
    /// `gofmt` over every Go file below the current directory: fails with the diff of each one it would change.
    GoFormat,
    /// `go vet ./...`, then `go test ./...`, in the module of the current directory. The tests run whatever vet says.
    GoTest,
    /// `cargo llvm-cov nextest --no-report` for each `--run` (a JSON list of nextest's arguments), then one
    /// report that fails under `--floor` percent of lines.
    Coverage {
        #[arg(long)]
        floor: u8,
        #[arg(long = "run", required = true)]
        runs: Vec<String>,
    },
    /// Clippy for each `--set` (a JSON object: `name`, `target`, `program`, `args`, `cfg`, `env`, `workspace`),
    /// in order, on one target directory: a crate is linted in the first set that gives it these inputs, not again
    /// in a later one that gives it the same, and not when the stamp directory named by the environment variable
    /// `--stamp` says it passed with them. `--package` names the crates to lint (default: all).
    Clippy {
        #[arg(long = "set", required = true)]
        sets: Vec<String>,
        #[arg(long = "package")]
        packages: Vec<String>,
        #[arg(long)]
        stamp: Option<String>,
    },
    /// Whether the cargo commands of each `--run` (a JSON list of cargo's arguments) build every registry
    /// dependency with the same features: one that differs is built again, with everything above it, by the
    /// next command on the same target directory. Reads each command's unit graph; compiles nothing.
    Features {
        #[arg(long = "run", required = true, num_args = 1)]
        runs: Vec<String>,
    },
    /// The lints of `cargo doc` for each `--run` (JSON: `label`, `argv` of a `cargo doc` and its `env`), without
    /// rendering HTML or sharing an output directory between crates: each crate's rustdoc runs for both lint sets
    /// (as cargo asks, and with `--document-private-items`) and a crate that passed is not linted again until its
    /// sources, its dependencies, its flags or the toolchain change.
    Rustdoc {
        #[arg(long = "run", required = true, num_args = 1)]
        runs: Vec<String>,
    },
    /// Run a cargo command with `--cfg` names on the rustflags of what it builds (`cfgflags`'s comment), before its
    /// first `--`. Exits 2 where the names couldn't be passed.
    WithCfg {
        #[arg(long = "cfg", required = true)]
        cfg: Vec<String>,
        #[arg(long)]
        target: Option<String>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Run a command, then put `Cargo.lock` back as it was: a fetch that may rewrite a stale lockfile.
    KeepLock {
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// `cargo fmt --check`, one `rustfmt --check` per workspace package at once, the largest first: cargo fmt
    /// runs them one after another, which on a large workspace is most of the time.
    Fmt,
    /// Whether `Cargo.lock` is in step with the manifests: `cargo metadata --locked --offline`, its output
    /// dropped.
    Locked,
    /// Run a command unless it already passed with the same `--key` files, in a cache the directory named by the
    /// environment variable `--stamp` holds: a warm slot's `cargo fetch` for an unchanged `Cargo.lock`. Without
    /// that variable, it just runs. A stamp is written only after the command passes, and lives in that cache, so
    /// what drops the cache drops the stamp.
    /// Inside a box run's network namespace (#288): relay each TCP connection to `127.0.0.1:<port>` to the unix
    /// socket `mek job` serves its HTTPS proxy on, outside. Writes `--ready` once it listens, and exits once the
    /// socket is gone. Not a check: `mek job` starts it.
    Bridge {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        port: u16,
        #[arg(long)]
        ready: PathBuf,
    },
    Once {
        #[arg(long = "key", required = true)]
        keys: Vec<String>,
        #[arg(long)]
        stamp: String,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
}

pub(crate) fn run(command: Command) -> anyhow::Result<()> {
    let code = match command {
        Command::ShellLint { tools } => shell_lint(Path::new("."), &tools)?,
        Command::TextLint { tools } => text_lint(Path::new("."), &tools)?,
        Command::ShellTest { patterns, exclude } => shell_test(Path::new("."), &patterns, &exclude)?,
        Command::PythonTest { dirs } => python_test(&dirs)?,
        Command::PythonLint { tools } => python_lint::run(Path::new("."), &tools)?,
        Command::GoFormat => go::Module { root: Path::new("."), env: &[] }.format()?,
        Command::GoTest => go::Module { root: Path::new("."), env: &[] }.test()?,
        Command::Coverage { floor, runs } => coverage(floor, &runs)?,
        Command::Features { runs } => features(&runs)?,
        Command::Clippy { sets, packages, stamp } => {
            let dir = stamp.and_then(std::env::var_os).filter(|v| !v.is_empty()).map(|v| PathBuf::from(v).join(".mek-clippy"));
            clippy::clippy(Path::new("."), &sets, &packages, dir.as_deref())?
        }
        Command::Rustdoc { runs } => rustdoc::lint(&runs)?,
        Command::WithCfg { cfg, target, argv } => cfgflags::run(&cfg, target.as_deref(), &argv)?,
        Command::KeepLock { argv } => keep_lock(Path::new("Cargo.lock"), &argv)?,
        Command::Once { keys, stamp, argv } => {
            let dir = std::env::var_os(&stamp).filter(|v| !v.is_empty()).map(|v| PathBuf::from(v).join(".mek-once"));
            once(Path::new("."), dir.as_deref(), &keys, &argv)?
        }
        Command::Fmt => fmt(Path::new("."))?,
        Command::Bridge { socket, port, ready } => bridge(&socket, port, &ready)?,
        Command::Locked => {
            let status = process("cargo")
                .args(["metadata", "--locked", "--offline", "--format-version", "1"])
                .stdout(Stdio::null())
                .status()
                .context("running cargo")?;
            exit_of(status)
        }
    };
    std::process::exit(code)
}

/// Every child here: the tools a function runs, which are what this command is for.
#[expect(clippy::disallowed_methods, reason = "the tools a machine function runs: the children this command is for")]
fn process(program: &str) -> Process {
    Process::new(program)
}

/// What a child's end means here: its own code, or 1 for a signal.
fn exit_of(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// The shell tools, in the order they run, and whether each applies when not named.
const SHELL_TOOLS: &[&str] = &["shellcheck", "shfmt", "actionlint", "zizmor", "yamllint"];

/// The text tools, in the order they run.
const TEXT_TOOLS: &[&str] = &["typos", "lychee"];

const YAMLLINT_CONFIGS: &[&str] = &[".yamllint", ".yamllint.yml", ".yamllint.yaml"];

/// The most files one shellcheck or shfmt call gets.
const CHUNK: usize = 200;

fn shell_lint(root: &Path, named: &[String]) -> anyhow::Result<i32> {
    if let Some(unknown) = named.iter().find(|t| !SHELL_TOOLS.contains(&t.as_str())) {
        bail!("mek tool shell-lint: no tool {unknown}");
    }
    let workflows = root.join(".github/workflows").is_dir();
    let yaml_config = YAMLLINT_CONFIGS.iter().any(|c| root.join(c).is_file());
    let tools: Vec<&str> = if named.is_empty() {
        SHELL_TOOLS
            .iter()
            .copied()
            .filter(|t| match *t {
                "actionlint" | "zizmor" => workflows,
                "yamllint" => yaml_config,
                _ => true,
            })
            .collect()
    } else {
        named.iter().map(String::as_str).collect()
    };
    let scripts = if tools.iter().any(|t| matches!(*t, "shellcheck" | "shfmt")) { shell_files(root)? } else { Vec::new() };
    // Every tool, and every chunk of scripts, at once: each is single-threaded, and they share nothing.
    let mut jobs: Vec<(&str, Vec<String>)> = Vec::new();
    let chunk = scripts.len().div_ceil(parallelism()).clamp(1, CHUNK);
    for tool in &tools {
        let owned = |w: &[&str]| -> Vec<String> { w.iter().map(|w| (*w).to_owned()).collect() };
        let words: Vec<String> = match *tool {
            "shellcheck" => owned(&["shellcheck"]),
            "shfmt" => owned(&["shfmt", "-d"]),
            "actionlint" => actionlint_argv(root)?,
            "zizmor" => owned(&["zizmor", "--offline", "--no-progress", ".github/workflows"]),
            _ => owned(&["yamllint", "--strict", "."]),
        };
        if matches!(*tool, "shellcheck" | "shfmt") {
            for files in scripts.chunks(chunk) {
                let mut argv = words.clone();
                argv.extend(files.iter().cloned());
                jobs.push((tool, argv));
            }
        } else {
            jobs.push((tool, words));
        }
    }
    let ran = parallel(root, jobs.iter().map(|(_, argv)| argv.clone()).collect())?;
    let mut failed: Vec<&str> = Vec::new();
    let mut said = std::collections::BTreeSet::new();
    for ((tool, _), (ok, out)) in jobs.iter().zip(&ran) {
        if said.insert(*tool) {
            println!("== {tool}");
        }
        print!("{out}");
        if !ok && !failed.contains(tool) {
            failed.push(tool);
        }
    }
    for tool in &tools {
        if matches!(*tool, "shellcheck" | "shfmt") && scripts.is_empty() {
            println!("== {tool}\nno shell scripts");
        }
    }
    if failed.is_empty() {
        Ok(0)
    } else {
        println!("failed: {}", failed.join(", "));
        Ok(1)
    }
}

/// actionlint over the workflow files by name, with the repository's config when it has one: given no files,
/// actionlint looks for the project through `.git`, which a source unpacked from a tarball doesn't have.
fn actionlint_argv(root: &Path) -> anyhow::Result<Vec<String>> {
    let mut argv = vec!["actionlint".to_owned()];
    if let Some(config) = [".github/actionlint.yaml", ".github/actionlint.yml"].into_iter().find(|c| root.join(c).is_file()) {
        argv.extend(["-config-file".to_owned(), config.to_owned()]);
    }
    let mut files: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(root.join(".github/workflows")).context("reading .github/workflows")? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if Path::new(&name).extension().is_some_and(|e| e == "yml" || e == "yaml") {
            files.push(format!(".github/workflows/{name}"));
        }
    }
    files.sort();
    argv.extend(files);
    Ok(argv)
}

fn text_lint(root: &Path, named: &[String]) -> anyhow::Result<i32> {
    if let Some(unknown) = named.iter().find(|t| !TEXT_TOOLS.contains(&t.as_str())) {
        bail!("mek tool text-lint: no tool {unknown}");
    }
    let tools: Vec<&str> = if named.is_empty() { TEXT_TOOLS.to_vec() } else { named.iter().map(String::as_str).collect() };
    let mut failed = Vec::new();
    let mut jobs: Vec<(&str, Vec<String>)> = Vec::new();
    for tool in tools {
        match text_argv(root, tool) {
            Ok(argv) => jobs.push((tool, argv)),
            Err(e) => {
                println!("== {tool}\n{e:#}");
                failed.push(tool);
            }
        }
    }
    let ran = parallel(root, jobs.iter().map(|(_, argv)| argv.clone()).collect())?;
    for ((tool, _), (ok, out)) in jobs.iter().zip(&ran) {
        println!("== {tool}");
        print!("{out}");
        if !ok {
            failed.push(*tool);
        }
    }
    if failed.is_empty() {
        Ok(0)
    } else {
        println!("failed: {}", failed.join(", "));
        Ok(1)
    }
}

/// What a `lychee.toml` may set: every key of lychee 0.24.2 but those that run a program (`preprocess`), write a file
/// (`output`, `cookie_jar`), take the files from a list (`files_from`) or check nothing (`dump`, `dump_inputs`,
/// `generate`). A text lint only reads the repository, and a later run may reuse its answer (docs/machines.md), so a key
/// that a later lychee adds is refused until it is looked at and named here.
const LYCHEE_KEYS: &[&str] = &[
    "accept",
    "accept_timeouts",
    "archive",
    "base",
    "base_url",
    "basic_auth",
    "cache",
    "cache_exclude_status",
    "default_extension",
    "exclude",
    "exclude_all_private",
    "exclude_file",
    "exclude_link_local",
    "exclude_loopback",
    "exclude_path",
    "exclude_private",
    "extensions",
    "fallback_extensions",
    "format",
    "github_token",
    "glob_ignore_case",
    "header",
    "hidden",
    "host_concurrency",
    "host_request_interval",
    "host_stats",
    "hosts",
    "include",
    "include_fragments",
    "include_mail",
    "include_verbatim",
    "include_wikilinks",
    "index_files",
    "insecure",
    "max_cache_age",
    "max_concurrency",
    "max_redirects",
    "max_retries",
    "method",
    "min_tls",
    "mode",
    "no_ignore",
    "no_progress",
    "offline",
    "remap",
    "require_https",
    "retry_wait_time",
    "root_dir",
    "scheme",
    "skip_missing",
    "suggest",
    "threads",
    "timeout",
    "user_agent",
    "verbose",
];

/// One text tool's command. lychee runs offline (the job has no network), so only links within the repository
/// are checked; the rest of `lychee.toml` applies, and without one it reads the Markdown files. It is always told its
/// config: on its own it also takes one from `Cargo.toml`, `pyproject.toml` or `package.json`. And never to keep a cache,
/// whatever the config says: `.lycheecache` may be a link to another file, which the cache would overwrite.
fn text_argv(root: &Path, tool: &str) -> anyhow::Result<Vec<String>> {
    let argv: &[&str] = match tool {
        "typos" => &["typos"],
        _ => match std::fs::read_to_string(root.join("lychee.toml")) {
            Ok(text) => {
                let config: toml::Table = toml::from_str(&text).context("reading lychee.toml")?;
                if let Some(key) = config.keys().find(|key| !LYCHEE_KEYS.contains(&key.as_str())) {
                    bail!("lychee.toml sets `{key}`, which mek's text lint doesn't take: it only reads, and checks every link");
                }
                &["lychee", "--offline", "--no-progress", "--cache=false", "--config", "lychee.toml", "."]
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                &["lychee", "--offline", "--no-progress", "--cache=false", "--config", "/dev/null", "--extensions", "md", "."]
            }
            Err(e) => return Err(e).context("reading lychee.toml"),
        },
    };
    Ok(argv.iter().map(|arg| (*arg).to_owned()).collect())
}

/// One command's end: whether it passed, and what it printed.
type Ran = anyhow::Result<(bool, String)>;

/// How many commands run at once: the machine's processors.
fn parallelism() -> usize {
    std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get)
}

/// Runs each command in `root`, [`parallelism`] at a time, each one's stdout and stderr kept apart from the
/// others' so the log reads in order: whether it passed, and what it printed.
fn parallel(root: &Path, commands: Vec<Vec<String>>) -> anyhow::Result<Vec<(bool, String)>> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<Ran>>> = commands.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..parallelism().min(commands.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(argv) = commands.get(i) else { break };
                    let ran = (|| {
                        let (program, args) = argv.split_first().context("an empty command")?;
                        let out = process(program)
                            .args(args)
                            .current_dir(root)
                            .stdin(Stdio::null())
                            .output()
                            .with_context(|| format!("running {program}"))?;
                        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                        text.push_str(&String::from_utf8_lossy(&out.stderr));
                        Ok((out.status.success(), text))
                    })();
                    if let Some(slot) = results.get(i) {
                        *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ran);
                    }
                }
            });
        }
    });
    results
        .into_iter()
        .map(|slot| slot.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner).context("a command never ran")?)
        .collect()
}

/// [`Command::Fmt`]: every package's `rustfmt --check` at once, each one's diff printed in the packages' order.
fn fmt(root: &Path) -> anyhow::Result<i32> {
    let out = process("cargo")
        .args(["metadata", "--no-deps", "--offline", "--format-version", "1"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("running cargo metadata")?;
    if !out.status.success() {
        println!("cargo metadata failed: {}", out.status);
        return Ok(1);
    }
    let metadata: serde_json::Value = serde_json::from_slice(&out.stdout).context("cargo metadata's output")?;
    let jobs = fmt_jobs(&metadata, source_bytes)?;
    let ran = parallel(root, jobs.iter().map(|(_, argv)| argv.clone()).collect())?;
    let mut failed = Vec::new();
    for ((name, _), (ok, out)) in jobs.iter().zip(&ran) {
        print!("{out}");
        if !ok {
            failed.push(name.as_str());
        }
    }
    if failed.is_empty() {
        Ok(0)
    } else {
        failed.sort_unstable();
        println!("not formatted: {}", failed.join(", "));
        Ok(1)
    }
}

/// One `rustfmt --check --edition <its edition>` over each package's targets, as cargo fmt runs it, the package
/// with the most source first so the longest one doesn't start last. `weight` says how much source is under a
/// package's directory.
fn fmt_jobs(metadata: &serde_json::Value, weight: impl Fn(&Path) -> u64) -> anyhow::Result<Vec<(String, Vec<String>)>> {
    let packages = metadata.get("packages").and_then(serde_json::Value::as_array).context("cargo metadata has `packages`")?;
    let mut jobs = Vec::new();
    for package in packages {
        let field = |key: &str| package.get(key).and_then(serde_json::Value::as_str).with_context(|| format!("a package has `{key}`"));
        let (name, edition, manifest) = (field("name")?, field("edition")?, field("manifest_path")?);
        let targets = package.get("targets").and_then(serde_json::Value::as_array).context("a package has `targets`")?;
        let mut argv: Vec<String> =
            ["rustfmt", "--check", "--color", "never", "--edition", edition].iter().map(|s| (*s).to_owned()).collect();
        for target in targets {
            let src = target.get("src_path").and_then(serde_json::Value::as_str).context("a target has `src_path`")?;
            if !argv.iter().any(|a| a == src) {
                argv.push(src.to_owned());
            }
        }
        let size = Path::new(manifest).parent().map_or(0, &weight);
        jobs.push((size, name.to_owned(), argv));
    }
    jobs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(jobs.into_iter().map(|(_, name, argv)| (name, argv)).collect())
}

/// The bytes of Rust under `dir`, not counting `target` or hidden directories: a package's size, to order the
/// work. A file that can't be read counts nothing.
fn source_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(kind) = entry.file_type() else { continue };
        let bytes = if kind.is_dir() {
            if name == "target" || name.to_string_lossy().starts_with('.') { 0 } else { source_bytes(&entry.path()) }
        } else if Path::new(&name).extension().is_some_and(|e| e == "rs") {
            entry.metadata().map_or(0, |m| m.len())
        } else {
            0
        };
        total = total.saturating_add(bytes);
    }
    total
}

/// The shell scripts as shfmt finds them (by extension and shebang), less what `.editorconfig` ignores.
fn shell_files(root: &Path) -> anyhow::Result<Vec<String>> {
    let out = process("shfmt")
        .args(["--apply-ignore", "-f", "."])
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()
        .context("running shfmt -f")?;
    if !out.status.success() {
        bail!("shfmt -f failed: {}", out.status);
    }
    Ok(script_names(&String::from_utf8_lossy(&out.stdout)))
}

/// The files `shfmt -f` listed, each from `./`: a script may be named `-w` or `--version`, which the tools would take
/// as an option.
fn script_names(listed: &str) -> Vec<String> {
    let mut files: Vec<String> = listed.lines().filter(|l| !l.is_empty()).map(|l| format!("./{l}")).collect();
    files.sort();
    files
}

fn status(root: &Path, argv: &[&str]) -> anyhow::Result<bool> {
    let (program, args) = argv.split_first().context("an empty command")?;
    let status = process(program).args(args).current_dir(root).status().with_context(|| format!("running {program}"))?;
    Ok(status.success())
}

/// Directories no test lives in, and that can be large.
const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target"];

fn shell_test(root: &Path, patterns: &[String], exclude: &[String]) -> anyhow::Result<i32> {
    let default = ["scripts/*.test.sh".to_owned()];
    let patterns = if patterns.is_empty() { &default[..] } else { patterns };
    let mut files = Vec::new();
    walk(root, root, &mut |path| {
        if patterns.iter().any(|p| glob(p, path)) && !exclude.iter().any(|p| glob(p, path)) {
            files.push(path.to_owned());
        }
    })?;
    files.sort();
    if files.is_empty() {
        println!("mek tool shell-test: no file matches {}", patterns.join(" "));
        return Ok(2);
    }
    // Several at once, as a repository's own runner does: each test makes its own scratch.
    let ran = parallel(root, files.iter().map(|f| vec!["bash".to_owned(), f.clone()]).collect())?;
    let mut failed = Vec::new();
    for (file, (ok, out)) in files.iter().zip(&ran) {
        println!("== {file}");
        print!("{out}");
        if !ok {
            failed.push(file.as_str());
        }
    }
    println!("{} of {} passed", files.len().saturating_sub(failed.len()), files.len());
    if failed.is_empty() {
        Ok(0)
    } else {
        println!("failed: {}", failed.join(", "));
        Ok(1)
    }
}

/// Every file below `dir`, by its path relative to `root` with `/`.
fn walk(root: &Path, dir: &Path, found: &mut dyn FnMut(&str)) -> anyhow::Result<()> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    entries.sort();
    for path in entries {
        let kind = std::fs::symlink_metadata(&path)?.file_type();
        if kind.is_dir() {
            if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| SKIP_DIRS.contains(&n)) {
                continue;
            }
            walk(root, &path, found)?;
        } else if kind.is_file()
            && let Some(rel) = path.strip_prefix(root).ok().and_then(Path::to_str)
        {
            found(&rel.replace('\\', "/"));
        }
    }
    Ok(())
}

/// Whether `path` matches `pattern`: `*` and `?` within one part, `**` any number of parts.
fn glob(pattern: &str, path: &str) -> bool {
    fn parts(p: &[&str], s: &[&str]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some((&"**", rest)) => (0..=s.len()).any(|i| parts(rest, &s[i..])),
            Some((first, rest)) => s.split_first().is_some_and(|(head, tail)| part(first.as_bytes(), head.as_bytes()) && parts(rest, tail)),
        }
    }
    fn part(p: &[u8], s: &[u8]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some((b'*', rest)) => (0..=s.len()).any(|i| part(rest, &s[i..])),
            Some((b'?', rest)) => !s.is_empty() && part(rest, &s[1..]),
            Some((c, rest)) => s.first() == Some(c) && part(rest, &s[1..]),
        }
    }
    let p: Vec<&str> = pattern.split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    parts(&p, &s)
}

fn python_test(dirs: &[String]) -> anyhow::Result<i32> {
    let commands =
        dirs.iter().map(|d| ["python3", "-I", "-m", "unittest", "discover", "-s", d].iter().map(|w| (*w).to_owned()).collect()).collect();
    let ran = parallel(Path::new("."), commands)?;
    let mut failed = Vec::new();
    for (dir, (ok, out)) in dirs.iter().zip(&ran) {
        println!("== {dir}");
        print!("{out}");
        if !ok {
            failed.push(dir.as_str());
        }
    }
    if failed.is_empty() {
        Ok(0)
    } else {
        println!("failed: {}", failed.join(", "));
        Ok(1)
    }
}

fn coverage(floor: u8, runs: &[String]) -> anyhow::Result<i32> {
    if floor > 100 {
        bail!("--floor is a percentage");
    }
    for run in runs {
        let args: Vec<String> = serde_json::from_str(run).with_context(|| format!("--run {run:.200} is not a JSON list of strings"))?;
        let mut argv =
            vec!["cargo", "llvm-cov", "nextest", "--locked", "--offline", "--no-report", "--hide-progress-bar", "--no-fail-fast"];
        argv.extend(args.iter().map(String::as_str));
        println!("== {}", argv.join(" "));
        if !status(Path::new("."), &argv)? {
            return Ok(1);
        }
    }
    let floor = floor.to_string();
    let argv = ["cargo", "llvm-cov", "report", "--summary-only", "--fail-under-lines", floor.as_str()];
    println!("== {}", argv.join(" "));
    Ok(i32::from(!status(Path::new("."), &argv)?))
}

/// For each dependency unit not in the workspace, by package and target kind: the feature sets it is built with.
type FeatureSets = std::collections::BTreeMap<(String, String), std::collections::BTreeSet<Vec<String>>>;

fn feature_sets(graph: &serde_json::Value) -> anyhow::Result<FeatureSets> {
    let units = graph.get("units").and_then(serde_json::Value::as_array).context("a unit graph has `units`")?;
    let mut sets = FeatureSets::new();
    for unit in units {
        let pkg = unit.get("pkg_id").and_then(serde_json::Value::as_str).context("a unit has `pkg_id`")?;
        if pkg.starts_with("path+file") {
            continue;
        }
        let name = pkg.rsplit_once('#').map_or(pkg, |(_, name)| name).to_owned();
        let kind = unit.pointer("/target/kind/0").and_then(serde_json::Value::as_str).unwrap_or("lib").to_owned();
        let mut features: Vec<String> = unit
            .get("features")
            .and_then(serde_json::Value::as_array)
            .map_or_else(Vec::new, |f| f.iter().filter_map(|f| f.as_str().map(str::to_owned)).collect());
        features.sort();
        sets.entry((name, kind)).or_default().insert(features);
    }
    Ok(sets)
}

/// One line per unit both build with other features.
fn feature_differences(base: &FeatureSets, other: &FeatureSets) -> Vec<String> {
    let flat =
        |sets: &std::collections::BTreeSet<Vec<String>>| sets.iter().flatten().cloned().collect::<std::collections::BTreeSet<String>>();
    base.iter()
        .filter_map(|(key, a)| {
            let b = other.get(key)?;
            if a == b {
                return None;
            }
            let (a, b) = (flat(a), flat(b));
            let only = |x: &std::collections::BTreeSet<String>, y: &std::collections::BTreeSet<String>| {
                x.difference(y).cloned().collect::<Vec<_>>().join(", ")
            };
            Some(format!("  {} ({}): the first has [{}], this one [{}]", key.0, key.1, only(&a, &b), only(&b, &a)))
        })
        .collect()
}

fn features(runs: &[String]) -> anyhow::Result<i32> {
    if runs.len() < 2 {
        bail!("features compares two or more runs");
    }
    let runs: Vec<Vec<String>> = runs
        .iter()
        .map(|run| serde_json::from_str(run).with_context(|| format!("--run {run:.200} is not a JSON list of strings")))
        .collect::<anyhow::Result<_>>()?;
    // Every unit graph at once: cargo resolves each without building, and the runs share nothing but the read-only
    // registry. `--unit-graph` is unstable; RUSTC_BOOTSTRAP lets the pinned stable toolchain take it.
    let graphs = std::thread::scope(|scope| {
        let running: Vec<_> = runs
            .iter()
            .map(|args| {
                scope.spawn(move || {
                    process("cargo")
                        .args(args)
                        .args(["--locked", "--offline", "-Zunstable-options", "--unit-graph"])
                        .env("RUSTC_BOOTSTRAP", "1")
                        .stdin(Stdio::null())
                        .output()
                })
            })
            .collect();
        running.into_iter().map(|t| t.join().unwrap_or_else(|_| Err(std::io::Error::other("a cargo thread panicked")))).collect::<Vec<_>>()
    });
    let mut sets = Vec::new();
    for (args, out) in runs.iter().zip(graphs) {
        let out = out.context("running cargo")?;
        if !out.status.success() {
            println!("cargo {} couldn't say what it builds: {}\n{}", args.join(" "), out.status, String::from_utf8_lossy(&out.stderr));
            return Ok(2);
        }
        let graph: serde_json::Value = serde_json::from_slice(&out.stdout).context("cargo's unit graph")?;
        sets.push((args.join(" "), feature_sets(&graph)?));
    }
    let (first, base) = &sets[0];
    let mut bad = 0usize;
    for (name, other) in &sets[1..] {
        let lines = feature_differences(base, other);
        if !lines.is_empty() {
            bad = bad.saturating_add(lines.len());
            println!("`cargo {first}` and `cargo {name}`: {} dependency units built with other features:", lines.len());
            println!("{}", lines.join("\n"));
        }
    }
    if bad == 0 {
        println!("features: {} commands agree on every dependency's features", sets.len());
        return Ok(0);
    }
    println!("\nA command that follows another on one target directory rebuilds these units and every crate above them.");
    println!("Enable the feature on a normal dependency of a workspace crate, so every command agrees.");
    Ok(1)
}

/// The stamp of `argv` with `keys` (files below `root`) as they are: SHA-256 over the command and each file's
/// name and bytes, a missing file as missing.
fn once_stamp(root: &Path, keys: &[String], argv: &[String]) -> anyhow::Result<String> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for a in argv {
        ctx.update(a.as_bytes());
        ctx.update(b"\0");
    }
    for k in keys {
        ctx.update(k.as_bytes());
        match std::fs::read(root.join(k)) {
            Ok(bytes) => {
                ctx.update(b"\x01");
                ctx.update(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
                ctx.update(&bytes);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ctx.update(b"\x02"),
            Err(e) => return Err(anyhow::Error::new(e).context(format!("reading {k}"))),
        }
    }
    Ok(ctx.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// [`Command::Once`]: runs `argv` in `root` unless its stamp is in `dir`, and writes the stamp once it passes.
fn once(root: &Path, dir: Option<&Path>, keys: &[String], argv: &[String]) -> anyhow::Result<i32> {
    let stamp = match dir {
        Some(dir) => Some(dir.join(once_stamp(root, keys, argv)?)),
        None => None,
    };
    if let Some(stamp) = &stamp
        && stamp.is_file()
    {
        println!("mek tool once: `{}` already passed with these {}", argv.join(" "), keys.join(", "));
        return Ok(0);
    }
    let (program, args) = argv.split_first().context("an empty command")?;
    let code = exit_of(process(program).args(args).current_dir(root).status().with_context(|| format!("running {program}"))?);
    if code == 0
        && let Some(stamp) = &stamp
    {
        // Best effort: a stamp that can't be written only means the command runs again next time.
        if let Some(dir) = stamp.parent() {
            let _ = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(stamp, b""));
        }
    }
    Ok(code)
}

fn keep_lock(lock: &Path, argv: &[String]) -> anyhow::Result<i32> {
    let kept = match std::fs::read(lock) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow::Error::new(e).context(format!("reading {}", lock.display()))),
    };
    let (program, args) = argv.split_first().context("keep-lock needs a command")?;
    let status = process(program).args(args).status().with_context(|| format!("running {program}"))?;
    match kept {
        Some(bytes) => std::fs::write(lock, bytes).with_context(|| format!("putting {} back", lock.display()))?,
        None => match std::fs::remove_file(lock) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(anyhow::Error::new(e).context("removing the lockfile the command made"));
            }
            _ => {}
        },
    }
    Ok(exit_of(status))
}

/// How often [`bridge`] looks whether its socket is still there.
const BRIDGE_LOOK: std::time::Duration = std::time::Duration::from_millis(500);

/// [`Command::Bridge`]: relays `127.0.0.1:port` to the unix socket at `socket` until the socket is gone, one thread
/// a direction a connection. The command it serves can't reach anything else: it has only loopback.
#[cfg(unix)]
#[expect(clippy::disallowed_methods, reason = "a background process with no event to wait on: it looks for its socket")]
fn bridge(socket: &Path, port: u16, ready: &Path) -> anyhow::Result<i32> {
    use std::net::{Shutdown, TcpListener};
    use std::os::unix::net::UnixStream;

    let listener = TcpListener::bind(("127.0.0.1", port)).with_context(|| format!("listening on 127.0.0.1:{port}"))?;
    std::fs::write(ready, b"").with_context(|| format!("writing {}", ready.display()))?;
    let watched = socket.to_owned();
    std::thread::spawn(move || {
        while watched.exists() {
            std::thread::sleep(BRIDGE_LOOK);
        }
        std::process::exit(0);
    });
    for tcp in listener.incoming() {
        let Ok(tcp) = tcp else { continue };
        let Ok(unix) = UnixStream::connect(socket) else {
            let _ = tcp.shutdown(Shutdown::Both);
            continue;
        };
        let (Ok(mut tcp_read), Ok(mut unix_write)) = (tcp.try_clone(), unix.try_clone()) else { continue };
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut tcp_read, &mut unix_write);
            let _ = unix_write.shutdown(Shutdown::Write);
        });
        let (mut unix_read, mut tcp_write) = (unix, tcp);
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut unix_read, &mut tcp_write);
            let _ = tcp_write.shutdown(Shutdown::Write);
        });
    }
    Ok(0)
}

#[cfg(not(unix))]
fn bridge(_socket: &Path, _port: u16, _ready: &Path) -> anyhow::Result<i32> {
    bail!("the bridge needs unix sockets")
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match_within_a_part_and_across_parts() {
        assert!(glob("scripts/*.test.sh", "scripts/a.test.sh"));
        assert!(!glob("scripts/*.test.sh", "scripts/ci/a.test.sh"));
        assert!(glob("scripts/**/test-*.sh", "scripts/test-a.sh"));
        assert!(glob("scripts/**/test-*.sh", "scripts/ci/deep/test-b.sh"));
        assert!(!glob("scripts/**/test-*.sh", "scripts/ci/a-test.sh"));
        assert!(glob("a/?.sh", "a/x.sh"));
        assert!(!glob("a/?.sh", "a/xy.sh"));
        assert!(glob("**", "any/thing"));
    }

    #[test]
    fn a_scripts_name_is_never_an_option() {
        assert_eq!(script_names("b.sh\n--version\n\na/-w\n"), ["./--version", "./a/-w", "./b.sh"]);
    }

    #[test]
    fn text_lint_runs_lychee_offline_on_the_markdown_without_a_config() {
        let scratch = mek_testkit::Scratch::new("tool-text-lint");
        let root = scratch.path();
        let argv = |tool| text_argv(root, tool).expect("a command");
        assert_eq!(argv("typos"), ["typos"]);
        let none = ["lychee", "--offline", "--no-progress", "--cache=false", "--config", "/dev/null", "--extensions", "md", "."];
        assert_eq!(argv("lychee"), none, "not what Cargo.toml or package.json may say");
        std::fs::write(root.join("lychee.toml"), "offline = true\ncache = true\n").expect("write");
        assert_eq!(argv("lychee"), ["lychee", "--offline", "--no-progress", "--cache=false", "--config", "lychee.toml", "."]);
        for refused in [
            "preprocess = { command = \"./p.sh\" }",
            "\"preprocess\".command = \"./p.sh\"",
            "output = \"x\"",
            "cookie_jar = \"x\"",
            "= broken",
        ] {
            std::fs::write(root.join("lychee.toml"), refused).expect("write");
            assert!(text_argv(root, "lychee").is_err(), "{refused}");
            assert_eq!(text_lint(root, &["lychee".to_owned()]).expect("it says so"), 1, "{refused}");
        }
        assert!(text_lint(root, &["spell".to_owned()]).is_err());
    }

    #[test]
    fn actionlint_names_the_workflows_and_the_config_without_git() {
        let scratch = mek_testkit::Scratch::new("tool-actionlint");
        let root = scratch.path();
        std::fs::create_dir_all(root.join(".github/workflows")).expect("dirs");
        std::fs::write(root.join(".github/workflows/ci.yml"), "on: push\n").expect("write");
        std::fs::write(root.join(".github/workflows/a.yaml"), "on: push\n").expect("write");
        std::fs::write(root.join(".github/workflows/README.md"), "").expect("write");
        assert_eq!(actionlint_argv(root).expect("argv"), ["actionlint", ".github/workflows/a.yaml", ".github/workflows/ci.yml"]);
        std::fs::write(root.join(".github/actionlint.yaml"), "").expect("write");
        assert_eq!(actionlint_argv(root).expect("argv")[1..3], ["-config-file", ".github/actionlint.yaml"]);
    }

    #[test]
    fn shell_test_runs_each_match_and_says_when_one_fails() {
        let scratch = mek_testkit::Scratch::new("tool-shell-test");
        let root = scratch.path();
        std::fs::create_dir_all(root.join("scripts/ci")).expect("dirs");
        std::fs::create_dir_all(root.join("target/scripts")).expect("dirs");
        std::fs::write(root.join("scripts/ci/test-ok.sh"), "exit 0\n").expect("write");
        std::fs::write(root.join("target/scripts/test-skipped.sh"), "exit 1\n").expect("write");
        let all = ["scripts/**/test-*.sh".to_owned()];
        assert_eq!(shell_test(root, &all, &[]).expect("ran"), 0);
        std::fs::write(root.join("scripts/test-bad.sh"), "exit 3\n").expect("write");
        assert_eq!(shell_test(root, &all, &[]).expect("ran"), 1);
        assert_eq!(shell_test(root, &all, &["scripts/test-bad.sh".to_owned()]).expect("ran"), 0);
        assert_eq!(shell_test(root, &["nothing/*.sh".to_owned()], &[]).expect("ran"), 2);
    }

    #[test]
    fn once_runs_again_only_when_a_key_changes_or_the_command_failed() {
        let scratch = mek_testkit::Scratch::new("tool-once");
        let root = scratch.path().to_path_buf();
        let stamps = root.join("stamps");
        let count = root.join("count");
        let argv: Vec<String> =
            ["sh", "-c", &format!("echo x >> {}; exit ${{FAIL:-0}}", count.display())].iter().map(|s| (*s).to_owned()).collect();
        let runs = || std::fs::read_to_string(&count).map_or(0, |s| s.lines().count());
        std::fs::write(root.join("Cargo.lock"), "one").expect("write");
        let keys = ["Cargo.lock".to_owned()];
        assert_eq!(once(&root, Some(&stamps), &keys, &argv).expect("once"), 0);
        assert_eq!(once(&root, Some(&stamps), &keys, &argv).expect("once"), 0);
        assert_eq!(runs(), 1, "the same lockfile: run once");
        std::fs::write(root.join("Cargo.lock"), "two").expect("write");
        assert_eq!(once(&root, Some(&stamps), &keys, &argv).expect("once"), 0);
        assert_eq!(runs(), 2, "a new lockfile: run again");
        assert_eq!(once(&root, None, &keys, &argv).expect("once"), 0);
        assert_eq!(runs(), 3, "no stamp directory: always run");
        let failing: Vec<String> = ["sh", "-c", "exit 3"].iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(once(&root, Some(&stamps), &keys, &failing).expect("once"), 3);
        assert_eq!(once(&root, Some(&stamps), &keys, &failing).expect("once"), 3, "a failure leaves no stamp");
    }

    #[test]
    fn keep_lock_puts_the_lockfile_back_and_passes_the_exit_on() {
        let scratch = mek_testkit::Scratch::new("tool-keep-lock");
        let lock = scratch.path().join("Cargo.lock");
        std::fs::write(&lock, "committed").expect("write");
        let script = format!("echo rewritten > {}; exit 4", lock.display());
        let code = keep_lock(&lock, &["sh".to_owned(), "-c".to_owned(), script]).expect("ran");
        assert_eq!(code, 4);
        assert_eq!(std::fs::read_to_string(&lock).expect("read"), "committed");
        std::fs::remove_file(&lock).expect("rm");
        let script = format!("echo made > {}", lock.display());
        assert_eq!(keep_lock(&lock, &["sh".to_owned(), "-c".to_owned(), script]).expect("ran"), 0);
        assert!(!lock.exists());
    }

    #[test]
    fn features_name_the_units_built_two_ways() {
        let graph = |features: &[&str]| {
            serde_json::json!({"units": [
                {"pkg_id": "registry+https://github.com/rust-lang/crates.io-index#num-traits@0.2.19", "target": {"kind": ["lib"]}, "features": features},
                {"pkg_id": "path+file:///work/src/crates/a#0.1.0", "target": {"kind": ["lib"]}, "features": ["x"]},
                {"pkg_id": "registry+https://github.com/rust-lang/crates.io-index#libc@0.2.1", "target": {"kind": ["lib"]}, "features": ["std"]}
            ]})
        };
        let a = feature_sets(&graph(&["std"])).expect("sets");
        assert_eq!(a.len(), 2, "the workspace's own units aren't compared");
        assert_eq!(feature_differences(&a, &feature_sets(&graph(&["std"])).expect("sets")), Vec::<String>::new());
        let b = feature_sets(&graph(&["i128", "std"])).expect("sets");
        assert_eq!(feature_differences(&a, &b), vec!["  num-traits@0.2.19 (lib): the first has [], this one [i128]".to_owned()]);
        assert!(feature_sets(&serde_json::json!({})).is_err());
    }

    #[test]
    fn fmt_runs_one_rustfmt_per_package_the_largest_first() {
        let metadata = serde_json::json!({"packages": [
            {"name": "small", "edition": "2021", "manifest_path": "/w/small/Cargo.toml",
             "targets": [{"src_path": "/w/small/src/lib.rs"}]},
            {"name": "big", "edition": "2024", "manifest_path": "/w/big/Cargo.toml",
             "targets": [{"src_path": "/w/big/src/lib.rs"}, {"src_path": "/w/big/src/main.rs"}, {"src_path": "/w/big/src/lib.rs"}]}
        ]});
        let jobs = fmt_jobs(&metadata, |dir| if dir == Path::new("/w/big") { 10 } else { 1 }).expect("jobs");
        let lines: Vec<String> = jobs.iter().map(|(name, argv)| format!("{name}: {}", argv.join(" "))).collect();
        assert_eq!(
            lines,
            [
                "big: rustfmt --check --color never --edition 2024 /w/big/src/lib.rs /w/big/src/main.rs",
                "small: rustfmt --check --color never --edition 2021 /w/small/src/lib.rs",
            ]
        );
        assert!(fmt_jobs(&serde_json::json!({}), |_| 0).is_err());
    }

    #[test]
    fn source_bytes_counts_rust_outside_target_and_hidden_directories() {
        let scratch = mek_testkit::Scratch::new("tool-fmt");
        let root = scratch.path();
        for (path, text) in
            [("src/lib.rs", "abc"), ("src/a/b.rs", "de"), ("target/x.rs", "zzzz"), (".git/y.rs", "zz"), ("README.md", "zzz")]
        {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
            std::fs::write(file, text).expect("write");
        }
        assert_eq!(source_bytes(root), 5);
        assert_eq!(source_bytes(&root.join("missing")), 0);
    }

    #[test]
    fn shell_lint_refuses_a_tool_it_doesnt_have() {
        assert!(shell_lint(Path::new("."), &["bash".to_owned()]).is_err());
    }
}
