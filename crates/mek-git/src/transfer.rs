//! The git commands that move a repository between a mirror and object storage ([`crate::remote`]). Each
//! takes the repository's directory, which for a hydration into an empty machine is a staging one.

use crate::{Error, Ref, git, hex, refs_at, run, run_with_input};
use std::path::{Path, PathBuf};

/// Makes an empty bare repository at `dir`.
pub(crate) fn init(dir: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(dir).map_err(|source| Error::Dir { path: dir.to_path_buf(), source })?;
    run("init", git(dir).args(["init", "--bare", "--quiet"])).map(drop)
}

/// Those of `objects` (hex ids) that the repository has.
pub(crate) fn present<'a>(dir: &Path, objects: &[&'a str]) -> Result<Vec<&'a str>, Error> {
    let mut input = String::new();
    for object in objects {
        input.push_str(hex(object)?);
        input.push('\n');
    }
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let output = run_with_input("cat-file", git(dir).args(["cat-file", "--batch-check=%(objectname)"]), input.as_bytes())?;
    let answers = String::from_utf8_lossy(&output.stdout);
    Ok(objects.iter().zip(answers.lines()).filter(|(_, line)| !line.ends_with(" missing")).map(|(object, _)| *object).collect())
}

/// Packs everything `tips` reach that `have` don't, into `out` (an empty directory), in packs of about
/// `max` bytes: a pack is longer only for one object that is. Every delta's base is in its own pack. The
/// packs written, none when there is nothing new.
pub(crate) fn pack(dir: &Path, tips: &[&str], have: &[&str], out: &Path, max: u64) -> Result<Vec<PathBuf>, Error> {
    let mut input = String::new();
    for tip in tips {
        input.push_str(hex(tip)?);
        input.push('\n');
    }
    for object in have {
        input.push('^');
        input.push_str(hex(object)?);
        input.push('\n');
    }
    let mut command = git(dir);
    // The server shares a small machine with everything else: unset, a full repack searches for deltas with a
    // window of unlimited memory in each of one thread a core.
    command.args(["-c", "pack.threads=1", "-c", "pack.windowMemory=64m", "-c", "pack.deltaCacheSize=32m"]);
    command.args(["pack-objects", "--quiet", "--revs", "--non-empty"]).arg(format!("--max-pack-size={max}")).arg(out.join("pack"));
    let output = run_with_input("pack-objects", &mut command, input.as_bytes())?;
    String::from_utf8_lossy(&output.stdout).lines().map(|name| Ok(out.join(format!("pack-{}.pack", hex(name.trim())?)))).collect()
}

/// Writes the index of the pack at `pack`, after which the repository at `dir` reads its objects. Fails on
/// a pack that isn't whole.
pub(crate) fn index(dir: &Path, pack: &Path) -> Result<(), Error> {
    run("index-pack", git(dir).arg("index-pack").arg(pack)).map(drop)
}

/// Fails unless every object that `tips` reach, beyond what the refs already reach, is there: what `git
/// fetch` checks before it moves a ref.
pub(crate) fn connected(dir: &Path, tips: &[&str]) -> Result<(), Error> {
    let mut input = String::new();
    for tip in tips {
        input.push_str(hex(tip)?);
        input.push('\n');
    }
    // `--not --all` are arguments, not lines of stdin: git before 2.42, as in the image, takes no options there.
    run_with_input("rev-list", git(dir).args(["rev-list", "--objects", "--quiet", "--stdin", "--not", "--all"]), input.as_bytes()).map(drop)
}

/// Makes the repository's branches and tags exactly `refs`, whose names and ids the caller checked. The
/// removals are one transaction and the rest another, so that a name can turn into a folder of names.
pub(crate) fn set_refs(dir: &Path, refs: &[Ref]) -> Result<(), Error> {
    let now = refs_at(dir)?;
    let removals: String =
        now.iter().filter(|old| !refs.iter().any(|new| new.name == old.name)).map(|old| format!("delete {}\n", old.name)).collect();
    let updates: String = refs.iter().filter(|new| !now.contains(new)).map(|new| format!("update {} {}\n", new.name, new.object)).collect();
    for input in [removals, updates] {
        if !input.is_empty() {
            run_with_input("update-ref", git(dir).args(["update-ref", "--stdin"]), input.as_bytes())?;
        }
    }
    Ok(())
}
