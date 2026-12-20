//! What a crate's lint reads and a key could miss: after a change to any of it, an earlier pass isn't reused.
use super::*;

/// Fails `-D warnings` wherever it is included from.
const UNUSED: &str = "pub fn one() -> i32 {\n    let unused = 1;\n    1\n}\n";
const ONE: &str = "pub fn one() -> i32 {\n    1\n}\n";

/// Lints twice with one stamp directory: as it is, which passes, then after `change`. The second exit code.
fn after(root: &Path, sets: &[String], change: &[(&str, &str)]) -> i32 {
    let stamps = root.join("stamps");
    assert_eq!(clippy(root, sets, &[], Some(&stamps)).expect("ran"), 0, "passes before the change");
    write(root, change);
    clippy(root, sets, &[], Some(&stamps)).expect("ran")
}

/// A set whose cargo, which logs to `at`'s `clippy.log`, builds in `root`'s `target`.
fn logged(root: &Path, at: &Path, extra: &Value) -> String {
    let mut one = json!({
        "program": [recording_cargo(at)],
        "env": {"LOG": at.join("clippy.log").display().to_string(), "CARGO_TARGET_DIR": root.join("target").display().to_string()},
    });
    for (k, v) in extra.as_object().expect("an object") {
        one[k] = v.clone();
    }
    set(root, one)
}

fn log(at: &Path) -> Vec<String> {
    std::fs::read_to_string(at.join("clippy.log")).expect("log").lines().map(str::to_owned).collect()
}

/// What was linted on this machine's target and then on another: cargo's arguments for each.
fn on_this_and_a_foreign_target(root: &Path) -> Vec<String> {
    let on = |name: &str, target: &str| logged(root, root, &json!({"name": name, "target": target}));
    assert_eq!(clippy(root, &[on("here", &host()), on("windows", "x86_64-pc-windows-msvc")], &[], None).expect("ran"), 0);
    let lines = log(root);
    assert_eq!(lines.len(), 2, "{lines:?}");
    lines
}

#[test]
fn with_cargo_a_module_named_target_is_source() {
    let scratch = mek_testkit::Scratch::new("clippy-target-module");
    let root = scratch.path();
    workspace(root);
    write(root, &[("plain/src/lib.rs", "pub mod target;\n"), ("plain/src/target/mod.rs", ONE)]);
    assert_eq!(after(root, &[set(root, json!({}))], &[("plain/src/target/mod.rs", UNUSED)]), 1);
}

/// An unchanged crate stays skipped, with every kind of target and cargo's own output below the package.
#[test]
fn with_cargo_the_target_directory_below_a_package_is_not_source() {
    let scratch = mek_testkit::Scratch::new("clippy-target-directory");
    // The package holds everything below `root`: what the test writes goes elsewhere.
    let outside = mek_testkit::Scratch::new("clippy-target-directory-log");
    let root = scratch.path();
    let main = "fn main() {\n    println!(\"{}\", all_alone::one());\n}\n";
    write(
        root,
        &[
            ("Cargo.toml", &manifest("all-alone", "")),
            ("src/lib.rs", ONE),
            ("src/main.rs", main),
            ("src/bin/a-tool.rs", main),
            ("examples/an-example.rs", main),
            ("benches/a-bench.rs", main),
            ("tests/a-test.rs", "#[test]\nfn one() {\n    assert_eq!(all_alone::one(), 1);\n}\n"),
        ],
    );
    lock(root);
    let sets = [logged(root, outside.path(), &json!({}))];
    for _ in 0..3 {
        assert_eq!(clippy(root, &sets, &[], Some(&outside.path().join("stamps"))).expect("ran"), 0);
    }
    assert!(root.join("target").is_dir());
    assert_eq!(log(outside.path()).len(), 1, "what cargo built is not an input");
}

/// A git dependency's `pkg_id` has no commit: only `Cargo.lock` says which one it is.
#[test]
fn with_cargo_a_git_dependency_is_keyed_by_its_locked_commit() {
    let scratch = mek_testkit::Scratch::new("clippy-git");
    let root = scratch.path();
    let home = root.join("cargo-home").display().to_string();
    let run = |program: &str, args: &[&str], dir: &Path| {
        let out = process(program)
            .args(args)
            .envs([("CARGO_HOME", home.as_str()), ("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")])
            .current_dir(dir)
            .output()
            .expect("run");
        assert!(out.status.success(), "{program} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    let dep = root.join("dep");
    let commit = |text: &str| {
        write(&dep, &[("src/lib.rs", text)]);
        run("git", &["add", "."], &dep);
        run("git", &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "c"], &dep);
    };
    write(&dep, &[("Cargo.toml", &manifest("gitdep", ""))]);
    run("git", &["init", "-q"], &dep);
    commit("pub fn two() -> i32 {\n    2\n}\n");
    let work = root.join("work");
    let uses = format!("[dependencies]\ngitdep = {{ git = \"file://{}\" }}\n", dep.display());
    write(
        &work,
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n"),
            ("app/Cargo.toml", &manifest("app", &uses)),
            ("app/src/lib.rs", "pub fn two() -> i32 {\n    gitdep::two()\n}\n"),
        ],
    );
    run("cargo", &["generate-lockfile"], &work);
    run("cargo", &["fetch", "--locked"], &work);
    let target = root.join("target").display().to_string();
    let env = json!({"CARGO_HOME": home, "CARGO_TARGET_DIR": target, "LOG": root.join("clippy.log").display().to_string()});
    let sets = [logged(root, root, &json!({"env": env}))];
    let stamps = root.join("stamps");
    for _ in 0..2 {
        assert_eq!(clippy(&work, &sets, &[], Some(&stamps)).expect("ran"), 0);
    }
    assert_eq!(log(root).len(), 1, "the same commit passed before");
    commit("#[deprecated]\npub fn two() -> i32 {\n    2\n}\n");
    run("cargo", &["update", "-p", "gitdep"], &work);
    run("cargo", &["fetch", "--locked"], &work);
    assert_eq!(clippy(&work, &sets, &[], Some(&stamps)).expect("ran"), 1, "another commit of the same version");
}

/// Every way a crate reads source from outside its package.
#[test]
fn with_cargo_source_outside_the_package_is_never_taken_as_unchanged() {
    let build = |body: &str| format!("fn main() {{\n    println!(\"cargo::rerun-if-changed=../shared/s.rs\");\n{body}}}\n");
    let copies = build(
        "    let out = std::env::var(\"OUT_DIR\").unwrap();\n    std::fs::copy(\"../shared/s.rs\", format!(\"{out}/s.rs\")).unwrap();\n",
    );
    let probes = build(
        "    println!(\"cargo::rustc-check-cfg=cfg(bad)\");\n    if std::fs::read_to_string(\"../shared/s.rs\").unwrap().contains(\"unused\") {\n        println!(\"cargo::rustc-cfg=bad\");\n    }\n",
    );
    let gated = format!("#[cfg(bad)]\n{UNUSED}");
    let cases: [(&str, Option<&str>, &str); 7] = [
        ("#[path]", None, "#[path = \"../../shared/s.rs\"]\npub mod s;\n"),
        ("include!", None, "include!(\"../../shared/s.rs\");\n"),
        (
            "a macro's include!",
            None,
            "macro_rules! from {\n    ($p:literal) => {\n        include!($p);\n    };\n}\nfrom!(\"../../shared/s.rs\");\n",
        ),
        ("a composed path", None, "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../shared/s.rs\"));\n"),
        ("a symlink", None, "pub mod s;\n"),
        ("generated source", Some(&copies), "include!(concat!(env!(\"OUT_DIR\"), \"/s.rs\"));\n"),
        ("a build script's cfg", Some(&probes), &gated),
    ];
    for (name, build, source) in cases {
        let scratch = mek_testkit::Scratch::new("clippy-outside");
        let root = scratch.path();
        workspace(root);
        write(root, &[("shared/s.rs", ONE), ("plain/src/lib.rs", source)]);
        if let Some(build) = build {
            write(root, &[("plain/build.rs", build)]);
        }
        if name == "a symlink" {
            std::os::unix::fs::symlink("../../shared/s.rs", root.join("plain/src/s.rs")).expect("symlink");
        }
        assert_eq!(after(root, &[set(root, json!({}))], &[("shared/s.rs", UNUSED)]), 1, "{name}");
    }
}

/// A file outside the package isn't scanned for what a target changes, so no other set is answered from its lint.
#[test]
fn with_cargo_source_outside_the_package_is_linted_in_every_set() {
    let scratch = mek_testkit::Scratch::new("clippy-outside-sets");
    let root = scratch.path();
    workspace(root);
    write(root, &[("shared/s.rs", ONE), ("plain/src/lib.rs", "#[path = \"../../shared/s.rs\"]\npub mod s;\n")]);
    let lines = on_this_and_a_foreign_target(root);
    assert!(lines[1].contains("-p plain") && !lines[1].contains("-p app"), "{}", lines[1]);
}

/// clippy takes the first `clippy.toml` or `.clippy.toml` from the crate's directory up.
#[test]
fn with_cargo_a_clippy_toml_between_the_crate_and_the_workspace_is_an_input() {
    for name in ["crates/clippy.toml", "crates/.clippy.toml", "crates/plain/clippy.toml"] {
        let scratch = mek_testkit::Scratch::new("clippy-between");
        let root = scratch.path();
        write(
            root,
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"crates/plain\"]\nresolver = \"3\"\n"),
                ("crates/plain/Cargo.toml", &manifest("plain", "")),
                ("crates/plain/src/lib.rs", "pub fn id(x: i32) -> i32 {\n    x\n}\n"),
            ],
        );
        lock(root);
        assert_eq!(after(root, &[set(root, json!({}))], &[(name, "too-many-arguments-threshold = 0\n")]), 1, "{name}");
    }
}

#[test]
fn with_cargo_the_directory_clippy_conf_dir_names_is_an_input() {
    let scratch = mek_testkit::Scratch::new("clippy-conf-dir");
    let root = scratch.path();
    workspace(root);
    write(root, &[("conf/clippy.toml", "too-many-arguments-threshold = 7\n")]);
    let env =
        json!({"CARGO_TARGET_DIR": root.join("target").display().to_string(), "CLIPPY_CONF_DIR": root.join("conf").display().to_string()});
    assert_eq!(after(root, &[set(root, json!({"env": env}))], &[("conf/clippy.toml", "too-many-arguments-threshold = 0\n")]), 1);
}

#[test]
fn with_cargo_a_platform_api_is_seen_however_it_is_imported() {
    for source in [
        "use std::{fs, os::fd::AsRawFd as _};\npub fn fd(f: &fs::File) -> i32 {\n    f.as_raw_fd()\n}\n",
        "use std::{fs, os as platform};\nuse platform::fd::AsRawFd as _;\npub fn fd(f: &fs::File) -> i32 {\n    f.as_raw_fd()\n}\n",
    ] {
        let scratch = mek_testkit::Scratch::new("clippy-platform");
        let root = scratch.path();
        workspace(root);
        write(root, &[("plain/src/lib.rs", source)]);
        let lines = on_this_and_a_foreign_target(root);
        assert!(lines[1].contains("-p plain") && !lines[1].contains("-p app"), "{source}: {}", lines[1]);
    }
}

/// `option_env!` of a variable that is no set's: its value is the machine's, so only that crate is linted each time.
#[test]
fn with_cargo_a_crate_that_reads_the_machines_environment_is_linted_each_time() {
    let scratch = mek_testkit::Scratch::new("clippy-env");
    let root = scratch.path();
    workspace(root);
    write(root, &[("plain/src/lib.rs", "pub const SEEN: Option<&str> = option_env!(\"A_VARIABLE_NOTHING_SETS\");\n")]);
    let sets = [logged(root, root, &json!({}))];
    for _ in 0..2 {
        assert_eq!(clippy(root, &sets, &[], Some(&root.join("stamps"))).expect("ran"), 0);
    }
    let lines = log(root);
    assert!(lines.len() == 2 && lines[1].contains("-p plain") && !lines[1].contains("-p app"), "{lines:?}");
}

/// A name no set's workspace has must not turn into a pass that linted nothing.
#[test]
fn with_cargo_naming_only_crates_no_set_has_is_not_a_pass() {
    let scratch = mek_testkit::Scratch::new("clippy-no-crate");
    let root = scratch.path();
    workspace(root);
    let sets = [logged(root, root, &json!({}))];
    assert_eq!(clippy(root, &sets, &["elsewhere".to_owned()], None).expect("ran"), 2);
    assert!(!root.join("clippy.log").exists(), "nothing was linted");
}
