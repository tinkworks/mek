//! The [`Store`] contract, run against a store with nothing in `acme`'s repositories, and the action log it writes to.

use crate::{Ask, Cursor, Decision, Issue, Label, Own, Page, Scope, Store, StoreError, Synced, VERB, Written};
use mek_settings::action::{self, Name, Principal, State, Step};

fn issue(number: u64, state: &str, title: &str) -> Issue {
    let labels = vec![Label { name: "bug".into(), color: Some("d73a4a".into()), description: None }];
    Issue { number, state: state.into(), title: title.into(), labels, ..Issue::default() }
}

/// # Panics
/// When the store breaks the contract.
pub async fn run(store: &dyn Store, actions: &dyn action::Store) {
    let name = |n: &str| Name::new(n).expect("a name");
    let sam = Principal::person(name("sam"));
    let here = Scope::repository("acme", "issues").expect("a repository");
    let there = Scope::repository("acme", "other").expect("a repository");
    let (start, second) = (Cursor::default(), Cursor::since(30));
    let all = Ask { limit: 10, ..Ask::default() };
    assert_eq!(store.synced(&here).await, Ok(None));
    assert_eq!(store.list(&here, all).await, Ok(Vec::new()));
    assert_eq!(store.one(&here, 1).await, Ok(None));

    // A stranger's text comes back as it was, a NUL too.
    let mut odd = issue(1, "open", "one");
    odd.body = Some("a\0b <script>x</script> \u{1F980}\n'; DROP TABLE mek_issue; --".into());
    let first = Page {
        issues: vec![(odd.clone(), 10), (issue(2, "closed", "two"), 20), (issue(3, "open", "three"), 30)],
        next: second,
        complete: false,
    };
    assert_eq!(store.import(&here, start, &first).await, Ok(true));
    assert_eq!(store.synced(&here).await, Ok(Some(Synced { at: second, complete: false })));
    assert_eq!(store.one(&here, 1).await.expect("read").expect("kept").issue, odd);
    assert_eq!(store.one(&there, 1).await, Ok(None), "another repository's");
    assert_eq!(store.synced(&there).await, Ok(None));

    let numbers = async |ask: Ask| -> Vec<u64> { store.list(&here, ask).await.expect("list").iter().map(|e| e.issue.number).collect() };
    assert_eq!(numbers(all).await, [3, 2, 1]);
    assert_eq!(numbers(Ask { open: Some(true), ..all }).await, [3, 1]);
    assert_eq!(numbers(Ask { open: Some(false), ..all }).await, [2]);
    assert_eq!(numbers(Ask { before: Some(3), limit: 1, ..all }).await, [2]);
    assert_eq!(numbers(Ask { before: Some(u64::MAX), ..all }).await, [3, 2, 1]);

    let own = writes(store, actions, &here, &sam).await;

    // Two imports asked at the same place: the second keeps nothing.
    let third = Cursor::since(40);
    let next = Page {
        // Issue 2 as it was before the change that is kept, issue 1 twice, the last of them closed.
        issues: vec![(issue(2, "open", "old"), 15), (issue(1, "open", "stale"), 40), (issue(1, "closed", "renamed"), 40)],
        next: third,
        complete: true,
    };
    assert_eq!(store.import(&here, start, &next).await, Ok(false));
    assert_eq!(store.one(&here, 1).await.expect("read").expect("kept").issue.title, "one");
    assert_eq!(store.import(&here, second, &next).await, Ok(true));
    let one = store.one(&here, 1).await.expect("read").expect("kept");
    assert_eq!((one.issue.title.as_str(), one.issue.state.as_str()), ("renamed", "closed"));
    assert_eq!((one.own, one.revision), (own, 5), "an import never changes mek's own fields");
    assert_eq!(store.one(&here, 2).await.expect("read").expect("kept").issue.title, "two", "the later change stays");
    assert_eq!(numbers(Ask { open: Some(true), ..all }).await, [3]);

    // Complete once is complete, also while a later import is under way.
    let more = Page { issues: Vec::new(), next: Cursor { since_ms: 40, skip: 50, anchor: 1 }, complete: false };
    assert_eq!(store.import(&here, third, &more).await, Ok(true));
    assert_eq!(store.synced(&here).await, Ok(Some(Synced { at: more.next, complete: true })));
    let elsewhere = Cursor { anchor: 2, ..more.next };
    assert_eq!(store.import(&here, elsewhere, &more).await, Ok(false), "another anchor is another place");

    // A repository that stopped following GitHub is imported into no more: not its issues, nor its cursor.
    assert_eq!(store.follows_github(&here).await, Ok(true));
    assert_eq!(store.set_follows_github(&here, Some(100)).await, Ok(()));
    assert_eq!(store.follows_github(&here).await, Ok(false));
    let later = Page { issues: vec![(issue(1, "open", "from GitHub"), 50), (issue(4, "open", "four"), 50)], ..more.clone() };
    let later = Page { next: Cursor::since(50), complete: true, ..later };
    assert_eq!(store.import(&here, more.next, &later).await, Ok(false));
    assert_eq!(store.synced(&here).await, Ok(Some(Synced { at: more.next, complete: true })));
    assert_eq!(store.one(&here, 1).await.expect("read").expect("kept").issue.title, "renamed");
    assert_eq!(store.one(&here, 4).await, Ok(None));
    let cleared = store.set_own(&here, 1, 5, &Own::default(), &sam).await;
    assert!(matches!(cleared, Ok(Written { revision: 6, .. })), "mek's own fields can still be set: {cleared:?}");

    // Also before its first page, and no other repository with it.
    assert_eq!(store.set_follows_github(&there, Some(100)).await, Ok(()));
    assert_eq!(store.import(&there, start, &first).await, Ok(false));
    assert_eq!(store.synced(&there).await, Ok(None));
    assert_eq!(store.list(&there, all).await, Ok(Vec::new()));
    assert_eq!(store.follows_github(&Scope::repository("acme", "third").expect("a repository")).await, Ok(true));

    // Following again goes on where the import stopped.
    assert_eq!(store.set_follows_github(&here, None).await, Ok(()));
    assert_eq!(store.follows_github(&here).await, Ok(true));
    assert_eq!(store.follows_github(&there).await, Ok(false));
    assert_eq!(store.import(&here, more.next, &later).await, Ok(true));
    assert_eq!(store.one(&here, 4).await.expect("read").expect("kept").issue.title, "four");
}

/// mek's own fields of issue 1 of `here`, which has issues 1 to 3: writes, undos and the action log. What they are
/// left as, at revision 5.
async fn writes(store: &dyn Store, actions: &dyn action::Store, here: &Scope, sam: &Principal) -> Own {
    let name = |n: &str| Name::new(n).expect("a name");
    let bot = Principal::agent(name("bot"), name("sam"), name("g1"));
    let all = Ask { limit: 10, ..Ask::default() };
    // mek's own fields: one writer wins, and what isn't there or doesn't read is refused.
    let own = Own {
        blocked_by: vec!["#2".into(), "acme/other#9".into()],
        route: Some("a person".into()),
        decisions: vec![Decision { question: "Which \0 one?".into(), answer: None }],
    };
    // Blockers are kept once each, one of this repository as `#2`.
    let sent = Own { blocked_by: vec!["ACME/Issues#2".into(), "acme/other#9".into(), "#2".into()], ..own.clone() };
    let first_write = store.set_own(here, 1, 0, &sent, sam).await.expect("written");
    assert_eq!(first_write.revision, 1);
    assert_eq!(store.one(here, 1).await.expect("read").expect("kept").own, own);
    assert_eq!(store.set_own(here, 1, 0, &Own::default(), sam).await, Err(StoreError::Moved));
    assert_eq!(store.set_own(here, 99, 0, &own, sam).await, Err(StoreError::Missing));
    for blocker in ["later", "rival/site#1", "#1", "acme/issues#1"] {
        let bad = Own { blocked_by: vec![blocker.into()], ..Own::default() };
        assert!(matches!(store.set_own(here, 1, 1, &bad, sam).await, Err(StoreError::Refused(_))), "{blocker}");
    }

    // Each write is in the action log, under who made it, and refused ones aren't.
    let log = actions.log("acme/issues#gh-1", 10).await.expect("log");
    assert_eq!(
        log.iter().map(|e| (e.id, e.action.what.as_str(), &e.action.principal)).collect::<Vec<_>>(),
        [(first_write.entry, VERB, sam)]
    );

    // An undo puts back what was replaced, once, and is undone in turn; an agent's is under its grant.
    let undone = store.undo_own(here, 1, first_write.entry, &bot).await.expect("undone");
    assert_eq!(undone.revision, 2);
    assert_eq!(store.one(here, 1).await.expect("read").expect("kept").own, Own::default());
    assert_eq!(actions.state(first_write.entry).await, Ok(Some(State::Reversible { undone_by: Some(undone.entry) })));
    let entry = actions.get(undone.entry).await.expect("read").expect("logged");
    assert_eq!(entry.action.principal, bot);
    assert!(matches!(entry.action.step, Step::Undo { of, .. } if of == first_write.entry));
    assert_eq!(store.undo_own(here, 1, first_write.entry, sam).await, Err(StoreError::Moved));
    let redone = store.undo_own(here, 1, undone.entry, sam).await.expect("redone");
    assert_eq!(redone.revision, 3);
    let back = store.one(here, 1).await.expect("read").expect("kept");
    assert_eq!((back.own, back.revision), (own.clone(), 3));
    assert_eq!(actions.state(first_write.entry).await, Ok(Some(State::Redone { by: redone.entry })));

    // A change of another issue, or none, is no change of this one; the generic log takes no `issue.*`.
    assert_eq!(store.undo_own(here, 2, redone.entry, sam).await, Err(StoreError::NoChange));
    assert_eq!(store.undo_own(here, 1, u64::MAX, sam).await, Err(StoreError::NoChange));
    let forged = action::Action::done(sam.clone(), VERB, "acme/issues#gh-1", "own:0").expect("an action");
    assert!(actions.append(&forged).await.is_err());
    // What an undo puts back is what a read showed before the write, its blockers too.
    let shown = async || store.one(here, 1).await.expect("read").expect("kept").own;
    let before = shown().await;
    let other = Own { blocked_by: vec!["acme/other#5".into()], ..Own::default() };
    let replaced = store.set_own(here, 1, 3, &other, sam).await.expect("written");
    assert_eq!(shown().await, other);
    store.undo_own(here, 1, replaced.entry, sam).await.expect("undone");
    assert_eq!(shown().await, before);

    let list = store.list(here, all).await.expect("list");
    assert_eq!(list.iter().map(|e| e.own.blocked_by.len()).collect::<Vec<_>>(), [0, 0, 2]);
    own
}
