//! `mek tool shell-lint`: shellcheck, shfmt, actionlint, zizmor and yamllint over a repository's scripts, workflows and YAML.
//!
//! The tools run in a copy of the tree ([`View`]) without the files that `mek_core::shell_inputs` leaves out, which mek
//! doesn't name as the job's inputs either: a pass can't have come from a file whose change wouldn't run the lint again.
//! Where the repository's configuration sends a tool to such files, both sides take the whole tree.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use mek_core::shell_inputs::{YAMLLINT_CONFIGS, config_widens, is_left_out, link_widens};

use super::{Stdio, parallel, parallelism, process};

/// The shell tools, in the order their output is shown.
const TOOLS: &[&str] = &["shellcheck", "shfmt", "actionlint", "zizmor", "yamllint"];

/// The most files one shellcheck or shfmt call gets.
const CHUNK: usize = 200;

pub(super) fn run(root: &Path, named: &[String]) -> anyhow::Result<i32> {
    if let Some(unknown) = named.iter().find(|t| !TOOLS.contains(&t.as_str())) {
        bail!("mek tool shell-lint: no tool {unknown}");
    }
    match View::of(root)? {
        Some(view) => lint(&view.dir, named),
        None => lint(root, named),
    }
}

/// A copy of a tree without what `mek_core::shell_inputs` leaves out, removed when this drops.
struct View {
    dir: PathBuf,
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl View {
    /// The copy of `root`, or `None` where the tools take the whole tree: a link or a configuration may send one to a file
    /// that would be left out. mek decides the same, from the same files, when it names the job's inputs.
    #[expect(clippy::disallowed_methods, reason = "a scratch directory with an unguessable name, removed on drop")]
    fn of(root: &Path) -> anyhow::Result<Option<View>> {
        let mut entries = Entries::default();
        entries.read(root, Path::new(""))?;
        for config in YAMLLINT_CONFIGS {
            let at = root.join(config);
            if at.is_file() && config_widens(&std::fs::read(&at).with_context(|| format!("reading {config}"))?) {
                return Ok(None);
            }
        }
        if entries.links.iter().any(|link| link_widens(&name(link))) {
            return Ok(None);
        }
        let unguessable: [u8; 16] =
            ring::rand::generate(&ring::rand::SystemRandom::new()).map_err(|_| anyhow::anyhow!("no random bytes"))?.expose();
        let suffix: String = unguessable.iter().map(|b| format!("{b:02x}")).collect();
        let view = View { dir: std::env::temp_dir().join(format!("mek-shell-lint-{suffix}")) };
        std::fs::create_dir_all(&view.dir).with_context(|| format!("making {}", view.dir.display()))?;
        for file in entries.files.iter().filter(|file| !is_left_out(&name(file))) {
            let (from, to) = (root.join(file), view.place(file)?);
            // A second name for the file costs less than a second file, where both are on one file system.
            if std::fs::hard_link(&from, &to).is_err() {
                std::fs::copy(&from, &to).with_context(|| format!("copying {}", file.display()))?;
            }
        }
        for link in &entries.links {
            let target = std::fs::read_link(root.join(link)).with_context(|| format!("reading the link {}", link.display()))?;
            // One that leaves the tree would lead back to files that are no inputs.
            if stays_inside(link, &target) {
                symlink(&target, &view.place(link)?).with_context(|| format!("making the link {}", link.display()))?;
            }
        }
        Ok(Some(view))
    }

    /// Where `path` goes, with its directory made.
    fn place(&self, path: &Path) -> anyhow::Result<PathBuf> {
        let to = self.dir.join(path);
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
        }
        Ok(to)
    }
}

/// The last part of `path`, which is all that says whether a file is an input.
fn name(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name().unwrap_or_default().to_string_lossy()
}

/// Whether the link at `link`, a path from the tree's root, points into the tree, read as text.
fn stays_inside(link: &Path, target: &Path) -> bool {
    use std::path::Component;
    let mut depth = link.components().count().saturating_sub(1);
    target.components().all(|part| match part {
        Component::Normal(_) => {
            depth = depth.saturating_add(1);
            true
        }
        Component::CurDir => true,
        Component::ParentDir => {
            let above = depth.checked_sub(1);
            depth = above.unwrap_or(0);
            above.is_some()
        }
        Component::RootDir | Component::Prefix(_) => false,
    })
}

#[cfg(unix)]
fn symlink(target: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

/// No machine of mek's runs Windows, and a link there needs a right most users lack: it is left out.
#[cfg(not(unix))]
fn symlink(_target: &Path, _at: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The files and links of a tree, by their path from its root; git's own directory, at the root, is no part of it.
#[derive(Default)]
struct Entries {
    files: Vec<PathBuf>,
    links: Vec<PathBuf>,
}

impl Entries {
    fn read(&mut self, root: &Path, below: &Path) -> anyhow::Result<()> {
        let dir = root.join(below);
        for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let path = below.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                self.links.push(path);
            } else if kind.is_file() {
                self.files.push(path);
            } else if kind.is_dir() && path != Path::new(".git") {
                self.read(root, &path)?;
            }
        }
        Ok(())
    }
}

/// One call: its tool, its command and how much there is to read, which orders the work and nothing else.
struct Job {
    tool: &'static str,
    argv: Vec<String>,
    weight: u64,
}

fn lint(root: &Path, named: &[String]) -> anyhow::Result<i32> {
    let workflows = root.join(".github/workflows").is_dir();
    let yaml_config = YAMLLINT_CONFIGS.iter().any(|c| root.join(c).is_file());
    let tools: Vec<&'static str> = if named.is_empty() {
        TOOLS
            .iter()
            .copied()
            .filter(|t| match *t {
                "actionlint" | "zizmor" => workflows,
                "yamllint" => yaml_config,
                _ => true,
            })
            .collect()
    } else {
        named.iter().filter_map(|name| TOOLS.iter().copied().find(|tool| tool == name)).collect()
    };
    let scripts = if tools.iter().any(|t| matches!(*t, "shellcheck" | "shfmt")) { shell_files(root)? } else { Vec::new() };
    let mut jobs: Vec<Job> = Vec::new();
    for tool in &tools {
        let owned = |w: &[&str]| -> Vec<String> { w.iter().map(|w| (*w).to_owned()).collect() };
        let words = match *tool {
            "shellcheck" => owned(&["shellcheck"]),
            "shfmt" => owned(&["shfmt", "-d"]),
            "actionlint" => actionlint_argv(root)?,
            "zizmor" => owned(&["zizmor", "--offline", "--no-progress", ".github/workflows"]),
            _ => owned(&["yamllint", "--strict", "."]),
        };
        if matches!(*tool, "shellcheck" | "shfmt") {
            // shellcheck takes seconds for a script that sources a long one, whatever its own size, and nothing to start: a
            // call each keeps those from sharing one. But where it doesn't open every file a script sources, it says SC1091 of
            // one that isn't in the same call, so there the calls stay as they are. shfmt takes milliseconds for them all.
            for (files, weight) in calls(&scripts, parallelism(), *tool == "shellcheck" && follows_sources(root)?) {
                jobs.push(Job { tool, argv: words.iter().cloned().chain(files).collect(), weight });
            }
        } else {
            // One call for all it reads: it starts before any script's.
            jobs.push(Job { tool, argv: words, weight: u64::MAX });
        }
    }
    // At once, the longest first, so that no long one starts when the others are done. What they say is shown in the
    // jobs' own order, whichever ended first.
    let order = longest_first(&jobs);
    let ran = parallel(root, order.iter().filter_map(|at| jobs.get(*at)).map(|job| job.argv.clone()).collect())?;
    let mut ended: Vec<(usize, (bool, String))> = order.into_iter().zip(ran).collect();
    ended.sort_by_key(|(at, _)| *at);
    let mut failed: Vec<&str> = Vec::new();
    let mut said = std::collections::BTreeSet::new();
    for (job, (_, (ok, out))) in jobs.iter().zip(&ended) {
        if said.insert(job.tool) {
            println!("== {}", job.tool);
        }
        print!("{out}");
        if !ok && !failed.contains(&job.tool) {
            failed.push(job.tool);
        }
    }
    for tool in &tools {
        if matches!(*tool, "shellcheck" | "shfmt") && scripts.is_empty() {
            println!("== {tool}\nno shell scripts");
        }
    }
    if failed.is_empty() {
        Ok(0)
    } else {
        println!("failed: {}", failed.join(", "));
        Ok(1)
    }
}

/// The jobs' places in the list, the heaviest first and equal ones as they are.
fn longest_first(jobs: &[Job]) -> Vec<usize> {
    let mut order: Vec<(usize, u64)> = jobs.iter().map(|job| job.weight).enumerate().collect();
    order.sort_by_key(|(_, weight)| std::cmp::Reverse(*weight));
    order.into_iter().map(|(at, _)| at).collect()
}

/// `scripts`, with their sizes, cut into the calls of one tool, in their order, each with its size. `alone`: a call for each
/// script. Otherwise one for each processor.
fn calls(scripts: &[(String, u64)], processors: usize, alone: bool) -> Vec<(Vec<String>, u64)> {
    let each = if alone { 1 } else { scripts.len().div_ceil(processors.max(1)).clamp(1, CHUNK) };
    let call = |chunk: &[(String, u64)]| {
        let size = chunk.iter().fold(0u64, |sum, (_, bytes)| sum.saturating_add(*bytes));
        (chunk.iter().map(|(file, _)| file.clone()).collect(), size)
    };
    scripts.chunks(each).map(call).collect()
}

/// Whether shellcheck opens every file a script sources, so that what it finds in one doesn't depend on which others
/// share its call: the root's `.shellcheckrc` says `external-sources=true`, and no other configuration in the tree may say
/// anything else.
fn follows_sources(root: &Path) -> anyhow::Result<bool> {
    let mut entries = Entries::default();
    entries.read(root, Path::new(""))?;
    let named = |path: &Path, names: &[&str]| names.contains(&&*name(path));
    let text = |path: &Path| std::fs::read_to_string(root.join(path)).unwrap_or_default();
    let says = |path: &Path| text(path).lines().any(|line| line.trim() == "external-sources=true");
    Ok(says(Path::new(".shellcheckrc"))
        && entries.links.iter().all(|link| !named(link, &[".shellcheckrc", "shellcheckrc", ".editorconfig"]))
        && entries.files.iter().filter(|file| named(file, &[".shellcheckrc", "shellcheckrc"])).all(|file| says(file))
        && entries.files.iter().filter(|file| named(file, &[".editorconfig"])).all(|file| !text(file).contains("shellcheck.")))
}

/// actionlint over the workflow files by name, with the repository's config when it has one: given no files,
/// actionlint looks for the project through `.git`, which a source unpacked from a tarball doesn't have.
fn actionlint_argv(root: &Path) -> anyhow::Result<Vec<String>> {
    // Without pyflakes, which it would run on Python steps where `PATH` has one: mek's image has none, and pins none.
    let mut argv = vec!["actionlint".to_owned(), "-pyflakes=".to_owned()];
    if let Some(config) = [".github/actionlint.yaml", ".github/actionlint.yml"].into_iter().find(|c| root.join(c).is_file()) {
        argv.extend(["-config-file".to_owned(), config.to_owned()]);
    }
    let mut files: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(root.join(".github/workflows")).context("reading .github/workflows")? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if Path::new(&name).extension().is_some_and(|e| e == "yml" || e == "yaml") {
            files.push(format!(".github/workflows/{name}"));
        }
    }
    files.sort();
    argv.extend(files);
    Ok(argv)
}

/// The shell scripts as shfmt finds them (by extension and shebang), less what `.editorconfig` ignores, with their sizes.
fn shell_files(root: &Path) -> anyhow::Result<Vec<(String, u64)>> {
    let out = process("shfmt")
        .args(["--apply-ignore", "-f", "."])
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()
        .context("running shfmt -f")?;
    if !out.status.success() {
        bail!("shfmt -f failed: {}", out.status);
    }
    let size = |file: &String| std::fs::metadata(root.join(file)).map_or(0, |found| found.len());
    Ok(script_names(&String::from_utf8_lossy(&out.stdout)).into_iter().map(|file| (file.clone(), size(&file))).collect())
}

/// The files `shfmt -f` listed, each from `./`: a script may be named `-w` or `--version`, which the tools would take
/// as an option.
fn script_names(listed: &str) -> Vec<String> {
    let mut files: Vec<String> = listed.lines().filter(|l| !l.is_empty()).map(|l| format!("./{l}")).collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
            std::fs::write(file, text).expect("write");
        }
    }

    fn seen(view: &View) -> Vec<String> {
        let mut entries = Entries::default();
        entries.read(&view.dir, Path::new("")).expect("read");
        entries.files.append(&mut entries.links);
        let mut seen: Vec<String> = entries.files.iter().map(|path| path.display().to_string()).collect();
        seen.sort();
        seen
    }

    #[test]
    fn a_scripts_name_is_never_an_option() {
        assert_eq!(script_names("b.sh\n--version\n\na/-w\n"), ["./--version", "./a/-w", "./b.sh"]);
    }

    #[test]
    fn actionlint_names_the_workflows_and_the_config_without_git() {
        let scratch = mek_testkit::Scratch::new("tool-actionlint");
        let root = scratch.path();
        write(
            root,
            &[(".github/workflows/ci.yml", "on: push\n"), (".github/workflows/a.yaml", "on: push\n"), (".github/workflows/README.md", "")],
        );
        assert_eq!(
            actionlint_argv(root).expect("argv"),
            ["actionlint", "-pyflakes=", ".github/workflows/a.yaml", ".github/workflows/ci.yml"]
        );
        write(root, &[(".github/actionlint.yaml", "")]);
        assert_eq!(actionlint_argv(root).expect("argv")[2..4], ["-config-file", ".github/actionlint.yaml"]);
    }

    #[test]
    fn it_refuses_a_tool_it_doesnt_have() {
        assert!(run(Path::new("."), &["bash".to_owned()]).is_err());
    }

    #[test]
    fn the_tools_see_no_file_that_is_no_input() {
        let scratch = mek_testkit::Scratch::new("tool-shell-view");
        let root = scratch.path();
        write(
            root,
            &[
                (".git/config", ""),
                (".yamllint", "extends: default\nignore-from-file: [.gitignore]\n"),
                ("README.md", "text"),
                ("docs/only.md", "text"),
                ("scripts/a.sh", "echo a\n"),
                ("scripts/tool", "#!/bin/sh\n"),
                ("src/lib.rs", "code"),
            ],
        );
        let view = View::of(root).expect("a view").expect("not the whole tree");
        assert_eq!(seen(&view), [".yamllint", "scripts/a.sh", "scripts/tool"]);
        assert!(!view.dir.join("docs").exists(), "a directory of files left out is no input either");
        assert_eq!(std::fs::read_to_string(view.dir.join("scripts/a.sh")).expect("read"), "echo a\n");
        let dir = view.dir.clone();
        drop(view);
        assert!(!dir.exists() && root.join("scripts/a.sh").exists(), "only the copy goes");
        write(root, &[(".yamllint", "yaml-files: ['*.md']\n")]);
        assert!(View::of(root).expect("no view").is_none(), "yamllint reads what it is told to");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_leads_nowhere_out_of_the_copy() {
        let scratch = mek_testkit::Scratch::new("tool-shell-links");
        let root = scratch.path();
        write(root, &[("LICENSE", "text"), ("a/b/x", ""), ("src/lib.rs", "code")]);
        let link = |target: &str, at: &str| symlink(Path::new(target), &root.join(at)).expect("link");
        link("../../LICENSE", "a/b/LICENSE");
        link("../../../src/lib.rs", "a/b/out");
        link(&root.join("src/lib.rs").display().to_string(), "a/absolute");
        link("../src/lib.rs", "a/code");
        let view = View::of(root).expect("a view").expect("not the whole tree");
        assert_eq!(seen(&view), ["LICENSE", "a/b/LICENSE", "a/b/x", "a/code"]);
        assert_eq!(std::fs::read_to_string(view.dir.join("a/b/LICENSE")).expect("read"), "text");
        assert!(std::fs::read(view.dir.join("a/code")).is_err(), "it points at a file that is left out");
        link("src/lib.rs", "values.yml");
        assert!(View::of(root).expect("no view").is_none(), "yamllint opens it by its name");
    }

    fn sized(sizes: &[u64]) -> Vec<(String, u64)> {
        sizes.iter().enumerate().map(|(at, size)| (format!("./{at}"), *size)).collect()
    }

    #[test]
    fn a_tool_gets_each_script_once_in_order() {
        let scripts = sized(&[1, 1, 9, 1, 1]);
        let cut = |processors, alone| -> Vec<(usize, u64)> {
            let cut = calls(&scripts, processors, alone);
            let all: Vec<String> = cut.iter().flat_map(|(files, _)| files.clone()).collect();
            assert_eq!(all, scripts.iter().map(|(file, _)| file.clone()).collect::<Vec<_>>());
            cut.iter().map(|(files, size)| (files.len(), *size)).collect()
        };
        assert_eq!(cut(2, false), [(3, 11), (2, 2)]);
        assert_eq!(cut(2, true), [(1, 1), (1, 1), (1, 9), (1, 1), (1, 1)]);
        assert_eq!(calls(&sized(&[1; 450]), 1, false).len(), 3, "a command line has a limit");
        assert!(calls(&[], 4, true).is_empty() && calls(&[], 4, false).is_empty());
    }

    #[test]
    fn the_longest_start_first() {
        let job = |weight| Job { tool: "shfmt", argv: Vec::new(), weight };
        assert_eq!(longest_first(&[job(2), job(5), job(2), job(u64::MAX)]), [3, 1, 0, 2]);
    }

    #[test]
    fn a_script_is_alone_in_its_call_only_where_every_source_is_followed() {
        let scratch = mek_testkit::Scratch::new("tool-shell-sources");
        let root = scratch.path();
        let follows = || follows_sources(root).expect("read");
        assert!(!follows(), "no configuration");
        write(root, &[(".shellcheckrc", "# yes\nexternal-sources=true\nsource-path=SCRIPTDIR\n")]);
        assert!(follows());
        write(root, &[(".editorconfig", "[*.sh]\nindent_size = 2\n")]);
        assert!(follows());
        write(root, &[(".editorconfig", "[*.sh]\nshellcheck.external-sources = false\n")]);
        assert!(!follows());
        write(root, &[(".editorconfig", ""), ("a/shellcheckrc", "disable=SC2086\n")]);
        assert!(!follows(), "the nearest file is the one that counts");
        write(root, &[("a/shellcheckrc", "external-sources=true\n"), (".shellcheckrc", "external-sources=false\n")]);
        assert!(!follows());
    }
}
