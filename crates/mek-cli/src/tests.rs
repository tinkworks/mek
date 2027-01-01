use super::*;
use crate::fake::Around;
use clap::{FromArgMatches as _, Subcommand as _};

fn parse(line: &str) -> Result<Command, clap::Error> {
    let command = Command::augment_subcommands(clap::Command::new("mek"));
    Command::from_arg_matches(&command.try_get_matches_from(line.split(' '))?)
}

fn question(line: &str) -> Question {
    match parse(line) {
        Ok(Command::Ask(question)) => question,
        Ok(Command::Mcp(_)) => panic!("{line}: mcp"),
        Err(e) => panic!("{line}: {e}"),
    }
}

#[test]
fn every_operation_is_a_command() {
    Command::augment_subcommands(clap::Command::new("mek")).debug_assert();
    for operation in OPERATIONS {
        let (group, verb) = operation.command;
        assert!(Command::has_subcommand(group));
        let required: String = operation.params.iter().filter(|p| p.need == Need::Always).map(|_| " 7").collect();
        assert_eq!(question(&format!("mek {group} {verb}{required}")).operation.command, operation.command);
    }
    assert!(Command::has_subcommand("mcp") && !Command::has_subcommand("serve"));
}

#[test]
fn arguments_and_flags_become_parameters() {
    let wait = question("mek run wait 7 --timeout 2m -R git.example.com/o/r");
    assert_eq!(Value::from(wait.params), serde_json::json!({"run": 7, "timeout": 120}));
    assert_eq!((wait.asked.repo.as_deref(), wait.asked.host), (Some("git.example.com/o/r"), None));
    let rerun = question("mek run rerun 7 --failed --attempt 2");
    assert_eq!(Value::from(rerun.params), serde_json::json!({"run": 7, "failed": true, "attempt": 2}));
    assert_eq!(Value::from(question("mek run rerun 7").params), serde_json::json!({"run": 7, "failed": false}));
    let list = question("mek run list --branch main --json id,state --host mek");
    assert_eq!(list.fields, Some(vec!["id".to_owned(), "state".to_owned()]));
    assert_eq!(list.asked.host.as_deref(), Some("mek"));
    let Ok(Command::Mcp(asked)) = parse("mek mcp --repo o/r") else { panic!("not mcp") };
    assert_eq!(asked.repo.as_deref(), Some("o/r"));

    for (wrong, says) in [
        ("mek run view", "<ID>"),
        ("mek run view x", "not a number from 1"),
        ("mek run list --commit abc1234", "not a full commit id"),
        ("mek run list --json nope", "possible values: attempt, branch"),
        ("mek run list --token x", "unexpected argument '--token'"),
        ("mek run rerun 7 --failed=no", "unexpected value 'no'"),
        ("mek run", "Usage"),
    ] {
        let error = parse(wrong).err().expect(wrong);
        assert_eq!(error.exit_code(), 2, "{wrong}");
        assert!(error.to_string().contains(says), "{wrong}: {error}");
    }
}

#[test]
fn a_connection_needs_a_token_only_where_there_is_something_to_ask() {
    let to = |host: &str, around: &Around| {
        connect(&Asked { host: Some(host.to_owned()), repo: None }, around, Limits::TERMINAL, None, |_| ())
            .map(|ctx| ctx.backend.host().to_owned())
    };
    let signed_in = Around::default().gh("github.com", "stored");
    assert_eq!(to("github.com", &signed_in), Ok("github.com".to_owned()));
    assert_eq!(to("mek", &Around::default()), Ok("mek".to_owned()));
    assert_eq!(to("git.example.com", &signed_in).expect_err("another host").exit(), 4);

    let missing = to("github.com", &signed_in.clone().var("SSL_CERT_FILE", "/no/such/file")).expect_err("no file");
    assert!(missing.to_string().starts_with("SSL_CERT_FILE: "), "{missing}");
}

/// An agent with a shell has no terminal, and the same limits in the same file as its MCP server.
#[test]
fn only_a_person_at_a_terminal_has_no_limit() {
    let around = Around::default().var("HOME", "/home/me").var("LOCALAPPDATA", "/home/me");
    assert!(writes(&around).is_some());
    let around = around.at_a_terminal();
    assert!(writes(&around).is_none());
    for agent in ["AI_AGENT", "CLAUDE_CODE_CHILD_SESSION", "CODEX_CI", "GEMINI_CLI"] {
        assert!(writes(&around.clone().var(agent, "1")).is_some(), "{agent}");
        for no in ["", "0", "false"] {
            assert!(writes(&around.clone().var(agent, no)).is_none(), "{agent}={no}");
        }
    }
}

/// What two servers on this machine were sent as `authorization`: an Enterprise Server's and mek's.
fn sent(server: &crate::fake::FakeServer) -> Vec<Option<String>> {
    server.requests().iter().map(|r| r.header("authorization").map(str::to_owned)).collect()
}

/// Each host gets its own token and no other, whichever way it was named; without one, no request at all.
#[tokio::test]
async fn each_host_gets_its_own_token_and_no_other() {
    use crate::fake::{FakeServer, Reply};
    let github = FakeServer::start(|_, _| Reply::status(404)).await;
    let mek = FakeServer::start(|_, _| Reply::json(&serde_json::json!({"key": "trust", "value": "remote", "source": "server"}))).await;
    let mek_url = format!("http://{}", mek.address);
    let tokens = Around::default()
        .var("GH_HOST", &github.address)
        .var("GH_ENTERPRISE_TOKEN", "server-secret")
        .var("GH_TOKEN", "dotcom-secret")
        .var("MEK_URL", &mek_url)
        .var("MEK_TOKEN", "mek-secret")
        .gh(&mek.address, "stored-secret");
    let asked = |host: Option<&str>| Asked { host: host.map(str::to_owned), repo: Some("o/r".to_owned()) };
    let open = |host: Option<&str>, around: &Around| connect(&asked(host), around, Limits::TERMINAL, None, |_| ());
    let get = OPERATIONS.iter().find(|o| o.command == ("settings", "get")).expect("settings get");
    let key = || serde_json::json!({"key": "trust"}).as_object().cloned().expect("an object");
    let repo = Repository::parse("o/r").expect("a repository");

    // GH_HOST names the Enterprise Server: GitHub's questions go there, settings to mek, from one context.
    let ctx = open(None, &tokens).expect("a context");
    assert_eq!(ctx.backend.host(), github.address);
    ctx.backend.run(&repo, 1).await.expect_err("the fake has no run");
    assert_eq!(get.call(&ctx, key()).await.expect("an answer").text(0), "remote\n");
    // GH_HOST naming mek's server with an Enterprise token set: which it is, is not guessed.
    let both = open(None, &tokens.clone().var("GH_HOST", &mek.address)).err().expect("MEK_URL and the Enterprise token's server");
    assert!(both.to_string().starts_with("MEK_URL and GH_HOST name the same server"), "{both}");
    // Without one, GH_HOST naming mek's server makes it mek: gh's token stays home.
    let mut no_enterprise = Around::default().var("GH_TOKEN", "dotcom-secret").var("MEK_URL", &mek_url).var("MEK_TOKEN", "mek-secret");
    no_enterprise = no_enterprise.gh(&mek.address, "stored-secret").var("GH_HOST", &mek.address);
    let ctx = open(None, &no_enterprise).expect("a context");
    assert_eq!(ctx.backend.host(), "mek");
    get.call(&ctx, key()).await.expect("an answer");
    ctx.backend.run(&repo, 1).await.expect_err("mek answers no runs yet");

    let github_got = sent(&github);
    assert!(!github_got.is_empty() && github_got.iter().all(|a| a.as_deref() == Some("Bearer server-secret")), "{github_got:?}");
    assert_eq!(sent(&mek), [Some("Bearer mek-secret".to_owned()), Some("Bearer mek-secret".to_owned())]);

    // Without tokens: GitHub isn't asked, mek's server isn't asked, and each says which token is missing.
    let bare = Around::default().var("GH_HOST", &github.address).var("MEK_URL", &mek_url);
    assert_eq!(open(None, &bare).err().expect("no GitHub token").exit(), 4);
    let ctx = open(Some("mek"), &bare).expect("mek needs no token to start");
    let missing = get.call(&ctx, key()).await.expect_err("no MEK_TOKEN");
    assert_eq!((missing.exit(), missing.to_string().contains("MEK_TOKEN")), (4, true), "{missing}");
    assert_eq!((sent(&github).len(), sent(&mek).len()), (github_got.len(), 2), "nothing more was sent");

    // A MEK_URL of GitHub's is refused before anything is sent: mek's token never goes to GitHub.
    let ctx = open(Some("mek"), &tokens.clone().var("MEK_URL", "https://api.github.com")).expect("a context");
    let refused = get.call(&ctx, key()).await.expect_err("GitHub's");
    assert!(refused.to_string().contains("mek's token never goes to GitHub"), "{refused}");
}

/// Without `MEK_TOKEN`, `mek settings` and `mek session` ask with the token `mek auth login` kept for that server,
/// and for no other; a route that takes no account's session never gets it.
#[tokio::test]
async fn settings_and_sessions_take_the_signed_in_accounts_token() {
    use crate::fake::{FakeServer, Reply};
    use serde_json::json;
    let mek = FakeServer::start(|_, _| Reply::json(&json!({"key": "trust", "value": "local", "sessions": []}))).await;
    let url = format!("http://{}", mek.address);
    let scratch = mek_testkit::Scratch::new("settings-signed-in");
    let home = scratch.path().to_str().expect("a path");
    // Wherever this system keeps a user's configuration.
    let around = Around::default().var("MEK_URL", &url).var("XDG_CONFIG_HOME", home).var("APPDATA", home);
    let hosts = crate::hosts::Hosts::of_user(&around);
    let ask = async |around: &Around, command: (&'static str, &'static str), args: serde_json::Value| {
        let asked = Asked { host: Some("mek".to_owned()), repo: Some("acme/widgets".to_owned()) };
        let ctx = connect(&asked, around, Limits::TERMINAL, None, |_| ()).expect("a context");
        let operation = OPERATIONS.iter().find(|o| o.command == command).expect("an operation");
        operation.call(&ctx, args.as_object().cloned().expect("an object")).await.map(drop)
    };
    let get = ("settings", "get");
    let key = || json!({"key": "trust"});

    hosts.save("https://elsewhere.example", &crate::MekToken::new("elsewheres".into())).expect("save");
    let out = ask(&around, get, key()).await.expect_err("signed in elsewhere only");
    assert_eq!((out.exit(), out.to_string().contains("run `mek auth login`")), (4, true), "{out}");
    assert!(mek.requests().is_empty(), "nothing was sent");

    hosts.save(&url, &crate::MekToken::new("the-accounts".into())).expect("save");
    ask(&around, get, key()).await.expect("with the account's");
    ask(&around, ("session", "list"), json!({})).await.expect("with the account's");
    let out = ask(&around, ("vouch", "report"), json!({"about": "lee", "reason": "spam"})).await.expect_err("takes no account");
    assert!(out.to_string().contains("MEK_TOKEN"), "{out}");
    ask(&around.clone().var("MEK_TOKEN", "the-variable"), get, key()).await.expect("with the variable");
    let sent: Vec<_> = mek.requests().iter().map(|r| r.header("authorization").map(str::to_owned)).collect();
    assert_eq!(sent, ["Bearer the-accounts", "Bearer the-accounts", "Bearer the-variable"].map(|t| Some(t.to_owned())));
}

/// An agent, or a program without a terminal, says so when it asks mek's server with a token: the server
/// reads the request as its person's agent's (a report of it is queued) and never as the person's. A
/// person at a terminal says nothing of the kind. The same holds through `mek mcp`, whose context is an
/// agent's.
#[tokio::test]
async fn an_agent_says_so_when_it_asks_mek_with_its_persons_token() {
    use crate::fake::{FakeServer, Reply};
    use serde_json::json;
    let mek = FakeServer::start(|_, _| {
        Reply::json(&json!({"received": true, "statement": {"id": 1, "kind": "report", "author": "nick", "about": "lee", "at_ms": 0}}))
    })
    .await;
    let around = Around::default().var("MEK_URL", &format!("http://{}", mek.address)).var("MEK_TOKEN", "nicks-token");
    let asked = Asked { host: Some("mek".to_owned()), repo: Some("acme/widgets".to_owned()) };
    let person = connect(&asked, &around, Limits::TERMINAL, None, |_| ()).expect("a context");
    let report = OPERATIONS.iter().find(|o| o.command == ("vouch", "report")).expect("vouch report");
    let args = || json!({"about": "lee", "reason": "spam"}).as_object().cloned().expect("an object");
    report.call(&person, args()).await.expect("a person at a terminal reports");
    let agent = Context { writes: Some(Arc::new(crate::change::Writes::of_user(&around))), ..person.clone() };
    report.call(&agent, args()).await.expect("an agent reports");
    let said: Vec<Option<String>> = mek.requests().iter().map(|r| r.header("x-mek-acting-as").map(str::to_owned)).collect();
    assert_eq!(said, [None, Some("agent".to_owned())]);
    // Settings are asked the same way, and the token is still the only credential sent.
    let list = OPERATIONS.iter().find(|o| o.command == ("settings", "get")).expect("settings get");
    let key = json!({"key": "trust"}).as_object().cloned().expect("an object");
    let _ = list.call(&agent, key).await;
    assert_eq!(mek.requests().last().and_then(|r| r.header("x-mek-acting-as")), Some("agent"));
    assert_eq!(sent(&mek).last(), Some(&Some("Bearer nicks-token".to_owned())));
}
