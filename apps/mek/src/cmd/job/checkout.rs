//! The source of a job on a warm slot: a git checkout kept on the slot's volume and moved to the job's commit,
//! instead of a tarball unpacked into an empty directory (#162).
//!
//! A tarball gives every file the commit's time, so cargo would see every file of the workspace as changed and
//! build every crate again: a warm `target/` needs the files that didn't change to keep their times. A checkout
//! moved from the last job's commit rewrites only the files that differ. It is also faster: on simee
//! (2026-12-19, from a cloud dev container, 293 files changed over 30 commits), a fetch of the new commit's
//! commits and trees took 1.1 s and the checkout, with the changed files' blobs, 1.7 s, against 5.2 s for the
//! tarball. The first job of a slot fetches every blob once (6.7 s).
//!
//! The repository (`<cache>/git`) is root's, and only root may change it: it is checked before each use, so a job
//! can't leave a hook or a config there for the next; git runs as root with hooks off. Others may read it: the job
//! gets a `.git` of its own in the work tree ([`job_git`]), whose objects are the repository's, for the tests that
//! read git (simee's `git archive HEAD`, `git ls-files`, `git check-attr`). A job that writes to its `.git` changes
//! only its own: the next checkout makes it again. The work tree (`<cache>/src`) is the job's: git
//! forces it back to the commit and removes what isn't tracked, then hands it to `job` again. git compares only
//! size and mtime (`core.checkStat=minimal`): with its default, the hand-over's new owner made every file look
//! changed, and on simee a warm clippy checked all 47 workspace crates again (38 s, 2026-12-19). Checked by hand
//! on simee, 30 commits apart, after a `chown -R`: 13,747 files rewritten by default, 284 with it.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context as _;
use base64::Engine as _;

/// The repository, `owner` and `name`, that a GitHub tarball URL names:
/// `https://api.github.com/repos/<owner>/<name>/tarball/<commit>`.
pub(super) fn github_repo(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://api.github.com/repos/")?;
    let mut parts = rest.split('/');
    let (owner, name, tarball) = (parts.next()?, parts.next()?, parts.next()?);
    let fine = |s: &str| !s.is_empty() && !s.starts_with('.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    (tarball == "tarball" && fine(owner) && fine(name)).then_some((owner, name))
}

/// Moves `<cache>/src` to `commit` of `owner/name` on GitHub, read with `token`, and answers it. Runs as root, with
/// the network: before the job's own commands.
pub(super) fn checkout(cache: &Path, owner: &str, name: &str, token: &str, commit: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()), "not a commit: {commit:?}");
    let (git_dir, src) = (cache.join("git"), cache.join("src"));
    if root_only(&git_dir) {
        make_root_only(&git_dir)?;
    } else {
        remove(&git_dir)?;
        make_root_only(&git_dir)?;
        let url = format!("https://github.com/{owner}/{name}.git");
        let git = Git { dir: &git_dir, work: None, token };
        git.run(&["init", "-q"])?;
        for (key, value) in [
            ("core.bare", "false"),
            ("remote.origin.url", url.as_str()),
            ("remote.origin.promisor", "true"),
            ("remote.origin.partialclonefilter", "blob:none"),
            ("extensions.partialClone", "origin"),
            ("gc.auto", "0"),
        ] {
            git.run(&["config", key, value])?;
        }
    }
    // The work tree is the job's: a link in its place would have root write elsewhere.
    if std::fs::symlink_metadata(&src).is_ok_and(|m| !m.is_dir()) {
        remove(&src)?;
    }
    std::fs::create_dir_all(&src).with_context(|| format!("making {}", src.display()))?;
    let git = Git { dir: &git_dir, work: Some(&src), token };
    git.run(&["fetch", "-q", "--no-tags", "--filter=blob:none", "origin", commit])?;
    git.run(&["checkout", "-q", "--force", "--detach", commit])?;
    git.run(&["clean", "-q", "-ffdx"])?;
    let head = git.output(&["rev-parse", "HEAD"])?;
    anyhow::ensure!(head.trim() == commit, "the checkout is at {}, not {commit}", head.trim());
    job_git(&git_dir, &src, commit)?;
    Ok(src)
}

/// Makes `<src>/.git` for the job: `HEAD` at `commit`, the checkout's index, and the objects of `git_dir` borrowed
/// through `objects/info/alternates`, so `git archive HEAD`, `git ls-files` and `git status` answer as in a clone. No
/// remote and no promisor: a job has no network, and every blob of `commit` is there after the checkout. Measured
/// by hand on simee (2026-12-19) on a work tree with such a `.git`: `scripts/test-ci-scope.sh` and
/// `scripts/ci/test-job-scope.sh`, which failed with none, pass, and `git status` is clean.
fn job_git(git_dir: &Path, src: &Path, commit: &str) -> anyhow::Result<()> {
    let dot = src.join(".git");
    remove(&dot)?;
    let objects = git_dir.join("objects");
    let alternates = objects.to_str().context("the repository's path isn't UTF-8")?;
    anyhow::ensure!(!alternates.contains('\n'), "the repository's path has a line break");
    for dir in ["objects/info", "objects/pack", "refs/heads", "refs/tags"] {
        std::fs::create_dir_all(dot.join(dir)).with_context(|| format!("making {}", dot.join(dir).display()))?;
    }
    let write = |path: &str, text: String| std::fs::write(dot.join(path), text).with_context(|| format!("writing .git/{path}"));
    write("HEAD", format!("{commit}\n"))?;
    write("config", "[core]\n\trepositoryformatversion = 0\n\tbare = false\n".to_owned())?;
    write("objects/info/alternates", format!("{alternates}\n"))?;
    std::fs::copy(git_dir.join("index"), dot.join("index")).context("copying the checkout's index")?;
    readable(&objects)
}

/// Lets anyone read `dir` and what is under it, never following a link: git writes what it fetches with root's
/// umask, which may leave the job unable to read the objects its `.git` borrows. A slot's repository holds a few
/// hundred files (packs, one per fetch), so the walk costs milliseconds.
#[cfg(unix)]
fn readable(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut todo = vec![dir.to_path_buf()];
    while let Some(path) = todo.pop() {
        let m = std::fs::symlink_metadata(&path).with_context(|| format!("reading {}", path.display()))?;
        if m.file_type().is_symlink() {
            continue;
        }
        let add = if m.is_dir() { 0o055 } else { 0o044 };
        let mode = m.permissions().mode();
        if mode & add != add {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode | add))
                .with_context(|| format!("opening {}", path.display()))?;
        }
        if m.is_dir() {
            for entry in std::fs::read_dir(&path).with_context(|| format!("listing {}", path.display()))? {
                todo.push(entry?.path());
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn readable(_dir: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// git on one repository, as root, with the token in its environment (never in its arguments) and no hooks.
struct Git<'a> {
    dir: &'a Path,
    work: Option<&'a Path>,
    token: &'a str,
}

impl Git<'_> {
    #[expect(clippy::disallowed_methods, reason = "a few git commands per job on a slot: its source")]
    fn command(&self, args: &[&str]) -> Command {
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{}", self.token));
        let mut c = Command::new("git");
        c.arg("--git-dir").arg(self.dir);
        if let Some(work) = self.work {
            c.arg("--work-tree").arg(work);
        }
        c.args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_COUNT", "4")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {basic}"))
            .env("GIT_CONFIG_KEY_1", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_1", "/dev/null")
            // The work tree is handed to `job` after each checkout: its owner and ctime differ from what the index
            // holds, and with git's default stat check every file would look changed and be written again, with a
            // new time, so cargo would build every crate. Size and mtime say whether a file changed.
            .env("GIT_CONFIG_KEY_2", "core.checkStat")
            .env("GIT_CONFIG_VALUE_2", "minimal")
            .env("GIT_CONFIG_KEY_3", "core.trustctime")
            .env("GIT_CONFIG_VALUE_3", "false");
        c
    }

    fn run(&self, args: &[&str]) -> anyhow::Result<()> {
        self.output(args).map(drop)
    }

    fn output(&self, args: &[&str]) -> anyhow::Result<String> {
        let out = self.command(args).output().context("starting git")?;
        anyhow::ensure!(out.status.success(), "git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// Whether `dir` is a directory, not a link, that only root can change. Others may read it (a job's `.git` borrows
/// its objects); a slot made before that has it unreadable, which
/// `make_root_only` and [`readable`] fix.
#[cfg(unix)]
fn root_only(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0)
}

#[cfg(not(unix))]
fn root_only(_dir: &Path) -> bool {
    false
}

fn make_root_only(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Removes `path`, a directory or anything else, if it is there; never follows a link.
fn remove(path: &Path) -> anyhow::Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    };
    removed.with_context(|| format!("removing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_github_tarball_url_names_its_repository() {
        assert_eq!(github_repo("https://api.github.com/repos/auto-mobile-oss/simee/tarball/abc"), Some(("auto-mobile-oss", "simee")));
        for url in [
            "https://api.github.com/repos/o/r/zipball/abc",
            "http://api.github.com/repos/o/r/tarball/abc",
            "https://example.com/repos/o/r/tarball/abc",
            "https://api.github.com/repos/o/../tarball/abc",
            "https://api.github.com/repos/o/r",
            "https://api.github.com/repos/o x/r/tarball/abc",
        ] {
            assert_eq!(github_repo(url), None, "{url}");
        }
    }

    #[test]
    #[cfg(unix)]
    #[expect(clippy::disallowed_methods, reason = "git itself is what the job's `.git` must satisfy")]
    fn a_job_git_reads_the_repository_s_objects_and_answers_like_a_clone() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = mek_testkit::Scratch::new("job-git");
        let (git_dir, src) = (scratch.path().join("git"), scratch.path().join("src"));
        std::fs::create_dir_all(&src).expect("src");
        std::fs::write(src.join("a.txt"), "a\n").expect("a file");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&git_dir)
                .arg("--work-tree")
                .arg(&src)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", scratch.path())
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["add", "a.txt"]);
        git(&["commit", "-qm", "one"]);
        let commit = git(&["rev-parse", "HEAD"]);
        let objects = git_dir.join("objects");
        std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        std::fs::create_dir_all(src.join(".git/hooks")).expect("a job's old .git");
        job_git(&git_dir, &src, &commit).expect("job git");
        assert!(!src.join(".git/hooks").exists(), "made again, not reused");
        assert_eq!(std::fs::metadata(&objects).expect("objects").permissions().mode() & 0o055, 0o055, "others may read");
        let job = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&src)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", scratch.path())
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        assert_eq!(job(&["rev-parse", "HEAD"]), commit);
        assert_eq!(job(&["ls-files"]), "a.txt");
        assert_eq!(job(&["status", "--porcelain"]), "", "{}", job(&["status"]));
        assert_eq!(job(&["show", "HEAD:a.txt"]), "a", "the blobs come from the repository");
    }

    #[test]
    fn a_checkout_wants_a_full_commit_id() {
        // Refused before anything is read or written.
        let scratch = Path::new("/nonexistent");
        assert!(checkout(scratch, "o", "r", "t", "HEAD").is_err());
        assert!(checkout(scratch, "o", "r", "t", "abc").is_err());
    }
}
