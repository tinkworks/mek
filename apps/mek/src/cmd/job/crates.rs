//! Kept crates, as `mek job` restores them (docs/machines.md, "Crates and git dependencies"). Cargo checks a crate's
//! SHA-256 when it downloads it and never again: a `.crate` already in its home is unpacked as it is. So what a restore
//! brought is checked here. A git object is checked by cargo itself each time it is read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Context as _;

/// Each crate file's name and the SHA-256 that `lock`, a `Cargo.lock`, gives it. Two registries may each have one.
fn named(lock: &str) -> anyhow::Result<BTreeMap<String, BTreeSet<String>>> {
    let lock: toml::Table = lock.parse().context("reading Cargo.lock")?;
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

    #[test]
    fn a_home_without_crates_is_fine() {
        let scratch = mek_testkit::Scratch::new("job-no-crates");
        let lock = scratch.path().join("Cargo.lock");
        std::fs::write(&lock, "version = 4\n").expect("a lockfile");
        assert_eq!(keep_named(scratch.path(), &lock).expect("checked"), (0, 0));
    }
}
