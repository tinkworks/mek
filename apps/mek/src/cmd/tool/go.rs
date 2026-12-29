//! `mek tool go-format` and `go-test`: Go's own checks of the module in a directory.
//!
//! They are two functions because a later run may reuse gofmt's answer: it only reads the files, takes no configuration
//! and runs nothing. `go test` runs the repository's code, and what a test reads can't be named.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::Context as _;

use super::process;

/// The packages of the module, one a line, each that has tests with ` [tests]` after it.
const PACKAGES: &str = "{{.ImportPath}}{{if or .TestGoFiles .XTestGoFiles}} [tests]{{end}}";

/// Where Go's programs run, and variables of theirs beside the job's.
pub(super) struct Module<'a> {
    pub root: &'a Path,
    pub env: &'a [(&'a str, PathBuf)],
}

/// How a command ended, and what it wrote.
struct Ended {
    passed: bool,
    stdout: String,
    stderr: String,
}

impl Module<'_> {
    /// Runs one command and prints what it said, stdout first.
    fn run(&self, argv: &[&str]) -> anyhow::Result<Ended> {
        let (program, args) = argv.split_first().context("an empty command")?;
        let mut child = process(program);
        child.args(args).current_dir(self.root).envs(self.env.iter().map(|(name, value)| (name, value))).stdin(Stdio::null());
        let out = child.output().with_context(|| format!("running {program}"))?;
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let ended = Ended { passed: out.status.success(), stdout: text(&out.stdout), stderr: text(&out.stderr) };
        println!("== {}", argv.join(" "));
        print!("{}{}", ended.stdout, ended.stderr);
        Ok(ended)
    }

    /// 0 when gofmt would change nothing, 1 when it would (its diff is printed), 2 when it couldn't read a file, such as
    /// one that isn't Go, or had none to read. Vendored and generated files count, as for `gofmt -l .`.
    pub(super) fn format(&self) -> anyhow::Result<i32> {
        if !gofmt_reads(self.root)? {
            println!("mek tool go-format: no Go file here");
            return Ok(2);
        }
        // Not by the exit code alone. gofmt 1.27.5 exits 1 on a difference and 2 on an error, but a difference it finds
        // after an error makes that 1 again, and an older gofmt exits 0 on a difference. Errors alone go to stderr.
        let ended = self.run(&["gofmt", "-d", "."])?;
        if !ended.stderr.is_empty() || (!ended.passed && ended.stdout.is_empty()) {
            println!("failed: gofmt couldn't read every file");
            return Ok(2);
        }
        if ended.stdout.is_empty() {
            return Ok(0);
        }
        println!("failed: gofmt would change these files");
        Ok(1)
    }

    /// 0 when vet and the tests pass, 1 when either fails, 2 when the module has no package (`go` only warns of that) or
    /// can't be read. A module without tests is judged by vet alone, and the log says so.
    pub(super) fn test(&self) -> anyhow::Result<i32> {
        let Ended { passed: listed, stdout: packages, .. } = self.run(&["go", "list", "-f", PACKAGES, "./..."])?;
        if !listed || packages.trim().is_empty() {
            println!("mek tool go-test: no Go package here that can be read");
            return Ok(2);
        }
        let mut failed = Vec::new();
        for check in ["vet", "test"] {
            if !self.run(&["go", check, "./..."])?.passed {
                failed.push(check);
            }
        }
        if !packages.lines().any(|package| package.ends_with(" [tests]")) {
            println!("mek tool go-test: no package here has a test, so only go vet checked it");
        }
        if failed.is_empty() {
            return Ok(0);
        }
        println!("failed: go {}", failed.join(", go "));
        Ok(1)
    }
}

/// Whether `gofmt .` has a file to read in `dir`: it goes into every directory, `.git`, `target` and hidden ones too,
/// but follows no link to one, and takes each name that ends with `.go` and doesn't start with a dot.
fn gofmt_reads(dir: &Path) -> anyhow::Result<bool> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let go = name.as_encoded_bytes().ends_with(b".go") && !name.as_encoded_bytes().starts_with(b".");
        if if entry.file_type()?.is_dir() { gofmt_reads(&entry.path())? } else { go } {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module `x.test/a` of `files`, and Go's directories, in a scratch: nothing of this host's Go but its programs.
    struct Fixture {
        scratch: mek_testkit::Scratch,
        env: Vec<(&'static str, PathBuf)>,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let scratch = mek_testkit::Scratch::new(name);
            let at = |dir: &str| scratch.path().join(dir);
            let mut env = vec![
                ("HOME", at("home")),
                // Go's telemetry goes here on Linux, before it looks at `HOME`.
                ("XDG_CONFIG_HOME", at("config")),
                ("GOCACHE", at("cache")),
                ("GOENV", PathBuf::from("off")),
                ("GOFLAGS", PathBuf::new()),
                ("GOPATH", at("gopath")),
                ("GOPROXY", PathBuf::from("off")),
                ("GOTOOLCHAIN", PathBuf::from("local")),
                ("GOWORK", PathBuf::from("off")),
            ];
            // Go takes an empty one for unset.
            for name in ["CGO_ENABLED", "GO111MODULE", "GOARCH", "GOEXPERIMENT", "GOOS", "GOROOT"] {
                env.push((name, PathBuf::new()));
            }
            Fixture { scratch, env }
        }

        fn module(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
            let root = self.scratch.path().join(name);
            for (file, text) in [("go.mod", "module x.test/a\n\ngo 1.19\n")].iter().chain(files) {
                let at = root.join(file);
                std::fs::create_dir_all(at.parent().expect("a directory")).expect("dirs");
                std::fs::write(at, text).expect("write");
            }
            root
        }

        fn format(&self, files: &[(&str, &str)], name: &str) -> i32 {
            let root = self.module(name, files);
            Module { root: &root, env: &self.env }.format().expect("gofmt runs: this test needs Go installed (CONTRIBUTING.md)")
        }

        fn test(&self, files: &[(&str, &str)], name: &str) -> i32 {
            let root = self.module(name, files);
            Module { root: &root, env: &self.env }.test().expect("go runs: this test needs Go installed (CONTRIBUTING.md)")
        }
    }

    const CLEAN: &str = "package a\n\nfunc F() int { return 1 }\n";

    #[test]
    fn a_tree_gofmt_reads_nothing_of_is_no_pass() {
        let go = Fixture::new("tool-go-format-none");
        assert_eq!(go.format(&[], "none"), 2);
        assert_eq!(go.format(&[(".hidden.go", CLEAN), ("a.go/README.md", "a directory"), ("a.gox", CLEAN)], "skipped"), 2);
    }

    #[test]
    fn with_go_gofmt_passes_a_clean_tree_only() {
        let go = Fixture::new("tool-go-format");
        assert_eq!(go.format(&[("a.go", CLEAN)], "clean"), 0);
        let bad = "package a\nfunc  F() {}\n";
        assert_eq!(go.format(&[("a.go", CLEAN), ("b/b.go", bad)], "difference"), 1);
        // What `walk` leaves out, gofmt reads.
        for dir in ["target", "node_modules", ".hidden"] {
            assert_eq!(go.format(&[(&format!("{dir}/a.go"), bad)], &format!("in-{dir}")), 1, "{dir}");
            assert_eq!(go.format(&[(&format!("{dir}/a.go"), CLEAN)], &format!("clean-{dir}")), 0, "{dir}");
        }
        let broken = "package a\n\nfunc F( {\n";
        for (name, files) in [
            ("alone", &[("a.go", broken)][..]),
            ("before", &[("a.go", broken), ("b.go", bad)]),
            ("after", &[("a.go", bad), ("b.go", broken)]),
        ] {
            assert_eq!(go.format(files, name), 2, "{name}: an error isn't a difference");
        }
    }

    #[test]
    fn with_go_vet_and_the_tests_both_count() {
        let go = Fixture::new("tool-go-test");
        let test = |body: &str| format!("package a\n\nimport \"testing\"\n\nfunc TestF(t *testing.T) {{ {body} }}\n");
        let (passes, fails) = (test("if F() != 1 { t.Fatal() }"), test("t.Fatal(\"no\")"));
        assert_eq!(go.test(&[("a.go", CLEAN), ("a_test.go", &passes)], "pass"), 0);
        assert_eq!(go.test(&[("a.go", CLEAN), ("a_test.go", &fails)], "fail"), 1);
        assert_eq!(go.test(&[("a.go", CLEAN)], "no-tests"), 0, "vet alone");
        // `go test` alone builds nothing of a package without tests: only vet sees this.
        assert_eq!(go.test(&[("a.go", "package a\n\nfunc F(x int) { x = x }\n")], "vet"), 1);
        assert_eq!(go.test(&[], "no-package"), 2);
        assert_eq!(go.test(&[("a.go", "package a\n\nfunc F( {\n")], "syntax"), 1);
    }
}
