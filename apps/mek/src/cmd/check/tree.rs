//! The files a check is about: the worktree's tracked ones, merged with the branch they go to, as mek tests them. All of it
//! is made in a scratch directory that borrows the checkout's objects, so nothing is written in the checkout.

use anyhow::{Context as _, bail};
use mek_cli::daemon::{Action, scan};
use mek_git::overlay::{Edit, Overlay};
use mek_git::{Name, Store};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

/// A directory of this run's own, which only this user can open, removed on drop.
pub(super) struct Scratch(PathBuf);

impl Scratch {
    #[expect(clippy::disallowed_methods, reason = "a scratch directory with an unguessable name, removed on drop")]
    fn new() -> anyhow::Result<Scratch> {
        let unguessable: [u8; 16] =
            ring::rand::generate(&ring::rand::SystemRandom::new()).map_err(|_| anyhow::anyhow!("no random bytes"))?.expose();
        let dir = std::env::temp_dir().join(format!("mek-check-{}", mek_cli::daemon::hex(&unguessable)));
        let mut made = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut made, 0o700);
        made.create(&dir).with_context(|| format!("making {}", dir.display()))?;
        Ok(Scratch(dir))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The merge, and where its files can be read.
pub(super) struct Tree {
    // Before `scratch`, which it is in.
    overlay: Overlay,
    pub(super) scratch: Arc<Scratch>,
    pub(super) name: Name,
    /// The commit the change is merged into, and what the user calls it.
    pub(super) base: String,
    pub(super) onto: String,
    pub(super) merge: String,
    changed: usize,
    untracked: usize,
    /// Changed files that aren't in it, each with the reason, fit for a terminal.
    pub(super) left_out: Vec<String>,
}

impl Tree {
    pub(super) fn of(worktree: &Path, repository: &str, base: Option<&str>) -> anyhow::Result<Tree> {
        let name = Name::parse(repository).with_context(|| format!("{repository:?} isn't OWNER/NAME"))?;
        // Paths in what git lists are from the top.
        let worktree = PathBuf::from(git(worktree, &["rev-parse", "--path-format=absolute", "--show-toplevel"])?);
        let (onto, base) = target(&worktree, base)?;
        let scan = scan(&worktree)?;

        let scratch = Arc::new(Scratch::new()?);
        let store = Store::new(scratch.path().join("git"));
        let bare = store.path(&name);
        std::fs::create_dir_all(&bare).with_context(|| format!("making {}", bare.display()))?;
        git(&bare, &["init", "--bare", "--quiet"])?;
        let mut objects = git(&worktree, &["rev-parse", "--path-format=absolute", "--git-path", "objects"])?;
        objects.push('\n');
        std::fs::write(bare.join("objects/info/alternates"), objects)?;

        let overlay = store.overlay(&name, "check")?;
        let edits: Vec<(String, Edit)> = scan
            .files
            .into_iter()
            .map(|file| {
                let edit = match (file.action, file.mode) {
                    (Action::Upsert, Some(mode)) => Edit::Write { mode, bytes: file.content.unwrap_or_default() },
                    _ => Edit::Delete,
                };
                (file.path, edit)
            })
            .collect();
        let change = overlay.commit(&scan.base, &edits)?;
        let Some(merge) = overlay.merge(&base, &change)? else {
            bail!("your files conflict with {onto}: mek can't test them until they merge");
        };
        let mut skipped = scan.skipped;
        if !skipped.is_empty() {
            // Files that only changed within a submodule's own checkout are no change of this repository: no push has them.
            let changed = git(&worktree, &["diff", "--raw", "-z", "--no-renames", "--ignore-submodules=dirty", &scan.base])?;
            skipped.retain(|file| changed.split('\0').any(|path| path == file.path));
        }
        let left_out = skipped.into_iter().map(|file| format!("{} ({})", one_line(&file.path), one_line(&file.reason))).collect();
        Ok(Tree { overlay, scratch, name, base, onto, merge, changed: edits.len(), untracked: scan.untracked, left_out })
    }

    pub(super) fn store(&self) -> Store {
        self.overlay.store().clone()
    }

    /// What is checked, in a line.
    pub(super) fn line(&self) -> String {
        let count = |n: usize, what: &str| if n == 1 { format!("1 {what} file") } else { format!("{n} {what} files") };
        let untracked = if self.untracked == 0 { String::new() } else { format!("; {} left out", count(self.untracked, "untracked")) };
        format!("Checking {} on {} {}{untracked}", count(self.changed, "changed"), self.onto, super::short(&self.base))
    }

    /// Writes the merge's files in `dir`, byte for byte and all of them, as a machine has them (docs/machines.md, "The
    /// commit's own files").
    pub(super) fn unpack(&self, dir: &Path) -> anyhow::Result<()> {
        std::fs::create_dir_all(dir)?;
        let archive = self.scratch.path().join("files.tar");
        let to = archive.to_str().context("the scratch directory's path isn't UTF-8")?;
        let bare = self.overlay.store().path(&self.name);
        std::fs::create_dir_all(bare.join("info"))?;
        std::fs::write(bare.join("info/attributes"), crate::cmd::job::checkout::EXACT)?;
        git(&bare, &["archive", "--format=tar", "--output", to, &self.merge])?;
        let unpacked = process("tar").arg("-xf").arg(&archive).arg("-C").arg(dir).stdin(Stdio::null()).output().context("running tar")?;
        anyhow::ensure!(unpacked.status.success(), "tar: {}", String::from_utf8_lossy(&unpacked.stderr).trim());
        std::fs::remove_file(&archive)?;
        let tree = git(&bare, &["rev-parse", &format!("{}^{{tree}}", self.merge)])?;
        // Not as text: a path need not be UTF-8.
        let listing = git_in(&bare, &["ls-tree", "-r", "-z", "--full-tree", &tree]).output().context("running git")?;
        anyhow::ensure!(listing.status.success(), "git ls-tree: {}", String::from_utf8_lossy(&listing.stderr).trim());
        crate::cmd::job::tree::check(dir, &listing.stdout, &tree)
    }
}

/// A name from the repository, fit for a terminal.
fn one_line(raw: &str) -> String {
    mek_cli::Text::line(raw).as_str().to_owned()
}

/// Where `git push` takes HEAD's branch.
pub(super) struct Pushed {
    /// The remote's URL, which may have a password in it: never shown.
    pub(super) url: String,
    pub(super) branch: String,
}

/// Where HEAD is pushed: where git says (`@{push}`), else the branch of the same name on the remote it is pushed to. The
/// branch that it follows says nothing of that: one made from `origin/part-1` follows it. An error where it can't be told.
pub(super) fn pushed(worktree: &Path) -> anyhow::Result<Pushed> {
    // The user's own configuration counts here, as for their `git push`.
    let ask = |args: &[&str]| run_git(git_in(worktree, args)).ok().filter(|said| !said.is_empty());
    let config = |name: &str| ask(&["config", "--get", name]);
    let unknown = |why: &str| anyhow::anyhow!("{why}, so mek can't tell its pull request: name it with --pr gh-N");
    let own = ask(&["symbolic-ref", "--quiet", "--short", "HEAD"]).ok_or_else(|| unknown("HEAD is on no branch"))?;
    let of = |key: &str| config(&format!("branch.{own}.{key}")).filter(|remote| remote != ".");
    if of("merge").is_some_and(|follows| !follows.starts_with("refs/heads/")) {
        // As `gh pr checkout` leaves it for a fork's pull request that can't be pushed to.
        return Err(unknown("this branch follows no branch of the remote"));
    }
    let only = || ask(&["remote"]).filter(|remotes| !remotes.contains('\n'));
    let remote = of("pushRemote").or_else(|| config("remote.pushDefault")).or_else(|| of("remote")).or_else(only);
    let remote = remote.unwrap_or_else(|| "origin".to_owned());
    let branch = if let Some(at) = ask(&["rev-parse", "--verify", "--quiet", "--symbolic-full-name", "@{push}"]) {
        at.strip_prefix(&format!("refs/remotes/{remote}/")).map(str::to_owned)
    } else {
        let named = config(&format!("remote.{remote}.push")).is_some();
        let follows = config("push.default").is_some_and(|how| matches!(how.to_ascii_lowercase().as_str(), "upstream" | "tracking"));
        (!named && !follows).then_some(own)
    };
    let branch = branch.ok_or_else(|| unknown("git doesn't say which branch this one is pushed to"))?;
    // A remote without a name is its URL.
    let url = ask(&["remote", "get-url", "--push", "--", &remote]).unwrap_or(remote);
    Ok(Pushed { url, branch })
}

/// Whether `branch` of a remote, as last fetched, is at `commit`.
pub(super) fn is_at(worktree: &Path, branch: &str, commit: &str) -> bool {
    let remotes = git(worktree, &["remote"]).unwrap_or_default();
    let at =
        |remote: &str| git(worktree, &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("refs/remotes/{remote}/{branch}")]);
    remotes.lines().any(|remote| at(remote).is_ok_and(|at| at == commit))
}

/// What to ask the remote whether `onto` is still at the commit that was fetched. With the user's own configuration, which
/// says how to sign in, and never a question to them.
pub(super) fn ask_remote(worktree: &Path, onto: &str) -> Option<Command> {
    let (remote, branch) = onto.split_once('/')?;
    let mut command = process("git");
    command.args(["ls-remote", "--exit-code", "--", remote, &format!("refs/heads/{branch}")]).current_dir(worktree);
    command.env("GIT_TERMINAL_PROMPT", "0");
    Some(command)
}

/// The commit a change goes to, with its name: `given`, else the remote's default branch.
fn target(worktree: &Path, given: Option<&str>) -> anyhow::Result<(String, String)> {
    let commit = |name: &str| git(worktree, &["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{name}^{{commit}}")]);
    if let Some(name) = given {
        let id = commit(name).with_context(|| format!("--base {name} isn't a commit here"))?;
        return Ok((name.to_owned(), id));
    }
    for name in ["upstream/HEAD", "origin/HEAD", "origin/main", "origin/master"] {
        if let Ok(id) = commit(&format!("refs/remotes/{name}")) {
            let called = git(worktree, &["rev-parse", "--abbrev-ref", name]).unwrap_or_else(|_| name.to_owned());
            return Ok((called, id));
        }
    }
    bail!("no default branch of a remote here: name where the change goes with --base")
}

/// `git args` in `dir`, without the user's configuration; its output, trimmed.
pub(super) fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let mut command = git_in(dir, args);
    command.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" });
    run_git(command)
}

fn git_in(dir: &Path, args: &[&str]) -> Command {
    let mut command = process("git");
    command.args(args).current_dir(dir).stdin(Stdio::null());
    // As a hook, mek would have the repository's own in these.
    for name in ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE"] {
        command.env_remove(name);
    }
    command
}

fn run_git(mut command: Command) -> anyhow::Result<String> {
    let out = command.output().context("running git")?;
    if !out.status.success() {
        let verb = command.get_args().next().unwrap_or_default().to_string_lossy();
        bail!("git {verb}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[expect(clippy::disallowed_methods, reason = "git, tar and the lint tools are what this command is for: a few of each")]
pub(super) fn process(program: impl AsRef<std::ffi::OsStr>) -> Command {
    Command::new(program)
}
