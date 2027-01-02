//! Dependencies main compiled, as `mek job` saves and restores them (docs/machines.md, "Compiled dependencies";
//! `mek_machines::built`). They come beside the source and the fetch phase, into a directory of their own, and become
//! `target/` just before the command, when this job's compiler, environment and files are known to be those they were made
//! with. What cargo makes of them is in the log: how many crates it compiled that aren't the repository's own.

#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use mek_machines::built::{Counts, Files, MADE, Machine, Made, Manifest, NO_SET, PARTS, PartOf, blob_id, compiled, counts, cpu, sha256};
use mek_machines::job::{Ending, Spec};
use mek_machines::plain_tar::Seen;

use super::beside::{Stop, Whole, hashed, only_files, unpack_into};
use super::fetching::{CRATES_MANIFEST, config, heard, listen, mb, put, read_manifest, say};
use super::{Tools, environment, make_private, remove_any};

/// How long a set may take, from the start of its download: this and [`SLOWEST`]'s time for its bytes. One that takes longer
/// costs more than it saves.
const START: Duration = Duration::from_secs(4);

/// Bytes a second, all parts together. mek's caches came at 31 MB/s and more on its machines (2027-01-02, the log lines of
/// 133 checks).
const SLOWEST: u64 = 20_000_000;

/// curl's limits for main's upload, which only its own job waits for.
const PUT: &str = "connect-timeout = 5\nspeed-limit = 1000000\nspeed-time = 10\nmax-time = 120\nretry = 0\n";

/// How deep below `target/` a profile's directory is: `llvm-cov-target/<triple>/<profile>`.
const DEPTH: usize = 3;

/// A set on its way.
pub(super) struct Coming {
    /// Beside the job's directory, whose owner changes meanwhile, and on its disk: `target/` is moved.
    dir: PathBuf,
    stop: Stop,
    task: tokio::task::JoinHandle<anyhow::Result<Came>>,
}

struct Came {
    set: Manifest,
    took: Duration,
}

/// Starts to download and unpack the set that `spec` asks for, beside the job's directory, which its home is in.
pub(super) fn coming(spec: &Spec, t: &Tools<'_>) -> Option<Coming> {
    let level = spec.fetch.built.as_ref()?.get.clone()?;
    let (dir, stop, scratch) = (t.home.parent()?.with_extension("built"), Stop::default(), t.scratch.join("built"));
    let (as_job, tar) = (t.host.switches_user(), t.host.unpacker());
    let (to, stopped) = (dir.clone(), stop.clone());
    let task = tokio::task::spawn_blocking(move || {
        let began = Instant::now();
        make_private(&scratch)?;
        let text = read_manifest(&level.manifest, &scratch, CRATES_MANIFEST).map_err(|e| anyhow::anyhow!("the manifest: {e}"))?;
        let set = Manifest::read(&text).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(set.parts.len() <= level.parts.len(), "the manifest names parts that have no URL");
        remove_any(&to)?;
        // The job's user alone can open it.
        make_private(&to)?;
        if as_job {
            super::chown_one(&to)?;
        }
        let most = START.saturating_add(Duration::from_secs(set.packed().div_ceil(SLOWEST)));
        let (parts, seen) = (set.parts.iter().zip(&level.parts).enumerate(), Seen::default());
        let get = |(n, (part, url)): (usize, (&PartOf, &String))| {
            let config = config(&scratch, &format!("set-{n}"), url)?;
            let limits = ["--connect-timeout", "2", "--max-time", &most.as_secs().to_string(), "--max-filesize", &part.packed.to_string()]
                .map(str::to_owned);
            let got =
                unpack_into(&config, &to, &tar, &limits, Some(Whole { bytes: part.unpacked, sha256: &part.sha256, seen: &seen }), &stopped);
            let _ = std::fs::remove_file(&config);
            let bytes = got.with_context(|| format!("part {n}"))?;
            anyhow::ensure!(bytes == part.packed, "{bytes} bytes of part {n} came, not the manifest's {}", part.packed);
            Ok(())
        };
        let ended = std::thread::scope(|scope| {
            let running: Vec<_> = parts
                .map(|part| {
                    let (get, stopped) = (&get, &stopped);
                    scope.spawn(move || get(part).inspect_err(|_| stopped.now()))
                })
                .collect();
            let ended = running.into_iter().map(|thread| thread.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a part's thread died"))));
            ended.collect::<Vec<_>>()
        });
        ended.into_iter().collect::<anyhow::Result<()>>()?;
        Ok(Came { set, took: began.elapsed() })
    });
    Some(Coming { dir, stop, task })
}

/// What a job's own set would be made of, once its toolchain is there: for the one it compares with, or the one it saves.
/// `src` is the repository, `dir` the workspace in it.
pub(super) fn made(spec: &Spec, src: &Path, dir: &Path, t: &Tools<'_>) -> anyhow::Result<Made> {
    let image = spec.fetch.built.as_ref().map_or_default(|b| b.image.clone());
    // A job that writes main's level has its own, in its home; no build script leaves it in what it makes for others.
    let env: Vec<_> = environment(&spec.env, t.home, None).into_iter().filter(|(name, _)| name != "TMPDIR").collect();
    anyhow::ensure!(!env.iter().any(|(_, value)| value.contains("native")), "the environment asks for this machine's own processor");
    // What cargo compares is the value, not the file it names.
    let inside = src.to_string_lossy();
    let named = env.iter().find(|(name, value)| name != "CARGO_TARGET_DIR" && value.contains(&*inside));
    anyhow::ensure!(named.is_none(), "{} names a file of the repository", named.map_or("", |(name, _)| name));
    let mut versions = String::new();
    for program in ["rustc", "cargo"] {
        versions.push_str(&version(program, dir, &env, t)?);
    }
    // Neither is there on a Mac, whose sets are only ever taken in a test.
    let host = |path: &str| std::fs::read_to_string(path).or_else(|e| if cfg!(target_os = "linux") { Err(e) } else { Ok(String::new()) });
    let machine = Machine {
        system: sha256(packages(&host("/var/lib/dpkg/status").context("reading the installed packages")?).as_bytes()),
        compiler: sha256(versions.as_bytes()),
        place: sha256(format!("{env:?}\n{}", dir.join("target").display()).as_bytes()),
        cpu: cpu(&host("/proc/cpuinfo").context("reading what the processor can do")?),
        source: source(&t.home.join(".cargo"))?,
    };
    Ok(Made { files: files(src)?, image, machine })
}

/// The packages that `status`, dpkg's own list, has installed, with their versions.
fn packages(status: &str) -> String {
    status.lines().filter(|line| ["Package: ", "Version: ", "Architecture: ", "Status: "].iter().any(|name| line.starts_with(name))).fold(
        String::new(),
        |mut all, line| {
            all.push_str(line);
            all.push('\n');
            all
        },
    )
}

/// Where cargo has the registry's crates from, by the configuration in its `home`, which is mek's own.
fn source(home: &Path) -> anyhow::Result<String> {
    let mut sources = Vec::new();
    for name in ["config", "config.toml"] {
        let config: toml::Table = match std::fs::read_to_string(home.join(name)) {
            Ok(text) => text.parse().with_context(|| format!("reading cargo's own {name}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading cargo's own {name}")),
        };
        sources.extend(config.get("source").map(|source| format!("{source:?}")));
    }
    Ok(if sources.is_empty() { "crates-io".to_owned() } else { sha256(format!("{sources:?}").as_bytes()) })
}

/// A toolchain file that names a toolchain in a directory: the compiler's commit doesn't tell it from others.
fn toolchain(text: &str) -> Result<(), String> {
    let own = text.lines().any(|line| line.trim_start().strip_prefix("path").is_some_and(|rest| rest.trim_start().starts_with('=')));
    if own || text.contains('/') { Err("it names a toolchain by its path".to_owned()) } else { Ok(()) }
}

/// What `program -vV` says, with its commit. It is the job's own program, found and started as the job's command finds it.
#[expect(clippy::disallowed_methods, reason = "twice per job with a set: the compiler's and cargo's version")]
fn version(program: &str, dir: &Path, env: &[(String, String)], t: &Tools<'_>) -> anyhow::Result<String> {
    let (argv, vars) = t.host.as_job(&[program.to_owned(), "-vV".to_owned()]).start(env.to_vec(), t.home)?;
    let (first, args) = argv.split_first().context("no command")?;
    let mut command = Command::new(first);
    command.args(args).current_dir(dir).env_clear().envs(vars).stdin(Stdio::null());
    let out = command.output().with_context(|| format!("starting {program}"))?;
    anyhow::ensure!(out.status.success(), "{program} -vV failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The files of the repository in `src` that count, as git names them. Refused when their configuration could change
/// what is compiled in a way that nothing here sees ([`super::harmless`]).
fn files(src: &Path) -> anyhow::Result<Files> {
    let (mut found, mut todo) = (Vec::new(), vec![src.to_path_buf()]);
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("listing {}", dir.display()))? {
            let entry = entry?;
            let (path, kind) = (entry.path(), entry.file_type()?);
            if kind.is_dir() {
                if entry.file_name() != ".git" {
                    todo.push(path);
                }
                continue;
            }
            let Some(name) = path.strip_prefix(src).ok().and_then(Path::to_str) else { continue };
            let line = counts(name);
            // Git names a link by where it goes, so what is read through it could change unseen.
            anyhow::ensure!(!kind.is_symlink() || (line.is_none() && entry.file_name() != ".cargo"), "{name} is a link");
            let Some(line) = line else { continue };
            let content = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            if line == Counts::Config {
                let text = String::from_utf8_lossy(&content);
                let checked = if name.contains("rust-toolchain") { toolchain(&text) } else { super::harmless::check(&text) };
                checked.map_err(|why| anyhow::anyhow!("{name}: {why}"))?;
            }
            found.push((name.to_owned(), blob_id(&content)));
        }
    }
    Ok(Files::of(found))
}

impl Coming {
    /// Makes the set `target/` of the workspace `dir`, if it is what this job (`mine`) would have compiled, and says so in
    /// the log. Nothing of a set that isn't taken stays in the way.
    ///
    /// # Errors
    /// Why it isn't, with [`NO_SET`] first.
    pub(super) async fn take(self, mine: anyhow::Result<Made>, dir: &Path, t: &Tools<'_>) -> anyhow::Result<()> {
        let Coming { dir: at, stop: _, task } = self;
        let waiting = Instant::now();
        let came = task.await;
        let waited = waiting.elapsed();
        let taken = async {
            let came = came??;
            let differs = mine?.differs(&came.set.made);
            anyhow::ensure!(differs.is_empty(), "main's is for another: {}", differs.join(", "));
            place(&at, &came.set, dir)?;
            Ok(came)
        };
        let taken: anyhow::Result<Came> = taken.await;
        let _ = remove_any(&at);
        let came = taken.map_err(|e| anyhow::anyhow!("{NO_SET}: {e:#}"))?;
        let line = format!(
            "mek job: main's compiled dependencies are in target/: {} in {} parts in {} ms beside the source and the fetch phase, {} ms of them waited for\n",
            mb(came.set.packed()),
            came.set.parts.len(),
            came.took.as_millis(),
            waited.as_millis()
        );
        say(t, line).await;
        Ok(())
    }

    /// Ends what still runs, for a job that won't use it.
    pub(super) async fn drop(self) {
        self.stop.now();
        let _ = self.task.await;
        let _ = remove_any(&self.dir);
    }
}

/// Moves what came in `at` to `dir/target`. It holds [`MADE`] of every part, as the manifest has it, and what cargo built of dependencies
/// that `dir`'s `Cargo.lock` names, in plain files, and nothing else.
fn place(at: &Path, set: &Manifest, dir: &Path) -> anyhow::Result<()> {
    only_files(at)?;
    for n in 0..set.parts.len() {
        let said = at.join(format!("{MADE}{n}"));
        let text = std::fs::read_to_string(&said).with_context(|| format!("part {n} doesn't say what it is of"))?;
        anyhow::ensure!(text == set.of(), "part {n} is another set's");
        std::fs::remove_file(&said)?;
    }
    let (from, to) = (at.join("target"), dir.join("target"));
    let known = dependencies(&from, &dir.join("Cargo.lock"))?;
    anyhow::ensure!(!known.is_empty(), "nothing is in it");
    let mut todo = vec![at.to_path_buf()];
    while let Some(next) = todo.pop() {
        if known.contains(&next) {
            continue;
        }
        anyhow::ensure!(next.is_dir(), "{} isn't a dependency's", next.display());
        for entry in std::fs::read_dir(&next)? {
            todo.push(entry?.path());
        }
    }
    anyhow::ensure!(std::fs::symlink_metadata(&to).is_err(), "the repository has a target/ of its own");
    std::fs::rename(&from, &to).with_context(|| format!("moving it to {}", to.display()))
}

/// The packages that `lock`, a `Cargo.lock`, takes from a registry or from git. A name that one of the repository's own
/// packages (or one at another path) has too isn't among them.
fn named(lock: &Path) -> anyhow::Result<BTreeSet<String>> {
    let lock: toml::Table = std::fs::read_to_string(lock).context("reading Cargo.lock")?.parse().context("reading Cargo.lock")?;
    let (mut from, mut own) = (BTreeSet::new(), BTreeSet::new());
    for package in lock.get("package").and_then(toml::Value::as_array).into_iter().flatten() {
        let Some(name) = package.get("name").and_then(toml::Value::as_str) else { continue };
        if package.get("source").is_some() {
            from.insert(name.to_owned())
        } else {
            own.insert(name.to_owned())
        };
    }
    Ok(from.difference(&own).cloned().collect())
}

/// What cargo built in `target` of the packages that `lock` takes from elsewhere, and only that: no crate of the
/// repository, no incremental state, no finished program. Cargo keeps them since 1.101 as
/// `<profile>/build/<package>/<hash>/`, and before as `<name>-<hash>` in three directories of a profile's.
fn dependencies(target: &Path, lock: &Path) -> anyhow::Result<BTreeSet<PathBuf>> {
    let names = named(lock)?;
    let mut found = BTreeSet::new();
    for profile in profiles(target)? {
        let old = profile.join(".fingerprint");
        if !old.is_dir() {
            found.extend(listed(&profile.join("build"))?.into_iter().filter(|(name, _)| names.contains(name)).map(|(_, path)| path));
            continue;
        }
        let of_dependency = |name: &str| unit(name).filter(|(package, _)| names.contains(*package)).map(|(_, hash)| hash.to_owned());
        let mut hashes = BTreeSet::new();
        for (name, path) in listed(&old)?.into_iter().chain(listed(&profile.join("build"))?) {
            if let Some(hash) = of_dependency(&name) {
                hashes.insert(hash);
                found.insert(path);
            }
        }
        // By the hash, which is the unit's in all three: a file here has the crate's name, which needn't be the package's.
        for (name, path) in listed(&profile.join("deps"))? {
            let stem = name.split('.').next().unwrap_or_default();
            if unit(stem).is_some_and(|(_, hash)| hashes.contains(hash)) {
                found.insert(path);
            }
        }
    }
    Ok(found)
}

/// `<name>-<hash>` as its two halves.
fn unit(name: &str) -> Option<(&str, &str)> {
    name.rsplit_once('-').filter(|(_, hash)| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The directories below `target` that cargo builds a profile in.
fn profiles(target: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let (mut found, mut todo) = (Vec::new(), vec![(target.to_path_buf(), 0usize)]);
    while let Some((dir, depth)) = todo.pop() {
        if depth > 0 && is_dir(&dir.join("build")) {
            found.push(dir);
        } else if depth < DEPTH {
            todo.extend(listed(&dir)?.into_iter().filter(|(_, path)| is_dir(path)).map(|(_, path)| (path, depth.saturating_add(1))));
        }
    }
    Ok(found)
}

/// Whether `path` is a directory and no link to one.
fn is_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// The names and paths in `dir`; none when it isn't there.
fn listed(dir: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
    };
    let named = |entry: std::io::Result<std::fs::DirEntry>| Ok(entry.map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))?);
    entries.map(named).collect()
}

/// Saves what the command compiled of the dependencies of the workspace `dir`, as the set `made`, if the command passed. Nothing here fails the
/// job: without the set a later one compiles as before.
pub(super) async fn save(spec: &Spec, ending: Ending, made: Option<anyhow::Result<Made>>, dir: &Path, t: &Tools<'_>) {
    let level = spec.fetch.built.as_ref().and_then(|b| b.put.as_ref()).filter(|_| ending == Ending::Passed);
    let (Some(level), Some(made)) = (level, made) else { return };
    t.host.end_job_processes();
    let (began, pack) = (Instant::now(), t.scratch.join("built-pack"));
    let saved = made.and_then(|made| {
        // A slot's `target/` has what pull requests' jobs left: mek gives such a job no slot.
        anyhow::ensure!(super::job_cache().is_none(), "this machine keeps its builds");
        make_private(t.scratch)?;
        remove_any(&pack)?;
        make_private(&pack)?;
        let (set, files) = pack_set(dir, Manifest { made, by: spec.id.clone(), parts: Vec::new() }, &pack)?;
        set.fits().map_err(anyhow::Error::msg)?;
        anyhow::ensure!(files.len() <= level.parts.len(), "more parts than URLs");
        let manifest = pack.join("manifest");
        // The parts take the place of those that main's manifest names. Should this job end before it writes its own, there
        // is no set, which main sees and makes again: parts that their manifest doesn't fit look whole to main.
        std::fs::write(&manifest, "none\n")?;
        sent_one(&level.manifest, &manifest)?;
        let sent = std::thread::scope(|scope| {
            let sending: Vec<_> = files.iter().zip(&level.parts).map(|(file, url)| scope.spawn(move || sent_one(url, file))).collect();
            let sent = sending.into_iter().map(|thread| thread.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a part's thread died"))));
            sent.collect::<Vec<_>>()
        });
        sent.into_iter().collect::<anyhow::Result<()>>()?;
        std::fs::write(&manifest, set.text())?;
        sent_one(&level.manifest, &manifest)?;
        Ok((set.packed(), set.parts.len()))
    });
    let _ = remove_any(&pack);
    let line = match saved {
        Ok((bytes, n)) => {
            format!("mek job: compiled dependencies saved: {} in {n} parts in {} ms\n", mb(bytes), began.elapsed().as_millis())
        }
        Err(e) => format!("mek job: compiled dependencies not saved: {e:#}\n"),
    };
    say(t, line).await;
}

/// Puts one file, with curl's files in a directory of its own, as others are put at the same time.
fn sent_one(url: &str, file: &Path) -> anyhow::Result<()> {
    let scratch = file.with_extension("put");
    make_private(&scratch)?;
    put(url, file, &scratch, PUT).with_context(|| format!("putting {}", file.file_name().unwrap_or_default().to_string_lossy()))
}

/// Packs the dependencies in `dir/target` into files in `pack`, each of about the same size and with its own [`MADE`], and
/// answers `set` with them as its parts.
fn pack_set(dir: &Path, mut set: Manifest, pack: &Path) -> anyhow::Result<(Manifest, Vec<PathBuf>)> {
    let mut kept = Vec::new();
    for path in dependencies(&dir.join("target"), &dir.join("Cargo.lock"))? {
        // One with a link in it is compiled again, and what is above it: a set has plain files only.
        if let Some(bytes) = single(&path)? {
            kept.push((bytes, path.strip_prefix(dir)?.to_path_buf()));
        }
    }
    anyhow::ensure!(!kept.is_empty(), "the command compiled no dependency");
    kept.sort_by(|a, b| b.cmp(a));
    let mut shares: Vec<(u64, Vec<PathBuf>)> = vec![(0, Vec::new()); PARTS.min(kept.len())];
    for (bytes, path) in kept {
        let least = shares.iter_mut().min_by_key(|(bytes, _)| *bytes).context("no part")?;
        least.0 = least.0.saturating_add(bytes);
        least.1.push(path);
    }
    let of = set.of();
    let packed = std::thread::scope(|scope| {
        let running: Vec<_> = shares
            .into_iter()
            .enumerate()
            .map(|(n, (_, paths))| {
                let of = &of;
                scope.spawn(move || pack_part(dir, &format!("{MADE}{n}"), of, &paths, pack))
            })
            .collect();
        running.into_iter().map(|t| t.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a part's thread died")))).collect::<Vec<_>>()
    });
    let (parts, files) = packed.into_iter().collect::<anyhow::Result<Vec<_>>>()?.into_iter().unzip();
    set.parts = parts;
    Ok((set, files))
}

/// Packs `paths` of `dir` and a file `said` with the text `of` into a file in `pack`. Times go with their fractions of a
/// second (tar's pax format), as cargo compares them.
#[expect(clippy::disallowed_methods, reason = "once per part of a saved set: tar and zstd pack it")]
fn pack_part(dir: &Path, said: &str, of: &str, paths: &[PathBuf], pack: &Path) -> anyhow::Result<(PartOf, PathBuf)> {
    // Beside what it goes with, as the two tars there are agree on no order of options that takes files from two places.
    // `create_new`: the command could have left a link of this name.
    let beside = dir.join(said);
    let file = std::fs::File::options().write(true).create_new(true).open(&beside);
    file.and_then(|mut file| file.write_all(of.as_bytes())).with_context(|| format!("writing {}", beside.display()))?;
    let (archive, list) = (pack.join(format!("{said}.tar.zst")), pack.join(format!("{said}.list")));
    // A list and not arguments: there can be thousands. Every name is cargo's own, with no line's end in it.
    let names: Vec<_> = paths.iter().map(|path| path.to_str().context("a name that isn't text")).collect::<anyhow::Result<_>>()?;
    std::fs::write(&list, format!("{said}\n{}\n", names.join("\n")))?;
    let mut tar = Command::new(super::own("tar"))
        .args(["--format=pax", "-cf", "-", "-C"])
        .arg(dir)
        .arg("-T")
        .arg(&list)
        // macOS's tar adds files of its own without this.
        .env("COPYFILE_DISABLE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting tar")?;
    let heard_tar = listen(tar.stderr.take());
    let mut zstd = Command::new(super::own("zstd"))
        .args(["-3", "-q", "-c"])
        .stdin(Stdio::piped())
        .stdout(std::fs::File::create(&archive)?)
        .stderr(Stdio::piped())
        .spawn()
        .context("starting zstd")?;
    let heard_zstd = listen(zstd.stderr.take());
    let (mut from, mut to) = (tar.stdout.take().context("tar's stdout")?, zstd.stdin.take().context("zstd's stdin")?);
    let copied = hashed(&mut from, &mut to);
    drop((from, to));
    let (tar, zstd) = (tar.wait()?, zstd.wait()?);
    anyhow::ensure!(tar.success(), "tar failed: {}", heard(heard_tar));
    anyhow::ensure!(zstd.success(), "zstd failed: {}", heard(heard_zstd));
    let (unpacked, sha256) = copied?;
    std::fs::remove_file(&beside)?;
    Ok((PartOf { packed: std::fs::metadata(&archive)?.len(), unpacked, sha256 }, archive))
}

/// Gives every file at and below `path` one name only, as cargo gives a build script two; all there are files and
/// directories, as their size together; `None` when one is something else.
fn single(path: &Path) -> anyhow::Result<Option<u64>> {
    let mut bytes = 0u64;
    let mut todo = vec![path.to_path_buf()];
    while let Some(path) = todo.pop() {
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            todo.extend(listed(&path)?.into_iter().map(|(_, path)| path));
        } else if !meta.is_file() {
            return Ok(None);
        } else {
            bytes = bytes.saturating_add(meta.len());
        }
        if meta.is_file() && super::beside::is_linked(&meta) {
            let copy = path.with_extension("mek-copy");
            std::fs::copy(&path, &copy)?;
            std::fs::File::options().write(true).open(&copy)?.set_modified(meta.modified()?)?;
            std::fs::rename(&copy, &path)?;
        }
    }
    Ok(Some(bytes))
}

/// How many crates cargo compiled that aren't the repository's own, counted in its messages as they come.
#[derive(Default)]
pub(super) struct Count {
    line: Vec<u8>,
    elsewhere: usize,
}

/// More of a line than says what cargo compiles.
const LINE: usize = 512;

impl Count {
    pub(super) fn heard(&mut self, mut piece: &[u8]) {
        while let Some((byte, rest)) = piece.split_first() {
            piece = rest;
            if *byte == b'\n' {
                if compiled(&String::from_utf8_lossy(&self.line)).is_some_and(|c| !c.own) {
                    self.elsewhere = self.elsewhere.saturating_add(1);
                }
                self.line.clear();
            } else if self.line.len() < LINE {
                self.line.push(*byte);
            }
        }
    }

    pub(super) fn elsewhere(&self) -> usize {
        self.elsewhere
    }
}

/// The line of the log that says it, for a job that saves or takes a set: 0 with a set that cargo took whole.
pub(super) fn compiled_line(spec: &Spec, elsewhere: usize) -> Option<String> {
    spec.fetch.built.is_some().then(|| format!("mek job: cargo compiled {elsewhere} crates that aren't the repository's own\n"))
}

#[cfg(test)]
mod tests {
    use mek_testkit::Scratch;

    use super::*;

    const LOCK: &str = "version = 4\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\n\
                        [[package]]\nname = \"two-names\"\nversion = \"1.0.0\"\nsource = \"git+x\"\n\
                        [[package]]\nname = \"app\"\nversion = \"1.0.0\"\n\
                        [[package]]\nname = \"patched\"\nversion = \"1.0.0\"\n\
                        [[package]]\nname = \"both\"\nversion = \"1.0.0\"\nsource = \"registry+x\"\n\
                        [[package]]\nname = \"both\"\nversion = \"2.0.0\"\n";

    /// What of `files`, below a `target/`, is kept.
    fn kept(name: &str, files: &[&str]) -> Vec<String> {
        let scratch = Scratch::new(name);
        for file in files {
            let path = scratch.join("target").join(file);
            std::fs::create_dir_all(path.parent().expect("a directory")).expect("dirs");
            std::fs::write(path, "x").expect("a file");
        }
        std::fs::write(scratch.join("Cargo.lock"), LOCK).expect("a lockfile");
        let found = dependencies(&scratch.join("target"), &scratch.join("Cargo.lock")).expect("found");
        found.iter().map(|path| path.strip_prefix(scratch.join("target")).expect("below it").display().to_string()).collect()
    }

    /// Since cargo 1.101: a directory for each package. Coverage's `target/` is one deeper.
    #[test]
    fn only_dependencies_are_kept_of_cargos_newer_layout() {
        let files = [
            "llvm-cov-target/debug/build/serde/0123456789abcdef/out/libserde.rlib",
            "llvm-cov-target/debug/build/app/0123456789abcdef/out/app",
            "llvm-cov-target/debug/build/patched/0123456789abcdef/out/libpatched.rlib",
            "llvm-cov-target/debug/build/both/0123456789abcdef/out/libboth.rlib",
            "llvm-cov-target/debug/incremental/serde-1/x",
            "llvm-cov-target/debug/app",
            "llvm-cov-target/x.profraw",
            "ci/build/two-names/0123456789abcdef/fingerprint/lib",
        ];
        assert_eq!(kept("built-newer", &files), ["ci/build/two-names", "llvm-cov-target/debug/build/serde"]);
    }

    /// Before: three directories, and a crate's file has its crate's name, which needn't be its package's.
    #[test]
    fn only_dependencies_are_kept_of_cargos_older_layout() {
        let files = [
            "ci/.fingerprint/serde-00000000000000aa/lib-serde",
            "ci/.fingerprint/two-names-00000000000000bb/lib-other",
            "ci/.fingerprint/app-00000000000000cc/bin-app",
            "ci/build/serde-00000000000000dd/out/x",
            "ci/build/app-00000000000000ee/out/x",
            "ci/deps/libserde-00000000000000aa.rlib",
            "ci/deps/other-00000000000000bb.d",
            "ci/deps/app-00000000000000cc",
            "ci/deps/serde-notahash.d",
            "ci/app",
        ];
        let all = [
            "ci/.fingerprint/serde-00000000000000aa",
            "ci/.fingerprint/two-names-00000000000000bb",
            "ci/build/serde-00000000000000dd",
            "ci/deps/libserde-00000000000000aa.rlib",
            "ci/deps/other-00000000000000bb.d",
        ];
        assert_eq!(kept("built-older", &files), all);
    }

    /// The job's variables are for its compiler alone, not for what makes it the job's user.
    #[cfg(unix)]
    #[test]
    fn a_version_is_asked_of_the_jobs_own_program() {
        let scratch = Scratch::new("built-version");
        let (own, second) = (scratch.join("own"), scratch.join("second"));
        let host = super::super::tests::host_of_stand_ins(&own, &second);
        let mek = super::super::Mek::new("http://127.0.0.1:1", "aaaaaaa1", "t").expect("mek");
        let tools = Tools { host: &host, mek: &mek, home: scratch.path(), scratch: scratch.path() };
        let env = [("MARK", "the job's".to_owned()), ("PATH", second.display().to_string())].map(|(name, value)| (name.to_owned(), value));
        let said = version("cargo", scratch.path(), &env, &tools).expect("it ran");
        assert_eq!(said, "setpriv none\ncargo the job's -vV\nsecond id\n");
        assert!(Path::new(&host.unpacker()[0]).starts_with(&own), "the switch to `job` before tar");
    }

    /// Cargo gives a build script two names: each gets a file of its own, with the time cargo compares.
    #[cfg(unix)]
    #[test]
    fn a_file_with_two_names_becomes_two_and_keeps_its_time() {
        let scratch = Scratch::new("built-single");
        let (one, two) = (scratch.join("one"), scratch.join("two"));
        std::fs::write(&one, "x").expect("a file");
        std::fs::hard_link(&one, &two).expect("a link");
        let time = std::fs::metadata(&one).expect("there").modified().expect("a time");
        assert_eq!(single(scratch.path()).expect("read"), Some(2));
        only_files(scratch.path()).expect("no links");
        for path in [&one, &two] {
            assert_eq!(std::fs::metadata(path).expect("there").modified().expect("a time"), time);
        }
        std::os::unix::fs::symlink(&one, scratch.join("link")).expect("a link");
        assert_eq!(single(scratch.path()).expect("read"), None);
    }

    /// mek's own configuration can put another registry in crates.io's place: a set made from one isn't the other's.
    #[test]
    fn the_source_is_what_cargos_home_names() {
        let scratch = Scratch::new("built-source");
        let of = |text: &str| {
            std::fs::write(scratch.join("config.toml"), text).expect("a config");
            source(scratch.path()).expect("read")
        };
        assert_eq!(source(&scratch.join("none")).expect("read"), "crates-io");
        assert_eq!(of("[net]\nretry = 1\n"), "crates-io");
        let (one, two) = (of("[source.m]\nregistry = \"sparse+https://one/\"\n"), of("[source.m]\nregistry = \"sparse+https://two/\"\n"));
        assert!(one != two && one != "crates-io");
    }

    /// Cargo and rustup read through a link, and git's id of it says nothing of what is there.
    #[cfg(unix)]
    #[test]
    fn a_link_where_a_file_counts_allows_no_set() {
        for name in [".cargo", "Cargo.lock", "Cargo.toml", "rust-toolchain.toml"] {
            let scratch = Scratch::new("built-links");
            std::fs::create_dir(scratch.join("other")).expect("a directory");
            std::os::unix::fs::symlink("other", scratch.join("docs")).expect("a link that doesn't count");
            files(scratch.path()).expect("no link counts");
            std::os::unix::fs::symlink("other", scratch.join(name)).expect("a link");
            assert!(files(scratch.path()).expect_err(name).to_string().contains("is a link"), "{name}");
        }
    }

    #[test]
    fn a_toolchain_by_its_path_allows_no_set() {
        assert_eq!(toolchain("[toolchain]\nchannel = \"1.101.0\"\nprofile = \"minimal\"\n"), Ok(()));
        for own in ["[toolchain]\npath = \"tools\"\n", "/opt/rust\n"] {
            assert!(toolchain(own).is_err(), "{own}");
        }
    }

    #[test]
    fn a_crate_is_counted_once_however_its_line_comes() {
        let mut count = Count::default();
        for piece in ["   Compi", "ling serde v1.0.0\n   Compiling app v1.0.0 (/work/src)\n", "Checking two-names v1.0.0 (https://x)\n"] {
            count.heard(piece.as_bytes());
        }
        assert_eq!(count.elsewhere(), 2);
    }
}
