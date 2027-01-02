//! `mek tool shallow-fetch`: a workspace's git dependencies at the commits `Cargo.lock` names, without their history.
//!
//! Stable cargo clones all of a git dependency's history to read the manifests at one commit. `-Zgit=shallow-deps` doesn't,
//! and is unstable, so it runs here alone, ahead of the ordinary `cargo fetch`: what it got is put where stable cargo
//! looks, and that fetch checks it and gets the rest. Nothing here decides an answer. Whatever goes wrong costs the time it
//! took, and the ordinary fetch then clones as it always did.

use std::path::{Path, PathBuf};

use super::process;

/// How cargo ends the names of what it cloned without history, so that no other cargo takes it for a whole clone.
const SHALLOW: &str = "-shallow";

/// Always 0: the fetch after this one says whether there is anything wrong.
pub(super) fn run() -> i32 {
    let Some(home) = cargo_home() else { return 0 };
    let lock = std::fs::read_to_string("Cargo.lock").unwrap_or_default();
    if has_all(&home, &commits(&lock)) {
        return 0;
    }
    let ran = fetch().status();
    let fetched = ran.is_ok_and(|status| status.success());
    if !fetched {
        println!("mek tool shallow-fetch: no shallow clones, the ordinary fetch clones them whole");
    }
    if let Err(e) = settle(&home, fetched) {
        println!("mek tool shallow-fetch: {e}");
    }
    0
}

/// The fetch without history. A download under 1 MB/s for 10 s is dropped and tried again, as in the ordinary fetch's
/// second try (`mek_github::commands`), whose last one has no limit.
fn fetch() -> std::process::Command {
    let mut cargo = process("cargo");
    cargo.args(["fetch", "--locked", "-Zgit=shallow-deps"]);
    // The variable is this child's alone: a manifest may then name unstable features, which the check itself must refuse.
    cargo.env("RUSTC_BOOTSTRAP", "1").env("CARGO_HTTP_LOW_SPEED_LIMIT", "1000000").env("CARGO_HTTP_TIMEOUT", "10");
    cargo
}

/// Where this cargo keeps what it fetched.
fn cargo_home() -> Option<PathBuf> {
    let named = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    named("CARGO_HOME").or_else(|| Some(named("HOME")?.join(".cargo")))
}

/// The commits of the git dependencies in a `Cargo.lock`: what follows the `#` of a `source = "git+..."`.
fn commits(lock: &str) -> Vec<&str> {
    let mut commits: Vec<&str> = lock
        .lines()
        .filter_map(|line| line.trim().strip_prefix("source = \"git+")?.strip_suffix('"')?.rsplit_once('#'))
        .map(|(_, commit)| commit)
        .collect();
    commits.sort_unstable();
    commits.dedup();
    commits
}

/// Whether `home` has a checkout of each of `commits`, as after another workspace with the same dependency. cargo names
/// a checkout by the first digits of its commit.
fn has_all(home: &Path, commits: &[&str]) -> bool {
    let checkouts: Vec<String> = names(&home.join("git/checkouts"))
        .iter()
        .flat_map(|repository| names(&home.join("git/checkouts").join(repository)))
        .filter(|commit| commit.len() >= 7)
        .collect();
    commits.iter().all(|commit| checkouts.iter().any(|checkout| commit.starts_with(checkout.as_str())))
}

/// Gives the shallow clones the names that stable cargo looks for, when all of them came, and removes any that is left: a
/// clone cut off partway, or one there is a whole clone of.
fn settle(home: &Path, fetched: bool) -> std::io::Result<()> {
    // A checkout without its clone is cloned again; a clone with no checkout would have to be a source for one.
    for kind in ["git/checkouts", "git/db"] {
        let dir = home.join(kind);
        for name in names(&dir) {
            let Some(whole) = name.strip_suffix(SHALLOW) else { continue };
            let (from, to) = (dir.join(&name), dir.join(whole));
            if fetched && !to.exists() {
                std::fs::rename(&from, &to)?;
            } else {
                std::fs::remove_dir_all(&from)?;
            }
        }
    }
    Ok(())
}

/// The names in `dir`; none where it can't be read.
fn names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries.filter_map(|entry| entry.ok()?.file_name().into_string().ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "2dbc911bc05c131f40a56a0d7cef424e5b948df0";

    fn home(name: &str, dirs: &[&str]) -> mek_testkit::Scratch {
        let scratch = mek_testkit::Scratch::new(name);
        for dir in dirs {
            std::fs::create_dir_all(scratch.path().join(dir)).expect("a directory");
        }
        scratch
    }

    /// Main's one job would otherwise wait on a slow connection for as long as it crawls.
    #[test]
    fn a_crawling_download_is_dropped() {
        let fetch = fetch();
        for (name, value) in [("CARGO_HTTP_LOW_SPEED_LIMIT", "1000000"), ("CARGO_HTTP_TIMEOUT", "10")] {
            assert!(fetch.get_envs().any(|(n, v)| n == name && v == Some(value.as_ref())), "{name}");
        }
    }

    #[test]
    fn only_the_commits_of_git_dependencies_are_read() {
        let lock = format!(
            "[[package]]\nname = \"a\"\nsource = \"git+https://example.com/a?rev=1#{COMMIT}\"\n\
             [[package]]\nname = \"b\"\nsource = \"git+https://example.com/a?rev=1#{COMMIT}\"\n\
             [[package]]\nname = \"c\"\nsource = \"registry+https://example.com/index\"\n"
        );
        assert_eq!(commits(&lock), [COMMIT]);
        assert_eq!(commits(""), Vec::<&str>::new());
    }

    #[test]
    fn a_checkout_of_every_commit_is_enough() {
        let scratch = home("shallow-has", &["git/checkouts/a-1/2dbc911", "git/checkouts/b-2/0e"]);
        assert!(has_all(scratch.path(), &[]), "no git dependency, nothing to fetch");
        assert!(has_all(scratch.path(), &[COMMIT]));
        assert!(!has_all(scratch.path(), &[COMMIT, "0ec1fd441f5b0ab795ccaf195c20804da3d31a1a"]));
        assert!(!has_all(&scratch.path().join("none"), &[COMMIT]));
    }

    #[test]
    fn shallow_clones_take_the_names_stable_cargo_looks_for() {
        let scratch = home("shallow-settle", &["git/checkouts/a-1-shallow/2dbc911", "git/db/a-1-shallow/objects"]);
        settle(scratch.path(), true).expect("settled");
        assert!(scratch.path().join("git/checkouts/a-1/2dbc911").is_dir());
        assert!(scratch.path().join("git/db/a-1/objects").is_dir());
        assert_eq!(names(&scratch.path().join("git/db")), ["a-1"]);
    }

    #[test]
    fn a_whole_clone_stays_and_a_failed_fetch_leaves_nothing() {
        let dirs = ["git/checkouts/a-1-shallow/2dbc911", "git/db/a-1-shallow/shallow", "git/db/a-1/whole"];
        for fetched in [true, false] {
            let scratch = home("shallow-left", &dirs);
            settle(scratch.path(), fetched).expect("settled");
            assert_eq!(names(&scratch.path().join("git/db")), ["a-1"]);
            assert!(scratch.path().join("git/db/a-1/whole").is_dir());
            assert_eq!(names(&scratch.path().join("git/checkouts")).len(), usize::from(fetched));
        }
        settle(Path::new("/nonexistent/mek"), true).expect("nothing there is nothing to do");
    }
}
