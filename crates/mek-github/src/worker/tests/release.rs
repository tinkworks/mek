//! `release()`: what merging would release, from the webhook to the check, on the fake GitHub.

use super::{App, lockfile, pipeline_app};
use crate::fake::sha;

const PROGRAM: &str = "const r = await release({changelog: 'CHANGELOG.md'}); if (!r.mode) throw new Error('no mode');";
const NOTES: &str = "## 1.1.0\n- Something\n\n## 1.0.0\n- First\n";

fn manifest(version: &str) -> String {
    format!("[package]\nname = \"a\"\nversion = \"{version}\"\n")
}

/// Pull request 5 takes the version from 1.0.0 on main to `version`, with `changelog` at the merge when there is one.
fn app(version: &str, changelog: Option<&str>) -> App {
    let app = pipeline_app(PROGRAM, &lockfile("three"));
    merged(&app, &sha(9), version, changelog);
    app.github.file_at(&sha(3), "Cargo.toml", &manifest("1.0.0"));
    app
}

fn merged(app: &App, merge: &str, version: &str, changelog: Option<&str>) {
    app.github.file_at(merge, crate::pipeline::FILE, PROGRAM);
    app.github.file_at(merge, "Cargo.toml", &manifest(version));
    if let Some(text) = changelog {
        app.github.file_at(merge, "CHANGELOG.md", text);
    }
}

/// The job's title and summary, as one text.
fn said(app: &App) -> String {
    let (_, _, title, summary) = app.job("mek / release", true).expect("the job");
    format!("{title}: {summary}")
}

async fn judged(app: &App) -> (String, String) {
    app.deliver("opened");
    app.work().await;
    (app.started("mek / release").1, said(app))
}

#[tokio::test]
async fn a_raised_version_without_a_tag_is_a_release() {
    let app = app("1.1.0", Some(NOTES));
    let (conclusion, said) = judged(&app).await;
    assert_eq!(conclusion, "success", "{said}");
    assert!(said.contains("release 1.1.0"), "{said}");
    let reads = app.github.reads();
    let merged = format!("Cargo.toml@{}", sha(9));
    assert_eq!(reads.iter().filter(|read| **read == merged).count(), 1, "read once for the inputs and the answer: {reads:?}");
    assert!(said.contains("Merging this: **release**, version `1.1.0` (tag `v1.1.0`). the version went from 1.0.0 to 1.1.0."), "{said}");
}

#[tokio::test]
async fn a_version_that_stays_the_same_or_has_its_tag_releases_nothing() {
    let same = app("1.0.0", Some(NOTES));
    let (conclusion, said) = judged(&same).await;
    assert_eq!(conclusion, "success", "{said}");
    assert!(said.contains("skip 1.0.0") && said.contains("the version is still 1.0.0"), "{said}");
    assert!(!said.contains("tag here"), "mek didn't look for the tag: {said}");

    let out = app("1.1.0", Some(NOTES));
    out.github.tag("v1.1.0");
    let (conclusion, said) = judged(&out).await;
    assert_eq!(conclusion, "success", "{said}");
    assert!(said.contains("skip 1.1.0") && said.contains("v1.1.0 already exists"), "{said}");
}

#[tokio::test]
async fn a_release_needs_the_changelog_the_call_names() {
    for (changelog, why) in [
        (None, "the merge has no `CHANGELOG.md`, the changelog the pipeline names"),
        (Some("## 1.0.0\n- First\n"), "CHANGELOG.md has no entry for 1.1.0"),
    ] {
        let app = app("1.1.0", changelog);
        let (conclusion, said) = judged(&app).await;
        assert_eq!(conclusion, "failure", "{said}");
        assert!(said.contains("Can't decide") && said.contains(why), "{said}");
    }
}

#[tokio::test]
async fn an_answer_is_reused_until_the_tag_or_a_file_changes() {
    let app = app("1.1.0", Some(NOTES));
    judged(&app).await;
    let push = |head: u8, merge: u8| {
        app.github.pull(5, &sha(head), &sha(3), &sha(1));
        app.github.merge(5, &sha(merge));
        merged(&app, &sha(merge), "1.1.0", Some(NOTES));
        app.deliver("synchronize");
    };
    push(4, 0x69);
    app.work().await;
    assert!(said(&app).contains("reused from an earlier run"), "{}", said(&app));

    app.github.tag("v1.1.0");
    push(5, 0x6a);
    app.work().await;
    let said = said(&app);
    assert!(said.contains("already exists") && !said.contains("reused from"), "{said}");
}

#[tokio::test]
async fn a_nul_in_what_a_manifest_says_fails_the_job_not_the_run() {
    let app = app("1.1.0", Some(NOTES));
    // TOML's escape, so the version holds a real NUL, and release-plan's error quotes it.
    app.github.file_at(&sha(9), "Cargo.toml", &manifest("1.0\\u0000"));
    let (conclusion, said) = judged(&app).await;
    assert_eq!(conclusion, "failure", "{said}");
    assert!(said.contains("Can't decide") && said.contains("1.0\u{fffd}"), "{said}");
}

#[tokio::test]
async fn a_release_is_not_decided_from_a_manifest_over_a_limit() {
    let app = app("1.1.0", Some(NOTES));
    let keys: String = (0..17_000).map(|n| format!("k{n}=1\n")).collect();
    app.github.file_at(&sha(9), "Cargo.toml", &format!("{}[k]\n{keys}", manifest("1.1.0")));
    let (conclusion, said) = judged(&app).await;
    assert_eq!(conclusion, "failure", "{said}");
    assert!(said.contains("Can't decide") && said.contains("`Cargo.toml` is over what mek reads of it"), "{said}");
}
