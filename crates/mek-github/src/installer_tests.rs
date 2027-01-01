//! An installation on an organization makes its first owner only when GitHub says the sender is an active owner of it
//! (docs/platform.md, "The first owner, as built").

use crate::Answer;
use crate::fake::{self, FakeGithub, MembershipTrouble, Trouble, installation_event, sign};
use crate::webhook::Receiver;
use crate::{Signature, api::Http};
use mek_core::clock::{Fake, SharedClock};
use mek_settings::action::{self, Name};
use mek_settings::trust::{self, Level, Store};
use serde_json::{Value, json};
use std::sync::Arc;

const DELIVERY: &[u8] = b"0b5e6f10-0000-4000-8000-00000000abcd";

struct App {
    receiver: Receiver,
    github: Arc<FakeGithub>,
    trust: Arc<dyn Store>,
}

fn name(text: &str) -> Name {
    Name::new(text).expect("a name")
}

fn app_on(http: impl FnOnce(Arc<FakeGithub>) -> Arc<dyn Http>, limit: impl mek_core::retry::Sleeper + 'static) -> App {
    // One key for the whole test binary: making one starts openssl.
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let pem = KEY.get_or_init(mek_testkit::rsa_key);
    let clock: SharedClock = Arc::new(Fake::default());
    let github = Arc::new(FakeGithub::new(pem, clock.clone()));
    let settings = FakeGithub::settings(pem, "https://api.github.com");
    let (receiver, _worker) = crate::start(settings, http(github.clone()), clock.clone(), mek_core::retry::Instant::default());
    let trust: Arc<dyn Store> = Arc::new(trust::MemStore::new(Arc::new(action::MemStore::new(clock))));
    let receiver = receiver.with_founding(trust.clone(), limit);
    App { receiver, github, trust }
}

fn app() -> App {
    app_on(|github| github, fake::NeverFires)
}

impl App {
    async fn deliver(&self, event: &Value) -> Answer {
        self.deliver_as("installation", event).await
    }

    async fn deliver_as(&self, kind: &str, event: &Value) -> Answer {
        let body = event.to_string().into_bytes();
        let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
        self.receiver.deliver(&signature, Some(kind.as_bytes()), Some(DELIVERY), &body).await
    }

    async fn members(&self, tenant: &str) -> Vec<(Name, Level)> {
        self.trust.members(&name(tenant)).await.expect("members")
    }
}

fn olive_owns_acme(app: &App) {
    app.github.member("acme", "olive", "admin", "active");
}

/// An active `admin` is an owner: the one row that records anyone, and with a token of its own.
#[tokio::test]
async fn an_active_owner_of_the_organization_is_recorded() {
    let app = app();
    olive_owns_acme(&app);
    assert_eq!(app.deliver(&installation_event("created")).await, Answer::Ignored);
    assert_eq!(app.members("acme").await, [(name("olive"), Level::Owner)]);
    assert_eq!(app.github.memberships_asked(), ["acme/olive"]);
}

#[tokio::test]
async fn another_role_or_a_pending_one_is_nobody() {
    for (role, state) in [
        ("member", "active"),
        ("billing_manager", "active"),
        ("admin", "pending"),
        ("member", "pending"),
        ("owner", "active"),
        ("admin", ""),
    ] {
        let app = app();
        app.github.member("acme", "olive", role, state);
        assert_eq!(app.deliver(&installation_event("created")).await, Answer::Ignored, "{role} {state}");
        assert_eq!(app.members("acme").await, [], "{role} {state}");
    }
}

#[tokio::test]
async fn a_sender_who_is_not_a_member_is_nobody() {
    let app = app();
    assert_eq!(app.deliver(&installation_event("created")).await, Answer::Ignored);
    assert_eq!(app.members("acme").await, []);
    assert_eq!(app.github.memberships_asked(), ["acme/olive"]);
}

#[tokio::test]
async fn a_forbidden_membership_is_nobody() {
    let app = app();
    olive_owns_acme(&app);
    app.github.membership_goes_wrong(MembershipTrouble::Forbidden);
    assert_eq!(app.deliver(&installation_event("created")).await, Answer::Ignored);
    assert_eq!(app.members("acme").await, []);
}

/// GitHub refuses the token that asks for "Members: read" (the installation hasn't accepted it): nobody is recorded,
/// and every other token goes on.
#[tokio::test]
async fn an_installation_that_has_not_accepted_the_permission_is_nobody_and_the_rest_goes_on() {
    let app = app();
    olive_owns_acme(&app);
    app.github.refuse_members_token();
    assert_eq!(app.deliver(&installation_event("created")).await, Answer::Ignored);
    assert_eq!(app.members("acme").await, []);
    assert_eq!(app.github.memberships_asked(), Vec::<String>::new(), "no token, no question");
    // A pull request's token, with its own permissions, is still given, and the delivery for one is queued.
    let repository = fake::repository();
    app.receiver.github.installation(fake::INSTALLATION, &repository).await.expect("a token");
    assert_eq!(app.github.tokens_issued(), 1);
    let body = fake::delivery("opened", 1);
    let signature = Signature::parse(sign(&body).as_bytes()).expect("a signature");
    assert_eq!(app.receiver.receive(&signature, Some(b"pull_request"), &body), Answer::Queued);
}

/// The members token asks for that permission alone and no repository, so an installation on every repository, or
/// on none, works; no other token ever asks for it.
#[tokio::test]
async fn the_members_token_is_its_own_and_asks_for_nothing_else() {
    assert!(!crate::PERMISSIONS.iter().any(|(name, _)| *name == "members"));
    assert!(!crate::bisect::PERMISSIONS.iter().any(|(name, _)| *name == "members"));
    assert!(!crate::red_main::PERMISSIONS.iter().any(|(name, _)| *name == "members"));
    let app = app();
    olive_owns_acme(&app);
    let mut event = installation_event("created");
    event["installation"]["repository_selection"] = json!("all");
    event["repositories"] = json!([]);
    assert_eq!(app.deliver(&event).await, Answer::Ignored);
    assert_eq!(app.members("acme").await, [(name("olive"), Level::Owner)]);
    assert_eq!(app.github.tokens_issued(), 1);
}

#[tokio::test]
async fn an_answer_that_cant_be_read_or_is_about_another_person_is_nobody() {
    for trouble in [MembershipTrouble::Unreadable, MembershipTrouble::Another] {
        let app = app();
        olive_owns_acme(&app);
        app.github.membership_goes_wrong(trouble);
        assert_eq!(app.deliver(&installation_event("created")).await, Answer::Ignored);
        assert_eq!(app.members("acme").await, []);
    }
}

/// GitHub's logins have no case: the sender's in capitals is the same person.
#[tokio::test]
async fn logins_are_compared_without_regard_to_letter_case() {
    let app = app();
    olive_owns_acme(&app);
    app.github.membership_goes_wrong(MembershipTrouble::OtherCase);
    let mut event = installation_event("created");
    event["sender"]["login"] = json!("Olive");
    event["installation"]["account"]["login"] = json!("ACME");
    assert_eq!(app.deliver(&event).await, Answer::Ignored);
    assert_eq!(app.members("acme").await, [(name("olive"), Level::Owner)]);
}

/// A failure of GitHub is for GitHub to send again; nothing is recorded, and the next try records.
#[tokio::test]
async fn a_failure_of_github_is_busy_and_the_next_try_records() {
    for trouble in [Trouble::Status(500), Trouble::Limited(429, vec![]), Trouble::Status(401), Trouble::Status(408)] {
        let app = app();
        olive_owns_acme(&app);
        app.github.trouble(trouble);
        assert_eq!(app.deliver(&installation_event("created")).await, Answer::Busy);
        assert_eq!(app.members("acme").await, []);
        assert_eq!(app.deliver(&installation_event("created")).await, Answer::Ignored);
        assert_eq!(app.members("acme").await, [(name("olive"), Level::Owner)]);
    }
}

#[tokio::test]
async fn a_membership_request_that_gets_no_answer_is_busy() {
    let app = app();
    olive_owns_acme(&app);
    app.github.trouble(Trouble::LostAfter("GET /orgs/acme/memberships/olive"));
    assert_eq!(app.deliver(&installation_event("created")).await, Answer::Busy);
    assert_eq!(app.members("acme").await, []);
}

/// A GitHub that hangs at the membership is given up on by the one limit, which covers the token, the question and
/// the store; the sleeper stands in for the clock.
#[tokio::test]
async fn a_hanging_github_is_busy_at_the_limit() {
    struct Hangs(Arc<FakeGithub>);
    impl Http for Hangs {
        fn send<'a>(
            &'a self,
            method: http::Method,
            url: &'a str,
            headers: &'a [(http::HeaderName, http::HeaderValue)],
            body: Option<bytes::Bytes>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<mek_client::Response, mek_client::Error>> + Send + 'a>> {
            if url.contains("/orgs/") { Box::pin(std::future::pending()) } else { self.0.send(method, url, headers, body) }
        }
    }
    let app = app_on(|github| Arc::new(Hangs(github)), mek_core::retry::Instant::default());
    olive_owns_acme(&app);
    assert_eq!(app.deliver(&installation_event("created")).await, Answer::Busy);
    assert_eq!(app.members("acme").await, []);
}

/// A personal account stays as it was: the sender is the account, and GitHub is not asked.
#[tokio::test]
async fn a_personal_account_is_its_own_person_and_github_is_not_asked() {
    let app = app();
    let mut event = installation_event("created");
    event["installation"]["account"] = json!({"login": "olive", "id": 2, "type": "User"});
    assert_eq!(app.deliver(&event).await, Answer::Ignored);
    assert_eq!(app.members("olive").await, [(name("olive"), Level::Owner)]);
    assert_eq!(app.github.requests(), 0);
    let mut other = installation_event("created");
    other["installation"]["account"] = json!({"login": "max", "id": 9, "type": "User"});
    assert_eq!(app.deliver(&other).await, Answer::Ignored);
    assert_eq!(app.members("max").await, []);
}

/// An installation that is only accepting permissions, or changing its repositories, is no installation made.
#[tokio::test]
async fn new_permissions_and_repository_changes_record_nobody() {
    let app = app();
    olive_owns_acme(&app);
    assert_eq!(app.deliver(&installation_event("new_permissions_accepted")).await, Answer::Ignored);
    for action in ["added", "removed"] {
        let mut event = installation_event(action);
        event["repositories_added"] = json!([]);
        assert_eq!(app.deliver_as("installation_repositories", &event).await, Answer::Ignored);
    }
    assert_eq!(app.members("acme").await, []);
    assert_eq!(app.github.requests(), 0);
}

/// Nobody but a confirmed owner is ever recorded: every account, sender, role, state and trouble there is. (Signing
/// for GitHub is slow in a test build: the cases that differ only in what can't matter are not all run.)
#[tokio::test]
async fn only_a_confirmed_owner_is_ever_recorded() {
    let confirmed = Some(("admin", "active"));
    let members = [None, confirmed, Some(("admin", "pending")), Some(("member", "active")), Some(("billing_manager", "active"))];
    let troubles = [None, Some(MembershipTrouble::Forbidden), Some(MembershipTrouble::Unreadable), Some(MembershipTrouble::Another)];
    // (account kind, login, sender kind, sender id, member, trouble, accepted)
    let mut cases = Vec::new();
    for member in members {
        for trouble in troubles {
            for accepted in [true, false] {
                for sender in [("User", 2), ("Bot", 2)] {
                    cases.push(("Organization", "acme", sender.0, sender.1, member, trouble, accepted));
                }
            }
        }
    }
    for (kind, login) in [("User", "olive"), ("Bot", "acme"), ("Enterprise", "acme")] {
        for sender in [("User", 2), ("Bot", 2), ("Organization", 2), ("User", 3)] {
            cases.push((kind, login, sender.0, sender.1, confirmed, None, true));
        }
    }
    for (kind, login, sender_kind, sender_id, member, trouble, accepted) in cases {
        let app = app();
        if let Some((role, state)) = member {
            app.github.member("acme", "olive", role, state);
        }
        if let Some(trouble) = trouble {
            app.github.membership_goes_wrong(trouble);
        }
        if !accepted {
            app.github.refuse_members_token();
        }
        let mut event = installation_event("created");
        event["installation"]["account"] = json!({"login": login, "id": 2, "type": kind});
        event["sender"] = json!({"login": "olive", "id": sender_id, "type": sender_kind});
        app.deliver(&event).await;
        let made = !app.members(login).await.is_empty() || !app.members("olive").await.is_empty();
        let organization_confirmed = kind == "Organization" && member == confirmed && trouble.is_none() && accepted;
        let person_is_themself = kind == "User" && sender_id == 2;
        let expected = sender_kind == "User" && (organization_confirmed || person_is_themself);
        let at = format!("{kind} {sender_kind} {sender_id} {member:?} {accepted} {}", trouble.is_some());
        assert_eq!(made, expected, "{at}");
    }
}

/// mek#509: the owner is recorded with both accounts' ids, and an org whose login another account founded (the org
/// renamed or deleted, its login taken) founds nothing and reads none of its levels: answered as any ignored delivery.
#[tokio::test]
async fn a_reused_org_login_founds_nothing() {
    let app = app();
    olive_owns_acme(&app);
    assert_eq!(app.deliver(&installation_event("created")).await, Answer::Ignored);
    let (acme, olive) = (trust::Account::new(name("acme"), id(1)), trust::Account::new(name("olive"), id(2)));
    assert_eq!(app.trust.level_of_account(&acme, &olive).await, Ok(Level::Owner), "recorded with the delivery's ids");
    let mut reused = installation_event("created");
    reused["installation"]["account"]["id"] = json!(77);
    reused["sender"] = json!({"login": "max", "id": 9, "type": "User"});
    app.github.member("acme", "max", "admin", "active");
    assert_eq!(app.deliver(&reused).await, Answer::Ignored);
    assert_eq!(app.members("acme").await, [(name("olive"), Level::Owner)]);
    let (other, max) = (trust::Account::new(name("acme"), id(77)), trust::Account::new(name("max"), id(9)));
    assert_eq!(app.trust.level_of_account(&other, &max).await, Err(trust::Refused::OtherTenant(name("acme")).into()));
}

/// mek#540: a person's login taken by another account gets nothing by a delivery either: an installation its new holder
/// makes changes nobody's level, and the level stays the first account's.
#[tokio::test]
async fn a_reused_person_login_founds_nothing() {
    let app = app();
    olive_owns_acme(&app);
    assert_eq!(app.deliver(&installation_event("created")).await, Answer::Ignored);
    let mut again = installation_event("created");
    again["sender"]["id"] = json!(7);
    assert_eq!(app.deliver(&again).await, Answer::Ignored);
    let acme = trust::Account::new(name("acme"), id(1));
    let read = async |who: u64| app.trust.level_of_account(&acme, &trust::Account::new(name("olive"), id(who))).await;
    assert_eq!(read(7).await, Err(trust::Refused::OtherAccount(name("olive")).into()));
    assert_eq!(read(2).await, Ok(Level::Owner));
}

fn id(n: u64) -> trust::GithubId {
    trust::GithubId::new(n).expect("an id")
}
