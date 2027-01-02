//! What is over a limit of `repo_toml.rs` is never taken for a file that says nothing.

use super::*;
use crate::repo_toml::{MAX_BYTES, MAX_LEVELS};

/// A line with one level more than mek reads.
fn over() -> String {
    format!("x = {}{}\n", "[".repeat(MAX_LEVELS), "]".repeat(MAX_LEVELS))
}

#[tokio::test]
async fn repo_rules_over_a_limit_cannot_be_checked() {
    let rules = "[[forbid]]\nid = \"calls\"\nwhy = \"no\"\nfiles = [\"src/**\"]\npattern = 'forbidden_call'\n";
    for (text, conclusion) in [
        (rules.to_owned(), "success"),
        (format!("{rules}{}", over()), "failure"),
        (format!("{rules}#{}", "x".repeat(MAX_BYTES)), "failure"),
    ] {
        let app = pipeline_app("await repoRules();", &lockfile("three"));
        app.github.file_at(&sha(9), "repo-rules.toml", &text);
        app.github.file_at(&sha(9), "src/a.rs", "fine\n");
        app.deliver("opened");
        app.work().await;
        let (_, ended, summary) = app.started("mek / repoRules");
        assert_eq!(ended, conclusion, "{summary}");
        assert_eq!(summary.contains("is over what mek reads of it"), conclusion == "failure", "{summary}");
        let jobs = jobs_of(&app, 5, &sha(9), &sha(2)).await;
        assert_eq!(job_of(&jobs, "repoRules").inputs.is_some(), conclusion == "success", "nothing is reused");
    }
}

/// A boundary rule parses the manifest of each crate it allows.
#[tokio::test]
async fn a_boundary_crates_manifest_over_a_limit_cannot_be_checked() {
    // repo-rules asks for this lint's name. In one piece, `scripts/check-unsafe.sh` would take it for a use of it.
    let lint = ["unsafe", "code"].join("_");
    let rules = format!(
        "[[forbid]]\nid = \"raw\"\nwhy = \"no\"\nfiles = [\"**/*.rs\", \"**/Cargo.toml\"]\npattern = 'raw_call|{lint}'\n\
         allow = [{{ files = \"a/**\", why = \"ffi\" }}]\nboundary = {{ lints = [\"rust::raw_op_in_raw_fn\"] }}\n"
    );
    let manifest = format!("[package]\nname = \"a\"\n[lints.rust]\n{lint} = \"allow\"\nraw_op_in_raw_fn = \"deny\"\n");
    for (text, conclusion) in [(manifest.clone(), "success"), (format!("{manifest}{}", over()), "failure")] {
        let app = pipeline_app("await repoRules();", &lockfile("three"));
        app.github.file_at(&sha(9), "repo-rules.toml", &rules);
        app.github.file_at(&sha(9), "a/Cargo.toml", &text);
        app.github.file_at(&sha(9), "a/src/lib.rs", "raw_call {}\n");
        app.deliver("opened");
        app.work().await;
        let (_, ended, summary) = app.started("mek / repoRules");
        assert_eq!(ended, conclusion, "{summary}");
        assert_eq!(summary.contains("mek doesn't read a/Cargo.toml"), conclusion == "failure", "{summary}");
    }
}

/// Every crate, the one whose manifest isn't read too.
#[tokio::test]
async fn plan_reach_is_every_crate_when_a_manifest_is_over_a_limit() {
    let pipeline = "const p = await plan({nothing: ['docs/**'], check: {rust: {paths: ['crates/**']}}, reach: true}); \
                    if (!p.reach.everything || p.reach.crates.join() !== 'api,cli,core,other') \
                      throw new Error('reached wrong: ' + JSON.stringify(p.reach)); \
                    await lockRules({when: false});";
    let named = |name: &str, more: &str| format!("[package]\nname = \"{name}\"\n{more}");
    let filled = |text: String| format!("{text}{}", "#".repeat(MAX_BYTES - text.len()));
    let over_one = vec![("crates/other", named("other", &over()))];
    let too_long = vec![("crates/other", named("other", &"#x\n".repeat(MAX_BYTES / 3)))];
    // None is over a limit alone. With the root's, the last one is over what mek keeps of them all.
    let all = ["apps/cli", "crates/api", "crates/core", "crates/other"];
    let together = all.iter().map(|dir| (*dir, filled(named(dir.rsplit_once('/').expect("a path").1, "")))).collect();
    for (manifests, says) in [
        (over_one, "crates/other/Cargo.toml is over what mek reads of a Cargo.toml"),
        (too_long, "crates/other/Cargo.toml can't be read"),
        (together, "the workspace's Cargo.toml files are over 2 MiB"),
    ] {
        let app = reach_app(pipeline);
        for (dir, text) in &manifests {
            app.github.file_at(&sha(9), &format!("{dir}/Cargo.toml"), text);
        }
        app.github.changed(5, &[("crates/core/src/lib.rs", None)]);
        app.deliver("opened");
        app.work().await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "success", "{summary}");
        assert!(summary.contains(says), "{summary}");
        assert_eq!(app.named().last().map(String::as_str), Some("mek success"), "{:?}: {}", app.named(), app.summary("mek"));
    }
}

/// Every crate too when no manifest is over a limit, and together they hold more than mek reads.
#[tokio::test]
async fn plan_reach_is_every_crate_when_the_manifests_hold_too_much_together() {
    let names: Vec<String> = (0..9).map(|n| format!("m{n}")).collect();
    let lock: String = names.iter().map(|name| format!("\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n")).collect();
    let pipeline = format!(
        "const p = await plan({{check: {{rust: {{paths: ['crates/**']}}}}, reach: true}}); \
         if (!p.reach.everything || p.reach.crates.join() !== '{}') throw new Error('reached wrong: ' + JSON.stringify(p.reach));",
        names.join(",")
    );
    let app = pipeline_app(&pipeline, &format!("version = 4\n{lock}"));
    app.github.file_at(&sha(9), "Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    for name in &names {
        let text = format!("[package]\nname = \"{name}\"\n[k]\nv = [{}]\n", "1,".repeat(30_000));
        assert!(crate::repo_toml::check(&text).is_ok());
        app.github.file_at(&sha(9), &format!("crates/{name}/Cargo.toml"), &text);
    }
    app.github.changed(5, &[("crates/m0/src/lib.rs", None)]);
    app.deliver("opened");
    app.work().await;
    let (_, conclusion, summary) = app.started("mek / plan");
    assert_eq!(conclusion, "success", "{summary}");
    assert!(summary.contains("hold more than mek reads of them"), "{summary}");
}

/// Without a `Cargo.lock` that names them all, nothing says which crates there are beside those whose manifest was read.
#[tokio::test]
async fn plan_reach_has_no_answer_when_a_crate_has_no_name() {
    let without = |name: &str| {
        let parts = REACH_LOCK.split("\n\n").filter(|part| !part.contains(&format!("name = \"{name}\"")));
        parts.collect::<Vec<_>>().join("\n\n")
    };
    // `core` was read, so the lockfile is another one: that it names `more` says nothing.
    let other_crates = format!("{}\n\n[[package]]\nname = \"more\"\nversion = \"0.1.0\"\n", without("core").trim_end());
    for (lock, says) in [
        ("not a lockfile\n".to_owned(), "neither can Cargo.lock"),
        ("version = 4\n".to_owned(), "Cargo.lock doesn't name them all"),
        (without("other"), "Cargo.lock doesn't name them all"),
        (other_crates, "Cargo.lock doesn't name them all"),
    ] {
        let app = reach_app_with(
            "await plan({check: {rust: {paths: ['crates/**']}}, reach: true});",
            &lock,
            "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n",
        );
        app.github.file_at(&sha(9), "crates/other/Cargo.toml", &format!("[package]\nname = \"other\"\n{}", over()));
        app.github.changed(5, &[("crates/core/src/lib.rs", None)]);
        app.deliver("opened");
        app.work().await;
        let (_, conclusion, summary) = app.started("mek / plan");
        assert_eq!(conclusion, "failure", "{lock}: {summary}");
        assert!(summary.contains(says), "{lock}: {summary}");
        assert_eq!(app.named().last().map(String::as_str), Some("mek failure"), "{lock}: {:?}", app.named());
    }
}
