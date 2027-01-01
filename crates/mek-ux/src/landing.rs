//! The commit of a stack's lower layer, the same from `mek pr land` and from the app (docs/stacks.md).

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

#[cfg(test)]
mod tests {
    use super::message;

    #[test]
    fn the_trailers_come_last() {
        assert_eq!(message("Why.\n\n", 3), "Why.\n\nMek-Lands-Next: #3\nskip-checks: true");
        assert_eq!(message("", 3), "Mek-Lands-Next: #3\nskip-checks: true");
    }
}
