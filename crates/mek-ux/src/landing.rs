//! What a stack's landing decides and writes, the same from `mek pr land` and from the app (docs/stacks.md).

/// The trailer on a stack's lower layer's commit: another layer lands right after it.
pub const LANDS_NEXT: &str = "Mek-Lands-Next";

/// The text of a lower layer's squash commit: the pull request's own, as GitHub's default has it, then the layer that
/// lands right after this one and `skip-checks: true`, GitHub's trailer (it must come last) that starts no `push`
/// workflow: the top layer's push checks the whole stack once.
#[must_use]
pub fn message(body: &str, next: u64) -> String {
    let body = body.trim_end();
    let sep = if body.is_empty() { "" } else { "\n\n" };
    format!("{body}{sep}{LANDS_NEXT}: #{next}\nskip-checks: true")
}

/// Whether GitHub would merge a pull request where it is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ready {
    Yes,
    /// GitHub hasn't worked it out yet.
    Wait,
    No(&'static str),
}

/// Read from GitHub's `mergeable_state` once a layer is on the branch it lands on, just before its merge: that branch's
/// rules count only there, and the merge itself lets a person who may bypass them through. Only the states known to be
/// good are.
#[must_use]
pub fn ready(mergeable_state: Option<&str>, draft: bool) -> Ready {
    match mergeable_state {
        _ if draft => Ready::No("it is a draft"),
        Some("clean" | "unstable" | "has_hooks") => Ready::Yes,
        Some("unknown") | None => Ready::Wait,
        Some("dirty") => Ready::No("it conflicts with the branch it lands on"),
        Some("blocked") => Ready::No("a rule of the branch it lands on blocks it"),
        Some("behind") => Ready::No("it has to be up to date with the branch it lands on"),
        Some(_) => Ready::No("GitHub says it can't be merged now"),
    }
}

/// A review: who wrote it, GitHub's `author_association` of them, and its `state`.
pub type Review<'a> = (&'a str, &'a str, &'a str);

/// Why a layer's reviews, oldest first, hold it back from a branch that requires `needed` approvals. On the layer
/// below's branch GitHub doesn't ask for them yet, so they are counted before anything lands.
#[must_use]
pub fn unreviewed<'a>(needed: u64, reviews: impl IntoIterator<Item = Review<'a>>) -> Option<&'static str> {
    if needed == 0 {
        return None;
    }
    // Each person's last word: a comment doesn't take an approval back.
    let mut last = std::collections::BTreeMap::new();
    for (who, association, state) in reviews {
        if !who.is_empty() && matches!(association, "OWNER" | "MEMBER" | "COLLABORATOR") && !matches!(state, "COMMENTED" | "PENDING") {
            last.insert(who, state);
        }
    }
    if last.values().any(|state| *state == "CHANGES_REQUESTED") {
        return Some("a review asks for changes");
    }
    let approvals = last.values().filter(|state| **state == "APPROVED").count();
    (u64::try_from(approvals).unwrap_or(u64::MAX) < needed).then_some("it lacks an approval that the branch it lands on requires")
}

#[cfg(test)]
mod tests {
    use super::{Ready, message, ready, unreviewed};

    #[test]
    fn only_a_state_known_to_be_good_is_ready() {
        for state in ["clean", "unstable", "has_hooks"] {
            assert_eq!(ready(Some(state), false), Ready::Yes);
            assert!(matches!(ready(Some(state), true), Ready::No(_)));
        }
        for state in ["blocked", "dirty", "behind", "draft", "invented"] {
            assert!(matches!(ready(Some(state), false), Ready::No(_)), "{state}");
        }
        assert_eq!((ready(None, false), ready(Some("unknown"), false)), (Ready::Wait, Ready::Wait));
    }

    #[test]
    fn approvals_are_each_persons_last_word() {
        let ok = ("ana", "MEMBER", "APPROVED");
        assert_eq!(unreviewed(0, []), None);
        assert_eq!(unreviewed(1, [ok, ("ana", "MEMBER", "COMMENTED")]), None);
        for held in [
            vec![],
            vec![("ana", "MEMBER", "COMMENTED")],
            vec![("stranger", "NONE", "APPROVED")],
            vec![ok, ("ana", "MEMBER", "DISMISSED")],
            vec![ok, ("bo", "OWNER", "CHANGES_REQUESTED")],
        ] {
            assert!(unreviewed(1, held.clone()).is_some(), "{held:?}");
        }
        assert!(unreviewed(2, [ok, ok]).is_some(), "one person is one approval");
    }

    #[test]
    fn the_trailers_come_last() {
        assert_eq!(message("Why.\n\n", 3), "Why.\n\nMek-Lands-Next: #3\nskip-checks: true");
        assert_eq!(message("", 3), "Mek-Lands-Next: #3\nskip-checks: true");
    }
}
