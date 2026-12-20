//! `config` against cargo: for each way of configuring rustflags, code behind the set's cfg fails its lint, and what
//! the repository's own flags made fail still does.
use super::*;
use std::path::PathBuf;
use std::process::Output;

/// Fails `needless_return`, behind the set's cfg.
const SET_ITEM: &str = "#[cfg(set_cfg)]\npub fn set_item() -> i32 {\n    return 1;\n}\n";
/// Fails `bool_comparison`, behind the repository's cfg.
const REPO_ITEM: &str = "#[cfg(repo_cfg)]\npub fn repo_item(x: bool) -> bool {\n    x == true\n}\n";
const SET_LINT: &str = "unneeded `return`";
const REPO_LINT: &str = "equality checks against true";

fn host_of(dir: &Path) -> String {
    host(dir, &BTreeMap::new()).expect("a host")
}

/// A package with both items, whose `.cargo/config.toml` is `config`, and an environment of its own cargo home.
struct Fixture {
    scratch: mek_testkit::Scratch,
    env: BTreeMap<String, String>,
}

impl Fixture {
    /// Writes `config` as the repository's: cargo reads it at each run, and the crate is built again for the flags.
    fn configure(&self, config: &str) {
        std::fs::write(self.dir().join(".cargo/config.toml"), config).expect("config");
    }

    /// The package's directory, below the scratch one: its parent's `.cargo/config.toml` is cargo's too.
    fn dir(&self) -> PathBuf {
        self.scratch.path().join("pkg")
    }

    /// Writes `config` as the file in the package's parent directory.
    fn configure_parent(&self, config: &str) {
        std::fs::create_dir_all(self.scratch.path().join(".cargo")).expect(".cargo");
        std::fs::write(self.scratch.path().join(".cargo/config.toml"), config).expect("config");
    }

    fn new(config: &str, env: &[(&str, &str)]) -> Fixture {
        let scratch = mek_testkit::Scratch::new("cfgflags");
        let root = &scratch.path().join("pkg");
        let lints = "[lints.rust]\nunexpected_cfgs = { level = \"warn\", check-cfg = ['cfg(set_cfg)', 'cfg(repo_cfg)'] }\n";
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::create_dir_all(root.join(".cargo")).expect(".cargo");
        std::fs::write(root.join("Cargo.toml"), format!("[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n{lints}"))
            .expect("manifest");
        std::fs::write(root.join("src/lib.rs"), format!("{SET_ITEM}{REPO_ITEM}")).expect("lib");
        std::fs::write(root.join("Cargo.lock"), "version = 4\n\n[[package]]\nname = \"fx\"\nversion = \"0.1.0\"\n").expect("lock");
        std::fs::write(root.join(".cargo/config.toml"), config).expect("config");
        let mut env: BTreeMap<String, String> = env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        // Nothing of the host's configuration, and one target directory for every run: the crate is one file.
        env.insert("CARGO_HOME".to_owned(), scratch.path().join("home").to_string_lossy().into_owned());
        env.insert("CARGO_TARGET_DIR".to_owned(), scratch.path().join("target").to_string_lossy().into_owned());
        Fixture { scratch, env }
    }

    /// Clippy with `-D warnings`, with `config`'s `--config`s, and what it said.
    fn clippy(&self, given: &[String]) -> Output {
        let mut cargo = process("cargo");
        cargo.args(["clippy", "--locked", "--offline", "--all-targets"]).current_dir(self.dir()).envs(&self.env);
        for value in given {
            cargo.args(["--config", value]);
        }
        cargo.args(["--", "-D", "warnings"]).stdin(Stdio::null()).output().expect("cargo ran")
    }
}

fn said(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// What `cfg = [set_cfg]` must do in `fixture`: lint the code behind it and still what the repository's flags make
/// fail without it; or, only where `refusable` (the one shape the module's comment says may be refused: a cfg table
/// and `build.rustflags` where the target has no flags of its own), be an error. Any other refusal is a new one, and
/// a change to that comment, this list and the design doc.
fn check(fixture: &Fixture, target: Option<&str>, why: &str, refusable: bool) {
    let baseline = said(&fixture.clippy(&[]));
    match config("cargo", &fixture.dir(), &fixture.env, target, &["set_cfg".to_owned()]) {
        Err(error) => assert!(refusable, "refused where cargo's rule carries the cfg: {why}: {error:#}"),
        Ok(given) => {
            let mut given = given;
            if let Some(target) = target {
                // Cargo is told the target as the tool's caller does.
                given.push(format!("build.target=\"{target}\""));
            }
            let ours = said(&fixture.clippy(&given));
            assert!(ours.contains(SET_LINT), "the set's cfg was not linted: {why}\n{given:?}\n{ours}");
            assert_eq!(
                ours.contains(REPO_LINT),
                baseline.contains(REPO_LINT),
                "the repository's own flags changed ({}): {why}\n{given:?}\n{ours}",
                baseline.contains(REPO_LINT)
            );
        }
    }
}

#[test]
fn with_cargo_the_cfg_is_linted_for_each_way_the_flags_are_configured() {
    let host = host_of(Path::new("."));
    let repo = r#"["--cfg", "repo_cfg"]"#;
    let build_targets = [
        (String::new(), "no build.target"),
        (format!("target = \"{host}\"\n"), "build.target"),
        (format!("target = [\"{host}\"]\n"), "build.target as a list"),
        ("target = \"host-tuple\"\n".to_owned(), "build.target = host-tuple"),
        ("target = [\"host-tuple\"]\n".to_owned(), "build.target = [host-tuple]"),
    ];
    let build_flags = [(String::new(), "no build.rustflags"), (format!("rustflags = {repo}\n"), "build.rustflags")];
    let own = [
        (String::new(), "no target rustflags", true),
        (format!("[target.{host}]\nrustflags = []\n"), "empty target rustflags", true),
        (format!("[target.{host}]\nrustflags = {repo}\n"), "target rustflags", false),
        (format!("[target.{host}]\nrustflags = \"--cfg repo_cfg\"\n"), "target rustflags as a string", false),
        (format!("[target.{host}]\nlinker = \"cc\"\n"), "a target without rustflags", true),
    ];
    let by_cfg = [(String::new(), "no cfg table"), (format!("[target.'cfg(all())']\nrustflags = {repo}\n"), "a cfg table")];
    // One directory for all: the crate is one file, and a changed configuration builds it again.
    let fixture = Fixture::new("", &[]);
    for (n, (target, t)) in build_targets.iter().enumerate() {
        for (flags, f) in &build_flags {
            // build.target as a string or a list is the same to cargo, and meets only the common shapes.
            for (own, o, empty) in own.iter().take(if n == 0 { own.len() } else { 3 }) {
                for (table, c) in by_cfg.iter().take(if n == 0 { by_cfg.len() } else { 1 }) {
                    let config = format!("[build]\n{target}{flags}\n{own}\n{table}");
                    fixture.configure(&config);
                    let refusable = *empty && !table.is_empty() && !flags.is_empty();
                    check(&fixture, None, &format!("{t}, {f}, {o}, {c}"), refusable);
                }
            }
        }
    }
}

#[test]
fn with_cargo_the_target_the_environment_or_the_set_names_is_the_one_whose_flags_are_joined() {
    let host = host_of(Path::new("."));
    let repo = r#"["--cfg", "repo_cfg"]"#;
    let config = format!("[build]\nrustflags = {repo}\n[target.{host}]\nrustflags = []\n");
    for name in [host.as_str(), "host-tuple"] {
        check(&Fixture::new(&config, &[("CARGO_BUILD_TARGET", name)]), None, "CARGO_BUILD_TARGET", false);
        check(&Fixture::new(&config, &[]), Some(name), "the set's target", false);
    }
}

#[test]
fn the_triples_are_what_cargo_builds_for_and_the_host_only_when_nothing_else_is_set() {
    let given = |config: &str, env: &[(&str, &str)], target: Option<&str>| {
        let f = Fixture::new(config, env);
        config_of(&f, target)
    };
    let cfg = r#"["--cfg","set_cfg"]"#;
    assert_eq!(
        given("[build]\ntarget = \"wasm32-unknown-unknown\"\n", &[], None).expect("ok"),
        vec![format!("target.wasm32-unknown-unknown.rustflags={cfg}")]
    );
    assert_eq!(
        given("[build]\ntarget = [\"a-b\", \"c-d\"]\n", &[], None).expect("ok"),
        vec![format!("target.a-b.rustflags={cfg}"), format!("target.c-d.rustflags={cfg}")]
    );
    assert_eq!(
        given("[build]\ntarget = \"a-b\"\n", &[("CARGO_BUILD_TARGET", "c-d")], None).expect("ok"),
        vec![format!("target.c-d.rustflags={cfg}")],
        "a string is replaced by the variable"
    );
    assert_eq!(
        given("[build]\ntarget = [\"a-b\"]\n", &[("CARGO_BUILD_TARGET", "c-d")], None).expect("ok"),
        vec![format!("target.a-b.rustflags={cfg}"), format!("target.c-d.rustflags={cfg}")],
        "a list is joined by it: cargo builds for both"
    );
    assert_eq!(
        given("[build]\ntarget = \"a-b\"\n", &[], Some("e-f")).expect("ok"),
        vec![format!("target.e-f.rustflags={cfg}")],
        "--target beats both"
    );
    let host = host_of(Path::new("."));
    assert_eq!(given("", &[], None).expect("ok"), vec![format!("target.{host}.rustflags={cfg}")]);
}

#[test]
fn build_rustflags_go_with_the_names_unless_the_target_has_flags_of_its_own() {
    let cfg = |flags: &str| format!(r#"["{flags}--cfg","set_cfg"]"#);
    let given = |config: &str| config_of(&Fixture::new(config, &[]), Some("a-b"));
    let out = |flags: &str| vec![format!("target.a-b.rustflags={}", cfg(flags))];
    assert_eq!(given("[build]\nrustflags = [\"-Cx\"]\n").expect("ok"), out("-Cx\",\""));
    assert_eq!(given("[build]\nrustflags = \"-Cx -Cy\"\n").expect("ok"), out("-Cx\",\"-Cy\",\""));
    assert_eq!(
        given("[build]\nrustflags = [\"-Cx\"]\n[target.a-b]\nrustflags = []\n").expect("ok"),
        out("-Cx\",\""),
        "an empty list is not set"
    );
    assert_eq!(
        given("[build]\nrustflags = [\"-Cx\"]\n[target.a-b]\nrustflags = [\"-Cy\"]\n").expect("ok"),
        out(""),
        "the target's own stay, and build's are shadowed"
    );
    assert_eq!(
        given("[target.'cfg(unix)']\nrustflags = [\"-Cy\"]\n").expect("ok"),
        out(""),
        "a cfg table without build.rustflags is nothing to carry"
    );
}

/// Every refusal the module's comment lists, and what it lets through beside each: a refusal that isn't here is new.
#[test]
fn what_cannot_be_carried_is_an_error_and_what_can_is_not() {
    let f = |config: &str, env: &[(&str, &str)]| config_of(&Fixture::new(config, env), Some("a-b"));
    let refused = |config: &str, env: &[(&str, &str)], what: &str| {
        let error = f(config, env).expect_err(what);
        assert!(format!("{error:#}").contains("nothing was linted"), "{what}: {error:#}");
    };
    // The environment: present at all for the two that win, not empty for the two cargo config get doesn't show.
    for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
        refused("", &[(name, "-Cx")], name);
        refused("", &[(name, "")], name);
    }
    for name in ["CARGO_BUILD_RUSTFLAGS", "CARGO_TARGET_A_B_RUSTFLAGS"] {
        refused("", &[(name, "-Cx")], name);
        assert!(f("", &[(name, "")]).is_ok(), "{name} empty does no harm");
    }
    // The configuration: other places rustflags come from, and shapes cargo itself would refuse.
    refused("[host]\nrustflags = [\"-Cx\"]\n", &[], "host.rustflags");
    refused("target-applies-to-host = false\n", &[], "target-applies-to-host");
    refused("[unstable]\nhost-config = true\n", &[], "unstable host-config");
    refused("[unstable]\nprofile-rustflags = true\n", &[], "unstable profile-rustflags");
    refused("[profile.dev]\nrustflags = []\n", &[], "profile rustflags");
    refused("[build]\nrustflags = 1\n", &[], "build.rustflags of another shape");
    refused("[build]\nrustflags = [1]\n", &[], "a flag that isn't a string");
    refused("[target.a-b]\nrustflags = [1]\n", &[], "target rustflags of another shape");
    refused("[target.'cfg(unix)']\nrustflags = [1]\n", &[], "cfg rustflags of another shape");
    assert!(
        format!("{:#}", config_of(&Fixture::new("[build]\ntarget = 1\n", &[]), None).expect_err("build.target of another shape"))
            .contains("nothing was linted")
    );
    assert!(config_of(&Fixture::new("", &[]), Some("custom/spec.json")).is_err(), "a path is not a triple");
    // Whether build's flags apply depends on a cfg mek doesn't evaluate: the one shape refused for that.
    refused("[build]\nrustflags = [\"-Cx\"]\n[target.'cfg(unix)']\nrustflags = [\"-Cy\"]\n", &[], "cfg table and build.rustflags");
    assert!(f("[target.'cfg(unix)']\nrustflags = [\"-Cy\"]\n", &[]).is_ok());
    assert!(
        f("[build]\nrustflags = [\"-Cx\"]\n[target.a-b]\nrustflags = [\"-Cy\"]\n[target.'cfg(unix)']\nrustflags = [\"-Cz\"]\n", &[])
            .is_ok()
    );
    assert!(config_of(&Fixture::new("", &[]), None).is_ok());
}

/// The platforms of the units cargo plans for `fixture`, the machine's own where a unit has none.
fn planned(fixture: &Fixture) -> std::collections::BTreeSet<String> {
    let mut cargo = process("cargo");
    cargo.args(["check", "--offline", "--unit-graph", "-Zunstable-options"]).env("RUSTC_BOOTSTRAP", "1");
    let out = cargo.current_dir(fixture.dir()).envs(&fixture.env).output().expect("cargo ran");
    let graph: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("a graph: {}", said(&out)));
    let host = host_of(&fixture.dir());
    graph["units"].as_array().expect("units").iter().map(|u| u["platform"].as_str().map_or_else(|| host.clone(), str::to_owned)).collect()
}

#[test]
fn with_cargo_the_cfg_goes_to_every_triple_cargo_plans_for() {
    let host = host_of(Path::new("."));
    for (config, env, why) in [
        ("", vec![], "nothing named"),
        ("[build]\ntarget = \"host-tuple\"\n", vec![], "host-tuple"),
        ("[build]\ntarget = [\"aarch64-apple-darwin\"]\n", vec![], "a list"),
        (
            "[build]\ntarget = [\"aarch64-apple-darwin\"]\n",
            vec![("CARGO_BUILD_TARGET", "wasm32-unknown-unknown")],
            "a list and the variable",
        ),
        ("[build]\ntarget = [\"aarch64-apple-darwin\"]\n", vec![("CARGO_BUILD_TARGET", "host-tuple")], "a list and host-tuple"),
        (
            "[build]\ntarget = \"aarch64-apple-darwin\"\n",
            vec![("CARGO_BUILD_TARGET", "wasm32-unknown-unknown")],
            "a string and the variable",
        ),
        ("", vec![("CARGO_BUILD_TARGET", "wasm32-unknown-unknown")], "the variable"),
    ] {
        let fixture = Fixture::new(config, &env);
        let given = config_of(&fixture, None).expect("carried");
        let keys: std::collections::BTreeSet<String> = given
            .iter()
            .filter_map(|g| {
                g.strip_prefix("target.")?.split_once(".rustflags").map(|(t, _)| if t == host { host.clone() } else { t.to_owned() })
            })
            .collect();
        let expected = if why == "nothing named" { std::iter::once(host.clone()).collect() } else { planned(&fixture) };
        assert_eq!(keys, expected, "{why}: {given:?}");
    }
}

#[test]
fn a_refusal_exits_2_and_never_1() {
    let words = |w: &[&str]| w.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
    // The command's own `--config` is refused before anything runs.
    let code = run(&words(&["set_cfg"]), None, &words(&["cargo", "clippy", "--config", "x"])).expect("ran");
    assert_eq!(code, 2);
    assert_eq!(refused(&anyhow::anyhow!("x")), 2);
}

#[test]
fn an_included_file_and_a_parents_string_are_cargos_configuration_too() {
    let host = host_of(Path::new("."));
    let repo = r#"["--cfg", "repo_cfg"]"#;
    // `include` brings rustflags in: the target's own stay, and build's are carried when it has none.
    let f = Fixture::new("include = [\"extra.toml\"]\n", &[]);
    std::fs::write(f.dir().join(".cargo/extra.toml"), format!("[target.{host}]\nrustflags = {repo}\n")).expect("extra");
    check(&f, None, "include of target rustflags", false);
    std::fs::write(f.dir().join(".cargo/extra.toml"), format!("[build]\nrustflags = {repo}\n")).expect("extra");
    f.configure("include = [\"extra.toml\"]\n");
    check(&f, None, "include of build.rustflags", false);
    // A string in the parent's file, and a list in the package's own (cargo can't join the two for a key).
    let p = Fixture::new("", &[]);
    p.configure_parent(&format!("[target.{host}]\nrustflags = \"--cfg repo_cfg\"\n"));
    check(&p, None, "a string in the parent's file", false);
    p.configure_parent(&format!("[build]\nrustflags = \"--cfg repo_cfg\"\n"));
    check(&p, None, "build.rustflags as a string in the parent's file", false);
    p.configure(&format!("[target.{host}]\nrustflags = {repo}\n"));
    p.configure_parent(&format!("[target.{host}]\nrustflags = \"--cfg repo_cfg\"\n"));
    assert!(
        config_of(&p, None).is_err() || {
            check(&p, None, "a list over a string", false);
            true
        }
    );
}

#[test]
fn a_command_that_sets_flags_or_a_target_itself_is_refused() {
    let words = |w: &[&str]| w.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
    for bad in [&["clippy", "--config", "x"][..], &["clippy", "--config=x"], &["clippy", "-Zhost-config"], &["clippy", "--target", "x-y"]] {
        assert!(check_command(&words(bad), Some("a-b")).is_err(), "{bad:?}");
    }
    assert!(check_command(&words(&["clippy", "--target=x-y"]), None).is_err());
    assert!(check_command(&words(&["clippy", "--target", "a-b", "--workspace"]), Some("a-b")).is_ok());
    assert!(check_command(&words(&["clippy", "--target=a-b"]), Some("a-b")).is_ok());
    assert!(check_command(&words(&["clippy", "--workspace", "-p", "x"]), None).is_ok());
}

#[test]
fn host_tuple_is_the_machines_triple_wherever_a_target_is_named() {
    let host = host_of(Path::new("."));
    let cfg = r#"["--cfg","set_cfg"]"#;
    let want = vec![format!("target.{host}.rustflags={cfg}")];
    assert_eq!(config_of(&Fixture::new("[build]\ntarget = \"host-tuple\"\n", &[]), None).expect("ok"), want);
    assert_eq!(config_of(&Fixture::new("[build]\ntarget = [\"host-tuple\"]\n", &[]), None).expect("ok"), want);
    assert_eq!(config_of(&Fixture::new("", &[("CARGO_BUILD_TARGET", "host-tuple")]), None).expect("ok"), want);
    assert_eq!(config_of(&Fixture::new("", &[]), Some("host-tuple")).expect("ok"), want);
}

/// `config` for `set_cfg` as the fixture's directory and environment have it.
fn config_of(f: &Fixture, target: Option<&str>) -> anyhow::Result<Vec<String>> {
    config("cargo", &f.dir(), &f.env, target, &["set_cfg".to_owned()])
}
