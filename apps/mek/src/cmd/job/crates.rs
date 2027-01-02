//! Kept crates, as `mek job` restores them (docs/machines.md, "Crates and git dependencies"). Cargo checks a crate's
//! SHA-256 when it downloads it and never again: a `.crate` already in its home is unpacked as it is. So what a restore
//! brought is checked here. A git object is checked by cargo itself each time it is read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Context as _;

/// Each crate file's name and the SHA-256 that `lock`, a `Cargo.lock`, gives it. Two registries may each have one.
fn named(lock: &str) -> anyhow::Result<BTreeMap<String, BTreeSet<String>>> {
    // Without the parser's words, which have a line of the file: it can be a link to this program's environment.
    let lock: toml::Table = lock.parse().map_err(|_| anyhow::anyhow!("Cargo.lock isn't TOML"))?;
    let mut named: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for package in lock.get("package").and_then(toml::Value::as_array).into_iter().flatten() {
        let text = |key: &str| package.get(key).and_then(toml::Value::as_str);
        // Without a checksum it is from no registry: one of the workspace's own, or a git dependency.
        if let (Some(name), Some(version), Some(checksum)) = (text("name"), text("version"), text("checksum")) {
            named.entry(format!("{name}-{version}.crate")).or_default().insert(checksum.to_owned());
        }
    }
    Ok(named)
}

/// What a clone's own `config` may say: what libgit2 writes as it makes one. Any other key could name a program to run.
const CONFIG: [&str; 7] =
    ["bare", "filemode", "ignorecase", "logallrefupdates", "precomposeunicode", "repositoryformatversion", "symlinks"];

/// Makes the kept directories under `home` fit to keep or to use: no link in them or on the way to them, and in a clone no
/// hooks (removed), no other configuration than [`CONFIG`] and nothing that sends git to another directory.
///
/// # Errors
/// What isn't fit: none of it may be kept or used.
pub(super) fn tidy(home: &Path) -> anyhow::Result<()> {
    for kept in mek_machines::fetch::CRATE_PATHS {
        let mut at = home.to_owned();
        for part in kept.split('/') {
            at.push(part);
            match std::fs::symlink_metadata(&at) {
                Ok(meta) => anyhow::ensure!(meta.is_dir(), "{} isn't a directory", at.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e).with_context(|| format!("looking at {}", at.display())),
            }
        }
        if at == home.join(kept) && at.exists() {
            plain(&at)?;
        }
    }
    let clones = match std::fs::read_dir(home.join(".cargo/git/db")) {
        Ok(clones) => clones,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("reading the kept clones"),
    };
    for clone in clones {
        let clone = clone?.path();
        super::remove_any(&clone.join("hooks"))?;
        for elsewhere in ["commondir", "config.worktree", "objects/info/alternates"] {
            anyhow::ensure!(!clone.join(elsewhere).exists(), "a clone has `{elsewhere}`");
        }
        let config = std::fs::read_to_string(clone.join("config")).context("reading a clone's config")?;
        for line in config.lines().map(str::trim).filter(|line| !line.is_empty() && *line != "[core]") {
            let known = line
                .split_once('=')
                .is_some_and(|(key, value)| CONFIG.contains(&key.trim()) && value.trim().bytes().all(|b| b.is_ascii_alphanumeric()));
            anyhow::ensure!(known, "a clone's config says {line:?}");
        }
    }
    Ok(())
}

/// Whether everything in `dir` is a file or a directory.
fn plain(dir: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        anyhow::ensure!(kind.is_dir() || kind.is_file(), "{} is a link or no file", entry.path().display());
        if kind.is_dir() {
            plain(&entry.path())?;
        }
    }
    Ok(())
}

/// Removes every crate file under `home` that `lock` doesn't name with the file's own SHA-256: cargo then downloads the
/// ones it needs. Gives how many stayed and how many went.
pub(super) fn keep_named(home: &Path, lock: &Path) -> anyhow::Result<(usize, usize)> {
    let named = named(&std::fs::read_to_string(lock).context("reading Cargo.lock")?)?;
    let (mut stayed, mut went) = (0usize, 0usize);
    let cache = home.join(".cargo/registry/cache");
    let registries = match std::fs::read_dir(&cache) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(e) => return Err(e).context("reading the kept crates"),
    };
    for registry in registries {
        let registry = registry?;
        // `file_type` follows no link, here and below.
        if !registry.file_type()?.is_dir() {
            super::remove_any(&registry.path())?;
            continue;
        }
        for file in std::fs::read_dir(registry.path())? {
            let file = file?;
            let wanted = named.get(&*file.file_name().to_string_lossy()).filter(|_| file.file_type().is_ok_and(|t| t.is_file()));
            if match wanted {
                Some(sums) => sums.contains(&super::fetching::sha256(&file.path())?.0),
                None => false,
            } {
                stayed = stayed.saturating_add(1);
            } else {
                super::remove_any(&file.path())?;
                went = went.saturating_add(1);
            }
        }
    }
    Ok((stayed, went))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    /// Cargo would compile a changed crate without a word (checked with cargo 1.101.0, 2027-01-01).
    #[test]
    fn a_kept_crate_that_isnt_the_lockfiles_goes() {
        let scratch = mek_testkit::Scratch::new("job-crates");
        let home = scratch.path().join("home");
        let registry = home.join(".cargo/registry/cache/index.crates.io-1");
        std::fs::create_dir_all(&registry).expect("dirs");
        let package = |name: &str| format!("[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\nchecksum = \"{ABC}\"\n");
        let local = "[[package]]\nname = \"own\"\nversion = \"1.0.0\"\n";
        let lock = scratch.path().join("Cargo.lock");
        std::fs::write(&lock, format!("version = 4\n{}{}{local}", package("good"), package("changed"))).expect("a lockfile");
        for (name, text) in [("good", "abc"), ("changed", "xyz"), ("unnamed", "abc"), ("own", "abc")] {
            std::fs::write(registry.join(format!("{name}-1.0.0.crate")), text).expect("a crate");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&registry, home.join(".cargo/registry/cache/linked")).expect("a link");
        assert_eq!(keep_named(&home, &lock).expect("checked"), (1, 3));
        let left: Vec<_> = std::fs::read_dir(&registry).expect("read").map(|f| f.expect("a file").file_name()).collect();
        assert_eq!(left, ["good-1.0.0.crate"]);
        assert!(std::fs::symlink_metadata(home.join(".cargo/registry/cache/linked")).is_err());
        std::fs::write(&lock, "not a lockfile").expect("write");
        assert!(keep_named(&home, &lock).is_err(), "nothing says what the crates are");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_a_hook_or_a_strange_config_is_neither_kept_nor_used() {
        let scratch = mek_testkit::Scratch::new("job-crates-tidy");
        let home = scratch.path().join("home");
        let clone = home.join(".cargo/git/db/one-1");
        let plain = "[core]\n\tbare = true\n\trepositoryformatversion = 0\n\tfilemode = true\n";
        let afresh = || {
            super::super::remove_any(&home).expect("gone");
            std::fs::create_dir_all(clone.join("hooks")).expect("dirs");
            std::fs::create_dir_all(clone.join("objects/info")).expect("dirs");
            std::fs::write(clone.join("hooks/post-checkout"), "evil").expect("a hook");
            std::fs::write(clone.join("config"), plain).expect("a config");
        };
        afresh();
        tidy(&home).expect("a clone as cargo makes it");
        assert!(!clone.join("hooks").exists() && clone.join("config").is_file());
        for strange in ["\tfsmonitor = evil\n", "[include]\n\tpath = /x\n", "[core] sshCommand = evil\n", "\tbare = true \\\n"] {
            afresh();
            std::fs::write(clone.join("config"), format!("{plain}{strange}")).expect("a config");
            assert!(tidy(&home).is_err(), "{strange:?}");
        }
        afresh();
        std::fs::write(clone.join("objects/info/alternates"), "/elsewhere").expect("a file");
        assert!(tidy(&home).is_err());
        for link in [".cargo", ".cargo/registry", ".cargo/registry/cache", ".cargo/registry/index/r", ".cargo/git/db/one-1/HEAD"] {
            afresh();
            let at = home.join(link);
            super::super::remove_any(&at).expect("gone");
            std::fs::create_dir_all(at.parent().expect("a parent")).expect("dirs");
            std::os::unix::fs::symlink(scratch.path(), &at).expect("a link");
            assert!(tidy(&home).is_err(), "{link}");
        }
    }

    #[test]
    fn a_home_without_crates_is_fine() {
        let scratch = mek_testkit::Scratch::new("job-no-crates");
        let lock = scratch.path().join("Cargo.lock");
        std::fs::write(&lock, "version = 4\n").expect("a lockfile");
        assert_eq!(keep_named(scratch.path(), &lock).expect("checked"), (0, 0));
        tidy(scratch.path()).expect("nothing to refuse");
    }
}
