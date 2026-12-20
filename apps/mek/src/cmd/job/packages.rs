//! The packages of mek's list a job sees (#164, `mek_core::packages`). The machine's image has them all: each one's
//! programs in `<root>/packages/<name>`, and in `/usr/bin` a link in each program's place to `<root>/unnamed/<name>`,
//! a script that fails and says which setting names the package (ci/machine/Dockerfile). [`open`] points the links of
//! the named ones at the programs and every other one back at its script, whatever an earlier job left. Nothing is
//! installed. It tells a repository what to name; it keeps nothing secret from a job.

use std::path::Path;

use anyhow::Context as _;
use mek_machines::job::Spec;

use super::Mek;

/// Where the image keeps the list's packages.
const ROOT: &str = "/opt/mek";
/// Where a job finds programs: in every `PATH`, Bazel's fixed one included, and where clang looks for `ld.mold`.
const BIN: &str = "/usr/bin";

/// [`open`] on this machine for `spec`, its line held for the job's log.
pub(super) fn here(spec: &Spec, mek: &Mek) -> anyhow::Result<()> {
    let note = open(spec.packages.as_deref(), Path::new(ROOT), Path::new(BIN))?;
    mek_core::clock::lock(&mek.held).extend_from_slice(note.as_bytes());
    Ok(())
}

/// Lets this job see `named` and no other package of the list, or all of them when its repository never set the setting
/// (`None`), and gives a line for its log. On a host without the
/// image's `root` (someone's own runner) nothing changes: its jobs see what is installed there.
fn open(named: Option<&[String]>, root: &Path, bin: &Path) -> anyhow::Result<String> {
    let packages = root.join("packages");
    if !packages.is_dir() {
        let note = "mek job: not mek's image, so the packages the repository names are whatever this host has\n";
        return Ok(if named.is_none_or(<[_]>::is_empty) { String::new() } else { note.to_owned() });
    }
    for name in named.unwrap_or_default() {
        anyhow::ensure!(packages.join(name).is_dir(), "the machine's image has no package `{name}`");
    }
    let mut all = read(&packages)?;
    all.sort();
    for package in &all {
        let dir = packages.join(package);
        let open = named.is_none_or(|named| named.iter().any(|name| package == name.as_str()));
        for program in read(&dir)? {
            let target = if open { dir.join(&program) } else { root.join("unnamed").join(package) };
            point(&bin.join(&program), &target)?;
        }
    }
    Ok(match named {
        None => {
            let all: Vec<_> = all.iter().map(|p| p.to_string_lossy()).collect();
            format!(
                "mek job: this repository's `packages` setting isn't set, so it sees all of mek's packages ({}); a maintainer names the ones it uses: mek settings set packages NAME,NAME -R OWNER/REPOSITORY\n",
                all.join(", ")
            )
        }
        Some([]) => String::new(),
        Some(named) => format!("mek job: packages this repository names: {}\n", named.join(", ")),
    })
}

fn read(dir: &Path) -> anyhow::Result<Vec<std::ffi::OsString>> {
    let entries = std::fs::read_dir(dir).and_then(|entries| entries.map(|e| e.map(|e| e.file_name())).collect());
    entries.with_context(|| format!("reading {}", dir.display()))
}

/// Makes `link` a link to `target`, if it isn't one, in one step: `link` is there all the while.
fn point(link: &Path, target: &Path) -> anyhow::Result<()> {
    if std::fs::read_link(link).is_ok_and(|at| at == target) {
        return Ok(());
    }
    let mut new = link.as_os_str().to_owned();
    new.push(".mek-new");
    match std::fs::remove_file(&new) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("replacing {}", link.display())),
        _ => {}
    }
    symlink(target, Path::new(&new)).and_then(|()| std::fs::rename(&new, link)).with_context(|| format!("linking {}", link.display()))
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("mek's machines run Linux"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_job_sees_the_packages_named_for_it_and_the_next_job_only_its_own() {
        let scratch = mek_testkit::Scratch::new("packages");
        let (root, bin) = (scratch.join("mek"), scratch.join("bin"));
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::create_dir_all(root.join("unnamed")).expect("unnamed");
        for (package, programs) in [("mold", ["mold", "ld.mold"]), ("nasm", ["nasm", "ndisasm"])] {
            let dir = root.join("packages").join(package);
            std::fs::create_dir_all(&dir).expect("a package");
            std::fs::write(root.join("unnamed").join(package), format!("names {package}")).expect("its script");
            for program in programs {
                std::fs::write(dir.join(program), format!("real {program}")).expect("a program");
            }
        }
        let says = |program: &str| std::fs::read_to_string(bin.join(program)).expect("a program");
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();

        assert_eq!(open(Some(&names(&["nasm"])), &root, &bin).expect("opened"), "mek job: packages this repository names: nasm\n");
        assert_eq!((says("nasm"), says("ndisasm")), ("real nasm".to_owned(), "real ndisasm".to_owned()));
        assert_eq!((says("mold"), says("ld.mold")), ("names mold".to_owned(), "names mold".to_owned()));
        // The next job on the same disk: what the first was given is taken back.
        assert_eq!(open(Some(&names(&["mold"])), &root, &bin).expect("opened"), "mek job: packages this repository names: mold\n");
        assert_eq!((says("nasm"), says("ld.mold")), ("names nasm".to_owned(), "real ld.mold".to_owned()));
        // Never set: all of them, and the log says how to name them.
        let note = open(None, &root, &bin).expect("opened");
        assert!(note.contains("sees all of mek's packages (mold, nasm)") && note.contains("mek settings set packages"), "{note}");
        assert_eq!(note.lines().count(), 1);
        assert_eq!((says("nasm"), says("ld.mold")), ("real nasm".to_owned(), "real ld.mold".to_owned()));
        // `none` is another state: nothing.
        assert_eq!(open(Some(&[]), &root, &bin).expect("opened"), "");
        assert_eq!((says("nasm"), says("mold")), ("names nasm".to_owned(), "names mold".to_owned()));

        let missing = open(Some(&names(&["nasm", "gone"])), &root, &bin).expect_err("not in the image");
        assert!(missing.to_string().contains("no package `gone`"), "{missing}");
        assert_eq!(says("nasm"), "names nasm", "refused before anything changed");
    }

    /// mek's list grew in this image: a repository that named its own sees what it did before.
    #[test]
    fn a_package_added_to_the_list_changes_nothing_for_a_repository_that_names_its_own() {
        let scratch = mek_testkit::Scratch::new("grown-packages");
        let (root, bin) = (scratch.join("mek"), scratch.join("bin"));
        std::fs::create_dir_all(&bin).expect("bin");
        for package in ["nasm", "protobuf"] {
            std::fs::create_dir_all(root.join("packages").join(package)).expect("a package");
            std::fs::write(root.join("packages").join(package).join(package), "").expect("a program");
        }
        open(Some(&["nasm".to_owned()]), &root, &bin).expect("opened");
        assert_eq!(std::fs::read_link(bin.join("nasm")).expect("a link"), root.join("packages/nasm/nasm"));
        assert_eq!(std::fs::read_link(bin.join("protobuf")).expect("a link"), root.join("unnamed/protobuf"));
    }

    #[test]
    fn a_host_without_the_image_changes_nothing_and_says_so() {
        let scratch = mek_testkit::Scratch::new("no-packages");
        let absent = scratch.join("mek");
        assert_eq!(open(None, &absent, &absent).expect("nothing to do"), "");
        assert_eq!(open(Some(&[]), &absent, &absent).expect("nothing to do"), "");
        assert!(open(Some(&["nasm".to_owned()]), &absent, &absent).expect("nothing to do").contains("not mek's image"));
        assert!(!absent.exists());
    }
}
