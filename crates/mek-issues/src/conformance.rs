//! The [`Store`] contract, run against a store with nothing in `acme`'s repositories.

use crate::{Ask, Cursor, Decision, Issue, Label, Own, Page, Scope, Store, StoreError, Synced};

fn issue(number: u64, state: &str, title: &str) -> Issue {
    let labels = vec![Label { name: "bug".into(), color: Some("d73a4a".into()), description: None }];
    Issue { number, state: state.into(), title: title.into(), labels, ..Issue::default() }
}

/// # Panics
/// When the store breaks the contract.
pub async fn run(store: &dyn Store) {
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

    // mek's own fields: one writer wins, and what isn't there or doesn't read is refused.
    let own = Own {
        blocked_by: vec!["#2".into(), "acme/other#9".into()],
        route: Some("a person".into()),
        decisions: vec![Decision { question: "Which \0 one?".into(), answer: None }],
    };
    assert_eq!(store.set_own(&here, 1, 0, &own).await, Ok(1));
    assert_eq!(store.set_own(&here, 1, 0, &Own::default()).await, Err(StoreError::Moved));
    assert_eq!(store.set_own(&here, 99, 0, &own).await, Err(StoreError::Missing));
    let bad = Own { blocked_by: vec!["later".into()], ..Own::default() };
    assert!(matches!(store.set_own(&here, 1, 1, &bad).await, Err(StoreError::Refused(_))));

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
    assert_eq!((one.own, one.revision), (own, 1), "an import never changes mek's own fields");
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
    assert_eq!(store.set_own(&here, 1, 1, &Own::default()).await, Ok(2), "mek's own fields can still be set");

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
