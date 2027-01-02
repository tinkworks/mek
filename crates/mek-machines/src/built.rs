//! The dependencies main compiled, kept for other jobs of the same repository (docs/machines.md, "Compiled dependencies"):
//! what names a set of them, and what passes between mek and `mek job` about one.
//!
//! A set is used only where nothing that could make cargo's answer another one differs: [`Made`] says what it was made of,
//! and a job compares every line with its own. Cargo's fingerprints decide again after that. Any doubt is a miss.
#![deny(clippy::arithmetic_side_effects)]

use std::collections::BTreeMap;
use std::time::Duration;

use ring::digest;
use serde::{Deserialize, Serialize};

use crate::fetch::{Level, Object, hex, object};
use crate::store::Bucket;

/// Changes when what a set holds, how it is packed or what it is named by changes.
const FORMAT: &str = "mek built 1";

/// The file in each part that says which set it is of: this, then the part's number.
pub const MADE: &str = "mek-built-";

/// The most a set may be, packed: past it nothing is saved, and a job takes none.
pub const MAX_PACKED: u64 = 600 << 20;

/// The most a set may be, unpacked: a machine's root file system is 8 GB, and the build needs most of it.
pub const MAX_UNPACKED: u64 = 3 << 30;

/// How many archives a set is at most: they are downloaded and unpacked side by side, as one of 1.5 GB takes seconds alone.
pub const PARTS: usize = 8;

/// A set of compiled dependencies a job puts or gets. Its URLs are signed: secrets.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Built {
    /// The set's name ([`name`]): the workspace and the command that compiles it.
    pub name: String,
    /// What [`Made::image`] is on this mek's machines.
    pub image: String,
    /// Where to get it. Such a job is a trial, whose answer counts for no check: without the set it runs nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub get: Option<Object>,
    /// Where main's own job puts it, once its command has passed. No other job has this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub put: Option<Object>,
}

impl std::fmt::Debug for Built {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Built { name, image, get, put } = self;
        f.debug_struct("Built").field("name", name).field("image", image).field("get", &get.is_some()).field("put", &put.is_some()).finish()
    }
}

/// The name of the set that `argv` with `env` compiles in `workspace`. `argv` compiles and runs nothing: every option that
/// changes what cargo compiles (features, profile, target, packages, instrumentation) is in it, and none that doesn't.
#[must_use]
pub fn name(workspace: &str, argv: &[String], env: &BTreeMap<String, String>) -> String {
    sha256(format!("{FORMAT}\n{workspace:?}\n{argv:?}\n{env:?}\n").as_bytes())
}

/// The set `name` of `repository` in `bucket`, with URLs for one `method` that live for `life` from `now`. There is one of
/// each name, main's newest, so that the bucket doesn't grow with every `Cargo.lock`. One that is replaced while a job
/// gets it is a miss: every part says which set it is of.
#[must_use]
pub fn place(bucket: &Bucket, repository: &str, name: &str, method: &str, now: Duration, life: Duration) -> Object {
    let object = key(repository, name);
    Object {
        manifest: bucket.presign(method, &format!("{object}.manifest"), now, life),
        parts: (0..PARTS).map(|n| bucket.presign(method, &format!("{object}.{n}.tar.zst"), now, life)).collect(),
    }
}

fn key(repository: &str, name: &str) -> String {
    object(repository, Level::Main, &format!("built-{name}"))
}

/// The repository's files that a set is made of, each by its git blob id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Files {
    /// The toolchain files and cargo's configuration: with others nothing of a set is of use.
    pub config: String,
    /// `Cargo.lock` and the manifests, with the profiles and the features in them: with others most of a set may still be.
    /// A line of its own, so that taking such a set is a change of who takes one and not of what is stored.
    pub lock: String,
}

impl Files {
    /// From every file of the repository, as its path and blob id, in any order: the ones that don't count are left out.
    pub fn of(files: impl IntoIterator<Item = (String, String)>) -> Files {
        let (mut config, mut lock) = (BTreeMap::new(), BTreeMap::new());
        for (path, id) in files {
            match counts(&path) {
                Some(Counts::Config) => config.insert(path, id),
                Some(Counts::Lock) => lock.insert(path, id),
                None => None,
            };
        }
        let digest = |files: &BTreeMap<String, String>| sha256(format!("{files:?}").as_bytes());
        Files { config: digest(&config), lock: digest(&lock) }
    }
}

/// Which line of [`Files`] a path counts for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counts {
    Config,
    Lock,
}

/// Whether the file at `path` of a repository counts for a set, in whichever directory it is: a workspace reads its own
/// and those of the directories above, and one too many costs a miss.
#[must_use]
pub fn counts(path: &str) -> Option<Counts> {
    let mut parts = path.rsplit('/');
    match (parts.next()?, parts.next()) {
        ("rust-toolchain" | "rust-toolchain.toml", _) | ("config" | "config.toml", Some(".cargo")) => Some(Counts::Config),
        ("Cargo.lock" | "Cargo.toml", _) => Some(Counts::Lock),
        _ => None,
    }
}

/// The id git gives a file with this content.
#[must_use]
pub fn blob_id(content: &[u8]) -> String {
    let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(format!("blob {}\0", content.len()).as_bytes());
    ctx.update(content);
    hex(ctx.finish().as_ref())
}

/// Everything a set was made of, as its manifest and the set itself say it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Made {
    pub files: Files,
    /// What mek's machines are made from: the linker, the system's libraries and headers, cargo's tools.
    pub image: String,
    /// What only the machine can tell.
    pub machine: Machine,
}

/// What a machine says of itself, each as a digest ([`sha256`]), so that a log can tell which one differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    /// The installed packages with their versions: the C compiler, the linker, libc and the system's libraries. The image's
    /// recipe doesn't pin them.
    pub system: String,
    /// The compiler and cargo as they name themselves, with their commits (`-vV`).
    pub compiler: String,
    /// The environment that cargo and the build scripts see, and the path of `target/`, which they write down.
    pub place: String,
    /// The kind of processor and what it can do: a build script can look at it.
    pub cpu: String,
    /// Where cargo has the registry's crates from: crates.io, or what mek's own configuration puts in its place. Cargo unpacks
    /// them in a directory named by it.
    pub source: String,
}

/// What `/proc/cpuinfo` says a processor can do, and its architecture. Not its model: two with the same instructions compile
/// the same.
#[must_use]
pub fn cpu(cpuinfo: &str) -> String {
    let flags = cpuinfo.lines().filter_map(|line| line.split_once(':')).filter(|(name, _)| ["flags", "Features"].contains(&name.trim()));
    let flags: std::collections::BTreeSet<&str> = flags.flat_map(|(_, flags)| flags.split_whitespace()).collect();
    sha256(format!("{} {flags:?}", std::env::consts::ARCH).as_bytes())
}

/// One archive of a set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartOf {
    /// Its length as it is stored.
    pub packed: u64,
    /// The length of the tar in it.
    pub unpacked: u64,
    /// That tar's SHA-256.
    pub sha256: String,
}

/// What a set's manifest says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub made: Made,
    /// The job that made it, by its id: parts of two sets that were made of the same never mix.
    pub by: String,
    pub parts: Vec<PartOf>,
}

impl Made {
    fn text(&self) -> String {
        let Made { files: Files { config, lock }, image, machine: Machine { system, compiler, place, cpu, source } } = self;
        format!(
            "{FORMAT}\nconfig {config}\nlock {lock}\nimage {image}\nsystem {system}\ncompiler {compiler}\nplace {place}\ncpu {cpu}\nsource {source}\n"
        )
    }

    /// What differs between this and `other`, by name; empty: a job with one may take the set of the other.
    #[must_use]
    pub fn differs(&self, other: &Made) -> Vec<&'static str> {
        let pairs = [
            ("the toolchain file or cargo's configuration", &self.files.config, &other.files.config),
            ("Cargo.lock or a manifest", &self.files.lock, &other.files.lock),
            ("the machine's image", &self.image, &other.image),
            ("the system's packages", &self.machine.system, &other.machine.system),
            ("the compiler or cargo", &self.machine.compiler, &other.machine.compiler),
            ("the environment or the path", &self.machine.place, &other.machine.place),
            ("the processor", &self.machine.cpu, &other.machine.cpu),
            ("the source of the crates", &self.machine.source, &other.machine.source),
        ];
        pairs.into_iter().filter(|(_, a, b)| a != b).map(|(name, _, _)| name).collect()
    }
}

/// What the report of a trial without a set starts with: it ran nothing, and compares with nothing.
pub const NO_SET: &str = "no compiled dependencies";

/// A crate that cargo says it compiles, from a line of its messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compiled<'a> {
    pub name: &'a str,
    /// Whether it is from the repository's own files (or another path), and so in no set.
    pub own: bool,
}

/// What `line` of cargo's messages says it compiles: `   Compiling serde v1.0.230`, with where it is from after it unless
/// that is crates.io.
#[must_use]
pub fn compiled(line: &str) -> Option<Compiled<'_>> {
    let rest = line.trim_start();
    let rest = rest.strip_prefix("Compiling ").or_else(|| rest.strip_prefix("Checking "))?;
    let (name, rest) = rest.split_once(" v")?;
    let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    (plain && rest.starts_with(|c: char| c.is_ascii_digit())).then(|| Compiled { name, own: rest.contains(" (/") })
}

impl Manifest {
    /// What each of its parts says it is of.
    #[must_use]
    pub fn of(&self) -> String {
        format!("{}by {}\n", self.made.text(), self.by)
    }

    #[must_use]
    pub fn text(&self) -> String {
        let parts: String = self.parts.iter().map(|p| format!("part {} {} {}\n", p.packed, p.unpacked, p.sha256)).collect();
        format!("{}{parts}", self.of())
    }

    /// Its parts' lengths together, as stored.
    #[must_use]
    pub fn packed(&self) -> u64 {
        self.parts.iter().fold(0, |sum, p| sum.saturating_add(p.packed))
    }

    /// # Errors
    /// When `text` isn't a manifest of this format, word for word, or its set isn't of a size that one may have.
    pub fn read(text: &str) -> Result<Manifest, String> {
        let line = |name: &str| {
            let value = text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(' '));
            value.map(str::to_owned).ok_or_else(|| format!("the manifest has no `{name}`"))
        };
        let files = Files { config: line("config")?, lock: line("lock")? };
        let machine = Machine {
            system: line("system")?,
            compiler: line("compiler")?,
            place: line("place")?,
            cpu: line("cpu")?,
            source: line("source")?,
        };
        let made = Made { files, image: line("image")?, machine };
        let part = |line: &str| {
            let (packed, rest) = line.strip_prefix("part ")?.split_once(' ')?;
            let (unpacked, sha256) = rest.split_once(' ')?;
            Some(PartOf { packed: packed.parse().ok()?, unpacked: unpacked.parse().ok()?, sha256: sha256.to_owned() })
        };
        let read = Manifest { made, by: line("by")?, parts: text.lines().filter_map(part).collect() };
        if read.text() != text {
            return Err("not a manifest of this format".to_owned());
        }
        read.fits().map(|()| read)
    }

    /// # Errors
    /// Why a set of this size is neither saved nor taken.
    pub fn fits(&self) -> Result<(), String> {
        let unpacked = self.parts.iter().fold(0u64, |sum, p| sum.saturating_add(p.unpacked));
        let some = !self.parts.is_empty() && self.parts.len() <= PARTS && self.parts.iter().all(|p| p.packed > 0);
        if some && self.packed() <= MAX_PACKED && unpacked <= MAX_UNPACKED {
            return Ok(());
        }
        Err(format!("a set of {} parts with {} bytes, {unpacked} unpacked", self.parts.len(), self.packed()))
    }
}

#[must_use]
pub fn sha256(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn made() -> Made {
        let files = Files { config: "c".to_owned(), lock: "a1".to_owned() };
        Made { files, image: "i".to_owned(), machine: machine() }
    }

    fn machine() -> Machine {
        let of = |name: &str| name.to_owned();
        Machine { system: of("s"), compiler: of("r"), place: of("p"), cpu: of("u"), source: of("c") }
    }

    fn manifest(parts: &[(u64, u64)]) -> Manifest {
        let parts = parts.iter().map(|&(packed, unpacked)| PartOf { packed, unpacked, sha256: "5a".to_owned() }).collect();
        Manifest { made: made(), by: "job-1".to_owned(), parts }
    }

    #[test]
    fn only_a_manifest_as_it_was_written_is_read() {
        let whole = manifest(&[(7, 20), (8, 30)]);
        let text = whole.text();
        assert_eq!(Manifest::read(&text), Ok(whole));
        let cut = &text[..text.len() - 1];
        let twice = format!("{text}lock other\n");
        let sizes = [
            manifest(&[]),
            manifest(&[(0, 1)]),
            manifest(&[(1, 1); PARTS + 1]),
            manifest(&[(MAX_PACKED, 1), (1, 1)]),
            manifest(&[(1, MAX_UNPACKED), (1, 1)]),
            manifest(&[(u64::MAX, u64::MAX), (1, 1)]),
        ]
        .map(|m| m.text());
        for bad in ["", "mek cache 2\n5\n", cut, &twice, &text.replace("built 1", "built 2")].into_iter().chain(sizes.iter().map(|s| &**s))
        {
            assert!(Manifest::read(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_line_counts() {
        let change: [&dyn Fn(&mut Made); 8] = [
            &|m| m.files.config.push('x'),
            &|m| m.files.lock.push('x'),
            &|m| m.image.push('x'),
            &|m| m.machine.system.push('x'),
            &|m| m.machine.compiler.push('x'),
            &|m| m.machine.place.push('x'),
            &|m| m.machine.cpu.push('x'),
            &|m| m.machine.source.push('x'),
        ];
        assert_eq!(made().differs(&made()), Vec::<&str>::new());
        for change in change {
            let mut other = made();
            change(&mut other);
            assert_eq!(made().differs(&other).len(), 1, "{other:?}");
        }
    }

    #[test]
    fn the_files_that_count_are_the_ones_cargo_and_rustup_read() {
        for (path, line) in [
            ("Cargo.lock", Some(Counts::Lock)),
            ("crates/a/Cargo.toml", Some(Counts::Lock)),
            (".cargo/config.toml", Some(Counts::Config)),
            ("desktop/.cargo/config", Some(Counts::Config)),
            ("rust-toolchain.toml", Some(Counts::Config)),
            ("config.toml", None),
            ("src/lib.rs", None),
            ("a.cargo/config.toml", None),
        ] {
            assert_eq!(counts(path), line, "{path}");
        }
        let file = |path: &str, id: &str| (path.to_owned(), id.to_owned());
        let one = Files::of([file("Cargo.lock", "1"), file("src/lib.rs", "2"), file(".cargo/config.toml", "3")]);
        assert_eq!(one, Files::of([file(".cargo/config.toml", "3"), file("src/lib.rs", "9"), file("Cargo.lock", "1")]));
        let lock = Files::of([file("Cargo.lock", "4"), file(".cargo/config.toml", "3")]);
        assert!(lock.lock != one.lock && lock.config == one.config);
        let moved = Files::of([file("a/Cargo.lock", "1"), file(".cargo/config.toml", "3")]);
        assert_ne!(moved.lock, one.lock);
    }

    #[test]
    fn a_processor_is_what_it_can_do_and_not_its_model_or_clock() {
        let info = "processor\t: 0\nmodel name\t: One\ncpu MHz\t\t: 2400.1\nflags\t\t: sse avx\n";
        let more = format!("{info}\n{}", info.replace(": 0", ": 1").replace("2400.1", "3100.9"));
        assert_eq!(cpu(info), cpu(&more));
        assert_ne!(cpu(info), cpu(&info.replace("avx", "avx avx512f")));
        assert_eq!(cpu(info), cpu(&info.replace("One", "Two").replace("sse avx", "avx sse")));
    }

    /// As `git hash-object` says.
    #[test]
    fn a_blob_has_gits_id() {
        assert_eq!(blob_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(blob_id(b"hello\n"), "ce013625030ba8dba906f756967f9e9ca394464a");
    }

    #[test]
    fn cargo_says_which_crates_are_of_the_repository() {
        let own = |line| compiled(line).map(|c| (c.name, c.own));
        assert_eq!(own("   Compiling serde v1.0.230"), Some(("serde", false)));
        assert_eq!(own("    Checking tot-core v0.1.0 (https://github.com/o/tot?rev=1#1)"), Some(("tot-core", false)));
        assert_eq!(own("   Compiling erk v0.1.0 (/work/src/apps/erk)"), Some(("erk", true)));
        for other in ["    Finished `ci` profile in 1s", "Compiling", "   Compiling the shaders v2", "   Compiling x vague"] {
            assert_eq!(own(other), None, "{other}");
        }
    }

    #[test]
    fn what_a_command_compiles_has_a_name_of_its_own() {
        let words = |w: &[&str]| w.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        let env = BTreeMap::from([("RUSTFLAGS".to_owned(), "-g".to_owned())]);
        let names = [
            name("", &words(&["a", "b"]), &BTreeMap::new()),
            name("", &words(&["a b"]), &BTreeMap::new()),
            name("w", &words(&["a", "b"]), &BTreeMap::new()),
            name("", &words(&["a", "b"]), &env),
        ];
        assert_eq!(names.iter().collect::<std::collections::BTreeSet<_>>().len(), names.len());
    }
}
