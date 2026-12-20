//! Where a set's `cfg` goes, a directory with a space in its name, the stamps' bound, and a file edited while cargo runs.
use super::*;
use std::time::{Duration, SystemTime};

const BAD: &str = "pub fn bad() -> i32 {\n    return 1;\n}\n";

/// `core` has an item that fails the lint behind each of `gates` (cfgs `declared` for rustc), and the repository's
/// `.cargo/config.toml` is `config`.
fn gated(root: &Path, gates: &[&str], config: &str) {
    workspace(root);
    let declared: Vec<String> = ["set_cfg", "repo_cfg"].iter().map(|c| format!("'cfg({c})'")).collect();
    let lints = format!("[lints.rust]\nunexpected_cfgs = {{ level = \"warn\", check-cfg = [{}] }}", declared.join(", "));
    let items: String = gates.iter().enumerate().map(|(n, g)| format!("#[cfg({g})]\n{}", BAD.replace("bad", &format!("bad{n}")))).collect();
    write(
        root,
        &[
            ("core/Cargo.toml", &manifest("core", &lints)),
            ("core/src/lib.rs", &format!("pub fn id(x: i32) -> i32 {{\n    x\n}}\n{items}")),
            (".cargo/config.toml", config),
        ],
    );
}

fn with_cfg(root: &Path) -> Vec<String> {
    vec![set(root, json!({"name": "mac", "cfg": ["set_cfg"]}))]
}

#[test]
fn with_cargo_a_cfg_is_linted_whatever_rustflags_the_repository_configures() {
    let host = host();
    let flags = r#"["--cfg", "repo_cfg"]"#;
    for (config, why) in [
        (String::new(), "no configuration"),
        (format!("[target.{host}]\nrustflags = {flags}\n"), "the host's rustflags"),
        (format!("[build]\nrustflags = {flags}\n"), "build.rustflags only"),
        (format!("[build]\nrustflags = {flags}\n[target.{host}]\nlinker = \"cc\"\n"), "build.rustflags and a target without rustflags"),
        (format!("[target.'cfg(unix)']\nrustflags = {flags}\n"), "rustflags of a cfg table"),
    ] {
        let scratch = mek_testkit::Scratch::new("clippy-cfg-config");
        let root = scratch.path();
        gated(root, &["set_cfg"], &config);
        assert_eq!(clippy(root, &with_cfg(root), &[], None).expect("ran"), 1, "the set's own cfg is linted: {why}");
        gated(root, &["not(set_cfg)"], &config);
        assert_eq!(clippy(root, &with_cfg(root), &[], None).expect("ran"), 0, "and the code without it is not: {why}");
        if config.contains("repo_cfg") {
            gated(root, &["repo_cfg"], &config);
            assert_eq!(clippy(root, &with_cfg(root), &[], None).expect("ran"), 1, "what the repository sets stays: {why}");
        }
    }
}

#[test]
fn with_cargo_a_cfg_that_cargo_would_ignore_is_an_error_and_lints_nothing() {
    let scratch = mek_testkit::Scratch::new("clippy-cfg-rustflags");
    let root = scratch.path();
    gated(root, &["set_cfg"], "");
    for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
        let one = set(root, json!({"name": "mac", "cfg": ["set_cfg"], "env": {name: "-C debuginfo=0"}}));
        let error = clippy(root, &[one], &[], None).expect_err("refused");
        assert!(format!("{error:#}").contains(name), "{error:#}");
    }
    // Without a cfg the variable changes nothing about what is passed.
    let one = set(root, json!({"name": "plain"}));
    assert_eq!(clippy(root, &[one], &[], None).expect("ran"), 0);
}

#[test]
fn a_set_whose_cfg_was_never_resolved_has_no_arguments() {
    let set = Set::parse(r#"{"name": "s", "cfg": ["set_cfg"]}"#).expect("set");
    assert!(set.cargo_args(&["--workspace".to_owned()]).is_err());
    let plain = Set::parse(r#"{"name": "s"}"#).expect("set");
    assert!(plain.cargo_args(&["--workspace".to_owned()]).is_ok());
}

#[test]
fn a_package_directory_is_a_decoded_url() {
    for (given, want) in [
        ("a%20b", "a b"),
        ("100%25", "100%"),
        ("%25zz", "%zz"),
        ("%C3%A9t%C3%A9", "été"),
        ("%2", "%2"),
        ("%", "%"),
        ("%zz", "%zz"),
        ("a%23b%3Fc", "a#b?c"),
        ("plain", "plain"),
    ] {
        assert_eq!(percent_decoded(given), want, "{given}");
    }
    assert_eq!(package("path+file:///w/my%20crate#0.1.0"), ("my crate".to_owned(), Some(PathBuf::from("/w/my crate"))));
    assert_eq!(package("path+file:///w/my%20crate#core@0.1.0"), ("core".to_owned(), Some(PathBuf::from("/w/my crate"))));
}

#[test]
fn with_cargo_a_directory_with_a_space_or_a_percent_is_linted_like_any_other() {
    for name in ["my crate", "100%", "a%20b"] {
        let scratch = mek_testkit::Scratch::new("clippy-odd-dir");
        let root = scratch.path();
        write(
            root,
            &[
                ("Cargo.toml", &format!("[workspace]\nmembers = [{name:?}]\nresolver = \"3\"\n")),
                (&format!("{name}/Cargo.toml"), &manifest("odd", "")),
                (&format!("{name}/src/lib.rs"), "pub fn one() -> i32 {\n    1\n}\n"),
            ],
        );
        lock(root);
        let sets = [set(root, json!({}))];
        assert_eq!(clippy(root, &sets, &[], None).expect("ran"), 0, "{name}");
        write(root, &[(&format!("{name}/src/lib.rs"), BAD)]);
        assert_eq!(clippy(root, &sets, &[], None).expect("ran"), 1, "{name}: it is linted, not skipped");
    }
}

#[test]
fn the_stamps_kept_are_the_most_recently_used() {
    let scratch = mek_testkit::Scratch::new("clippy-prune");
    let dir = scratch.join("stamps");
    std::fs::create_dir_all(&dir).expect("dir");
    for n in 0..5u64 {
        let file = std::fs::File::create(dir.join(format!("k{n}"))).expect("stamp");
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1000 * (n + 1))).expect("mtime");
    }
    prune(&dir, 5);
    assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 5, "at the bound, none go");
    assert!(stamped(Some(&dir), "k0") && !stamped(Some(&dir), "nope") && !stamped(None, "k0"), "a hit; a miss; no directory");
    prune(&dir, 3);
    let mut kept: Vec<String> =
        std::fs::read_dir(&dir).expect("dir").map(|e| e.expect("entry").file_name().to_string_lossy().into_owned()).collect();
    kept.sort();
    assert_eq!(kept, ["k0", "k3", "k4"], "the one just used stays, the two used longest ago go");
    prune(&dir, 0);
    assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 0);
    prune(&scratch.join("missing"), 0);
}

#[test]
fn with_cargo_a_crate_edited_while_cargo_ran_is_linted_again_and_not_stamped() {
    let scratch = mek_testkit::Scratch::new("clippy-edited");
    let root = scratch.path();
    workspace(root);
    write(
        root,
        &[(
            "editing-cargo",
            "#!/bin/sh\nif [ \"$1\" = clippy ]; then echo '// edited while it was linted' >> \"$ROOT/plain/src/lib.rs\"; fi\nexec cargo \"$@\"\n",
        )],
    );
    let program = root.join("editing-cargo");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let stamps = root.join("stamps");
    let sets = [set(
        root,
        json!({"program": [program.display().to_string()], "env": {"ROOT": root.display().to_string(), "CARGO_TARGET_DIR": root.join("target").display().to_string()}}),
    )];
    assert_eq!(clippy(root, &sets, &[], Some(&stamps)).expect("ran"), 0);
    let names = std::fs::read_dir(&stamps).expect("stamps").count();
    assert_eq!(names, 2, "core and app are stamped; plain, which changed under cargo, is not");
}
