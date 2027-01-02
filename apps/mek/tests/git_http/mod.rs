//! `git clone` and `git fetch` from a running mek (#185), by the git client itself.
#![cfg(unix)]

use super::{Server, git};
use mek_core::clock::System;
use mek_git::{Name, Store};
use mek_server::git_http::GitHttp;
use mek_server::settings::ApiTokens;
use mek_server::{AppState, Config};
use mek_testkit::Scratch;
use std::path::Path;
use std::sync::Arc;

const TOKEN: &str = "e2e-git-token-hhhhhhhhhhhhhhhhhhhhhhhhhhhh";

/// Commits `files` in the repository at `dir`, each with the same text.
fn commit(dir: &Path, files: &[&str], text: &str, message: &str) -> String {
    for file in files {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
        std::fs::write(path, format!("{file}: {text}\n")).expect("write");
    }
    git(dir, &["add", "."]);
    git(dir, &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "--quiet", "--allow-empty", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

/// The git client, with no configuration of the host's: whether it succeeded, and what it printed.
async fn client(dir: &Path, args: &[&str]) -> (bool, String) {
    let (dir, args) = (dir.to_owned(), args.iter().map(|&a| a.to_owned()).collect::<Vec<_>>());
    let ran = tokio::task::spawn_blocking(move || {
        std::process::Command::new("git")
            .args(&args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("GIT_DIR")
            .output()
            .expect("run git")
    });
    let out = ran.await.expect("join");
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

async fn works(dir: &Path, args: &[&str]) -> String {
    let (ok, said) = client(dir, args).await;
    assert!(ok, "git {args:?}: {said}");
    said.trim().to_owned()
}

/// A clone has the source's tree at the same commit, a fetch brings what came since, and a shallow and a partial clone,
/// which CI machines make, have no more than they asked for. Without a token there is nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_clones_and_fetches_from_mek() {
    let scratch = Scratch::new("e2e-git-http");
    let (source, at) = (scratch.join("source"), scratch.path().to_owned());
    std::fs::create_dir(&source).expect("dir");
    git(&source, &["init", "--quiet", "--initial-branch=main"]);
    commit(&source, &["a.txt", "dir/b.txt"], "one", "first");
    // Enough branches that the fetch of a full clone is a zipped request.
    for n in 0..25 {
        commit(&source, &[], "", &format!("commit {n}"));
        git(&source, &["branch", &format!("branch-{n}")]);
    }
    let head = commit(&source, &["a.txt"], "two", "last");
    let (store, name) = (Store::new(scratch.join("mirrors")), Name::parse("acme/widgets").expect("a name"));
    let remote = source.to_str().expect("UTF-8").to_owned();
    store.fetch(&System, &name, &remote, None).expect("the mirror");

    let tokens = Arc::new(ApiTokens::parse(&format!("user:ada acme read {TOKEN}")).expect("tokens"));
    let served = GitHttp::new(store.clone(), &["acme/widgets".to_owned()], tokens, Arc::new(System));
    let state = AppState::new(Config { git: Some(Arc::new(served)), ..Config::default() });
    let srv = Server::start_app(mek_server::router(state.clone()), state, None).await;
    let url = format!("http://any:{TOKEN}@{}/acme/widgets.git", srv.addr);

    works(&at, &["clone", "--quiet", "--branch", "main", &url, "full"]).await;
    let full = at.join("full");
    assert_eq!(works(&full, &["rev-parse", "HEAD"]).await, head);
    assert_eq!(works(&full, &["rev-parse", "HEAD^{tree}"]).await, git(&source, &["rev-parse", "HEAD^{tree}"]));
    assert_eq!(std::fs::read_to_string(full.join("a.txt")).expect("a.txt"), "a.txt: two\n");
    assert_eq!(works(&full, &["status", "--porcelain"]).await, "");
    works(&full, &["fsck", "--full", "--strict"]).await;

    let next = commit(&source, &["c.txt"], "three", "after the clone");
    store.fetch(&System, &name, &remote, None).expect("the mirror");
    works(&full, &["fetch", "--quiet"]).await;
    assert_eq!(works(&full, &["rev-parse", "origin/main"]).await, next);

    works(&at, &["clone", "--quiet", "--depth", "1", "--branch", "main", &url, "shallow"]).await;
    let shallow = at.join("shallow");
    assert_eq!(works(&shallow, &["rev-list", "--count", "HEAD"]).await, "1");
    works(&shallow, &["fetch", "--quiet", "--depth", "3"]).await;
    assert_eq!(works(&shallow, &["rev-list", "--count", "origin/main"]).await, "3");
    // One commit by its id, as a CI machine fetches it.
    works(&shallow, &["fetch", "--quiet", "--depth", "1", &url, &head]).await;

    works(&at, &["clone", "--quiet", "--filter=blob:none", "--no-checkout", "--branch", "main", &url, "partial"]).await;
    let partial = at.join("partial");
    let missing = works(&partial, &["rev-list", "--objects", "--missing=print", "--all"]).await;
    assert!(missing.lines().any(|l| l.starts_with('?')), "the files aren't there: {missing}");
    // The checkout asks for the files it needs.
    works(&partial, &["checkout", "--quiet", "main"]).await;
    assert_eq!(std::fs::read_to_string(partial.join("c.txt")).expect("c.txt"), "c.txt: three\n");

    // git's own refusal reaches the client: an object the mirror doesn't have.
    let (ok, said) = client(&full, &["fetch", &url, &"12".repeat(20)]).await;
    assert!(!ok && said.contains("not our ref"), "{said}");

    // Nor does one that the mirror still has, once a force push took it from its branch.
    git(&source, &["reset", "--quiet", "--hard", &head]);
    store.fetch(&System, &name, &remote, None).expect("the mirror");
    assert!(store.has(&name, &[&next]).expect("has"), "the mirror still has it");
    let other = at.join("other");
    std::fs::create_dir(&other).expect("dir");
    git(&other, &["init", "--quiet"]);
    commit(&other, &["own.txt"], "own", "a history mek knows nothing of");
    for what in [vec![], vec!["--depth", "1"], vec!["--filter=blob:none"]] {
        let (ok, said) = client(&other, &[&["fetch"][..], &what, &[&url, &next]].concat()).await;
        assert!(!ok && said.contains("not our ref"), "{what:?}: {said}");
    }
    works(&other, &["fetch", "--quiet", &url, "main"]).await;
    assert_eq!(works(&other, &["rev-parse", "FETCH_HEAD"]).await, head);
    // A clone that has it goes on fetching.
    let after = commit(&source, &["d.txt"], "four", "after the force push");
    store.fetch(&System, &name, &remote, None).expect("the mirror");
    for clone in ["full", "shallow", "partial"] {
        works(&at.join(clone), &["fetch", "--quiet"]).await;
        assert_eq!(works(&at.join(clone), &["rev-parse", "origin/main"]).await, after, "{clone}");
    }

    let bare = format!("http://{}/acme/widgets.git", srv.addr);
    let wrong = format!("http://any:not-a-token@{}/acme/widgets.git", srv.addr);
    let unknown = format!("http://any:{TOKEN}@{}/acme/gadgets.git", srv.addr);
    for refused in [&bare, &wrong, &unknown] {
        let (ok, said) = client(&at, &["clone", "--quiet", refused, "refused"]).await;
        assert!(!ok && !said.contains("refs/"), "{said}");
    }
    let (ok, said) = client(&full, &["push", "--quiet", &url, "HEAD:refs/heads/mine"]).await;
    assert!(!ok && said.contains("403"), "{said}");
    srv.shutdown().await;
}
