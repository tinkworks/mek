//! The [`Store`] contract, for the memory store and, in the e2e suite, Postgres. Each part uses repositories of
//! its own; together they expect an empty store with [`SMALL`] caps.
#![expect(clippy::arithmetic_side_effects, reason = "small numbers in tests")]

use crate::{
    Ask, By, Caps, Claim, Conclusion, Decision, Finding, Kind, MAX_CLAIMS, MAX_EVENT_BYTES, MAX_FINDING, MAX_FINDINGS, MAX_PAGE,
    MAX_PAGE_BYTES, NewClaim, Review, Store, StoreError, Subject, Verdict,
};
use mek_settings::store::Scope;
use serde_json::json;

const MINUTE: u64 = 60_000;

/// Caps quick to fill, with room for more than a page's bytes.
pub const SMALL: Caps = Caps { events: 20, bytes: 2 * MAX_PAGE_BYTES };

fn repository(name: &str) -> Scope {
    Scope::repository("acme", name).expect("a repository")
}

fn agent(name: &str, user: &str) -> By {
    By { agent: Some(name.into()), user: user.into(), grant: "agents:write".into() }
}

fn person(user: &str) -> By {
    By { agent: None, user: user.into(), grant: "write".into() }
}

fn subject(name: &str) -> Subject {
    Subject::new(name).expect("a subject")
}

/// A claim of ten minutes.
fn new(scope: &Scope, on: &str, by: &By, at_ms: u64) -> NewClaim {
    NewClaim::new(scope.clone(), subject(on), "on it", 10, by.clone(), at_ms).expect("a claim")
}

fn all() -> Ask {
    Ask { limit: MAX_PAGE, ..Ask::default() }
}

/// Every part of the contract, one after the other.
pub async fn run(store: &dyn Store) {
    one_holder_at_a_time_until_it_lapses(store).await;
    only_the_holder_renews_and_their_person_releases(store).await;
    a_repository_holds_so_many_claims(store).await;
    events_are_read_in_order_by_page_and_filter(store).await;
    the_oldest_events_go_past_the_caps_and_no_id_comes_back(store).await;
    a_page_has_so_many_bytes(store).await;
    a_claim_kept_as_gh_n_is_still_found(store).await;
}

/// The version before this one kept `gh-42` as it was asked. That is GitHub's issue 42 all the same.
pub async fn a_claim_kept_as_gh_n_is_still_found(store: &dyn Store) {
    let here = repository("before");
    let (fixer, other, on) = (agent("fixer", "alice"), agent("other", "bob"), subject("gh-42"));
    let mut old = new(&here, "red-main", &fixer, 0);
    old.subject = Subject("gh-42".into());
    let claim = store.take(&old).await.expect("taken");
    for name in ["gh-42", "issue-42"] {
        let held = store.take(&new(&here, name, &other, 1)).await;
        assert_eq!(held, Err(StoreError::Held(Box::new(claim.clone()))), "{name}");
    }
    let renewed = store.renew(&here, &on, claim.id, &fixer, 2, 20 * MINUTE).await.expect("renewed");
    assert_eq!(renewed, Claim { until_ms: 20 * MINUTE, ..claim.clone() });
    assert_eq!(store.claims(&here, 3).await.expect("claims"), [renewed]);
    assert_eq!(store.release(&here, &on, claim.id, &fixer, false, 3).await.expect("released").id, claim.id);
    let next = store.take(&new(&here, "gh-42", &other, 4)).await.expect("free");
    assert_eq!(next.subject, "issue-42");
    let page = store.events(&here, &Ask { about: Some("issue-42".into()), ..all() }).await.expect("events");
    let said: Vec<_> = page.events.iter().map(|e| (e.kind.as_str(), e.about.as_str())).collect();
    assert_eq!(said, [("claim.taken", "gh-42"), ("claim.released", "gh-42"), ("claim.taken", "issue-42")]);
}

pub async fn one_holder_at_a_time_until_it_lapses(store: &dyn Store) {
    let (here, there) = (repository("claims"), repository("elsewhere"));
    let (fixer, other) = (agent("fixer", "alice"), agent("other", "bob"));
    let first = store.take(&new(&here, "red-main", &fixer, 0)).await.expect("taken");
    assert_eq!(
        first,
        Claim { id: 1, subject: "red-main".into(), note: "on it".into(), by: fixer.clone(), at_ms: 0, until_ms: 10 * MINUTE }
    );
    // Anyone else, and the same agent's other worker, are told who holds it.
    for by in [&other, &fixer] {
        let held = store.take(&new(&here, "red-main", by, 10 * MINUTE - 1)).await;
        assert_eq!(held, Err(StoreError::Held(Box::new(first.clone()))));
    }
    store.take(&new(&here, "issue-1", &other, 1)).await.expect("another subject");
    store.take(&new(&there, "red-main", &other, 1)).await.expect("another repository");
    assert_eq!(store.claims(&here, 2).await.expect("claims").iter().map(|c| c.id).collect::<Vec<_>>(), [1, 2]);

    // It lapses at its end, to the millisecond, with nothing having run.
    assert_eq!(store.claims(&here, 10 * MINUTE).await.expect("claims").len(), 1);
    let again = store.take(&new(&here, "red-main", &other, 10 * MINUTE)).await.expect("taken over");
    assert_eq!((again.id, &again.by), (3, &other));
    // The first holder's id is good for nothing now.
    let (on, late) = (subject("red-main"), 10 * MINUTE + 1);
    assert_eq!(store.renew(&here, &on, 1, &fixer, late, late + 1).await, Err(StoreError::Over));
    assert_eq!(store.release(&here, &on, 1, &fixer, true, late).await, Err(StoreError::Over));
    assert_eq!(store.claims(&here, late).await.expect("claims"), [again]);
}

pub async fn only_the_holder_renews_and_their_person_releases(store: &dyn Store) {
    let here = repository("holders");
    let (fixer, on) = (agent("fixer", "alice"), subject("issue-7"));
    assert_eq!(store.renew(&here, &on, 1, &fixer, 0, 1).await, Err(StoreError::Over), "nothing held yet");
    let claim = store.take(&new(&here, "issue-7", &fixer, 0)).await.expect("taken");
    for by in [agent("other", "alice"), agent("fixer", "bob"), person("alice")] {
        assert_eq!(store.renew(&here, &on, claim.id, &by, 1, MINUTE).await, Err(StoreError::NotYours), "{by}");
    }
    let renewed = store.renew(&here, &on, claim.id, &fixer, 9 * MINUTE, 19 * MINUTE).await.expect("renewed");
    assert_eq!(renewed, Claim { until_ms: 19 * MINUTE, ..claim.clone() });
    assert_eq!(store.claims(&here, 15 * MINUTE).await.expect("claims"), [renewed]);

    for by in [agent("other", "alice"), agent("fixer", "bob"), person("bob")] {
        assert_eq!(store.release(&here, &on, claim.id, &by, false, 15 * MINUTE).await, Err(StoreError::NotYours), "{by}");
    }
    let mut at = 15 * MINUTE;
    let mut id = claim.id;
    for (by, any) in [(person("alice"), false), (fixer.clone(), false), (person("bob"), true)] {
        assert_eq!(store.release(&here, &on, id, &by, any, at).await.expect("released").id, id);
        assert_eq!(store.release(&here, &on, id, &by, any, at).await, Err(StoreError::Over), "once");
        assert_eq!(store.claims(&here, at).await.expect("claims"), []);
        let last = store.events(&here, &all()).await.expect("events").events.pop().expect("an event");
        assert_eq!(
            (last.kind.as_str(), last.about.as_str(), &last.by, &last.detail),
            ("claim.released", "issue-7", &by, &json!({ "claim": id }))
        );
        at += 1;
        id = store.take(&new(&here, "issue-7", &fixer, at)).await.expect("free again").id;
    }
}

pub async fn a_repository_holds_so_many_claims(store: &dyn Store) {
    let (here, by) = (repository("full"), person("alice"));
    for n in 0..MAX_CLAIMS {
        store.take(&new(&here, &format!("issue-{n}"), &by, 0)).await.expect("taken");
    }
    assert_eq!(store.take(&new(&here, "one-more", &by, 1)).await, Err(StoreError::Full));
    store.take(&new(&here, "one-more", &by, 10 * MINUTE)).await.expect("the lapsed ones don't count");
}

pub async fn events_are_read_in_order_by_page_and_filter(store: &dyn Store) {
    let here = repository("events");
    let empty = store.events(&here, &all()).await.expect("events");
    assert_eq!((empty.events.len(), empty.next, empty.end), (0, 0, 0));

    let (fixer, commit) = (agent("fixer", "alice"), "a1".repeat(20));
    store.take(&new(&here, "red-main", &fixer, 5)).await.expect("taken");
    let verdict = Verdict::new(&commit, "repro", Conclusion::Fail, "still red").expect("a verdict");
    store.record(&verdict.event(here.clone(), fixer.clone(), 6).expect("an event")).await.expect("recorded");
    let finding = Finding::new("src/lib.rs", Some(3), true, "off by one").expect("a finding");
    let review = Review::new(12, &commit, Decision::Block, "no", vec![finding]).expect("a review");
    let kept = store.record(&review.event(here.clone(), person("bob"), 7).expect("an event")).await.expect("recorded");

    let page = store.events(&here, &all()).await.expect("events");
    assert_eq!((page.next, page.end), (3, 3));
    let said: Vec<_> = page.events.iter().map(|e| (e.id, e.at_ms, e.kind.as_str(), e.about.as_str(), &e.by)).collect();
    let bob = person("bob");
    assert_eq!(
        said,
        [(1, 5, "claim.taken", "red-main", &fixer), (2, 6, "verdict", commit.as_str(), &fixer), (3, 7, "review", "pull-12", &bob)]
    );
    assert_eq!(page.events[1].detail, json!({ "name": "repro", "conclusion": "fail", "summary": "still red" }));
    assert_eq!(page.events[2], kept);
    assert_eq!(kept.detail["findings"], json!([{ "path": "src/lib.rs", "line": 3, "blocking": true, "text": "off by one" }]));

    let ids = async |ask: Ask| {
        let page = store.events(&here, &ask).await.expect("events");
        (page.events.iter().map(|e| e.id).collect::<Vec<_>>(), page.next)
    };
    assert_eq!(ids(Ask { limit: 2, ..all() }).await, (vec![1, 2], 2), "a full page: ask from its last");
    assert_eq!(ids(Ask { after: 2, ..all() }).await, (vec![3], 3));
    assert_eq!(ids(Ask { after: 3, ..all() }).await, (vec![], 3));
    assert_eq!(ids(Ask { after: 9, ..all() }).await, (vec![], 3), "past the end: back to it");
    assert_eq!(ids(Ask { kind: Some(Kind::Verdict), ..all() }).await, (vec![2], 3), "and on past what didn't match");
    assert_eq!(ids(Ask { about: Some("pull-12".into()), ..all() }).await, (vec![3], 3));
    assert_eq!(ids(Ask { kind: Some(Kind::Verdict), about: Some("pull-12".into()), ..all() }).await, (vec![], 3));
    assert_eq!(store.events(&repository("quiet"), &all()).await.expect("events").end, 0, "another repository's are its own");
}

/// Posts a verdict, as small as they come.
async fn small(store: &dyn Store, scope: &Scope) -> u64 {
    let verdict = Verdict::new(&"c3".repeat(20), "x", Conclusion::Pass, "").expect("a verdict");
    store.record(&verdict.event(scope.clone(), person("alice"), 1).expect("an event")).await.expect("recorded").id
}

/// Posts a review of about 50 KB, on pull request `pull`.
async fn large(store: &dyn Store, scope: &Scope, pull: u32) -> u64 {
    let finding = Finding::new("a", None, false, &"x".repeat(MAX_FINDING)).expect("a finding");
    let review = Review::new(pull, &"c3".repeat(20), Decision::Comment, "", vec![finding; MAX_FINDINGS]).expect("a review");
    store.record(&review.event(scope.clone(), person("alice"), 1).expect("an event")).await.expect("recorded").id
}

pub async fn the_oldest_events_go_past_the_caps_and_no_id_comes_back(store: &dyn Store) {
    let read = async |scope: &Scope, after: u64| {
        let page = store.events(scope, &Ask { after, ..all() }).await.expect("events");
        (page.events.first().map(|e| e.id), page.end, page.missed)
    };
    let (many, other) = (repository("many"), repository("many-other"));
    small(store, &other).await;
    for n in 1..=SMALL.events {
        assert_eq!(small(store, &many).await, n);
    }
    assert_eq!(read(&many, 0).await, (Some(1), SMALL.events, false), "full, and none gone");
    for n in 1..=3 {
        assert_eq!(small(store, &many).await, SMALL.events + n, "ids go on");
    }
    let end = SMALL.events + 3;
    assert_eq!(read(&many, 0).await, (Some(4), end, true), "a reader from the start is told");
    assert_eq!(read(&many, 2).await, (Some(4), end, true), "3 is gone");
    assert_eq!(read(&many, 3).await, (Some(4), end, false));
    assert_eq!(read(&other, 0).await, (Some(1), 1, false), "another repository's stay");

    let heavy = repository("heavy");
    let events = SMALL.events;
    for n in 1..events {
        assert_eq!(large(store, &heavy, 1).await, n);
    }
    let (mut after, mut held) = (0, 0);
    loop {
        let page = store.events(&heavy, &Ask { after, ..all() }).await.expect("events");
        held += page.events.iter().map(|e| u64::try_from(e.detail.to_string().len()).expect("a size")).sum::<u64>();
        after = page.next;
        if after == page.end {
            break;
        }
    }
    let one = u64::try_from(MAX_EVENT_BYTES).expect("a size");
    assert!(held <= SMALL.bytes && held > SMALL.bytes - 2 * one, "{held} bytes held");
}

pub async fn a_page_has_so_many_bytes(store: &dyn Store) {
    let here = repository("pages");
    for pull in 1..=7 {
        large(store, &here, pull).await;
    }
    let read = async |ask: Ask| {
        let page = store.events(&here, &ask).await.expect("events");
        let bytes: usize = page.events.iter().map(|e| e.detail.to_string().len()).sum();
        assert!(u64::try_from(bytes).is_ok_and(|n| n <= MAX_PAGE_BYTES), "{bytes} bytes in a page");
        (page.events.iter().map(|e| e.id).collect::<Vec<_>>(), page.next)
    };
    assert_eq!(read(all()).await, (vec![1, 2, 3, 4], 4), "what fits, and where to go on");
    assert_eq!(read(Ask { after: 4, ..all() }).await, (vec![5, 6, 7], 7));
    assert_eq!(read(Ask { about: Some("pull-7".into()), ..all() }).await, (vec![7], 7));
    assert_eq!(read(Ask { kind: Some(Kind::Review), after: 1, ..all() }).await, (vec![2, 3, 4, 5], 5));
}
