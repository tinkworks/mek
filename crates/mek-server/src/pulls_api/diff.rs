//! A pull request's changed files, one file's patch and its conversation.
//!
//! **The diff** is from mek's git mirror when it has both commits: from the merge base GitHub compares from
//! (`PullReads::merge_base`) to the head, so that a comment's line numbers are the diff's. A fork's head is never
//! looked for there and never fetched for the app: a stranger's pull request would make a `GET` write to the mirror.
//! It, and whatever else the mirror can't answer, is read from GitHub's list of the files.

use super::{bad, number, pull_number, read, reads, why};
use crate::read_api::SignedIn;
use crate::state::AppState;
use axum::extract::{Path, RawQuery, State};
use axum::response::Response;
use mek_git::browse::{Change, Failure, Patch};
use mek_github::pulls::{FILE_PAGES, FILES_PAGE, MAX_PATCH, MAX_PATCH_LINES, PullReads, Refused};
use mek_ux::wire;
use percent_encoding::percent_decode_str;

/// The longest path read, in bytes.
const MAX_PATH: usize = 4096;

/// A page of files, from 1 to [`FILE_PAGES`].
fn page(text: &str) -> Option<u32> {
    number(text).and_then(|n| u32::try_from(n).ok()).filter(|n| *n <= FILE_PAGES)
}

/// `path=` (percent-decoded) and the page of files in `page=` or `after=`.
fn asked(query: Option<&str>, paged_by: &str) -> Result<(Option<String>, u32), &'static str> {
    let (mut path, mut at) = (None, 1);
    for pair in query.unwrap_or_default().split('&') {
        match pair.split_once('=') {
            Some(("path", value)) => {
                let value = percent_decode_str(value).decode_utf8().map_err(|_| "`path` isn't UTF-8")?;
                if value.is_empty() || value.len() > MAX_PATH || value.contains('\0') {
                    return Err("`path` is a changed file's name");
                }
                path = Some(value.into_owned());
            }
            Some((key, value)) if key == paged_by => at = page(value).ok_or("the page is what the files said")?,
            _ => {}
        }
    }
    Ok((path, at))
}

/// The commits a mirror compares for a pull request of the repository's own branch.
struct Compared {
    merge_base: String,
    head: String,
    changed_files: u64,
}

/// `None` for a fork's pull request, or without mirrors.
async fn compared(state: &AppState, reads: &PullReads, repository: &str, number: u64) -> Result<Option<Compared>, Response> {
    if state.0.code.is_none() {
        return Ok(None);
    }
    let pull = reads.one(repository, number).await.map_err(|refused| why(&refused))?;
    if pull.pull.head.repository.as_deref() != Some(repository) {
        return Ok(None);
    }
    let head = pull.pull.head.commit.clone();
    let merge_base = reads.merge_base(repository, &pull.pull.base.commit, &head).await.map_err(|refused| why(&refused))?;
    Ok(Some(Compared { merge_base: merge_base.to_string(), head, changed_files: pull.changed_files }))
}

fn row(change: &Change) -> wire::PullFile {
    let status = match change.status {
        'A' => "added",
        'D' => "removed",
        'R' => "renamed",
        'C' => "copied",
        'T' => "changed",
        _ => "modified",
    };
    let (additions, deletions) = change.lines.unwrap_or_default();
    wire::PullFile {
        path: change.path.clone(),
        previous_path: change.previous.clone(),
        status: status.to_owned(),
        additions,
        deletions,
        binary: change.lines.is_none(),
    }
}

/// Page `at` of the mirror's list, when it can give one.
async fn mirrored_files(state: &AppState, repository: &str, compared: Compared, at: u32) -> Option<wire::PullFiles> {
    let code = state.0.code.as_ref()?;
    let (from, to) = (compared.merge_base.clone(), compared.head.clone());
    let changes = code.with_mirror(repository, move |store, name, deadline| store.changes(name, &from, &to, deadline)).await?;
    let changes = changes.inspect_err(|error| tracing::debug!(%error, "the mirror has no diff: asking GitHub")).ok()?;
    let skipped = usize::try_from(at.saturating_sub(1)).ok()?.saturating_mul(FILES_PAGE);
    let more = changes.len() > skipped.saturating_add(FILES_PAGE);
    Some(wire::PullFiles {
        head: compared.head,
        merge_base: Some(compared.merge_base),
        total: compared.changed_files,
        page: at,
        files: changes.iter().skip(skipped).take(FILES_PAGE).map(row).collect(),
        next: (more && at < FILE_PAGES).then(|| at.saturating_add(1).to_string()),
        truncated: more && at == FILE_PAGES,
    })
}

pub(crate) async fn files(
    _: SignedIn,
    State(state): State<AppState>,
    Path((owner, repo, pull)): Path<(String, String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let at = match asked(query.as_deref(), "after") {
        Ok((_, at)) => at,
        Err(why) => return bad(why),
    };
    read(&state, async {
        let pull = pull_number(&pull)?;
        let repository = format!("{owner}/{repo}");
        let reads = reads(&state)?;
        if let Some(compared) = compared(&state, &reads, &repository, pull).await?
            && let Some(files) = mirrored_files(&state, &repository, compared, at).await
        {
            return Ok(files);
        }
        let files = reads.files(&repository, pull, at).await.map_err(|refused| why(&refused))?;
        Ok(wire::PullFiles::clone(&files))
    })
    .await
}

/// The diff has no file of the name asked for.
struct NotChanged;

/// The mirror's patch of `path`; `None` when the mirror can't say.
async fn mirrored_patch(
    state: &AppState,
    repository: &str,
    compared: Compared,
    path: String,
) -> Option<Result<wire::PullPatch, NotChanged>> {
    let code = state.0.code.as_ref()?;
    let found = code.with_mirror(repository, move |store, name, deadline| {
        let (from, to) = (&compared.merge_base, &compared.head);
        let changes = store.changes(name, from, to, deadline)?;
        let Some(change) = changes.iter().find(|c| c.path == path) else { return Ok(Err(NotChanged)) };
        let patch = store.patch(name, from, to, change, (MAX_PATCH, MAX_PATCH_LINES), deadline)?;
        let (patch, omitted) = match patch {
            Patch::Text(text) => (Some(text), None),
            Patch::Binary => (None, Some("binary".to_owned())),
            Patch::TooLarge => (None, Some("too_large".to_owned())),
        };
        Ok::<_, Failure>(Ok(wire::PullPatch { head: to.clone(), file: row(change), patch, omitted }))
    });
    found.await?.inspect_err(|error| tracing::debug!(%error, "the mirror has no patch: asking GitHub")).ok()
}

pub(crate) async fn patch(
    _: SignedIn,
    State(state): State<AppState>,
    Path((owner, repo, pull)): Path<(String, String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let (path, at) = match asked(query.as_deref(), "page") {
        Ok((Some(path), at)) => (path, at),
        Ok((None, _)) => return bad("`path` is a changed file's name"),
        Err(why) => return bad(why),
    };
    read(&state, async {
        let pull = pull_number(&pull)?;
        let repository = format!("{owner}/{repo}");
        let reads = reads(&state)?;
        if let Some(compared) = compared(&state, &reads, &repository, pull).await?
            && let Some(found) = mirrored_patch(&state, &repository, compared, path.clone()).await
        {
            return found.map_err(|NotChanged| why(&Refused::NoFile));
        }
        reads.patch(&repository, pull, &path, at).await.map_err(|refused| why(&refused))
    })
    .await
}

pub(crate) async fn conversation(
    _: SignedIn,
    State(state): State<AppState>,
    Path((owner, repo, pull)): Path<(String, String, String)>,
) -> Response {
    read(&state, async {
        let pull = pull_number(&pull)?;
        let repository = format!("{owner}/{repo}");
        let found = reads(&state)?.conversation(&repository, pull).await.map_err(|refused| why(&refused))?;
        Ok(wire::Conversation::clone(&found))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Served, get};
    use super::*;
    use crate::access::tests::{NOW, access, token};
    use crate::code_api::CodeApi;
    use crate::{Config, router};
    use axum::http::StatusCode;
    use mek_core::clock::{Fake, System};
    use mek_git::{Name, Store};
    use mek_github::fake::{FakeGithub, sha};
    use mek_testkit::Scratch;
    use serde_json::{Value, json};
    use std::fmt::Write as _;
    use std::sync::Arc;
    use std::time::Duration;

    const REPO: &str = "octo/repo";

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        #[expect(clippy::disallowed_methods, reason = "the test's repository is made by git, as the mirror reads it")]
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(dir).args(args).env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com");
        command.env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com");
        let out = command.output().expect("run git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// The mirror of `octo/repo`: where a branch left `main`, and the branch's head, which renames a file with a
    /// change, changes a binary one, adds a huge one and adds 60 small ones. `main` has moved since.
    fn mirror(scratch: &Scratch) -> (Store, String, String) {
        let source = scratch.join("remote");
        std::fs::create_dir_all(source.join("src")).expect("dirs");
        let write = |path: &str, bytes: &[u8]| std::fs::write(source.join(path), bytes).expect("write");
        let mut long = String::new();
        for n in 0..30 {
            writeln!(long, "line {n}").expect("a string");
        }
        git(&source, &["init", "--quiet", "--initial-branch=main"]);
        write("src/old.rs", long.as_bytes());
        write("image.bin", &[0, 1, 2]);
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "first"]);
        let left = git(&source, &["rev-parse", "HEAD"]);
        git(&source, &["checkout", "--quiet", "-b", "feature"]);
        git(&source, &["mv", "src/old.rs", "src/new.rs"]);
        write("src/new.rs", long.replace("line 10\n", "line ten\n").as_bytes());
        write("image.bin", &[0, 9]);
        write("huge.txt", "x\n".repeat(MAX_PATCH_LINES + 1).as_bytes());
        for n in 0..60 {
            write(&format!("z{n:02}"), b"z\n");
        }
        git(&source, &["add", "-A"]);
        git(&source, &["commit", "--quiet", "-m", "feature"]);
        let head = git(&source, &["rev-parse", "HEAD"]);
        git(&source, &["checkout", "--quiet", "main"]);
        write("unrelated", b"main moved\n");
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "second"]);
        let store = Store::new(scratch.join("mirrors"));
        store.fetch(&System, &Name::parse(REPO).expect("a name"), source.to_str().expect("UTF-8"), None).expect("fetch");
        (store, left, head)
    }

    /// Pull request 1 is the branch in the mirror; 2 is a fork's, 3 a branch whose head the mirror hasn't got.
    fn served(scratch: &Scratch) -> (Served, String, String) {
        let (store, left, head) = mirror(scratch);
        let clock = Arc::new(Fake::at_unix(NOW));
        let pem = mek_testkit::rsa_key();
        let github = Arc::new(FakeGithub::new(&pem, clock.clone()));
        github.pull(1, &head, &sha(100), &left);
        github.about(1, json!({"changed_files": 63}));
        github.pull(2, &head, &sha(100), &left);
        github.fork(2);
        github.pull(3, &sha(3), &sha(100), &left);
        let files = vec![
            json!({"filename": "a", "status": "modified", "additions": 1, "deletions": 1, "changes": 2, "patch": "@@ -1 +1 @@\n-a\n+b"}),
            json!({"filename": "img", "status": "modified", "additions": 0, "deletions": 0, "changes": 0}),
            json!({"filename": "new", "previous_filename": "old", "status": "renamed", "additions": 0, "deletions": 0, "changes": 0}),
            json!({"filename": "huge", "status": "added", "additions": 90000, "deletions": 0, "changes": 90000}),
            json!({"filename": "long", "status": "added", "additions": 1, "deletions": 0, "changes": 1, "patch": "x".repeat(MAX_PATCH + 1)}),
        ];
        github.pull_files(2, files.clone());
        github.pull_files(3, files);
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let (receiver, _) = mek_github::start(settings, github.clone(), clock, mek_client::TokioSleeper);
        let code = CodeApi::new(store, &[REPO.to_owned()], Arc::new(System));
        let config = Config {
            access: Some(Arc::new(access(Fake::at_unix(NOW)).0)),
            github: Some(receiver),
            code: Some(Arc::new(code)),
            request_timeout: Duration::from_secs(600),
            ..Config::default()
        };
        (Served { app: router(AppState::new(config)), github }, left, head)
    }

    async fn ok<T: serde::de::DeserializeOwned>(served: &Served, path: String) -> T {
        let (status, _, body) = get(&served.app, &path, Some(&token("owner@example.com"))).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        serde_json::from_value(body).expect("the wire type")
    }

    async fn patched(served: &Served, pull: u64, path: &str) -> (Option<String>, Option<String>) {
        let found: wire::PullPatch = ok(served, wire::pull_patch(REPO, pull, path, 1)).await;
        assert_eq!(found.file.path, path);
        (found.patch, found.omitted)
    }

    #[tokio::test]
    async fn the_mirror_answers_from_the_merge_base_githubs_compare_gives() {
        let scratch = Scratch::new("server-pull-diff");
        let (served, left, head) = served(&scratch);
        let first: wire::PullFiles = ok(&served, wire::pull_files(REPO, 1, None)).await;
        assert_eq!(
            (first.merge_base.as_deref(), first.head.as_str(), first.total, first.page),
            (Some(left.as_str()), head.as_str(), 63, 1)
        );
        assert_eq!((first.files.len(), first.next.as_deref(), first.truncated), (FILES_PAGE, Some("2"), false));
        // What main gained since isn't the pull request's.
        assert!(first.files.iter().all(|f| f.path != "unrelated"));
        let named = |path: &str| first.files.iter().find(|f| f.path == path).expect("listed").clone();
        let renamed = named("src/new.rs");
        assert_eq!(
            (renamed.status.as_str(), renamed.previous_path.as_deref(), renamed.additions, renamed.deletions),
            ("renamed", Some("src/old.rs"), 1, 1)
        );
        assert!(named("image.bin").binary);
        let rest: wire::PullFiles = ok(&served, wire::pull_files(REPO, 1, first.next.as_deref())).await;
        assert_eq!((rest.files.len(), rest.page, rest.next), (13, 2, None));

        let (patch, omitted) = patched(&served, 1, "src/new.rs").await;
        assert!(patch.expect("hunks").contains("-line 10\n+line ten"));
        assert_eq!(omitted, None);
        assert_eq!(patched(&served, 1, "image.bin").await, (None, Some("binary".to_owned())));
        assert_eq!(patched(&served, 1, "huge.txt").await, (None, Some("too_large".to_owned())));
    }

    #[tokio::test]
    async fn a_fork_and_a_head_the_mirror_lacks_are_read_from_githubs_list() {
        let scratch = Scratch::new("server-pull-fork");
        let (served, _, _) = served(&scratch);
        for pull in [2, 3] {
            let files: wire::PullFiles = ok(&served, wire::pull_files(REPO, pull, None)).await;
            assert_eq!(files.merge_base, None);
            let shown: Vec<_> = files.files.iter().map(|f| (f.path.as_str(), f.status.as_str(), f.binary)).collect();
            assert_eq!(
                shown,
                [
                    ("a", "modified", false),
                    ("img", "modified", true),
                    ("new", "renamed", false),
                    ("huge", "added", false),
                    ("long", "added", false)
                ]
            );
            assert_eq!(patched(&served, pull, "a").await, (Some("@@ -1 +1 @@\n-a\n+b".to_owned()), None));
            assert_eq!(patched(&served, pull, "img").await, (None, Some("binary".to_owned())));
            assert_eq!(patched(&served, pull, "new").await, (Some(String::new()), None));
            assert_eq!(patched(&served, pull, "huge").await, (None, Some("too_large".to_owned())));
            assert_eq!(patched(&served, pull, "long").await, (None, Some("too_large".to_owned())));
        }
    }

    #[tokio::test]
    async fn refusals_cost_github_nothing_and_no_path_reaches_git() {
        let scratch = Scratch::new("server-pull-refused");
        let (served, _, _) = served(&scratch);
        let admin = token("owner@example.com");
        let paths = |repository: &str, number: &str| {
            ["files", "patch?path=a", "conversation"].map(|tail| format!("/api/app/repositories/{repository}/pulls/{number}/{tail}"))
        };
        for path in paths(REPO, "1") {
            for refused in [None, Some("not a token"), Some(token("stranger@example.com").as_str())] {
                assert_eq!(get(&served.app, &path, refused).await.0, StatusCode::FORBIDDEN, "{path}");
            }
        }
        for path in paths("octo/other", "1").iter().chain(&paths(REPO, "0")).chain(&paths(REPO, "x")) {
            assert_eq!(get(&served.app, path, Some(&admin)).await.0, StatusCode::NOT_FOUND, "{path}");
        }
        let base = format!("/api/app/repositories/{REPO}/pulls/1");
        for tail in [
            "files?after=0",
            "files?after=61",
            "files?after=x",
            "patch",
            "patch?path=",
            "patch?path=a%00",
            "patch?path=%ff",
            "patch?path=a&page=99",
        ] {
            assert_eq!(get(&served.app, &format!("{base}/{tail}"), Some(&admin)).await.0, StatusCode::BAD_REQUEST, "{tail}");
        }
        assert_eq!(served.github.requests(), 0);
        for path in ["--output=x", ":(top)", "*", "src", "HEAD", "unrelated"] {
            let (status, _, body) = get(&served.app, &wire::pull_patch(REPO, 1, path, 1), Some(&admin)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        }
        let (status, _, _): (_, _, Value) = get(&served.app, &wire::pull_conversation(REPO, 77), Some(&admin)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_conversation_has_comments_reviews_and_threads_with_their_lines() {
        let scratch = Scratch::new("server-pull-talk");
        let (served, _, head) = served(&scratch);
        let someone = json!({"login": "octocat", "type": "User"});
        for n in 0..55 {
            served
                .github
                .commented(1, json!({"id": n, "user": someone, "body": "<script>x</script>", "created_at": "2026-12-01T00:00:00Z"}));
        }
        served.github.reviewed(1, json!({"id": 100, "user": someone, "state": "CHANGES_REQUESTED", "body": "no", "commit_id": head}));
        served.github.reviewed(1, json!({"id": 101, "user": someone, "state": "PENDING", "body": "draft"}));
        served.github.commented_on_diff(1, json!({"id": 200, "user": someone, "body": "why", "path": "src/new.rs", "line": 11, "start_line": 9, "side": "RIGHT", "original_line": 11, "original_commit_id": head}));
        served.github.commented_on_diff(
            1,
            json!({"id": 201, "user": null, "body": "because", "path": "src/new.rs", "line": 11, "in_reply_to_id": 200}),
        );
        let talk: wire::Conversation = ok(&served, wire::pull_conversation(REPO, 1)).await;
        assert_eq!((talk.comments.len(), talk.truncated, talk.comments[0].body.as_str()), (55, false, "<script>x</script>"));
        assert_eq!(talk.reviews.iter().map(|r| (r.id, r.state.as_str())).collect::<Vec<_>>(), [(100, "changes_requested")]);
        let thread = &talk.threads[0];
        assert_eq!(
            (talk.threads.len(), thread.path.as_str(), thread.line, thread.start_line, thread.side.as_str()),
            (1, "src/new.rs", Some(11), Some(9), "right")
        );
        assert_eq!(thread.comments.len(), 2);
        // Kept for a while: asked again, GitHub isn't.
        let before = served.github.requests();
        let _: wire::Conversation = ok(&served, wire::pull_conversation(REPO, 1)).await;
        assert_eq!(served.github.requests(), before);
    }

    #[tokio::test]
    async fn a_low_budget_refuses_the_diff_and_the_conversation() {
        let scratch = Scratch::new("server-pull-budget");
        let (served, _, _) = served(&scratch);
        served.github.remaining(10, NOW + 600);
        let admin = token("owner@example.com");
        // The first read learns of it.
        get(&served.app, &wire::pull(REPO, 2), Some(&admin)).await;
        let before = served.github.requests();
        for path in [
            wire::pull_files(REPO, 2, None),
            wire::pull_patch(REPO, 2, "a", 1),
            wire::pull_conversation(REPO, 2),
            wire::pull_files(REPO, 1, None),
        ] {
            let (status, retry, body) = get(&served.app, &path, Some(&admin)).await;
            assert_eq!(
                (status, body["error"]["code"].as_str()),
                (StatusCode::SERVICE_UNAVAILABLE, Some(wire::GITHUB_BUDGET_LOW)),
                "{path}"
            );
            assert!(retry.is_some());
        }
        assert_eq!(served.github.requests(), before);
    }
}
