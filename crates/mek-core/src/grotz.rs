//! The name of a tenant's grotz app on Fly (docs/hosting.md, docs/settings.md).
//!
//! Every tenant's grotz runs in mek's own Fly organization, and mek only touches apps named `grotz-*`. One
//! check, used when the setting is stored and again when it is read, so a setting can't point a key or a job
//! at another app.

/// What an app's name starts with.
pub const PREFIX: &str = "grotz-";

/// Fly's longest app name.
pub const MAX_APP: usize = 30;

/// Whether `name` is an app mek may use: [`PREFIX`], then at least one lowercase letter, digit or hyphen, at
/// most [`MAX_APP`] bytes, no hyphen last. Fly's own rules are looser; mek's are the ones that make the name
/// safe in a hostname (`<app>.flycast`) and in a log.
#[must_use]
pub fn valid_app(name: &str) -> bool {
    name.len() <= MAX_APP
        && name.strip_prefix(PREFIX).is_some_and(|rest| !rest.is_empty() && !rest.ends_with('-'))
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_grotz_prefixed_names_in_a_hostname_safe_alphabet() {
        for ok in ["grotz-a", "grotz-acme", "grotz-e8cd-2", &format!("{PREFIX}{}", "a".repeat(MAX_APP - PREFIX.len()))] {
            assert!(valid_app(ok), "{ok}");
        }
        let long = format!("{PREFIX}{}", "a".repeat(MAX_APP - PREFIX.len() + 1));
        for bad in [
            "",
            "grotz",
            "grotz-",
            "grotz-a-",
            "Grotz-a",
            "grotz-A",
            "other-app",
            "grotz.evil",
            "grotz-a.b",
            "grotz-a:1",
            "grotz-a b",
            "grotz-é",
            "agrotz-a",
            "grotz-a\n",
            &long,
        ] {
            assert!(!valid_app(bad), "{bad:?}");
        }
    }
}
