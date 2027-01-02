//! What a machine function runs: a call's options, checked, turned into the [`Command`] a machine's
//! [`Spec`](mek_machines::job::Spec) carries (docs/design.md, "What a pipeline can call").
//!
//! A pipeline is data a stranger wrote, so every option is refused unless it is one of the shapes below: no
//! option is a command, a URL or a version, a name has no spaces, quotes or `=`, and a path has no `..`. Each
//! command is one argv with no shell. Where a function runs several tools or needs more than one command, the
//! argv is `mek tool …`, mek's own code in the machine's image (`apps/mek/src/cmd/tool.rs`), never a script of
//! the repository's.

use mek_machines::slots::MOUNT;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The functions that need a machine, and the options each takes besides `when` and `on`.
pub(crate) const MACHINE: &[(&str, &[&str])] = &[
    ("bazel", &["command", "configs", "sdk", "targets", "workspace"]),
    (
        "check",
        &["cfg", "env", "features", "incremental", "locked", "noDefaultFeatures", "packages", "profile", "target", "workspace", "xwin"],
    ),
    ("clippy", &["packages", "sets"]),
    (
        "coverage",
        &[
            "env",
            "features",
            "filter",
            "floor",
            "ignored",
            "incremental",
            "noDefaultFeatures",
            "packages",
            "profile",
            "runs",
            "threads",
            "workspace",
        ],
    ),
    ("docs", &["cfg", "env", "features", "incremental", "noDefaultFeatures", "packages", "profile", "target", "workspace", "xwin"]),
    ("features", &["incremental", "runs", "workspace"]),
    ("format", &["files", "workspace"]),
    ("goFormat", &["workspace"]),
    ("goTest", &["workspace"]),
    ("lint", &["cfg", "env", "features", "incremental", "noDefaultFeatures", "packages", "profile", "target", "workspace", "xwin"]),
    ("pgmigLint", &["dir"]),
    ("pythonLint", &["tools", "workspace"]),
    ("pythonTest", &["paths"]),
    ("releaseCheck", &["checks", "env", "features", "noDefaultFeatures", "package", "profile", "workspace"]),
    ("rustdoc", &["cfg", "env", "features", "noDefaultFeatures", "packages", "profile", "runs", "target", "workspace"]),
    ("shellLint", &["tools"]),
    ("shellTest", &["exclude", "excludeFile", "firstFile", "paths"]),
    (
        "test",
        &[
            "archive",
            "env",
            "features",
            "filter",
            "ignored",
            "incremental",
            "noDefaultFeatures",
            "packages",
            "partition",
            "profile",
            "threads",
            "workspace",
        ],
    ),
    ("textLint", &["tools"]),
    ("verify", &["check"]),
];

/// The options one entry of `coverage({ runs })` takes: a nextest run's own.
const RUN_OPTIONS: &[&str] = &["features", "filter", "ignored", "noDefaultFeatures", "packages", "profile", "threads"];

/// The options one entry of `rustdoc({ runs })` takes: what differs between a host's and a target's documentation.
const RUSTDOC_RUN_OPTIONS: &[&str] = &["cfg", "env", "features", "noDefaultFeatures", "packages", "profile", "target"];

/// The most runs `rustdoc` takes: each is a `cargo doc` on its own target.
const MAX_RUNS: usize = 8;

/// The functions `features({ runs })` compares, and the options each of its runs takes besides `function`.
const FEATURE_FUNCTIONS: &[&str] = &["check", "docs", "lint", "rustdoc", "test"];
const FEATURE_RUN_OPTIONS: &[&str] = &["features", "function", "noDefaultFeatures", "packages", "profile"];

/// The targets `lint`, `check` and `docs` take. A target other than the machine's is checked, never linked or
/// run. `aarch64-unknown-linux-gnu`'s C builds with the image's cross gcc; `x86_64-pc-windows-msvc` runs through
/// cargo-xwin ([`XWIN`]).
pub(crate) const TARGETS: &[&str] =
    &["aarch64-apple-darwin", "aarch64-unknown-linux-gnu", "wasm32-unknown-unknown", "x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"];

/// The target cargo-xwin builds for: its cargo commands are `cargo xwin <command>`, and `prepare` downloads the
/// MSVC CRT and Windows SDK it links against (`cargo xwin cache xwin`, into `~/.cache/cargo-xwin`, which a warm
/// slot keeps) with the network. Choosing the target accepts Microsoft's license for them, as a repository's own
/// CI does with `XWIN_ACCEPT_LICENSE`. `xwin: false` is plain cargo with none of it, for a workspace whose build for
/// this target compiles no C ([`Options::xwin`]).
const XWIN: &str = "x86_64-pc-windows-msvc";

/// What cargo-xwin downloads the libraries for: [`XWIN`]'s processor alone. Its default is ARM64's too, which no target here
/// builds for. A cache that holds both still serves: cargo-xwin downloads only when one it is asked for is missing.
const XWIN_ARCH: &str = "x86_64";

/// What cargo-xwin keeps of the MSVC CRT and Windows SDK, relative to the job's home: `cargo xwin cache xwin` took
/// 1,064 s of a 20-minute Windows lint on a machine without it (simee, 2026-12-19), so it goes in the fetch phase's cache.
const XWIN_CACHE: &str = ".cache/cargo-xwin";

/// The fetch phase's cache a command's `prepare` gains from, beyond the crates: the directories it keeps, relative to
/// the job's home, and the commands that fill them, which make its key. `None` when only cargo's own downloads.
pub(crate) fn kept(prepare: &[Vec<String>]) -> Option<(Vec<&'static str>, Vec<Vec<String>>)> {
    let xwin = words(&["cargo", "xwin", "cache", "xwin"]);
    prepare.contains(&xwin).then(|| (vec![XWIN_CACHE], vec![xwin]))
}

/// Whether `prepare` downloads the crates of the job's own workspace.
pub(crate) fn fetches_crates(prepare: &[Vec<String>]) -> bool {
    prepare.contains(&fetch_locked())
}

/// Where a partitioned test's archive is in the job's home: the build writes it, each runner reads it
/// (`mek_machines::job::Handoff`).
pub(crate) const ARCHIVE: &str = "mek-tests.tar.zst";

/// The options that change what a partitioned test builds, so the shares of one `test()` that differ only in what
/// they run (`partition`'s m, `filter`, `threads`, `ignored`) take one build between them.
const ARCHIVE_OPTIONS: &[&str] = &["env", "features", "incremental", "noDefaultFeatures", "packages", "profile", "workspace"];

/// A partitioned `test()` as one build and its runners (#407): `cargo nextest archive` once, then each share runs from
/// the archive with no build.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Archived {
    /// Builds the archive, in [`ARCHIVE`].
    pub build: Command,
    /// Runs this call's share of the archived tests.
    pub run: Command,
    /// What the shares that may take one build have in common, as JSON: their build options and `n`.
    pub group: String,
    /// Lists the tests the build made, as JSON, and compiles nothing.
    pub list: Vec<String>,
    /// Which share this call is, and of how many.
    pub share: (u8, u8),
    /// Whether it runs its share of every test that runs by default, so that main's times tell how to split them: with a
    /// `filter` or `ignored`, nextest counts.
    pub whole: bool,
}

/// `test`'s call as a build and a run, when it names a `partition` and says `archive: true` (a repository opts in: its
/// tests must not depend on where the build ran); `None` for every other call, which runs as one command ([`command`]). The same refusals as [`command`].
pub(crate) fn archived(function: &str, options: Option<&Map<String, Value>>) -> Result<Option<Archived>, String> {
    let empty = Map::new();
    let fields = options.unwrap_or(&empty);
    let o = Options { function, fields };
    // Only for a repository that asks: its tests must not read the build machine's paths (see `ARCHIVE`).
    let asked = function == "test" && o.flag("archive")?;
    let Some((m, n)) = o.share()?.filter(|_| asked) else { return Ok(None) };
    let whole = command(function, options)?;
    let mut build_env = BTreeMap::from([("CARGO_TERM_COLOR".to_owned(), "never".to_owned())]);
    o.env(&mut build_env)?;
    o.incremental(&mut build_env)?;
    let home = format!("~/{ARCHIVE}");
    let mut argv = words(&["cargo", "nextest", "archive", "--locked", "--offline"]);
    let options = o.cargo_options(fields, "--cargo-profile")?;
    argv.extend(options.clone());
    argv.extend(["--archive-file".to_owned(), home.clone()]);
    let mut list = words(&["cargo", "nextest", "list", "--locked", "--offline"]);
    list.extend(options);
    list.extend(words(&["--message-format", "json"]));
    let build = Command { prepare: whole.prepare, argv, env: build_env, limit_secs: LIMIT_SECS };
    // The runners keep the call's environment but build nothing: nextest runs the archive's binaries, which
    // `--workspace-remap` points at the checkout for the files the tests read.
    let mut argv = words(&["cargo", "nextest", "run", "--no-fail-fast", "--archive-file"]);
    // The archive's `target/` goes back where the build had it, beside the source at the same path
    // (`mek_machines::job::Handoff::root`), so the paths compiled into the tests (`CARGO_MANIFEST_DIR`,
    // `CARGO_BIN_EXE_*`, `OUT_DIR`) lead to what they name.
    argv.extend([home, "--workspace-remap".to_owned(), ".".to_owned(), "--extract-to".to_owned(), MOUNT.to_owned()]);
    argv.push("--extract-overwrite".to_owned());
    argv.extend(o.selection(fields)?);
    // As a call with no archive is split: one share may run from the archive while another, which couldn't get it, builds
    // for itself, and two ways to split one list would lose tests. A split by recorded time takes the place of both
    // (`archive::Split`).
    argv.extend(o.partition()?);
    let run = Command { prepare: vec![rustup_show()], argv, env: whole.env, limit_secs: LIMIT_SECS };
    let shared: Map<String, Value> =
        fields.iter().filter(|(k, _)| ARCHIVE_OPTIONS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    let group = serde_json::json!({"build": shared, "n": n}).to_string();
    let whole = !fields.contains_key("filter") && !fields.contains_key("ignored");
    Ok(Some(Archived { build, run, group, list, share: (m, n), whole }))
}

/// The tools `shellLint` runs, in order; `tools` picks some of them.
pub(crate) const SHELL_TOOLS: &[&str] = &["shellcheck", "shfmt", "actionlint", "zizmor", "yamllint"];

/// The tools `pythonLint` runs, in order; `tools` picks some of them.
pub(crate) const PYTHON_TOOLS: &[&str] = &["ruff", "ruff-format", "mypy"];

/// The tools `textLint` runs, in order; `tools` picks some of them.
pub(crate) const TEXT_TOOLS: &[&str] = &["typos", "lychee"];

/// The longest most commands run.
const LIMIT_SECS: u64 = 30 * 60;

/// The longest `test({ filter })`: a filterset joined from `plan`'s `reach.platforms.macos.tests` for a few dozen crates
/// (simee's 31 macOS crates: 1,055 bytes on 2026-12-19) fits with room.
const MAX_FILTER: usize = 8 << 10;

/// Coverage builds everything instrumented and runs every test: longer.
const COVERAGE_LIMIT_SECS: u64 = 60 * 60;

/// How long `pgmigLint`'s pgmig may take, and the job around it: what `mek job` stops at its limit says nothing of what it
/// was doing.
const PGMIG_SECS: u64 = 10 * 60;
const PGMIG_LIMIT_SECS: u64 = 15 * 60;

/// Environment names a pipeline may not set: they would change the tools rather than the build.
const FORBIDDEN_ENV: &[&str] =
    &["HOME", "LD_LIBRARY_PATH", "LD_PRELOAD", "PATH", "RUSTDOC", "RUSTFLAGS", "RUSTDOCFLAGS", "RUSTUP_TOOLCHAIN", "SHELL"];

/// The most entries any list option takes.
const MAX_LIST: usize = 64;

/// The most crates `packages` names: `plan`'s `reach.crates`, which is every crate of a large workspace when it can't
/// tell.
const MAX_CRATES: usize = 512;

/// The most sets `clippy({ sets })` takes, and the options of one.
const MAX_SETS: usize = 8;

/// The most `checks` `releaseCheck` takes: each is a nextest run of its own.
const MAX_CHECKS: usize = 16;

const SET_OPTIONS: &[&str] =
    &["cfg", "env", "exhaustive", "features", "name", "noDefaultFeatures", "profile", "target", "workspace", "xwin"];

/// What a machine runs for one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Command {
    /// Run first, with the network: the toolchain and what `Cargo.lock` names.
    pub prepare: Vec<Vec<String>>,
    /// The command, with no network.
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub limit_secs: u64,
}

/// The command that compiles what `function` with `options` would and runs none of it, for the functions whose compiled
/// dependencies are kept (`built_deps`). Options that change nothing of what is compiled are not in it, so calls that differ
/// in them share a set. `coverage` alone for now: of the jobs measured it is the longest whose set is small.
pub(crate) fn compiles(function: &str, options: Option<&Map<String, Value>>) -> Option<Command> {
    if function != "coverage" {
        return None;
    }
    let mut fields = options?.clone();
    // A build script can read the file that a path in `env` names, which no one compares.
    let paths = |env: &Value| env.as_object().is_some_and(|env| env.values().any(|v| v.as_str().is_some_and(|v| v.contains(['/', '\\']))));
    if fields.get("env").is_some_and(paths) {
        return None;
    }
    let runs_nothing = |fields: &mut Map<String, Value>| fields.retain(|key, _| !["filter", "ignored", "threads"].contains(&key.as_str()));
    runs_nothing(&mut fields);
    fields.get_mut("runs").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut).for_each(runs_nothing);
    let mut command = command(function, Some(&fields)).ok()?;
    let floor = command.argv.iter().position(|arg| arg == "--floor")?;
    command.argv.splice(floor..floor.saturating_add(2), ["--build-only".to_owned()]);
    Some(command)
}

/// The functions that build, so a warm slot saves them time: cargo's `target/`, and for `bazel` its output base in
/// the slot's `~/.cache` (also more room than a machine's 8 GB root file system, which an Android build outgrows).
/// Only these take one. The rest (`format`, the shell and Python checks) run as fast on a clean machine, and would
/// hold a slot a build could use.
const WARM: &[&str] = &["bazel", "check", "clippy", "coverage", "docs", "features", "lint", "releaseCheck", "rustdoc", "test"];

/// The functions whose commands read the repository's git (`git ls-files`, `git archive HEAD`): shell tests do, as
/// simee's `scripts/test-repo-rules.sh` and `scripts/ci/test-job-scope.sh` do. Their machine, a slot or not, has a
/// `.git` at the job's commit (`Spec::git`), so they take no slot: a few seconds of shell is no build.
const GIT: &[&str] = &["shellTest"];

/// Whether `function` reads the repository's git, and so needs a `.git` in its source.
pub(crate) fn needs_git(function: &str) -> bool {
    GIT.contains(&function)
}

/// Whether `function` may run on a slot: it builds with cargo or bazel.
pub(crate) fn warms(function: &str) -> bool {
    WARM.contains(&function)
}

/// The functions that outgrow a clean machine's 8 GB root file system: Bazel's output base for an Android build
/// (its JDK, SDK and Maven jars) filled one twice on simee. When every slot is busy they wait for one.
const ROOMY: &[&str] = &["bazel"];

/// Whether `function` needs a slot's volume, and so waits for a slot rather than take a clean machine.
pub(crate) fn needs_room(function: &str) -> bool {
    ROOMY.contains(&function)
}

/// The longest a build waits for a busy slot before it takes a clean machine, and how long before mek has seen any
/// slot come (`Slots::patience` adjusts it to the fleet's load). On simee a warm slot's clippy answers in
/// 1.4 s and a clean one's in about 2 minutes (2026-12-19, docs/machines.md), so a build is better off waiting for a
/// slot than starting cold, unless the slots are held by long jobs.
pub(crate) const WARM_PATIENCE: std::time::Duration = std::time::Duration::from_secs(90);

/// The options that change what a build compiles; the rest (`packages`, `filter`, `threads`, `ignored`, `when`)
/// pick what it runs from the same build.
const KIND_OPTIONS: &[&str] =
    &["cfg", "env", "features", "incremental", "noDefaultFeatures", "profile", "sets", "target", "workspace", "xwin"];

/// What kind of build a call is, so it takes the slot whose target directory is warm for it: the function and the
/// options that change what cargo compiles. Test shards over different packages are one kind, and so are a call with
/// `incremental: true` and one that says nothing: on a slot both build incrementally (`apps/mek/src/cmd/job/incremental.rs`).
pub(crate) fn kind(function: &str, options: Option<&Map<String, Value>>) -> String {
    let of = |given: &Map<String, Value>| -> Map<String, Value> {
        given
            .iter()
            .filter(|(k, v)| KIND_OPTIONS.contains(&k.as_str()) && !(*k == "incremental" && **v == Value::Bool(true)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    // Each of `runs` is a build of its own, with the same options.
    let runs = options.and_then(|o| o.get("runs")).and_then(Value::as_array);
    let runs: Vec<Map<String, Value>> = runs.map_or_default(|r| r.iter().map(|run| run.as_object().map_or_default(of)).collect());
    let mut options = options.map_or_default(of);
    if runs.iter().any(|run| !run.is_empty()) {
        options.insert("runs".to_owned(), runs.into());
    }
    if options.is_empty() { function.to_owned() } else { format!("{function} {}", Value::Object(options)) }
}

/// Machine functions whose answer is the same on every system and every machine (owner, 2026-12-19): an answer
/// from the owner's Mac counts for them when the change trusts local answers. Not `lint` (clippy reads the
/// platform's `cfg`), tests or builds.
const NEUTRAL: &[&str] = &["format", "goFormat", "shellLint", "textLint"];

/// Whether `function`'s answer is the same wherever it runs.
pub(crate) fn is_neutral(function: &str) -> bool {
    NEUTRAL.contains(&function)
}

/// What `together()` takes, for its refusals.
pub(crate) const TOGETHER_TEXT: &str =
    "`check` with `locked: true`, `features`, `format`, `goFormat`, `goTest`, `pythonLint`, `pythonTest`, `shellLint` and `textLint`";

/// `function`'s name, if one machine may run it beside other checks (`together()`): a quick one that needs no slot, no
/// `.git` and no target directory of its own.
pub(crate) fn runs_together(function: &str, options: &Map<String, Value>) -> Option<&'static str> {
    let quick = match function {
        "check" => options.get("locked") == Some(&Value::Bool(true)),
        "features" | "format" | "goFormat" | "goTest" | "pythonLint" | "pythonTest" | "shellLint" | "textLint" => true,
        _ => false,
    };
    MACHINE.iter().map(|(name, _)| *name).find(|name| quick && *name == function)
}

/// When a check of a `together()` runs ([`mek_machines::job::Part::stage`]): the less of the repository's code it can
/// run, the earlier, so that code can't reach the answers a later run may reuse ([`NEUTRAL`]).
pub(crate) fn stage(function: &str) -> u8 {
    match function {
        // mek's own tools, which only read the files. gofmt has no configuration at all.
        "goFormat" | "shellLint" | "textLint" => 0,
        // The toolchain `rust-toolchain.toml` names, which can be one in the repository (`path`).
        "format" => 1,
        // Cargo, which runs what `.cargo/config.toml` names, such as a `rustc-wrapper`: its `prepare` does, too.
        "check" | "features" => 2,
        // What runs the repository's code by design. `goTest` is here with its `go vet`, which runs none but hands a
        // package's C to gcc with the flags its `#cgo` lines ask for. `pythonLint`'s programs are the ones the repository's
        // `uv.lock` names, from where it says, and mypy loads the plugins its configuration names.
        _ => 3,
    }
}

/// Whether `function` needs a machine.
pub(crate) fn is_machine(function: &str) -> bool {
    MACHINE.iter().any(|(name, _)| *name == function)
}

/// Offline, then with the network. A download under 1 MB/s for 10 s is dropped, and cargo tries it again on a new
/// connection; the last try has no such limit. One connection to GitHub in some hundred crawls at about 300 kB/s: the
/// 311 MB of simee's one git dependency then took 1,000 s, not 40 (2026-12-26).
///
/// Each try says how long it took and its exit code, as the first one's errors aren't shown. Where `date` has no
/// `%N`, as on an older macOS, it prints something that is no number, which would end the shell in the sum: then the time is
/// in whole seconds.
const FETCH: &str = "now() { n=$(date +%s%N); case $n in ''|*[!0-9]*) n=$(date +%s)000000000;; esac; echo $((n / 1000000)); }; \
    try() { t=$(now); \"$@\"; s=$?; echo \"$* took $(($(now) - t)) ms, exit $s\"; return $s; }; \
    try cargo fetch --locked --offline 2>/dev/null \
    || try env CARGO_HTTP_LOW_SPEED_LIMIT=1000000 CARGO_HTTP_TIMEOUT=10 cargo fetch --locked \
    || try cargo fetch --locked";

/// `cargo fetch --locked`, once per lockfile on a warm slot (`mek tool once`, its stamp in `CARGO_HOME`): with the
/// same `Cargo.lock` and toolchain, everything it names is in the slot's cargo home already. Even offline, the fetch
/// took 0.89 s of simee's warm lint (2026-12-19). Otherwise offline first, then with the network for what is missing
/// ([`FETCH`]).
fn fetch_locked() -> Vec<String> {
    words(&[
        "mek",
        "tool",
        "once",
        "--key",
        "Cargo.lock",
        "--key",
        "rust-toolchain.toml",
        "--key",
        "rust-toolchain",
        "--stamp",
        "CARGO_HOME",
        "--",
        "sh",
        "-c",
        FETCH,
    ])
}

/// The fetch of a check that only looks at the lockfile (`check` with `locked: true`).
fn fetch_for_lock() -> Vec<String> {
    words(&["mek", "tool", "keep-lock", "--", "cargo", "fetch"])
}

/// Has the lockfile checks among the `prepares` of one machine's checks clone git dependencies without their history
/// first (`mek tool shallow-fetch`). Not where another check there compiles the crates: a build script could tell the
/// difference (`git describe`). And only for `together()`, which takes no warm slot: a slot would keep the shallow clones.
pub(crate) fn clone_shallow<'a>(prepares: impl Iterator<Item = &'a mut Vec<Vec<String>>>) {
    let mut prepares: Vec<_> = prepares.collect();
    if prepares.iter().any(|prepare| prepare.contains(&fetch_locked())) {
        return;
    }
    for prepare in &mut prepares {
        if let Some(at) = prepare.iter().position(|argv| *argv == fetch_for_lock()) {
            prepare.insert(at, words(&["mek", "tool", "shallow-fetch"]));
        }
    }
}

/// Has main's job that keeps the crates clone git dependencies without their history first (`mek tool shallow-fetch`): what
/// it keeps is then a third smaller for spectra's `desktop` (docs/machines.md). Its own answer is no pull request's.
pub(crate) fn keep_shallow(prepare: &mut Vec<Vec<String>>) {
    if let Some(at) = prepare.iter().position(|argv| *argv == fetch_locked()) {
        prepare.insert(at, words(&["mek", "tool", "shallow-fetch"]));
    }
}

/// `rustup show`, which installs the toolchain the repository pins, once per pin on a warm slot (its stamp in
/// `RUSTUP_HOME`): 0.25 s of simee's warm lint (2026-12-19).
fn rustup_show() -> Vec<String> {
    words(&[
        "mek",
        "tool",
        "once",
        "--key",
        "rust-toolchain.toml",
        "--key",
        "rust-toolchain",
        "--stamp",
        "RUSTUP_HOME",
        "--",
        "rustup",
        "show",
    ])
}

/// The toolchain and the lockfile of another workspace of the repository, as [`rustup_show`] and [`fetch_locked`] do
/// for the root's: `dir`'s own `rust-toolchain.toml` and `Cargo.lock`.
fn in_workspace(dir: &str) -> Vec<Vec<String>> {
    let once = |keys: &[&str], stamp: &str, script: &str| {
        let mut argv = words(&["mek", "tool", "once"]);
        for key in keys {
            argv.extend(["--key".to_owned(), format!("{dir}/{key}")]);
        }
        argv.extend(words(&["--stamp", stamp, "--", "sh", "-c", script]));
        argv.push(dir.to_owned());
        argv
    };
    vec![
        once(&["rust-toolchain.toml", "rust-toolchain"], "RUSTUP_HOME", r#"cd "$0" && rustup show"#),
        once(&["Cargo.lock", "rust-toolchain.toml", "rust-toolchain"], "CARGO_HOME", &format!(r#"cd "$0" && ({FETCH})"#)),
    ]
}

/// What `go` runs with. The image's Go, never the one `go.mod`'s `toolchain` line names, which it would download. And
/// modules from the proxy alone: a module it doesn't have fails, where `direct`, Go's own second choice, would run git
/// on an address the repository chose. `go.sum` and Go's checksum database say what each module is.
const GO_ENV: &[(&str, &str)] = &[("GOPROXY", "https://proxy.golang.org"), ("GOTOOLCHAIN", "local")];

/// The development tools `uv.lock` pins, each checked against its hash there, into `.venv` with the image's Python. A
/// lockfile that is behind `pyproject.toml` fails. uv may run the project's build backend to read what its
/// `pyproject.toml` leaves open, and `--no-build` is no way out: uv 0.5.0 then refuses a project that has a build
/// backend at all (simee's, 2026-12-28).
const UV_SYNC: &[&str] =
    &["uv", "sync", "--quiet", "--locked", "--only-group", "dev", "--no-install-project", "--no-python-downloads", "--python", "python3"];

/// The command for a call of `function` with `options` (its one object, or none), or why it is refused.
pub(crate) fn command(function: &str, options: Option<&Map<String, Value>>) -> Result<Command, String> {
    let empty = Map::new();
    let o = Options { function, fields: options.unwrap_or(&empty) };
    let mut env = BTreeMap::from([("CARGO_TERM_COLOR".to_owned(), "never".to_owned())]);
    let cargo = || vec![rustup_show(), fetch_locked()];
    let (prepare, argv, limit_secs) = match function {
        "test" => {
            o.env(&mut env)?;
            o.incremental(&mut env)?;
            let mut argv = words(&["cargo", "nextest", "run", "--locked", "--offline", "--no-fail-fast"]);
            argv.extend(o.nextest(o.fields)?);
            argv.extend(o.partition()?);
            (cargo(), argv, LIMIT_SECS)
        }
        "coverage" => {
            o.env(&mut env)?;
            o.incremental(&mut env)?;
            let mut prepare = cargo();
            prepare.insert(1, words(&["rustup", "component", "add", "llvm-tools-preview"]));
            (prepare, o.coverage()?, COVERAGE_LIMIT_SECS)
        }
        "lint" | "check" | "docs" => {
            o.env(&mut env)?;
            o.incremental(&mut env)?;
            o.build_command(&mut env)?
        }
        "clippy" => {
            let (prepare, argv) = o.clippy(&mut env)?;
            (prepare, argv, LIMIT_SECS)
        }
        "features" => {
            o.incremental(&mut env)?;
            (cargo(), o.features()?, LIMIT_SECS)
        }
        "releaseCheck" => {
            o.env(&mut env)?;
            (cargo(), o.release_check()?, LIMIT_SECS)
        }
        "rustdoc" => {
            let (prepare, argv) = o.rustdoc()?;
            (prepare, argv, LIMIT_SECS)
        }
        "format" => {
            let mut argv = words(&["mek", "tool", "fmt"]);
            let files = o.paths("files")?;
            if !files.is_empty() {
                argv = words(&["rustfmt", "--check", "--edition", "2024"]);
                argv.extend(files);
            }
            (vec![rustup_show()], argv, LIMIT_SECS)
        }
        "goFormat" => (Vec::new(), words(&["mek", "tool", "go-format"]), LIMIT_SECS),
        "goTest" => {
            env.extend(GO_ENV.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())));
            (vec![words(&["go", "mod", "download"])], words(&["mek", "tool", "go-test"]), LIMIT_SECS)
        }
        "shellLint" => (Vec::new(), o.tools("shell-lint", SHELL_TOOLS)?, LIMIT_SECS),
        "textLint" => (Vec::new(), o.tools("text-lint", TEXT_TOOLS)?, LIMIT_SECS),
        "shellTest" => {
            let mut argv = words(&["mek", "tool", "shell-test"]);
            for exclude in o.paths("exclude")? {
                argv.extend(["--exclude".to_owned(), exclude]);
            }
            for (option, flag) in [("excludeFile", "--exclude-file"), ("firstFile", "--first-file")] {
                if let Some(file) = o.path(option)? {
                    argv.extend([flag.to_owned(), file]);
                }
            }
            argv.extend(o.paths("paths")?);
            (Vec::new(), argv, LIMIT_SECS)
        }
        "verify" => match o.fields.get("check").and_then(Value::as_str) {
            // tlala is in the machine's image, and the specs need no toolchain.
            Some("tla") => (Vec::new(), words(&["mek", "tool", "tla"]), LIMIT_SECS),
            Some("loom") => (cargo(), words(&["mek", "tool", "loom"]), LIMIT_SECS),
            _ => return Err(o.refuse("`check` is one of `loom` and `tla`")),
        },
        "bazel" => {
            let steps = mek_machines::fetch::steps(&bazel_ask(options)?).map_err(|refused| o.refuse(&refused.to_string()))?;
            env.extend(steps.env);
            (steps.prepare, steps.argv, LIMIT_SECS)
        }
        "pgmigLint" => (Vec::new(), o.pgmig_lint()?, PGMIG_LIMIT_SECS),
        "pythonLint" => (vec![words(UV_SYNC)], o.tools("python-lint", PYTHON_TOOLS)?, LIMIT_SECS),
        "pythonTest" => {
            let paths = o.paths("paths")?;
            if paths.is_empty() {
                return Err(o.refuse("`paths` names the directories whose `test*.py` unittest discovers"));
            }
            let mut argv = words(&["mek", "tool", "python-test"]);
            argv.extend(paths);
            (Vec::new(), argv, LIMIT_SECS)
        }
        _ => return Err(format!("mek has no machine function {function:.100}")),
    };
    // The download and every build read it: a build that asked for more than the download got would download again.
    if kept(&prepare).is_some() {
        env.insert("XWIN_ARCH".to_owned(), XWIN_ARCH.to_owned());
    }
    Ok(Command { prepare, argv, env, limit_secs })
}

/// `bazel()`'s options as `mek_machines::fetch` takes them: `command` (`build`, the default, or `test`),
/// `targets`, `configs` and `sdk`. The Bazel version is the repository's `.bazelversion`, which the
/// pipeline reads; [`mek_machines::fetch::steps`] checks the rest.
pub(crate) fn bazel_ask(options: Option<&Map<String, Value>>) -> Result<mek_machines::fetch::BazelAsk, String> {
    let empty = Map::new();
    let o = Options { function: "bazel", fields: options.unwrap_or(&empty) };
    let command = match o.fields.get("command") {
        None => "build".to_owned(),
        Some(Value::String(c)) if c.len() <= 16 => c.clone(),
        Some(_) => return Err(o.refuse("`command` is `build` or `test`")),
    };
    let text = |s: &str| !s.is_empty() && s.len() <= 200 && !s.contains(char::is_control);
    Ok(mek_machines::fetch::BazelAsk {
        command,
        targets: o.names("targets", text)?,
        configs: o.names("configs", text)?,
        sdk: o.names("sdk", |s| text(s) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b';' | b'.' | b'_' | b'-')))?,
        version: String::new(),
    })
}

fn words(w: &[&str]) -> Vec<String> {
    w.iter().map(|w| (*w).to_owned()).collect()
}

/// A crate, feature or profile name: what cargo accepts, no more.
pub(crate) fn plain_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn feature_name(s: &str) -> bool {
    match s.split_once('/') {
        Some((package, feature)) => plain_name(package) && plain_name(feature),
        None => plain_name(s),
    }
}

fn cfg_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !s.as_bytes()[0].is_ascii_digit()
}

/// An environment name: upper case, or starting so and with a lower-case part as cc's per-target names have
/// (`CC_aarch64_apple_darwin`). The forbidden prefixes and names hold in any case.
fn env_name(s: &str) -> bool {
    let upper = s.to_ascii_uppercase();
    !s.is_empty()
        && s.len() <= 64
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && s.as_bytes()[0].is_ascii_uppercase()
        && !upper.starts_with("CARGO")
        && !upper.starts_with("RUSTC")
        && !upper.starts_with("MEK")
        && !FORBIDDEN_ENV.contains(&upper.as_str())
}

/// A path or glob below the workspace: relative, no `.` or `..` part, and only characters a path needs.
fn relative_path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with('/')
        && !s.starts_with('-')
        && s.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'*'))
}

/// A command's `prepare`, `argv` and time limit.
type Steps = (Vec<Vec<String>>, Vec<String>, u64);

struct Options<'a> {
    function: &'a str,
    fields: &'a Map<String, Value>,
}

impl Options<'_> {
    fn refuse(&self, why: &str) -> String {
        format!("{}: {why}", self.function)
    }

    fn flag(&self, key: &str) -> Result<bool, String> {
        match self.fields.get(key) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(self.refuse(&format!("`{key}` is true or false"))),
        }
    }

    /// A list of names, each one `ok` accepts.
    fn names(&self, key: &str, ok: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
        self.names_up_to(MAX_LIST, key, ok)
    }

    fn names_up_to(&self, most: usize, key: &str, ok: impl Fn(&str) -> bool) -> Result<Vec<String>, String> {
        let Some(given) = self.fields.get(key) else { return Ok(Vec::new()) };
        let items = given
            .as_array()
            .filter(|a| a.len() <= most)
            .ok_or_else(|| self.refuse(&format!("`{key}` is a list of at most {most} names")))?;
        items
            .iter()
            .map(|item| match item.as_str() {
                Some(s) if ok(s) => Ok(s.to_owned()),
                _ => Err(self.refuse(&format!("`{key}` can't name {:.100}", item.to_string()))),
            })
            .collect()
    }

    fn paths(&self, key: &str) -> Result<Vec<String>, String> {
        self.names(key, relative_path)
    }

    /// `mek tool <command>` with the `tools` the call picks of `known`.
    fn tools(&self, command: &str, known: &[&str]) -> Result<Vec<String>, String> {
        let mut argv = words(&["mek", "tool", command]);
        for tool in self.names("tools", |t| known.contains(&t))? {
            argv.extend(["--tool".to_owned(), tool]);
        }
        Ok(argv)
    }

    /// One file of the repository's, by its path from the root.
    fn path(&self, key: &str) -> Result<Option<String>, String> {
        match self.fields.get(key) {
            None => Ok(None),
            Some(Value::String(path)) if relative_path(path) => Ok(Some(path.clone())),
            Some(_) => Err(self.refuse(&format!("`{key}` is the path of a file in the repository"))),
        }
    }

    /// `features`, `noDefaultFeatures`, `packages` and `profile` of `fields`, as cargo's arguments. `profile_flag`
    /// is cargo's `--profile` or nextest's `--cargo-profile`.
    fn cargo_options(&self, fields: &Map<String, Value>, profile_flag: &str) -> Result<Vec<String>, String> {
        let inner = Options { function: self.function, fields };
        let mut argv = Vec::new();
        let packages = inner.names_up_to(MAX_CRATES, "packages", plain_name)?;
        if packages.is_empty() {
            argv.push("--workspace".to_owned());
        }
        for package in packages {
            argv.extend(["-p".to_owned(), package]);
        }
        match fields.get("features") {
            None => {}
            Some(Value::String(all)) if all == "all" => argv.push("--all-features".to_owned()),
            Some(_) => {
                let features = inner
                    .names("features", feature_name)
                    .map_err(|_| self.refuse("`features` is \"all\" or a list of features, each `name` or `package/name`"))?;
                if !features.is_empty() {
                    argv.extend(["--features".to_owned(), features.join(",")]);
                }
            }
        }
        if inner.flag("noDefaultFeatures")? {
            argv.push("--no-default-features".to_owned());
        }
        match fields.get("profile") {
            None => {}
            Some(Value::String(p)) if plain_name(p) => argv.extend([profile_flag.to_owned(), p.clone()]),
            Some(_) => return Err(self.refuse("`profile` is a cargo profile's name")),
        }
        Ok(argv)
    }

    fn build(&self) -> Result<Vec<String>, String> {
        self.cargo_options(self.fields, "--profile")
    }

    /// A nextest run's arguments from `fields`: the build options, `threads`, `ignored` and `filter`.
    fn nextest(&self, fields: &Map<String, Value>) -> Result<Vec<String>, String> {
        let mut argv = self.cargo_options(fields, "--cargo-profile")?;
        argv.extend(self.selection(fields)?);
        Ok(argv)
    }

    /// What a nextest run does with a build it has: `threads`, `ignored` and `filter`, which an archive's runners
    /// take too.
    fn selection(&self, fields: &Map<String, Value>) -> Result<Vec<String>, String> {
        let mut argv = Vec::new();
        match fields.get("threads") {
            None => {}
            Some(t) => match t.as_u64().filter(|t| (1..=64).contains(t)) {
                Some(t) => argv.extend(["--test-threads".to_owned(), t.to_string()]),
                None => return Err(self.refuse("`threads` is a number from 1 to 64")),
            },
        }
        match fields.get("ignored").map(|v| v.as_str()) {
            None => {}
            Some(Some("only")) => argv.extend(words(&["--run-ignored", "only"])),
            Some(Some("include")) => argv.extend(words(&["--run-ignored", "all"])),
            Some(_) => return Err(self.refuse("`ignored` is \"only\" or \"include\"")),
        }
        match fields.get("filter") {
            None => {}
            Some(Value::String(f)) if !f.is_empty() && f.len() <= MAX_FILTER && !f.contains(char::is_control) => {
                argv.extend(["-E".to_owned(), f.clone()]);
            }
            Some(_) => return Err(self.refuse(&format!("`filter` is a nextest filterset, as one line of at most {MAX_FILTER} bytes"))),
        }
        Ok(argv)
    }

    fn target(&self) -> Result<Option<&'static str>, String> {
        match self.fields.get("target") {
            None => Ok(None),
            Some(Value::String(t)) => match TARGETS.iter().find(|known| *known == t) {
                Some(known) => Ok(Some(known)),
                None => Err(self.refuse(&format!("`target` is one of {}", TARGETS.join(", ")))),
            },
            Some(_) => Err(self.refuse("`target` is a target's name")),
        }
    }

    /// Whether the call builds through cargo-xwin, with Microsoft's CRT and SDK: for Windows' target, unless it says
    /// `xwin: false`. A check links nothing, so only a dependency that compiles C needs those files.
    fn xwin(&self) -> Result<bool, String> {
        let windows = self.target()? == Some(XWIN);
        if !self.fields.contains_key("xwin") {
            return Ok(windows);
        }
        if !windows {
            return Err(self.refuse(&format!("`xwin` goes with `target: \"{XWIN}\"`")));
        }
        self.flag("xwin")
    }

    /// `env`: an object of names to values, added to the command's environment.
    fn env(&self, env: &mut BTreeMap<String, String>) -> Result<(), String> {
        let Some(given) = self.fields.get("env") else { return Ok(()) };
        let fields =
            given.as_object().filter(|f| f.len() <= MAX_LIST).ok_or_else(|| self.refuse("`env` is an object of names and values"))?;
        for (name, value) in fields {
            if !env_name(name) {
                return Err(self.refuse(&format!(
                    "`env` can't set {name:.100}: a name starts upper case, and is not CARGO*, RUSTC*, MEK*, PATH, HOME, RUSTFLAGS or LD_PRELOAD"
                )));
            }
            match value.as_str() {
                Some(v) if v.len() <= 200 && !v.contains("://") && !v.contains(char::is_control) => {
                    env.insert(name.clone(), v.to_owned());
                }
                _ => return Err(self.refuse(&format!("`env.{name}` is a short string with no URL"))),
            }
        }
        Ok(())
    }

    /// `incremental`: `CARGO_INCREMENTAL`, which wins over the cargo profile's own. Without the option it isn't set
    /// here, where nobody knows yet which machine the job gets: `mek job` turns it on where the target directory is
    /// kept (a slot, a box), and a clean machine builds as the profile says.
    fn incremental(&self, env: &mut BTreeMap<String, String>) -> Result<(), String> {
        if self.fields.contains_key("incremental") {
            let on = self.flag("incremental")?;
            env.insert("CARGO_INCREMENTAL".to_owned(), if on { "1" } else { "0" }.to_owned());
        }
        Ok(())
    }

    /// `coverage`'s argv: each run without a report, then one report held to `floor`.
    fn coverage(&self) -> Result<Vec<String>, String> {
        let mut argv = words(&["mek", "tool", "coverage", "--floor"]);
        argv.push(self.floor()?.to_string());
        let Some(runs) = self.fields.get("runs") else {
            argv.push("--run".to_owned());
            argv.push(Value::from(self.nextest(self.fields)?).to_string());
            return Ok(argv);
        };
        if let Some(key) = RUN_OPTIONS.iter().find(|key| self.fields.contains_key(**key)) {
            return Err(self.refuse(&format!("takes `{key}` in each of `runs`, or `runs` not at all")));
        }
        let runs =
            runs.as_array().filter(|r| !r.is_empty() && r.len() <= 8).ok_or_else(|| self.refuse("`runs` is a list of 1 to 8 objects"))?;
        for run in runs {
            let fields = run.as_object().ok_or_else(|| self.refuse("each of `runs` is an object"))?;
            if let Some(key) = fields.keys().find(|k| !RUN_OPTIONS.contains(&k.as_str())) {
                return Err(self.refuse(&format!("a run has no option `{key:.100}`")));
            }
            argv.push("--run".to_owned());
            argv.push(Value::from(self.nextest(fields)?).to_string());
        }
        Ok(argv)
    }

    /// `pgmigLint`'s argv, less the `--base` that only the repository's trees say ([`crate::pgmig_lint`]): without it the
    /// tool fails.
    fn pgmig_lint(&self) -> Result<Vec<String>, String> {
        let dir = self.path("dir")?.filter(|dir| !dir.contains('*'));
        let dir = dir.ok_or_else(|| self.refuse("`dir` is the path of the migrations' directory in the repository"))?;
        Ok(words(&["mek", "tool", "pgmig-lint", "--dir", &dir, "--limit-secs", &PGMIG_SECS.to_string()]))
    }

    /// `releaseCheck`'s argv: the build's options as cargo and nextest both take them, the profile that the check's own
    /// inherits, and each of `checks`. Without `checks` the build alone is checked; an empty list is refused, as it is
    /// more likely a mistake than that.
    fn release_check(&self) -> Result<Vec<String>, String> {
        let package = match self.fields.get("package") {
            Some(Value::String(p)) if plain_name(p) => p.clone(),
            _ => return Err(self.refuse("`package` names the package whose binary is built")),
        };
        let profile = match self.fields.get("profile") {
            None => "release",
            // What they leave in, a release build lacks.
            Some(Value::String(p)) if plain_name(p) && !matches!(p.as_str(), "dev" | "test") => p,
            Some(_) => return Err(self.refuse("`profile` is the name of the cargo profile that ships, by default `release`")),
        };
        let mut build = self.fields.clone();
        build.remove("profile");
        build.insert("packages".to_owned(), serde_json::json!([package]));
        let mut argv = words(&["mek", "tool", "release-check", "--profile", profile, "--args"]);
        argv.push(Value::from(self.cargo_options(&build, "--profile")?).to_string());
        let Some(checks) = self.fields.get("checks") else { return Ok(argv) };
        let checks = checks.as_array().filter(|c| (1..=MAX_CHECKS).contains(&c.len()));
        let checks = checks.ok_or_else(|| self.refuse(&format!("`checks` is a list of 1 to {MAX_CHECKS} nextest filtersets")))?;
        for check in checks {
            let mut one = Map::new();
            one.insert("filter".to_owned(), check.clone());
            let filter = self.selection(&one).map_err(|_| self.refuse("each of `checks` is a nextest filterset, as one line"))?;
            argv.extend(filter.into_iter().skip(1).map(|filter| format!("--check={filter}")));
        }
        Ok(argv)
    }

    /// `features`' argv: for each run, the cargo command whose unit graph says what that function would build.
    fn features(&self) -> Result<Vec<String>, String> {
        let runs = self.fields.get("runs").and_then(Value::as_array).filter(|r| (2..=8).contains(&r.len()));
        let runs =
            runs.ok_or_else(|| self.refuse("`runs` is a list of 2 to 8 objects, each a call of lint, check, docs, rustdoc or test"))?;
        let mut argv = words(&["mek", "tool", "features"]);
        for run in runs {
            let fields = run.as_object().ok_or_else(|| self.refuse("each of `runs` is an object"))?;
            if let Some(key) = fields.keys().find(|k| !FEATURE_RUN_OPTIONS.contains(&k.as_str())) {
                return Err(self.refuse(&format!("a run has no option `{key:.100}`")));
            }
            let function = fields.get("function").and_then(Value::as_str).filter(|f| FEATURE_FUNCTIONS.contains(f));
            let function =
                function.ok_or_else(|| self.refuse("each run's `function` is \"lint\", \"check\", \"docs\", \"rustdoc\" or \"test\""))?;
            // What each function builds: clippy builds as `check --all-targets` does, nextest as `test --no-run`.
            let mut cargo = match function {
                "lint" => words(&["check", "--all-targets"]),
                "check" => words(&["check"]),
                "docs" | "rustdoc" => words(&["doc", "--no-deps"]),
                _ => words(&["test", "--no-run"]),
            };
            cargo.extend(self.cargo_options(fields, "--profile")?);
            argv.push("--run".to_owned());
            argv.push(Value::from(cargo).to_string());
        }
        Ok(argv)
    }

    /// `clippy`'s prepare and argv: `mek tool clippy` with each set as one JSON object of what it lints with, and the
    /// crates `packages` names. A set's options are `lint`'s, with a `name` (what a diagnostic says) and `exhaustive`
    /// (lint every crate in this set, whether or not an earlier one gave it the same inputs).
    fn clippy(&self, env: &mut BTreeMap<String, String>) -> Result<(Vec<Vec<String>>, Vec<String>), String> {
        let sets = self.fields.get("sets").and_then(Value::as_array).filter(|s| (1..=MAX_SETS).contains(&s.len()));
        let sets =
            sets.ok_or_else(|| self.refuse(&format!("`sets` is a list of 1 to {MAX_SETS} objects, each a target and feature set")))?;
        let mut argv = words(&["mek", "tool", "clippy", "--stamp", "CARGO_HOME"]);
        let mut prepare = vec![rustup_show(), fetch_locked()];
        let mut seen: Vec<&str> = Vec::new();
        let mut targets: Vec<&'static str> = Vec::new();
        let mut xwin = false;
        let mut workspaces: Vec<String> = Vec::new();
        for set in sets {
            let fields = set.as_object().ok_or_else(|| self.refuse("each of `sets` is an object"))?;
            if let Some(key) = fields.keys().find(|k| !SET_OPTIONS.contains(&k.as_str())) {
                return Err(self.refuse(&format!("a set has no option `{key:.100}`")));
            }
            let inner = Options { function: self.function, fields };
            let name = match fields.get("name") {
                Some(Value::String(n)) if plain_name(n) && !seen.contains(&n.as_str()) => n.as_str(),
                _ => return Err(self.refuse("each set has a `name` of its own, a plain name")),
            };
            seen.push(name);
            let mut one = Map::new();
            one.insert("name".to_owned(), Value::from(name));
            let target = inner.target()?;
            if let Some(target) = target {
                one.insert("target".to_owned(), Value::from(target));
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
            if inner.xwin()? {
                xwin = true;
                one.insert("program".to_owned(), Value::from(words(&["cargo", "xwin"])));
                env.insert("XWIN_ACCEPT_LICENSE".to_owned(), "1".to_owned());
            }
            // The tool picks the crates, so cargo is never given `--workspace` here.
            let args: Vec<String> = inner.build()?.into_iter().filter(|a| a != "--workspace").collect();
            one.insert("args".to_owned(), Value::from(args));
            one.insert("cfg".to_owned(), Value::from(inner.names("cfg", cfg_name)?));
            let mut set_env = BTreeMap::new();
            inner.env(&mut set_env)?;
            one.insert("env".to_owned(), serde_json::to_value(set_env).map_err(|e| self.refuse(&e.to_string()))?);
            let workspace = match fields.get("workspace") {
                None => String::new(),
                Some(Value::String(w)) if relative_path(w) && !w.contains('*') => w.clone(),
                Some(_) => return Err(self.refuse("a set's `workspace` is a directory below the repository's root")),
            };
            if !workspace.is_empty() && !workspaces.contains(&workspace) {
                workspaces.push(workspace.clone());
            }
            one.insert("workspace".to_owned(), Value::from(workspace));
            one.insert("exhaustive".to_owned(), Value::from(inner.flag("exhaustive")?));
            argv.extend(["--set".to_owned(), Value::Object(one).to_string()]);
        }
        let packages = match self.fields.get("packages") {
            None => Vec::new(),
            Some(given) => {
                let items = given
                    .as_array()
                    .filter(|a| a.len() <= MAX_CRATES)
                    .ok_or_else(|| self.refuse(&format!("`packages` is a list of at most {MAX_CRATES} names")))?;
                items
                    .iter()
                    .map(|i| {
                        i.as_str()
                            .filter(|n| plain_name(n))
                            .map(str::to_owned)
                            .ok_or_else(|| self.refuse(&format!("`packages` can't name {:.100}", i.to_string())))
                    })
                    .collect::<Result<Vec<_>, _>>()?
            }
        };
        // An empty `packages` is a change that reaches no crate: nothing to lint, not the whole workspace, and never a
        // pass. A call that `when` skips is checked too, and runs nothing.
        if self.fields.contains_key("packages") && packages.is_empty() && self.fields.get("when") != Some(&Value::Bool(false)) {
            return Err(self.refuse("`packages` is empty: leave it out for the workspace, or skip the call with `when: false`"));
        }
        for package in packages {
            argv.extend(["--package".to_owned(), package]);
        }
        for (n, target) in targets.iter().enumerate() {
            prepare.insert(n.saturating_add(1), words(&["rustup", "target", "add", target]));
        }
        if xwin {
            prepare.push(words(&["cargo", "xwin", "cache", "xwin"]));
        }
        for workspace in &workspaces {
            prepare.extend(in_workspace(workspace));
        }
        Ok((prepare, argv))
    }

    /// `target` of the cargo command `argv` (cargo first): `--target`, and cargo-xwin's command for Windows; and what
    /// the machine prepares for it.
    fn target_and_cfg(
        &self,
        prepare: &mut Vec<Vec<String>>,
        argv: &mut Vec<String>,
        env: &mut BTreeMap<String, String>,
    ) -> Result<(), String> {
        let target = self.target()?;
        if let Some(target) = target {
            let add = words(&["rustup", "target", "add", target]);
            if !prepare.contains(&add) {
                prepare.insert(1, add);
            }
            argv.extend(words(&["--target", target]));
        }
        if self.xwin()? {
            argv.insert(1, "xwin".to_owned());
            let cache = words(&["cargo", "xwin", "cache", "xwin"]);
            if !prepare.contains(&cache) {
                prepare.push(cache);
            }
            env.insert("XWIN_ACCEPT_LICENSE".to_owned(), "1".to_owned());
        }
        Ok(())
    }

    /// `argv`, a cargo command, as `mek tool with-cfg` runs it when the call has `cfg`: the tool puts the names on the
    /// rustflags where cargo's own configuration can't shadow them (`cfgflags` in the `mek` crate), which only the
    /// machine's checkout can tell. Without `cfg`, `argv` as it is.
    fn with_cfg(&self, argv: Vec<String>) -> Result<Vec<String>, String> {
        let cfg = self.names("cfg", cfg_name)?;
        if cfg.is_empty() {
            return Ok(argv);
        }
        let mut wrapped = words(&["mek", "tool", "with-cfg"]);
        for name in cfg {
            wrapped.extend(["--cfg".to_owned(), name]);
        }
        if let Some(target) = self.target()? {
            wrapped.extend(words(&["--target", target]));
        }
        wrapped.push("--".to_owned());
        wrapped.extend(argv);
        Ok(wrapped)
    }

    /// `rustdoc`'s argv and what it prepares: `mek tool rustdoc` with a `--run` for each of `runs` (or the one the
    /// options make): the options of the call are every run's, and a run's own replace them. Each run is a `cargo doc`
    /// for its target and features and the environment its `env` names.
    fn rustdoc(&self) -> Result<(Vec<Vec<String>>, Vec<String>), String> {
        let mut shared = self.fields.clone();
        let given = shared.remove("runs");
        let runs: Vec<Map<String, Value>> = match given {
            None => vec![shared],
            Some(list) => {
                let list = list.as_array().filter(|r| (1..=MAX_RUNS).contains(&r.len()));
                let list =
                    list.ok_or_else(|| self.refuse(&format!("`runs` is a list of 1 to {MAX_RUNS} objects, each a target's options")))?;
                let mut runs = Vec::new();
                for run in list {
                    let own = run.as_object().ok_or_else(|| self.refuse("each of `runs` is an object"))?;
                    if let Some(key) = own.keys().find(|k| !RUSTDOC_RUN_OPTIONS.contains(&k.as_str())) {
                        return Err(self.refuse(&format!("a run has no option `{key:.100}`")));
                    }
                    let mut merged = shared.clone();
                    merged.extend(own.clone());
                    runs.push(merged);
                }
                runs
            }
        };
        let mut prepare = vec![rustup_show(), fetch_locked()];
        let mut argv = words(&["mek", "tool", "rustdoc"]);
        for fields in &runs {
            let run = Options { function: self.function, fields };
            let mut env = BTreeMap::new();
            run.env(&mut env)?;
            // `--keep-going`: every crate that has errors says so in one run, not the first one.
            let mut cargo = words(&["cargo", "doc", "--locked", "--offline", "--no-deps", "--keep-going"]);
            let options = run.cargo_options(fields, "--profile")?;
            cargo.extend(options.iter().cloned());
            run.target_and_cfg(&mut prepare, &mut cargo, &mut env)?;
            let cargo = run.with_cfg(cargo)?;
            let label = format!("{} {}", run.target()?.unwrap_or("the host target"), options.join(" "));
            argv.push("--run".to_owned());
            // rustdoc gets them from the tool: cargo passes `rustflags` to the compiler only.
            let cfg = run.names("cfg", cfg_name)?;
            argv.push(serde_json::json!({ "label": label.trim(), "argv": cargo, "env": env, "cfg": cfg }).to_string());
        }
        Ok((prepare, argv))
    }

    /// `lint`, `check` and `docs`: prepare, argv and limit.
    fn build_command(&self, env: &mut BTreeMap<String, String>) -> Result<Steps, String> {
        if self.function == "check" && self.flag("locked")? {
            if let Some(key) =
                self.fields.keys().find(|k| !matches!(k.as_str(), "advisory" | "locked" | "report" | "workspace" | "when" | "on"))
            {
                return Err(self.refuse(&format!("`locked: true` checks only the lockfile, so it takes no `{key}`")));
            }
            // The fetch may rewrite `Cargo.lock` to download what a stale one lacks; `keep-lock` puts the
            // committed one back, so the offline `cargo metadata --locked` judges the lockfile as committed.
            let prepare = vec![rustup_show(), fetch_for_lock()];
            return Ok((prepare, words(&["mek", "tool", "locked"]), LIMIT_SECS));
        }
        let mut prepare = vec![rustup_show(), fetch_locked()];
        let mut argv = match self.function {
            "lint" => words(&["cargo", "clippy", "--locked", "--offline", "--all-targets"]),
            "check" => words(&["cargo", "check", "--locked", "--offline"]),
            _ => words(&["cargo", "doc", "--locked", "--offline", "--no-deps"]),
        };
        argv.extend(self.build()?);
        self.target_and_cfg(&mut prepare, &mut argv, env)?;
        match self.function {
            "lint" => argv.extend(words(&["--", "-D", "warnings"])),
            "docs" => {
                // The `--cfg`s too, which are rustflags for the compiler and never reach rustdoc (a name has no space).
                let cfg: Vec<String> = self.names("cfg", cfg_name)?.iter().map(|c| format!(" --cfg {c}")).collect();
                env.insert("RUSTDOCFLAGS".to_owned(), format!("-D warnings{}", cfg.concat()));
            }
            _ => {}
        }
        Ok((prepare, self.with_cfg(argv)?, LIMIT_SECS))
    }

    /// `partition: "m/n"`: the m-th of n shares of the tests, every n-th test from the m-th (nextest's `count:`), so
    /// n machines run one build's tests at once, each building the same and running a share.
    fn partition(&self) -> Result<Vec<String>, String> {
        Ok(self.share()?.map_or_default(|(m, n)| vec!["--partition".to_owned(), format!("count:{m}/{n}")]))
    }

    /// `partition`'s `(m, n)`, or `None` without the option.
    fn share(&self) -> Result<Option<(u8, u8)>, String> {
        let Some(given) = self.fields.get("partition") else { return Ok(None) };
        let refuse = || self.refuse("`partition` is \"m/n\": the m-th of n shares, 1 ≤ m ≤ n ≤ 64");
        let (m, n) = given.as_str().and_then(|p| p.split_once('/')).ok_or_else(refuse)?;
        let (m, n): (u8, u8) = (m.parse().map_err(|_| refuse())?, n.parse().map_err(|_| refuse())?);
        if m == 0 || m > n || n > 64 {
            return Err(refuse());
        }
        Ok(Some((m, n)))
    }

    fn floor(&self) -> Result<u32, String> {
        match self.fields.get("floor").and_then(Value::as_u64) {
            Some(f) if f <= 100 => Ok(u32::try_from(f).unwrap_or(100)),
            _ => Err(self.refuse("`floor` is the line coverage it must reach, a number from 0 to 100")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(function: &str, options: Value) -> Result<Command, String> {
        command(function, options.as_object())
    }

    fn argv(function: &str, options: Value) -> String {
        run(function, options).expect("a command").argv.join(" ")
    }

    /// The first try's errors aren't shown, so what the tries say of themselves is all there is to tell them apart.
    #[cfg(unix)]
    #[test]
    fn each_try_of_the_fetch_says_how_it_ended() {
        let scratch = mek_testkit::Scratch::new("fetch-tries");
        tries_of_the_fetch(&scratch);
    }

    /// The fetch passes all the same, and its time is in whole seconds.
    #[cfg(unix)]
    #[test]
    fn a_date_without_nanoseconds_fails_no_fetch() {
        let scratch = mek_testkit::Scratch::new("fetch-tries-date");
        script(&scratch, "date", "case $1 in +%s) echo 1798852452;; *) echo 1798852452N;; esac");
        tries_of_the_fetch(&scratch);
    }

    /// Puts a program `name` in `scratch`.
    #[cfg(unix)]
    fn script(scratch: &mek_testkit::Scratch, name: &str, text: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let path = scratch.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).expect("a script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("executable");
    }

    /// Runs [`FETCH`] with the programs in `scratch` and a cargo that passes at the last try.
    #[cfg(unix)]
    fn tries_of_the_fetch(scratch: &mek_testkit::Scratch) {
        // A cargo that has nothing offline, and drops a slow connection until nothing tells it to.
        script(scratch, "cargo", "echo why >&2\ncase \"$*$CARGO_HTTP_TIMEOUT\" in *--offline) exit 101;; *10) exit 7;; esac");
        let path = format!("{}:/usr/bin:/bin", scratch.path().display());
        #[expect(clippy::disallowed_methods, reason = "what a shell makes of the line is what is tested")]
        let ran = std::process::Command::new("/bin/sh").args(["-c", FETCH]).env("PATH", path).output().expect("sh");
        assert!(ran.status.success(), "{ran:?}");
        let said = String::from_utf8(ran.stdout).expect("text");
        let tries: Vec<(&str, &str)> = said
            .lines()
            .map(|line| {
                let (tried, rest) = line.split_once(" took ").expect("its time");
                let (ms, exit) = rest.split_once(" ms, ").expect("milliseconds");
                assert!(ms.parse::<u32>().is_ok(), "{line}");
                (tried, exit)
            })
            .collect();
        let dropped = "env CARGO_HTTP_LOW_SPEED_LIMIT=1000000 CARGO_HTTP_TIMEOUT=10 cargo fetch --locked";
        assert_eq!(tries, [("cargo fetch --locked --offline", "exit 101"), (dropped, "exit 7"), ("cargo fetch --locked", "exit 0")]);
        assert_eq!(String::from_utf8_lossy(&ran.stderr).lines().count(), 2, "the offline try's errors are no news");
    }

    /// `options` with `archive: true`, which a repository says to build once.
    fn archived_of(mut options: Value) -> Result<Option<Archived>, String> {
        options.as_object_mut().expect("options").entry("archive").or_insert(json!(true));
        archived("test", options.as_object())
    }

    #[test]
    fn building_once_is_something_a_repository_asks_for() {
        let asked = |options: Value| archived("test", options.as_object());
        assert_eq!(asked(json!({"partition": "1/2"})), Ok(None), "a partition alone builds on every machine, as before");
        assert_eq!(asked(json!({"partition": "1/2", "archive": false})), Ok(None));
        assert_eq!(asked(json!({"archive": true})), Ok(None), "no partition, one machine");
        assert!(asked(json!({"partition": "1/2", "archive": true})).expect("allowed").is_some());
        assert!(asked(json!({"partition": "1/2", "archive": "yes"})).is_err());
        // The call as one command is what it was.
        assert_eq!(
            argv("test", json!({"partition": "1/2", "archive": true})),
            "cargo nextest run --locked --offline --no-fail-fast --workspace --partition count:1/2"
        );
    }

    /// A share that can't get the archive builds for itself while the others run from it: both take the same tests.
    #[test]
    fn a_share_has_the_same_tests_with_the_archive_and_without() {
        for share in ["1/3", "2/3", "3/3"] {
            let archived = archived_of(json!({"partition": share})).expect("allowed").expect("partitioned");
            let alone = argv("test", json!({"partition": share, "archive": true}));
            let split = |argv: &str| argv.split(" --partition ").nth(1).map(str::to_owned);
            assert_eq!(split(&archived.run.argv.join(" ")), Some(format!("count:{share}")));
            assert_eq!(split(&alone), Some(format!("count:{share}")));
        }
    }

    /// A partitioned test is one build and a run from its archive (#407): the build is `cargo nextest archive` with the
    /// call's build options and none of its run options, the run has the run options and the share and no build options.
    #[test]
    fn a_partitioned_test_is_an_archive_and_a_run_from_it() {
        let both = archived_of(json!({
            "partition": "2/3", "packages": ["a"], "features": ["x"], "profile": "ci", "threads": 4, "ignored": "include", "filter": "test(t)",
            "env": {"RUST_LOG": "debug"}
        }))
        .expect("allowed")
        .expect("partitioned");
        let (build, run) = (both.build.argv.join(" "), both.run.argv.join(" "));
        assert_eq!(
            build,
            "cargo nextest archive --locked --offline -p a --features x --cargo-profile ci --archive-file ~/mek-tests.tar.zst"
        );
        assert_eq!(
            run,
            "cargo nextest run --no-fail-fast --archive-file ~/mek-tests.tar.zst --workspace-remap . --extract-to /cache --extract-overwrite --test-threads 4 --run-ignored all -E test(t) \
             --partition count:2/3"
        );
        assert!(both.build.prepare.iter().any(|p| p.join(" ").contains("cargo fetch")), "the build fetches the crates");
        assert!(both.run.prepare.iter().all(|p| !p.join(" ").contains("cargo fetch")), "a share builds nothing: no crates");
        assert_eq!(both.run.env.get("RUST_LOG").map(String::as_str), Some("debug"));
        assert_eq!(both.build.env.get("RUST_LOG").map(String::as_str), Some("debug"));
    }

    #[test]
    fn shares_that_differ_only_in_what_they_run_take_one_build() {
        let group = |options: Value| archived_of(options).expect("allowed").expect("partitioned").group;
        let one = group(json!({"partition": "1/2", "packages": ["a"]}));
        assert_eq!(one, group(json!({"partition": "2/2", "packages": ["a"]})));
        assert_eq!(one, group(json!({"partition": "2/2", "packages": ["a"], "filter": "test(x)", "threads": 2, "ignored": "only"})));
        assert_ne!(one, group(json!({"partition": "1/3", "packages": ["a"]})), "another n is another split");
        assert_ne!(one, group(json!({"partition": "1/2", "packages": ["b"]})));
        assert_ne!(one, group(json!({"partition": "1/2", "packages": ["a"], "features": "all"})));
        assert_ne!(one, group(json!({"partition": "1/2", "packages": ["a"], "env": {"X": "1"}})));
        assert_ne!(one, group(json!({"partition": "1/2", "packages": ["a"], "workspace": "w"})));
    }

    #[test]
    fn only_a_partitioned_test_is_archived_and_its_refusals_are_the_commands() {
        assert_eq!(archived_of(json!({})), Ok(None));
        assert_eq!(archived_of(json!({"filter": "x"})), Ok(None));
        assert_eq!(archived("lint", json!({"partition": "1/2"}).as_object()), Ok(None));
        for bad in ["0/2", "3/2", "1/65", "x", "1"] {
            assert!(archived_of(json!({"partition": bad})).is_err(), "{bad}");
        }
        assert!(archived_of(json!({"partition": "1/2", "threads": 0})).is_err());
        assert!(archived_of(json!({"partition": "1/2", "filter": "a\nb"})).is_err());
    }

    #[test]
    fn every_machine_function_has_a_command_with_no_options() {
        for (function, _) in MACHINE {
            let got = run(function, json!({}));
            match *function {
                "coverage" => assert!(got.expect_err("floor").contains("floor")),
                "pgmigLint" => assert!(got.expect_err("dir").contains("dir")),
                "pythonTest" => assert!(got.expect_err("paths").contains("paths")),
                "bazel" => assert!(got.expect_err("targets").contains("targets")),
                "features" => assert!(got.expect_err("runs").contains("runs")),
                "clippy" => assert!(got.expect_err("sets").contains("sets")),
                "releaseCheck" => assert!(got.expect_err("package").contains("package")),
                "verify" => assert!(got.expect_err("check").contains("check")),
                _ => assert!(got.is_ok(), "{function}: {got:?}"),
            }
        }
    }

    #[test]
    fn a_pgmig_lint_names_one_directory() {
        assert_eq!(argv("pgmigLint", json!({"dir": "db/m"})), "mek tool pgmig-lint --dir db/m --limit-secs 600");
        for refused in ["", "/db", "../db", "db/*", "-db", "db m", "."] {
            assert!(run("pgmigLint", json!({"dir": refused})).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_release_check_names_a_package_and_checks_that_can_run() {
        assert_eq!(argv("releaseCheck", json!({"package": "app"})), r#"mek tool release-check --profile release --args ["-p","app"]"#);
        assert_eq!(
            run(
                "releaseCheck",
                json!({"package": "app", "profile": "dist", "features": ["a"], "checks": ["test(x) | test(y)", "-test(z)"]})
            )
            .expect("a command")
            .argv[3..],
            ["--profile", "dist", "--args", r#"["-p","app","--features","a"]"#, "--check=test(x) | test(y)", "--check=-test(z)"]
        );
        for refused in [
            json!({"package": "app lib"}),
            json!({"package": ["app"]}),
            json!({"package": "app", "checks": []}),
            json!({"package": "app", "checks": "test(x)"}),
            json!({"package": "app", "checks": [""]}),
            json!({"package": "app", "checks": ["a\nb"]}),
            json!({"package": "app", "profile": "dev"}),
            json!({"package": "app", "env": {"CARGO_PROFILE_RELEASE_LTO": "fat"}}),
        ] {
            assert!(run("releaseCheck", refused.clone()).is_err(), "{refused}");
        }
    }

    #[test]
    fn test_takes_simees_linux_options() {
        let got = argv(
            "test",
            json!({"features": ["simee/openh264", "simee/hevc"], "profile": "ci", "threads": 8, "packages": ["simee-emu-kvm"], "ignored": "only", "filter": "not test(notify_cost)"}),
        );
        assert_eq!(
            got,
            "cargo nextest run --locked --offline --no-fail-fast -p simee-emu-kvm --features simee/openh264,simee/hevc --cargo-profile ci --test-threads 8 --run-ignored only -E not test(notify_cost)"
        );
        assert_eq!(
            argv("test", json!({"partition": "2/3"})),
            "cargo nextest run --locked --offline --no-fail-fast --workspace --partition count:2/3"
        );
        for bad in [json!("0/2"), json!("3/2"), json!("1/65"), json!("1"), json!("a/b"), json!(2)] {
            assert!(run("test", json!({"partition": bad})).is_err(), "{bad}");
        }
        assert_eq!(kind("test", &json!({"partition": "1/2"})), kind("test", &json!({"partition": "2/2"})), "shares are one kind");
    }

    /// [`super::kind`] of a call with these options.
    fn kind(function: &str, options: &Value) -> String {
        super::kind(function, options.as_object())
    }

    #[test]
    fn incremental_is_set_only_when_the_call_says() {
        for function in ["check", "coverage", "docs", "features", "lint", "test"] {
            let mut options = json!({});
            match function {
                "coverage" => options["floor"] = json!(1),
                "features" => options["runs"] = json!([{"function": "lint"}, {"function": "test"}]),
                _ => {}
            }
            let absent = run(function, options.clone()).expect("a command");
            assert!(!absent.env.contains_key("CARGO_INCREMENTAL"), "{function}: the machine decides: {absent:?}");
            assert_eq!(kind(function, &json!({"incremental": true})), function, "a slot's default is on, so one kind");
            assert_ne!(kind(function, &json!({"incremental": false})), function);
            for (given, value) in [(true, "1"), (false, "0")] {
                options["incremental"] = json!(given);
                let mut said = run(function, options.clone()).expect("a command");
                assert_eq!(said.env.remove("CARGO_INCREMENTAL").as_deref(), Some(value), "{function}");
                assert_eq!(said, absent, "{function}: nothing else changes");
            }
            for bad in [json!("true"), json!(1), json!(null)] {
                options["incremental"] = bad.clone();
                assert!(run(function, options.clone()).is_err(), "{function}: {bad}");
            }
        }
        // What a clean machine ran before the option existed (#409).
        let lint = run("lint", json!({"profile": "ci"})).expect("lint");
        assert_eq!(lint.argv.join(" "), "cargo clippy --locked --offline --all-targets --workspace --profile ci -- -D warnings");
        assert_eq!(lint.env, BTreeMap::from([("CARGO_TERM_COLOR".to_owned(), "never".to_owned())]));
    }

    #[test]
    fn lint_for_another_target_adds_it_and_its_cfgs() {
        let cmd = run(
            "lint",
            json!({"target": "aarch64-apple-darwin", "noDefaultFeatures": true, "cfg": ["simee_no_apple_sdk"], "env": {"LIBSQLITE3_SYS_USE_PKG_CONFIG": "1"}}),
        )
        .expect("lint");
        assert_eq!(
            cmd.argv.join(" "),
            "mek tool with-cfg --cfg simee_no_apple_sdk --target aarch64-apple-darwin -- cargo clippy --locked --offline --all-targets --workspace --no-default-features --target aarch64-apple-darwin -- -D warnings"
        );
        assert_eq!(cmd.prepare[1], words(&["rustup", "target", "add", "aarch64-apple-darwin"]));
        assert_eq!(cmd.env.get("LIBSQLITE3_SYS_USE_PKG_CONFIG").map(String::as_str), Some("1"));
        let cc = run("lint", json!({"env": {"CC_aarch64_apple_darwin": "clang"}})).expect("cc");
        assert_eq!(cc.env.get("CC_aarch64_apple_darwin").map(String::as_str), Some("clang"));
    }

    #[test]
    fn windows_goes_through_cargo_xwin_with_its_sdk_fetched_first() {
        let cmd = run("lint", json!({"target": "x86_64-pc-windows-msvc", "noDefaultFeatures": true})).expect("lint");
        assert_eq!(
            cmd.argv.join(" "),
            "cargo xwin clippy --locked --offline --all-targets --workspace --no-default-features --target x86_64-pc-windows-msvc -- -D warnings"
        );
        assert_eq!(cmd.prepare.last(), Some(&words(&["cargo", "xwin", "cache", "xwin"])));
        assert_eq!(kept(&cmd.prepare).map(|(paths, _)| paths), Some(vec![XWIN_CACHE]), "the SDK is kept between machines");
        assert_eq!(cmd.env.get("XWIN_ACCEPT_LICENSE").map(String::as_str), Some("1"));
        // Every function that can download it asks for the same, whichever of them filled the cache.
        for function in ["check", "docs", "lint", "rustdoc"] {
            let cmd = run(function, json!({"target": "x86_64-pc-windows-msvc"})).expect(function);
            assert_eq!(cmd.env.get("XWIN_ARCH").map(String::as_str), Some("x86_64"), "{function}");
        }
        let arm = run("lint", json!({"target": "aarch64-unknown-linux-gnu"})).expect("arm");
        assert!(arm.argv.starts_with(&words(&["cargo", "clippy"])));
        assert!(!arm.env.contains_key("XWIN_ACCEPT_LICENSE") && !arm.env.contains_key("XWIN_ARCH"));
    }

    #[test]
    fn windows_without_xwin_is_plain_cargo_with_none_of_microsofts_files() {
        let options = json!({"target": "x86_64-pc-windows-msvc", "noDefaultFeatures": true, "cfg": ["no_c"], "xwin": false});
        let cmd = run("lint", options).expect("lint");
        assert_eq!(
            cmd.argv.join(" "),
            "mek tool with-cfg --cfg no_c --target x86_64-pc-windows-msvc -- cargo clippy --locked --offline --all-targets --workspace --no-default-features --target x86_64-pc-windows-msvc -- -D warnings"
        );
        assert_eq!(cmd.prepare[1], words(&["rustup", "target", "add", "x86_64-pc-windows-msvc"]));
        assert!(!cmd.prepare.iter().flatten().any(|word| word == "xwin"), "{:?}", cmd.prepare);
        assert_eq!(kept(&cmd.prepare), None);
        assert!(!cmd.env.contains_key("XWIN_ACCEPT_LICENSE"));

        let set = json!({"sets": [{"name": "windows", "target": "x86_64-pc-windows-msvc", "xwin": false}]});
        let cmd = clippy(set);
        assert!(!cmd.prepare.iter().chain([&cmd.argv]).flatten().any(|word| word.contains("xwin")), "{cmd:?}");
        assert!(!cmd.env.contains_key("XWIN_ACCEPT_LICENSE"));

        let on = json!({"target": "x86_64-pc-windows-msvc", "xwin": true});
        assert_eq!(run("lint", on), run("lint", json!({"target": "x86_64-pc-windows-msvc"})), "true is the default");
        for refused in [
            json!({"xwin": false}),
            json!({"target": "aarch64-apple-darwin", "xwin": false}),
            json!({"target": "x86_64-pc-windows-msvc", "xwin": "no"}),
        ] {
            assert!(run("lint", refused.clone()).is_err(), "{refused}");
        }
    }

    #[test]
    fn check_locked_checks_only_the_lockfile() {
        let cmd = run("check", json!({"locked": true, "workspace": "desktop"})).expect("check");
        assert_eq!(cmd.argv, words(&["mek", "tool", "locked"]));
        assert_eq!(cmd.prepare[1], words(&["mek", "tool", "keep-lock", "--", "cargo", "fetch"]));
        assert!(run("check", json!({"locked": true, "packages": ["a"]})).expect_err("refused").contains("packages"));
        assert_eq!(
            argv("check", json!({"target": "wasm32-unknown-unknown", "packages": ["simee-core"]})),
            "cargo check --locked --offline -p simee-core --target wasm32-unknown-unknown"
        );
    }

    #[test]
    fn coverage_runs_each_entry_and_judges_one_report() {
        let got =
            run("coverage", json!({"floor": 72, "runs": [{"features": ["a/b"], "profile": "ci"}, {"packages": ["k"], "ignored": "only"}]}))
                .expect("coverage");
        assert_eq!(
            got.argv,
            vec![
                "mek",
                "tool",
                "coverage",
                "--floor",
                "72",
                "--run",
                r#"["--workspace","--features","a/b","--cargo-profile","ci"]"#,
                "--run",
                r#"["-p","k","--run-ignored","only"]"#
            ]
        );
        assert_eq!(got.limit_secs, COVERAGE_LIMIT_SECS);
        assert!(run("coverage", json!({"floor": 72, "packages": ["a"], "runs": [{}]})).is_err());
        assert!(run("coverage", json!({"floor": 101})).is_err());
        assert!(run("coverage", json!({"floor": 50, "runs": [{"env": {}}]})).is_err());
    }

    #[test]
    fn a_coverage_that_only_compiles_has_every_option_that_changes_the_build() {
        let of = |options: Value| compiles("coverage", options.as_object()).map(|c| c.argv.join(" "));
        let whole = json!({"floor": 72, "features": ["a/b"], "profile": "ci", "filter": "test(x)", "ignored": "only", "threads": 2});
        let argv = r#"mek tool coverage --build-only --run ["--workspace","--features","a/b","--cargo-profile","ci"]"#;
        assert_eq!(of(whole).as_deref(), Some(argv));
        let runs = json!({"floor": 1, "runs": [{"features": ["a/b"], "profile": "ci", "filter": "test(x)"}]});
        assert_eq!(of(runs).as_deref(), Some(argv));
        assert_ne!(of(json!({"floor": 72, "features": ["a/b"]})).as_deref(), Some(argv));
        assert!(compiles("test", json!({}).as_object()).is_none());
        assert!(of(json!({ "floor": 5, "env": { "SCHEMA": "on" } })).is_some());
        assert!(of(json!({ "floor": 5, "env": { "SCHEMA": "/work/src/schema.json" } })).is_none(), "a file that no one compares");
    }

    #[test]
    fn features_compares_what_each_named_function_builds() {
        let got = run(
            "features",
            json!({"runs": [{"function": "lint"}, {"function": "lint", "features": ["simee/hevc"]}, {"function": "docs"}, {"function": "test", "packages": ["a"]}]}),
        )
        .expect("features");
        assert_eq!(
            got.argv,
            vec![
                "mek",
                "tool",
                "features",
                "--run",
                r#"["check","--all-targets","--workspace"]"#,
                "--run",
                r#"["check","--all-targets","--workspace","--features","simee/hevc"]"#,
                "--run",
                r#"["doc","--no-deps","--workspace"]"#,
                "--run",
                r#"["test","--no-run","-p","a"]"#
            ]
        );
        assert!(run("features", json!({"runs": [{"function": "lint"}]})).is_err());
        assert!(run("features", json!({"runs": [{"function": "lint"}, {"function": "fmt"}]})).is_err());
        assert!(run("features", json!({"runs": [{"function": "lint"}, {"function": "lint", "target": "x"}]})).is_err());
    }

    #[test]
    fn rustdoc_runs_each_target_as_data_and_never_takes_a_command() {
        let got = run(
            "rustdoc",
            json!({
                "profile": "ci",
                "packages": ["a", "b"],
                "runs": [
                    {},
                    {"target": "aarch64-apple-darwin", "noDefaultFeatures": true, "cfg": ["simee_no_apple_sdk"], "env": {"LIBSQLITE3_SYS_USE_PKG_CONFIG": "1"}},
                ]
            }),
        )
        .expect("rustdoc");
        assert_eq!(&got.argv[..4], ["mek", "tool", "rustdoc", "--run"]);
        let runs: Vec<Value> =
            got.argv.iter().skip(1).filter(|a| a.starts_with('{')).map(|a| serde_json::from_str(a).expect("json")).collect();
        assert_eq!(runs.len(), 2, "{:?}", got.argv);
        assert_eq!(runs[0]["label"], "the host target --workspace".replace("--workspace", "-p a -p b --profile ci"));
        assert_eq!(
            runs[0]["argv"],
            json!(["cargo", "doc", "--locked", "--offline", "--no-deps", "--keep-going", "-p", "a", "-p", "b", "--profile", "ci"])
        );
        assert_eq!(runs[0]["env"], json!({}));
        assert_eq!(runs[0]["cfg"], json!([]));
        // The tool gives rustdoc the cfgs, as the compiler's rustflags never reach it.
        assert_eq!(runs[1]["cfg"], json!(["simee_no_apple_sdk"]));
        assert_eq!(
            runs[1]["argv"],
            json!([
                "mek",
                "tool",
                "with-cfg",
                "--cfg",
                "simee_no_apple_sdk",
                "--target",
                "aarch64-apple-darwin",
                "--",
                "cargo",
                "doc",
                "--locked",
                "--offline",
                "--no-deps",
                "--keep-going",
                "-p",
                "a",
                "-p",
                "b",
                "--no-default-features",
                "--profile",
                "ci",
                "--target",
                "aarch64-apple-darwin"
            ])
        );
        assert_eq!(runs[1]["env"], json!({"LIBSQLITE3_SYS_USE_PKG_CONFIG": "1"}));
        assert!(got.prepare.contains(&words(&["rustup", "target", "add", "aarch64-apple-darwin"])), "{:?}", got.prepare);
        // RUSTDOCFLAGS and RUSTDOC are the tool's, never the pipeline's.
        assert!(!got.env.contains_key("RUSTDOCFLAGS"));
        assert!(run("rustdoc", json!({"env": {"RUSTDOCFLAGS": "-A warnings"}})).is_err());
        assert!(run("rustdoc", json!({"runs": [{"env": {"RUSTDOC": "x"}}]})).is_err());
        assert!(run("rustdoc", json!({"runs": []})).is_err());
        assert!(run("rustdoc", json!({"runs": [{"when": true}]})).is_err());
        assert!(run("rustdoc", json!({"runs": [{"target": "x86_64-apple-darwin"}]})).is_err());
        let one = run("rustdoc", json!({"target": "wasm32-unknown-unknown"})).expect("one run");
        assert_eq!(one.argv.iter().filter(|a| *a == "--run").count(), 1);
    }

    #[test]
    fn rustdoc_takes_every_crate_of_a_large_workspace_and_refuses_more_than_it_can_name() {
        let crates = |n: usize| -> Vec<String> { (0..n).map(|i| format!("crate-{i}")).collect() };
        let got = run("rustdoc", json!({"packages": crates(512), "runs": [{}, {"target": "aarch64-apple-darwin"}]})).expect("512 crates");
        for given in got.argv.iter().filter(|a| a.starts_with('{')) {
            let given: Value = serde_json::from_str(given).expect("json");
            let argv = given["argv"].as_array().expect("argv");
            assert_eq!(argv.iter().filter(|a| *a == "-p").count(), 512, "none left out");
            assert!(argv.contains(&json!("crate-511")) && !argv.contains(&json!("--workspace")));
        }
        let refused = run("rustdoc", json!({"packages": crates(513)})).expect_err("too many");
        assert_eq!(refused, "rustdoc: `packages` is a list of at most 512 names");
        assert!(run("rustdoc", json!({"runs": [{"packages": crates(513)}]})).is_err());
    }

    #[test]
    fn calls_whose_runs_build_for_different_targets_are_different_kinds() {
        let mac = json!({"runs": [{}, {"target": "aarch64-apple-darwin", "packages": ["a"]}]});
        assert_eq!(kind("rustdoc", &mac), r#"rustdoc {"runs":[{},{"target":"aarch64-apple-darwin"}]}"#);
        assert_ne!(kind("rustdoc", &mac), kind("rustdoc", &json!({"runs": [{}, {"target": "wasm32-unknown-unknown"}]})));
        // The same build, whatever each run picks from it.
        assert_eq!(kind("rustdoc", &mac), kind("rustdoc", &json!({"runs": [{"packages": ["b"]}, {"target": "aarch64-apple-darwin"}]})));
        assert_eq!(kind("coverage", &json!({"floor": 80, "runs": [{"filter": "x"}, {"threads": 1}]})), "coverage");
    }

    #[test]
    fn rustdoc_shares_one_build_for_features() {
        let got = run("features", json!({"runs": [{"function": "docs"}, {"function": "rustdoc", "packages": ["a"]}]})).expect("features");
        assert!(got.argv.contains(&r#"["doc","--no-deps","-p","a"]"#.to_owned()), "{:?}", got.argv);
    }

    #[test]
    fn docs_deny_warnings_through_rustdoc() {
        let cmd = run("docs", json!({"features": "all"})).expect("docs");
        assert_eq!(cmd.argv.join(" "), "cargo doc --locked --offline --no-deps --workspace --all-features");
        assert_eq!(cmd.env.get("RUSTDOCFLAGS").map(String::as_str), Some("-D warnings"));
    }

    #[test]
    fn docs_gives_rustdoc_the_cfgs_and_not_only_the_compiler() {
        let cmd = run("docs", json!({"cfg": ["a", "b_c"]})).expect("docs");
        assert_eq!(cmd.env.get("RUSTDOCFLAGS").map(String::as_str), Some("-D warnings --cfg a --cfg b_c"));
        assert_eq!(
            cmd.argv.join(" "),
            "mek tool with-cfg --cfg a --cfg b_c -- cargo doc --locked --offline --no-deps --workspace",
            "the compiler has them too"
        );
        assert!(run("docs", json!({"cfg": ["a b"]})).is_err());
    }

    #[test]
    fn verify_runs_the_check_it_names() {
        let tla = run("verify", json!({"check": "tla"})).expect("tla");
        assert_eq!((tla.argv.join(" ").as_str(), tla.prepare.len()), ("mek tool tla", 0), "no toolchain to fetch");
        let loom = run("verify", json!({"check": "loom"})).expect("loom");
        assert_eq!(loom.argv.join(" "), "mek tool loom");
        assert_eq!(loom.prepare, [rustup_show(), fetch_locked()]);
        for refused in [json!({}), json!({"check": "kani"}), json!({"check": ["tla"]})] {
            assert!(run("verify", refused.clone()).is_err(), "{refused}");
        }
    }

    #[test]
    fn shell_and_python_functions_run_mek_tools() {
        assert_eq!(argv("shellLint", json!({"tools": ["shfmt", "yamllint"]})), "mek tool shell-lint --tool shfmt --tool yamllint");
        assert_eq!(argv("shellTest", json!({"paths": ["scripts/**/test-*.sh"]})), "mek tool shell-test scripts/**/test-*.sh");
        assert_eq!(
            argv("shellTest", json!({"paths": ["t/*.sh"], "exclude": ["t/a.sh"], "excludeFile": "t/out.txt", "firstFile": "t/slow.txt"})),
            "mek tool shell-test --exclude t/a.sh --exclude-file t/out.txt --first-file t/slow.txt t/*.sh"
        );
        assert_eq!(argv("pythonTest", json!({"paths": ["clients/python/tests"]})), "mek tool python-test clients/python/tests");
        assert_eq!(argv("pythonLint", json!({"workspace": "clients/python"})), "mek tool python-lint");
        assert_eq!(argv("pythonLint", json!({"tools": ["ruff", "mypy"]})), "mek tool python-lint --tool ruff --tool mypy");
        assert!(run("pythonLint", json!({"tools": ["black"]})).is_err());
        assert_eq!(argv("format", json!({})), "mek tool fmt");
        assert_eq!(argv("goFormat", json!({"workspace": "clients/go"})), "mek tool go-format");
        assert_eq!(argv("goTest", json!({"workspace": "clients/go"})), "mek tool go-test");
        assert_eq!(kind("test", &json!({"packages": ["a"], "filter": "x"})), "test");
        assert_eq!(kind("test", &json!({"packages": ["b"]})), kind("test", &json!({"packages": ["a"]})), "shards are one kind");
        assert_eq!(kind("lint", &json!({"target": "wasm32-unknown-unknown", "when": true})), r#"lint {"target":"wasm32-unknown-unknown"}"#);
        assert_ne!(kind("lint", &json!({"features": ["tls"]})), kind("lint", &json!({})));
        assert_eq!(argv("format", json!({"files": ["desktop/src/main.rs"]})), "rustfmt --check --edition 2024 desktop/src/main.rs");
        assert!(run("shellLint", json!({"tools": ["bash"]})).is_err());
    }

    fn clippy(options: Value) -> Command {
        run("clippy", options).expect("clippy")
    }

    #[test]
    fn clippy_runs_every_set_in_one_command_and_names_the_crates() {
        let cmd = clippy(json!({
            "packages": ["simee-core", "simee"],
            "sets": [
                {"name": "linux", "profile": "ci"},
                {"name": "codecs", "profile": "ci", "features": ["simee/openh264", "simee/hevc"]},
            ],
        }));
        assert_eq!(&cmd.argv[..5], ["mek", "tool", "clippy", "--stamp", "CARGO_HOME"]);
        let sets: Vec<Value> =
            cmd.argv.windows(2).filter(|w| w[0] == "--set").map(|w| serde_json::from_str(&w[1]).expect("json")).collect();
        assert_eq!(
            sets,
            [
                json!({"name": "linux", "args": ["--profile", "ci"], "cfg": [], "env": {}, "workspace": "", "exhaustive": false}),
                json!({"name": "codecs", "args": ["--features", "simee/openh264,simee/hevc", "--profile", "ci"], "cfg": [], "env": {}, "workspace": "", "exhaustive": false}),
            ]
        );
        assert_eq!(cmd.argv[cmd.argv.len() - 4..], ["--package", "simee-core", "--package", "simee"]);
        assert_eq!(cmd.prepare.len(), 2, "the toolchain and the lockfile: {:?}", cmd.prepare);
        assert!(!cmd.argv.iter().any(|a| a == "--workspace"), "the tool picks the crates");
    }

    #[test]
    fn clippy_prepares_each_target_workspace_and_the_windows_sdk() {
        let cmd = clippy(json!({"sets": [
            {"name": "mac", "target": "aarch64-apple-darwin", "noDefaultFeatures": true, "cfg": ["no_sdk"], "env": {"PKG": "1"}},
            {"name": "desktop", "target": "aarch64-apple-darwin", "workspace": "desktop"},
            {"name": "windows", "target": "x86_64-pc-windows-msvc", "exhaustive": true},
        ]}));
        let prepare: Vec<String> = cmd.prepare.iter().map(|p| p.join(" ")).collect();
        assert_eq!(prepare.iter().filter(|p| p.starts_with("rustup target add")).count(), 2, "{prepare:?}");
        assert!(prepare.contains(&"rustup target add aarch64-apple-darwin".to_owned()));
        assert!(prepare.contains(&"cargo xwin cache xwin".to_owned()));
        assert!(prepare.iter().any(|p| p.contains("--key desktop/Cargo.lock") && p.ends_with("desktop")), "{prepare:?}");
        assert_eq!(cmd.env.get("XWIN_ACCEPT_LICENSE").map(String::as_str), Some("1"));
        assert_eq!(cmd.env.get("XWIN_ARCH").map(String::as_str), Some("x86_64"));
        let text = cmd.argv.join(" ");
        assert!(
            text.contains(r#""program":["cargo","xwin"]"#)
                && text.contains(r#""env":{"PKG":"1"}"#)
                && text.contains(r#""exhaustive":true"#),
            "{text}"
        );
        assert!(!cmd.env.contains_key("PKG"), "a set's environment is the set's, not the job's");
    }

    #[test]
    fn clippy_refuses_what_isnt_a_set_or_a_crate() {
        let refused = [
            json!({}),
            json!({"sets": []}),
            json!({"sets": [{}]}),
            json!({"sets": [{"name": "a"}, {"name": "a"}]}),
            json!({"sets": [{"name": "a b"}]}),
            json!({"sets": [{"name": "a", "version": "1"}]}),
            json!({"sets": [{"name": "a", "target": "riscv64gc-unknown-linux-gnu"}]}),
            json!({"sets": [{"name": "a", "workspace": "../x"}]}),
            json!({"sets": [{"name": "a", "env": {"RUSTFLAGS": "-C x"}}]}),
            json!({"sets": [{"name": "a", "cfg": ["a=\"b\""]}]}),
            json!({"sets": [{"name": "a", "exhaustive": "yes"}]}),
            json!({"sets": [{"name": "a"}], "packages": []}),
            json!({"sets": [{"name": "a"}], "packages": ["--config=x"]}),
            json!({"sets": (0..9).map(|n| json!({"name": format!("s{n}")})).collect::<Vec<_>>()}),
        ];
        for options in refused {
            assert!(run("clippy", options.clone()).is_err(), "{options}");
        }
    }

    /// `when: p.reach.crates.length > 0` skips the call, whose options are checked all the same.
    #[test]
    fn clippy_takes_no_crates_only_when_it_is_skipped() {
        let of = |when: bool| run("clippy", json!({"sets": [{"name": "a"}], "packages": [], "when": when}));
        assert!(of(false).is_ok());
        assert!(of(true).expect_err("refused").contains("`packages` is empty"));
    }

    #[test]
    fn options_that_could_be_commands_urls_or_escapes_are_refused() {
        let refused = [
            ("test", json!({"features": ["a b"]})),
            ("test", json!({"features": "some"})),
            ("test", json!({"packages": ["--config=x"]})),
            ("test", json!({"profile": "ci --config x"})),
            ("test", json!({"threads": 0})),
            ("test", json!({"threads": 65})),
            ("test", json!({"ignored": "yes"})),
            ("test", json!({"filter": "a\nb"})),
            ("test", json!({"env": {"PATH": "/x"}})),
            ("test", json!({"env": {"RUSTFLAGS": "-C x"}})),
            ("test", json!({"env": {"CARGO_HOME": "/x"}})),
            ("test", json!({"env": {"lower": "x"}})),
            ("test", json!({"env": {"Path": "/x"}})),
            ("test", json!({"env": {"Cargo_home": "/x"}})),
            ("test", json!({"env": {"PROXY": "http://x"}})),
            ("lint", json!({"target": "riscv64gc-unknown-linux-gnu"})),
            ("lint", json!({"cfg": ["a=\"b\""]})),
            ("shellTest", json!({"paths": ["../x.sh"]})),
            ("shellTest", json!({"paths": ["/etc/x"]})),
            ("shellTest", json!({"paths": ["a/./b"]})),
            ("shellTest", json!({"firstFile": "../slow.txt"})),
            ("shellTest", json!({"firstFile": "--exclude"})),
            ("shellTest", json!({"excludeFile": ["out.txt"]})),
            ("pythonTest", json!({"paths": ["-c"]})),
            ("format", json!({"files": ["a b.rs"]})),
            ("nope", json!({})),
        ];
        for (function, options) in refused {
            assert!(run(function, options.clone()).is_err(), "{function} {options}");
        }
    }

    #[test]
    fn go_never_downloads_another_go_or_asks_a_server_the_repository_names() {
        let go = command("goTest", None).expect("a command");
        assert_eq!(go.prepare, [words(&["go", "mod", "download"])]);
        assert_eq!(go.env.get("GOTOOLCHAIN").map(String::as_str), Some("local"));
        assert_eq!(go.env.get("GOPROXY").map(String::as_str), Some("https://proxy.golang.org"), "no `direct`");
        for refused in [json!({"env": {"GOFLAGS": "-x"}}), json!({"packages": ["./..."]})] {
            assert!(options_refused("goTest", &refused), "{refused}");
        }
    }

    /// Whether `function` has no such option: `MACHINE` is what a call's options are checked against.
    fn options_refused(function: &str, options: &Value) -> bool {
        let known = MACHINE.iter().find(|(name, _)| *name == function).map_or(&[][..], |(_, options)| *options);
        options.as_object().is_some_and(|o| o.keys().all(|key| !known.contains(&key.as_str())))
    }

    #[test]
    fn a_check_with_an_answer_to_reuse_ends_before_any_that_runs_code_of_the_repository() {
        let last = NEUTRAL.iter().map(|f| stage(f)).max().expect("some");
        for f in ["check", "features", "goTest", "pythonLint", "pythonTest"] {
            assert!(stage(f) > last && !is_neutral(f), "{f}");
        }
    }

    #[test]
    fn only_builds_take_a_warm_slot() {
        for f in WARM {
            assert!(is_machine(f), "{f}");
        }
        for f in ["format", "goFormat", "goTest", "shellLint", "pythonLint", "pythonTest", "plan"] {
            assert!(!warms(f), "{f}");
        }
        assert!(warms("lint") && warms("test") && warms("bazel"));
        for f in ROOMY {
            assert!(warms(f), "{f} waits for a slot, so it must be able to take one");
        }
        assert!(needs_room("bazel") && !needs_room("test"), "cargo fits a clean machine; it doesn't wait");
        for f in GIT {
            assert!(is_machine(f) && !warms(f), "{f} reads git, which every machine has: it holds no slot");
        }
        assert!(needs_git("shellTest") && !needs_git("shellLint"), "shellcheck reads files, not git");
        let target = |f: &str, o: Value| command(f, o.as_object()).expect("a command").env.get("CARGO_TARGET_DIR").cloned();
        assert_eq!(target("shellTest", json!({})), None, "no slot, so nothing to unset");
        assert_eq!(target("lint", json!({})), None, "a build keeps the slot's");
    }

    #[test]
    fn every_option_a_function_names_is_one_it_reads() {
        // Each option in MACHINE changes the command for some value, so none is listed and then ignored.
        let samples: &[(&str, Value)] = &[
            ("cfg", json!(["x"])),
            ("check", json!("loom")),
            ("command", json!("test")),
            ("configs", json!(["ci"])),
            ("env", json!({"X": "1"})),
            ("exclude", json!(["t/skip.sh"])),
            ("excludeFile", json!("t/out.txt")),
            ("features", json!(["f"])),
            ("files", json!(["a.rs"])),
            ("filter", json!("test(a)")),
            ("firstFile", json!("t/slow.txt")),
            ("ignored", json!("only")),
            ("incremental", json!(true)),
            ("locked", json!(true)),
            ("noDefaultFeatures", json!(true)),
            ("packages", json!(["p"])),
            ("partition", json!("1/2")),
            ("paths", json!(["t"])),
            ("profile", json!("ci")),
            ("runs", json!([{"packages": ["p"]}])),
            ("sdk", json!(["platforms;android-37.1"])),
            ("package", json!("q")),
            ("checks", json!(["test(a)"])),
            ("featureRuns", json!([{"function": "lint"}, {"function": "docs"}])),
            ("clippySets", json!([{"name": "a"}, {"name": "b", "target": "aarch64-apple-darwin"}])),
            ("target", json!("wasm32-unknown-unknown")),
            ("targets", json!(["//b"])),
            ("dir", json!("db/migrations")),
            ("threads", json!(4)),
            ("tools", json!(["shfmt"])),
            ("textTools", json!(["typos"])),
            ("pythonTools", json!(["mypy"])),
            ("workspace", json!("w")),
            ("xwin", json!(false)),
        ];
        for (function, options) in MACHINE {
            for option in *options {
                if *option == "workspace" || *option == "floor" || *option == "archive" {
                    // The spec's directory, coverage's one required option, and the choice of `archived` over `command`.
                    continue;
                }
                let base = if *function == "coverage" {
                    json!({"floor": 1})
                } else if *function == "pgmigLint" {
                    json!({"dir": "m"})
                } else if *function == "pythonTest" {
                    json!({"paths": ["u"]})
                } else if *function == "bazel" {
                    json!({"targets": ["//a"]})
                } else if *function == "releaseCheck" {
                    json!({"package": "p"})
                } else if *function == "verify" {
                    json!({"check": "tla"})
                } else {
                    json!({})
                };
                let sample_name = match (*function, *option) {
                    ("features", "runs") => "featureRuns",
                    ("clippy", "sets") => "clippySets",
                    ("textLint", "tools") => "textTools",
                    ("pythonLint", "tools") => "pythonTools",
                    _ => option,
                };
                let base = match *function {
                    "features" => json!({"runs": [{"function": "lint"}, {"function": "check"}]}),
                    "clippy" => json!({"sets": [{"name": "a"}]}),
                    // Of Windows' target only.
                    _ if *option == "xwin" => json!({"target": XWIN}),
                    _ => base,
                };
                let (_, sample) = samples.iter().find(|(name, _)| *name == sample_name).expect("a sample for every option");
                let mut with = base.clone();
                with[*option] = sample.clone();
                let (a, b) =
                    (run(function, base).expect("base"), run(function, with.clone()).unwrap_or_else(|e| panic!("{function} {with}: {e}")));
                assert_ne!(a, b, "{function}: `{option}` changes nothing");
            }
        }
    }
}
