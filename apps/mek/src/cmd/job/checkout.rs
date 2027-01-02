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

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context as _;
use base64::Engine as _;

use super::slot::{self, Moved};
use super::tree;

/// The repository, `owner` and `name`, that a GitHub tarball URL names:
/// `https://api.github.com/repos/<owner>/<name>/tarball/<commit>`.
pub(super) fn github_repo(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://api.github.com/repos/")?;
    let mut parts = rest.split('/');
    let (owner, name, tarball) = (parts.next()?, parts.next()?, parts.next()?);
    let fine = |s: &str| !s.is_empty() && !s.starts_with('.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    (tarball == "tarball" && fine(owner) && fine(name)).then_some((owner, name))
}

/// What a checkout is of: the commit, and its tree where mek names it ([`mek_machines::job::Spec::tree`]).
#[derive(Clone, Copy)]
pub(super) struct Want<'a> {
    pub(super) commit: &'a str,
    pub(super) tree: Option<&'a str>,
}

impl Want<'_> {
    fn check(&self) -> anyhow::Result<()> {
        let commit = self.commit;
        anyhow::ensure!(commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()), "not a commit: {commit:?}");
        Ok(())
    }
}

/// Moves `<cache>/src` to `want` of `owner/name` on GitHub, read with `token`, for a job of `kind` ([`slot::kind`]), and
/// answers it and what that did. Runs as root, with the network: before the job's own commands.
pub(super) fn checkout(cache: &Path, owner: &str, name: &str, token: &str, want: Want<'_>, kind: &str) -> anyhow::Result<(PathBuf, Moved)> {
    want.check()?;
    let moved = on_slot(cache, &format!("https://github.com/{owner}/{name}.git"), token, want, kind, root_only)?;
    Ok((cache.join("src"), moved))
}

/// [`checkout`] from `url`; a repository that isn't `trusted` is made again first. So is one whose checkout fails, once: a
/// machine stopped at the wrong moment can leave it without its configuration, or with an empty index, which git refuses at
/// every later checkout too. The new one takes its place only when it has the commit, so that a network that is down costs
/// the slot nothing, and the work tree starts empty: with no index, git can't say what is in the old one.
fn on_slot(cache: &Path, url: &str, token: &str, want: Want<'_>, kind: &str, trusted: impl Fn(&Path) -> bool) -> anyhow::Result<Moved> {
    let (git_dir, src, new) = (cache.join("git"), cache.join("src"), cache.join("git.new"));
    // Left by a machine that was stopped in the middle of the fetch below. Nothing else would ever free its room.
    if let Err(e) = remove(&new) {
        tracing::warn!(error = %format!("{e:#}"), "what an earlier checkout left stays on the slot's volume");
    }
    if trusted(&git_dir) {
        let moved = make_root_only(&git_dir).and_then(|()| move_to(&git_dir, &src, token, want, kind));
        let Err(e) = moved else { return moved };
        tracing::warn!(error = %format!("{e:#}"), "the slot's checkout failed: once more with a new repository");
    }
    remove(&new)?;
    make_root_only(&new)?;
    let fetched = new_repository(&new, url, token).and_then(|()| {
        Git { dir: &new, work: None, token }.fetch(&["fetch", "-q", "--no-tags", "--filter=blob:none", "origin", want.commit])
    });
    if let Err(e) = fetched {
        let _ = remove(&new);
        return Err(e);
    }
    remove(&src)?;
    remove(&git_dir)?;
    std::fs::rename(&new, &git_dir).with_context(|| format!("moving the new repository to {}", git_dir.display()))?;
    move_to(&git_dir, &src, token, want, kind)
}

/// Makes the slot's repository in `git_dir`: partial, its blobs fetched from `url` as a checkout needs them.
fn new_repository(git_dir: &Path, url: &str, token: &str) -> anyhow::Result<()> {
    let git = Git { dir: git_dir, work: None, token };
    git.run(&["init", "-q"])?;
    for (key, value) in [
        ("core.bare", "false"),
        ("remote.origin.url", url),
        ("remote.origin.promisor", "true"),
        ("remote.origin.partialclonefilter", "blob:none"),
        ("extensions.partialClone", "origin"),
        ("gc.auto", "0"),
    ] {
        git.run(&["config", key, value])?;
    }
    Ok(())
}

/// Moves `src` to `commit`, and records the job in `git_dir` ([`slot::record`]). A file whose content is the same in the
/// commit `src` was at keeps its modification time, whosever commit that was. One that differs gets a new time, also when
/// the checkout goes back to an earlier commit: its old time would have cargo take for fresh what was built in between.
///
/// The files are compared with the commit's tree afterwards ([`tree`]).
fn move_to(git_dir: &Path, src: &Path, token: &str, want: Want<'_>, kind: &str) -> anyhow::Result<Moved> {
    let commit = want.commit;
    // The work tree is the job's: a link in its place would have root write elsewhere.
    if std::fs::symlink_metadata(src).is_ok_and(|m| !m.is_dir()) {
        remove(src)?;
    }
    std::fs::create_dir_all(src).with_context(|| format!("making {}", src.display()))?;
    // One job has the slot at a time, so a lock is what a machine stopped in the middle of a checkout left. With it git
    // refuses this checkout and every later one, and a source elsewhere has cargo build every crate again.
    for lock in ["index.lock", "HEAD.lock", "shallow.lock"] {
        remove(&git_dir.join(lock))?;
    }
    let git = Git { dir: git_dir, work: Some(src), token };
    let (last, same) = before(&git, kind);
    let began = Instant::now();
    git.fetch(&["fetch", "-q", "--no-tags", "--filter=blob:none", "origin", commit])?;
    let fetched = began.elapsed();
    // What git writes from here on is as new as this file, by the same clock: the file system's.
    let mark = git_dir.join("mek-mark");
    let since = std::fs::write(&mark, "").and_then(|()| std::fs::metadata(&mark)?.modified()).unwrap_or_else(|e| {
        // Only the count of rewritten files needs it, and this clock is close to that one.
        tracing::warn!(error = %e, "marking the time of the slot's checkout");
        SystemTime::now()
    });
    let began = Instant::now();
    exact(git_dir)?;
    git.run(&["checkout", "-q", "--force", "--detach", commit])?;
    git.run(&["clean", "-q", "-ffdx"])?;
    let checked_out = began.elapsed();
    let began = Instant::now();
    let known = tree::Known::of(git_dir);
    // What is known of these files is no more once they are the job's; the hand-over has it written again.
    tree::Known::forget(git_dir)?;
    let tree = git.compared(want, &known)?;
    let compared = began.elapsed();
    let files = git.output(&["ls-files", "-z"])?;
    let rewritten = slot::written_since(src, files.split('\0').filter(|f| !f.is_empty()), since);
    job_git(git_dir, src, commit)?;
    note(git_dir, commit, kind, false);
    let far = |job: slot::Earlier| {
        let files = git.differ(&job.commit, commit);
        (job, files)
    };
    Ok(Moved { last: last.map(far), same: same.map(far), rewritten, fetched, checked_out, compared, files: tree })
}

/// Records the slot's files as they are now, in the job's hands and before its first process ([`tree::Known`]). A failure is
/// only logged: the next job reads them all.
pub(super) fn handed(cache: &Path, moved: &Moved) {
    if let Err(e) = tree::Known::record(&cache.join("git"), &cache.join("src"), &moved.files) {
        tracing::warn!(error = %format!("{e:#}"), "recording the slot's files");
    }
}

/// Has git write every file as the commit has it, byte for byte. Only mek's own git commands read this file.
fn exact(git_dir: &Path) -> anyhow::Result<()> {
    let info = git_dir.join("info");
    std::fs::create_dir_all(&info).with_context(|| format!("making {}", info.display()))?;
    std::fs::write(info.join("attributes"), EXACT).with_context(|| format!("writing {}", info.join("attributes").display()))
}

/// The attributes of [`exact`]: git converts nothing.
pub(in crate::cmd) const EXACT: &str = "* -text -eol -crlf -ident -filter -working-tree-encoding -export-ignore -export-subst\n";

/// Records the slot's job ([`slot::record`]). A failure is only logged: the checkout is good without it.
fn note(git_dir: &Path, commit: &str, kind: &str, ended: bool) {
    if let Err(e) = slot::record(git_dir, commit, kind, ended) {
        tracing::warn!(error = %format!("{e:#}"), "recording the slot's job");
    }
}

/// The slot's last job, and its last of `kind` whose command ended: one that was cut off may have built nothing. The checkout's own `HEAD` says where it is; the record says whose that was.
fn before(git: &Git<'_>, kind: &str) -> (Option<slot::Earlier>, Option<slot::Earlier>) {
    let mut jobs = slot::earlier(git.dir);
    let same = jobs.iter().find(|j| j.ended && j.kind.as_deref() == Some(kind)).cloned();
    let head = git.output(&["rev-parse", "--verify", "-q", "HEAD^{commit}"]).ok().map(|head| head.trim().to_owned());
    let last = head.map(|commit| {
        let recorded = jobs.pop().filter(|j| j.commit == commit);
        recorded.unwrap_or(slot::Earlier { commit, kind: None, ended: true })
    });
    (last, same)
}

/// Records that the command of the job of `kind` at `commit` ended, for the slot's next job to say what its build is of.
pub(super) fn ended(cache: &Path, commit: &str, kind: &str) {
    note(&cache.join("git"), commit, kind, true);
}

/// Puts commit `commit` of `owner/name` in `dir` with a `.git` of its own, for a job on a machine with no slot's
/// checkout: `git fetch --depth=1` of the commit, then a checkout. Runs as root, with the network, before the job's own
/// commands.
///
/// Every object of the commit is in `.git` (a shallow fetch with its blobs, not a partial one: a partial clone
/// fetches blobs lazily, which a job with no network can't), so `git status`, `diff`, `ls-files`, `archive HEAD` and
/// `check-attr` answer offline. The `.git` has no remote, no promisor and no credential: the token goes in git's
/// environment for the fetch, never in its arguments or a file, and the URL is an argument, not a configured remote.
/// Measured on simee at efcc966 (2026-12-20, a cloud VM in Oregon, not a Fly region): the fetch took 3.7 s and the
/// checkout 1.4 s, 64 MB, against 4.8 s and 1.8 s for the tarball (docs/machines.md, "Git on every machine").
///
/// Its files are the commit's, byte for byte ([`exact`]), or the error is [`tree::NotTheCommits`]. What the comparison took
/// is the answer.
pub(super) fn git_source(dir: &Path, owner: &str, name: &str, token: &str, want: Want<'_>) -> anyhow::Result<Duration> {
    fetch_git(dir, &format!("https://github.com/{owner}/{name}.git"), token, want)
}

/// [`git_source`] from `url`.
fn fetch_git(dir: &Path, url: &str, token: &str, want: Want<'_>) -> anyhow::Result<Duration> {
    want.check()?;
    let commit = want.commit;
    anyhow::ensure!(!dir.join(".git").exists(), "{} has a .git already", dir.display());
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    anyhow::ensure!(std::fs::read_dir(dir)?.next().is_none(), "{} isn't empty", dir.display());
    let dot = dir.join(".git");
    let git = Git { dir: &dot, work: Some(dir), token };
    // No template: its sample hooks are not for a job to find.
    git.run(&["init", "-q", "--template="])?;
    // What the job's own git reads (as the job user, with no hooks to disable): the size and mtime that a hand-over
    // to `job` leaves alone, as for a slot (`Git::command`).
    for (key, value) in [("core.checkStat", "minimal"), ("core.trustctime", "false"), ("gc.auto", "0")] {
        git.run(&["config", key, value])?;
    }
    git.fetch(&["fetch", "-q", "--no-tags", "--depth=1", url, commit])?;
    exact(&dot)?;
    git.run(&["checkout", "-q", "--force", "--detach", commit])?;
    let began = Instant::now();
    git.compared(want, &tree::Known::default())?;
    let compared = began.elapsed();
    // The job's own git reads the repository's attributes, as in a clone (`git check-attr`, `git archive`).
    remove(&dot.join("info/attributes"))?;
    Ok(compared)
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

    /// Runs a `git fetch`, once more when it fails or crawls ([`super::CRAWLING_SECS`]), then with no limit on its speed.
    fn fetch(&self, args: &[&str]) -> anyhow::Result<()> {
        let mut first = self.command(args);
        first.env("GIT_HTTP_LOW_SPEED_LIMIT", super::CRAWLING.to_string()).env("GIT_HTTP_LOW_SPEED_TIME", super::CRAWLING_SECS.to_string());
        match Self::said(first, args) {
            Ok(_) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "fetching with git failed: again");
                self.run(args)
            }
        }
    }

    /// The commit's files, once the work tree has them and nothing else ([`tree::put_right`]).
    fn compared(&self, want: Want<'_>, known: &tree::Known) -> anyhow::Result<tree::Listing> {
        let src = self.work.context("a repository with no work tree")?;
        let commit = want.commit;
        let head = self.output(&["rev-parse", "HEAD", "HEAD^{tree}"])?;
        let (head, id) = head.trim().split_once('\n').context("git named no tree")?;
        anyhow::ensure!(head == commit, "the checkout is at {head}, not {commit}");
        let args = ["ls-tree", "-r", "-z", "--full-tree", id];
        let files = tree::commits(&Self::bytes(self.command(&args), &args)?, id, want.tree)?;
        tree::put_right(src, &files, known, || self.run(&["checkout", "-q", "--force", "--detach", commit]))?;
        Ok(files)
    }

    /// How many files differ between two commits, from their trees alone; `None` when one isn't here, which is no reason to
    /// fetch it, or when it takes longer than [`DIFF_LIMIT`].
    fn differ(&self, from: &str, to: &str) -> Option<u32> {
        let args = ["diff-tree", "-r", "--no-renames", "--name-only", "-z", from, to];
        let mut command = self.command(&args);
        command.env("GIT_NO_LAZY_FETCH", "1");
        let files = within(command, DIFF_LIMIT)?;
        u32::try_from(files.split(|b| *b == 0).filter(|f| !f.is_empty()).count()).ok()
    }

    fn output(&self, args: &[&str]) -> anyhow::Result<String> {
        Self::said(self.command(args), args)
    }

    fn said(command: Command, args: &[&str]) -> anyhow::Result<String> {
        Self::bytes(command, args).map(|out| String::from_utf8_lossy(&out).into_owned())
    }

    fn bytes(mut command: Command, args: &[&str]) -> anyhow::Result<Vec<u8>> {
        let out = command.output().context("starting git")?;
        anyhow::ensure!(out.status.success(), "git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
        Ok(out.stdout)
    }
}

/// How long a job waits for the count of files that differ: it only explains the job's time.
const DIFF_LIMIT: Duration = Duration::from_secs(1);

/// What `command` prints when it ends well within `limit`; it is killed when it doesn't.
fn within(mut command: Command, limit: Duration) -> Option<Vec<u8>> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut pipe = child.stdout.take()?;
    let (send, said) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let read = pipe.read_to_end(&mut out).map(|_| out);
        let _ = send.send(read);
    });
    let out = said.recv_timeout(limit).ok().and_then(Result::ok);
    if out.is_none() {
        let _ = child.kill();
    }
    let ended = child.wait().ok()?;
    out.filter(|_| ended.success())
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

    fn at(commit: &str) -> Want<'_> {
        Want { commit, tree: None }
    }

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

    /// `git` with `args` in `dir`, as a job's own would be: no configuration but the repository's, answering its output.
    #[expect(clippy::disallowed_methods, reason = "git itself is what the job's `.git` must satisfy")]
    fn git_in(dir: &Path, home: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", home)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .expect("git")
    }

    fn git_out(dir: &Path, home: &Path, args: &[&str]) -> String {
        let out = git_in(dir, home, args);
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn a_machine_with_no_checkout_fetches_the_commit_with_a_git_that_answers_offline() {
        let scratch = mek_testkit::Scratch::new("git-source");
        let (origin, dir) = (scratch.path().join("origin"), scratch.path().join("src"));
        std::fs::create_dir_all(origin.join("scripts")).expect("origin");
        let git = |args: &[&str]| git_out(&origin, scratch.path(), args);
        git(&["init", "-q"]);
        std::fs::write(origin.join("old.txt"), "old\n").expect("old");
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        std::fs::write(origin.join("scripts/test.sh"), "#!/bin/sh\ntrue\n").expect("script");
        std::fs::write(origin.join(".gitattributes"), "*.sh text eol=lf\n").expect("attributes");
        git(&["add", "."]);
        git(&["update-index", "--chmod=+x", "scripts/test.sh"]);
        git(&["commit", "-qm", "two"]);
        let commit = git(&["rev-parse", "HEAD"]);
        let url = format!("file://{}", origin.display());
        let token = "not-a-real-token-for-tests";
        assert!(fetch_git(&dir, &url, token, at(&commit)).is_ok());

        // Offline: the repository it came from is gone, and nothing was left to ask for a blob.
        std::fs::remove_dir_all(&origin).expect("origin gone");
        let job = |args: &[&str]| git_out(&dir, scratch.path(), args);
        assert_eq!(job(&["rev-parse", "HEAD"]), commit);
        assert_eq!(job(&["status", "--porcelain"]), "", "{}", job(&["status"]));
        assert_eq!(job(&["ls-files"]), ".gitattributes\nold.txt\nscripts/test.sh");
        assert_eq!(job(&["diff", "--stat"]), "");
        assert_eq!(job(&["show", "HEAD:old.txt"]), "old");
        assert!(git_in(&dir, scratch.path(), &["archive", "HEAD", "-o", "/dev/null"]).status.success(), "archive HEAD");
        assert!(job(&["check-attr", "eol", "scripts/test.sh"]).ends_with("eol: lf"));
        std::fs::write(dir.join("old.txt"), "changed\n").expect("edit");
        assert_eq!(job(&["diff", "--name-only"]), "old.txt", "a change shows");

        // Nothing it shouldn't have: no remote, no promisor, no credential, no hooks.
        assert_eq!(job(&["remote"]), "");
        let config = std::fs::read_to_string(dir.join(".git/config")).expect("config");
        assert!(!config.contains("promisor") && !config.contains("url") && !config.contains("extraheader"), "{config}");
        assert!(!dir.join(".git/hooks").exists(), "no sample hooks");
        let mut todo = vec![dir.join(".git")];
        while let Some(path) = todo.pop() {
            if path.is_dir() {
                todo.extend(std::fs::read_dir(&path).expect("list").map(|e| e.expect("entry").path()));
            } else if let Ok(text) = std::fs::read(&path) {
                assert!(!text.windows(token.len()).any(|w| w == token.as_bytes()), "the token is in {}", path.display());
            }
        }
    }

    /// What makes a slot warm: cargo builds a crate again when a file of it has a newer time than its build.
    #[test]
    #[cfg(unix)]
    fn a_checkout_on_a_slot_leaves_the_time_of_every_file_that_did_not_change() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = mek_testkit::Scratch::new("slot-checkout");
        let path = |p: &str| scratch.path().join(p);
        let (origin, git_dir, src) = (path("origin"), path("git"), path("src"));
        for dir in [&origin, &git_dir] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        let git = |args: &[&str]| git_out(&origin, scratch.path(), args);
        git(&["init", "-q"]);
        for key in ["uploadpack.allowFilter", "uploadpack.allowAnySHA1InWant"] {
            git(&["config", key, "true"]);
        }
        let commit = |files: &[(&str, &str)]| {
            for (name, text) in files {
                std::fs::write(origin.join(name), text).expect("a file");
            }
            git(&["add", "."]);
            git(&["commit", "-qm", "c"]);
            git(&["rev-parse", "HEAD"])
        };
        let a = commit(&[("same.rs", "same"), ("one.rs", "a"), ("two.rs", "a")]);
        let b = commit(&[("one.rs", "b")]);
        // Another pull request's, from `a`.
        git(&["checkout", "-q", "--detach", &a]);
        let c = commit(&[("two.rs", "c"), ("new.rs", "c")]);

        new_repository(&git_dir, &format!("file://{}", origin.display()), "t").expect("a repository");
        let time = |name: &str| std::fs::metadata(src.join(name)).expect("there").modified().expect("a time");
        let times = || ["same.rs", "one.rs", "two.rs"].map(time);
        let to = |commit: &str, kind: &str| {
            let moved = move_to(&git_dir, &src, "t", at(commit), kind).expect("moved");
            let job = |at: Option<slot::Distance>| at.map(|(job, files)| (job.commit, job.ended, files));
            // The hand-over to `job` gives each file a new ctime, and its command leaves files of its own.
            for name in ["same.rs", "one.rs", "two.rs"] {
                std::fs::set_permissions(src.join(name), std::fs::Permissions::from_mode(0o600)).expect("chmod");
            }
            std::fs::write(src.join("left.txt"), "x").expect("left");
            (moved.rewritten, job(moved.last), job(moved.same))
        };
        assert_eq!(to(&a, "test/1"), (3, None, None), "a new slot");
        let at_a = times();
        slot::record(&git_dir, &a, "test/1", true).expect("ended");

        assert_eq!(to(&b, "lint/1"), (1, Some((a.clone(), true, Some(1))), None));
        let at_b = times();
        assert_eq!((at_b[0], at_b[2]), (at_a[0], at_a[2]), "what didn't change keeps its time");
        assert!(at_b[1] > at_a[1]);

        // Back to `a`: cargo must see the file that went there and back as changed, or it takes what `b` built for it.
        assert_eq!(to(&a, "test/1"), (1, Some((b.clone(), false, Some(1))), Some((a.clone(), true, Some(0)))));
        let back = times();
        assert!(back[0] == at_a[0] && back[2] == at_a[2] && back[1] > at_b[1]);

        // Another pull request's commit, after a machine that stopped in the middle of a checkout.
        for lock in ["index.lock", "HEAD.lock"] {
            std::fs::write(git_dir.join(lock), "").expect("a lock");
        }
        assert_eq!(to(&c, "test/1").0, 2);
        assert_eq!((time("same.rs"), time("one.rs")), (back[0], back[1]));

        // The same commit again: nothing is written. What a job changed in a file of the commit is.
        assert_eq!(to(&c, "test/1").0, 0);
        std::fs::write(src.join("same.rs"), "changed by a test").expect("changed");
        assert_eq!(to(&c, "test/1").0, 1);
    }

    #[test]
    #[cfg(unix)]
    fn a_slots_repository_that_git_refuses_is_made_again_and_one_with_no_network_is_kept() {
        let scratch = mek_testkit::Scratch::new("slot-remade");
        let (origin, cache) = (scratch.path().join("origin"), scratch.path().join("cache"));
        for dir in [&origin, &cache] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        let git = |args: &[&str]| git_out(&origin, scratch.path(), args);
        git(&["init", "-q"]);
        git(&["config", "uploadpack.allowFilter", "true"]);
        std::fs::write(origin.join("a.rs"), "a").expect("a file");
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        let commit = git(&["rev-parse", "HEAD"]);
        let url = format!("file://{}", origin.display());
        let (git_dir, src) = (cache.join("git"), cache.join("src"));
        let to = |url: &str, commit: &str| on_slot(&cache, url, "t", at(commit), "test/1", Path::is_dir);
        let good = || {
            assert_eq!(std::fs::read_to_string(src.join("a.rs")).expect("there"), "a");
            assert!(!src.join("left.rs").exists() && !cache.join("git.new").exists());
            assert_eq!(git_out(&src, scratch.path(), &["status", "--porcelain"]), "");
        };
        // Stopped in the first `init`, before any configuration.
        std::fs::create_dir_all(&git_dir).expect("a start of a repository");
        assert_eq!(to(&url, &commit).expect("made again").rewritten, 1);
        good();

        // An empty index, over a work tree that isn't the commit's.
        std::fs::write(git_dir.join("index"), "").expect("an empty index");
        std::fs::write(src.join("a.rs"), "another commit's").expect("changed");
        std::fs::write(src.join("left.rs"), "left").expect("left");
        assert_eq!(to(&url, &commit).expect("made again").rewritten, 1);
        good();

        // A commit that can't be had is no reason to lose what the slot has.
        assert!(to(&format!("{url}-gone"), &"b".repeat(40)).is_err());
        // Nor does what a machine stopped in such a fetch left stay, though the slot's repository is good.
        std::fs::create_dir_all(cache.join("git.new/objects")).expect("a start of a new repository");
        assert_eq!(to(&url, &commit).expect("as it was").rewritten, 0);
        good();

        // A record and a mark that can't be written cost the line, not the checkout.
        for name in ["mek-jobs", "mek-mark"] {
            let _ = std::fs::remove_file(git_dir.join(name));
            std::fs::create_dir_all(git_dir.join(name).join("x")).expect("a directory in its place");
        }
        let moved = to(&url, &commit).expect("checked out");
        assert!(moved.same.is_none() && git_dir.join("mek-mark").is_dir(), "the same repository: {moved:?}");
        good();
    }

    /// A repository with a file of each kind: its commit, and that commit's tree.
    #[cfg(unix)]
    fn of_every_kind(origin: &Path, home: &Path) -> (String, String) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(origin.join("a/b")).expect("origin");
        let git = |args: &[&str]| git_out(origin, home, args);
        git(&["init", "-q"]);
        for key in ["uploadpack.allowFilter", "uploadpack.allowAnySHA1InWant"] {
            git(&["config", key, "true"]);
        }
        let attributes = "*.bat text eol=crlf\n*.id ident\n*.u16 working-tree-encoding=UTF-16\n*.big filter=lfs -text\n";
        let big = "version https://git-lfs.github.com/spec/v1\noid sha256:00\nsize 1\n";
        let files = [
            (".gitattributes", attributes),
            ("a/b/run.sh", "#!/bin/sh\n"),
            ("a.bat", "one\ntwo\n"),
            ("a.id", "$Id$\n"),
            ("a.u16", "text\n"),
            ("a.big", big),
            ("a-0", ""),
            ("a0", "as it is\r\n"),
        ];
        for (name, text) in files {
            std::fs::write(origin.join(name), text).expect("a file");
        }
        std::fs::set_permissions(origin.join("a/b/run.sh"), std::fs::Permissions::from_mode(0o755)).expect("chmod");
        std::os::unix::fs::symlink("b/run.sh", origin.join("a/link")).expect("a link");
        std::os::unix::fs::symlink("nowhere", origin.join("dangling")).expect("a link");
        // Committed as the files are.
        std::fs::write(origin.join(".git/info/attributes"), EXACT).expect("attributes");
        git(&["add", "."]);
        git(&["update-index", "--add", "--cacheinfo", &format!("160000,{},module", "1".repeat(40))]);
        git(&["commit", "-qm", "one"]);
        (git(&["rev-parse", "HEAD"]), git(&["rev-parse", "HEAD^{tree}"]))
    }

    /// What each kind of repository gets: the bytes that are committed, LF where a checkout would have CRLF, and a pointer
    /// for a file of LFS. A submodule is an empty directory.
    #[test]
    #[cfg(unix)]
    fn a_fetched_source_has_the_commits_bytes() {
        let scratch = mek_testkit::Scratch::new("git-source-exact");
        let (origin, dir) = (scratch.path().join("origin"), scratch.path().join("src"));
        let (commit, tree) = of_every_kind(&origin, scratch.path());
        let url = format!("file://{}", origin.display());
        fetch_git(&dir, &url, "t", Want { commit: &commit, tree: Some(&tree) }).expect("fetched");
        let text = |name: &str| std::fs::read_to_string(dir.join(name)).expect("there");
        assert_eq!((text("a.bat"), text("a.id"), text("a.u16")), ("one\ntwo\n".into(), "$Id$\n".into(), "text\n".into()));
        assert_eq!(text("a0"), "as it is\r\n");
        assert!(text("a.big").starts_with("version https://git-lfs") && text("a/link") == "#!/bin/sh\n");
        assert_eq!(std::fs::read_dir(dir.join("module")).expect("an empty directory").count(), 0);
        // The job's git reads the repository's attributes, not mek's, and finds nothing changed.
        let job = |args: &[&str]| git_out(&dir, scratch.path(), args);
        assert!(job(&["check-attr", "eol", "a.bat"]).ends_with("eol: crlf"));
        assert_eq!(job(&["status", "--porcelain"]), "");

        let other = scratch.path().join("other");
        let wrong = Want { commit: &commit, tree: Some("0000000000000000000000000000000000000001") };
        assert!(format!("{:#}", fetch_git(&other, &url, "t", wrong).expect_err("another tree")).contains("mek asked for"));
    }

    /// A slot's files are compared with the commit's tree for each job, and those that differ are written again.
    #[test]
    #[cfg(unix)]
    fn a_slots_files_are_compared_with_the_commits() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = mek_testkit::Scratch::new("slot-compared");
        let (origin, cache) = (scratch.path().join("origin"), scratch.path().join("cache"));
        std::fs::create_dir_all(&cache).expect("cache");
        let (commit, tree) = of_every_kind(&origin, scratch.path());
        let (url, src) = (format!("file://{}", origin.display()), cache.join("src"));
        let to = || {
            let want = Want { commit: &commit, tree: Some(&tree) };
            let moved = on_slot(&cache, &url, "t", want, "test/1", Path::is_dir).expect("moved");
            handed(&cache, &moved);
            moved.rewritten
        };
        let same = || {
            let listing = git_in(&origin, scratch.path(), &["ls-tree", "-r", "-z", "--full-tree", &tree]).stdout;
            tree::check(&src, &listing, &tree).map_err(|e| e.to_string())
        };
        assert_eq!((to(), same()), (10, Ok(())), "a new slot");
        assert_eq!((to(), same()), (0, Ok(())), "nothing to do");

        let at = src.join("a0");
        let time = std::fs::metadata(&at).and_then(|m| m.modified()).expect("its time");
        std::fs::write(&at, "as it was\r\n").expect("the same size");
        std::fs::File::options().write(true).open(&at).and_then(|f| f.set_modified(time)).expect("its time set back");
        assert_eq!(
            git_out(&src, scratch.path(), &["-c", "core.checkStat=minimal", "-c", "core.trustctime=false", "diff", "--name-only"]),
            ""
        );
        assert!(same().is_err());
        assert_eq!((to(), same()), (1, Ok(())), "only that file is written again");

        // A mode, a file gone, one more, links for a file and for a directory, a directory for a file, and a pipe.
        std::fs::set_permissions(src.join("a/b/run.sh"), std::fs::Permissions::from_mode(0o644)).expect("chmod");
        std::fs::remove_file(src.join("a-0")).expect("gone");
        std::fs::write(src.join("module/x"), "x").expect("more");
        for (name, to) in [("a.id", "a0"), ("dangling", "a0")] {
            std::fs::remove_file(src.join(name)).expect("gone");
            std::os::unix::fs::symlink(to, src.join(name)).expect("a link");
        }
        std::fs::remove_file(src.join("a.bat")).expect("gone");
        std::fs::create_dir_all(src.join("a.bat/x")).expect("a directory");
        assert!(git_in(&src, scratch.path(), &["init", "-q", "nested"]).status.success());
        assert_eq!((to() > 0, same()), (true, Ok(())));

        std::fs::rename(src.join("a"), scratch.path().join("elsewhere")).expect("moved");
        std::os::unix::fs::symlink(scratch.path().join("elsewhere"), src.join("a")).expect("a link");
        assert_eq!((to() > 0, same()), (true, Ok(())));
        assert!(scratch.path().join("elsewhere/b/run.sh").exists(), "what a link points to isn't touched");
    }

    #[test]
    #[cfg(unix)]
    #[expect(clippy::disallowed_methods, reason = "a child that is killed when its time is up")]
    fn a_count_that_takes_too_long_is_given_up() {
        let mut slow = Command::new("sleep");
        slow.arg("600");
        assert_eq!(within(slow, Duration::ZERO), None);
        let mut quick = Command::new("echo");
        quick.arg("x");
        assert_eq!(within(quick, Duration::from_secs(60)), Some(b"x\n".to_vec()));
        assert_eq!(within(Command::new("false"), Duration::from_secs(60)), None, "what failed has no count");
    }

    #[test]
    fn a_failed_fetch_is_an_error_and_a_source_that_isn_t_empty_or_has_a_git_is_refused() {
        let scratch = mek_testkit::Scratch::new("git-source-fails");
        let commit = "a".repeat(40);
        let dir = scratch.path().join("src");
        let missing = format!("file://{}", scratch.path().join("nowhere").display());
        let why = format!("{:#}", fetch_git(&dir, &missing, "t", at(&commit)).expect_err("no such repository"));
        assert!(why.contains("git fetch failed"), "{why}");
        assert!(fetch_git(&dir, &missing, "t", at(&commit)).is_err(), "a .git left by the failure is no source to reuse");
        let full = scratch.path().join("full");
        std::fs::create_dir_all(&full).expect("full");
        std::fs::write(full.join("a"), "a").expect("a");
        assert!(format!("{:#}", fetch_git(&full, &missing, "t", at(&commit)).expect_err("not empty")).contains("isn't empty"));
        assert!(fetch_git(&full, &missing, "t", at("HEAD")).is_err(), "a full commit id only");
    }

    #[test]
    fn a_checkout_wants_a_full_commit_id() {
        // Refused before anything is read or written.
        let scratch = Path::new("/nonexistent");
        assert!(checkout(scratch, "o", "r", "t", at("HEAD"), "test/1").is_err());
        assert!(checkout(scratch, "o", "r", "t", at("abc"), "test/1").is_err());
    }
}
