//! Whether a new password is in a known breach, by Have I Been Pwned's range API (docs/accounts.md).
//!
//! - **What leaves mek** is the first 5 hex digits of the password's SHA-1, which hundreds of breached passwords
//!   share. The answer lists the rest of each, and mek looks for its own there.
//! - **Without an answer** the password is allowed and the log says so: another service's outage stops no sign-up.
#![deny(clippy::arithmetic_side_effects)]

use crate::password::Weak;
use crate::service::{Accounts, Refused};
use mek_core::cache::BoxFut;
use ring::digest::{SHA1_FOR_LEGACY_USE_ONLY, digest};
use std::fmt::Write as _;

/// The hex digits sent.
const PREFIX: usize = 5;
/// The hex digits of the rest of a SHA-1.
const SUFFIX: usize = 35;

/// What lists breached passwords by the start of their SHA-1.
pub trait Breaches: Send + Sync + 'static {
    /// The lines `SUFFIX:COUNT` for a prefix of 5 uppercase hex digits. The reason for a failure is logged: it
    /// never quotes the prefix.
    fn range(&self, prefix: &str) -> BoxFut<'static, Result<String, String>>;
}

/// The password's SHA-1 in uppercase hex: the part that is sent, and the rest.
fn split(password: &str) -> (String, String) {
    let mut hex = String::with_capacity(PREFIX.saturating_add(SUFFIX));
    for b in digest(&SHA1_FOR_LEGACY_USE_ONLY, password.as_bytes()).as_ref() {
        let _ = write!(hex, "{b:02X}");
    }
    let rest = hex.split_off(PREFIX);
    (hex, rest)
}

/// Whether `answer` lists `suffix`. A count of 0 is padding, which hides the answer's real length. `None` if it has a
/// line that isn't a suffix and a count, or none at all: not an answer of the range API.
fn listed(answer: &str, suffix: &str) -> Option<bool> {
    let (mut any, mut found) = (false, false);
    for line in answer.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let (rest, count) = line.split_once(':')?;
        let count: u64 = count.parse().ok()?;
        if rest.len() != SUFFIX || !rest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        any = true;
        found |= count > 0 && rest.eq_ignore_ascii_case(suffix);
    }
    any.then_some(found)
}

impl Accounts {
    /// Refuses a new password that is in a known breach. One that can't be checked is allowed.
    pub(crate) async fn not_breached(&self, password: &str) -> Result<(), Refused> {
        let Some(breaches) = &self.breaches else { return Ok(()) };
        let (prefix, suffix) = split(password);
        let found = match breaches.range(&prefix).await {
            Ok(answer) => listed(&answer, &suffix).ok_or_else(|| "the answer isn't a list of suffixes".to_owned()),
            Err(error) => Err(error),
        };
        match found {
            Ok(true) => Err(Weak::Breached.into()),
            Ok(false) => Ok(()),
            Err(error) => {
                tracing::warn!(%error, "a new password wasn't checked against known breaches: allowed");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mek_core::clock::lock;
    use std::sync::Mutex;

    /// Lists the passwords it is given, or fails; keeps the prefixes it was asked for.
    pub(crate) struct Fake {
        pub(crate) breached: Vec<&'static str>,
        pub(crate) down: bool,
        pub(crate) asked: Mutex<Vec<String>>,
    }

    impl Fake {
        pub(crate) fn new(breached: &[&'static str]) -> Fake {
            Fake { breached: breached.to_vec(), down: false, asked: Mutex::default() }
        }
    }

    impl Breaches for Fake {
        fn range(&self, prefix: &str) -> BoxFut<'static, Result<String, String>> {
            lock(&self.asked).push(prefix.to_owned());
            let mut answer = format!("{}:0\r\n", "0".repeat(SUFFIX));
            for (start, rest) in self.breached.iter().map(|p| split(p)) {
                if start == prefix {
                    answer.push_str(&format!("{rest}:7\r\n"));
                }
            }
            let answer = if self.down { Err("down".to_owned()) } else { Ok(answer) };
            Box::pin(async move { answer })
        }
    }

    /// `printf password | shasum`, in uppercase.
    #[test]
    fn a_sha1_is_split_after_five_digits() {
        assert_eq!(split("password"), ("5BAA6".to_owned(), "1E4C9B93F3F0682250B6CF8331B7EE68FD8".to_owned()));
    }

    #[test]
    fn a_suffix_is_found_unless_it_is_padding() {
        let (_, rest) = split("password");
        let other = "0".repeat(SUFFIX);
        assert_eq!(listed(&format!("{other}:3\r\n{rest}:12"), &rest), Some(true));
        assert_eq!(listed(&format!("{}:1\n", rest.to_lowercase()), &rest), Some(true));
        assert_eq!(listed(&format!("{other}:3\r\n{rest}:0\r\n"), &rest), Some(false), "padding");
        assert_eq!(listed(&format!("{other}:3"), &rest), Some(false));
    }

    #[test]
    fn another_answer_is_no_answer() {
        let (_, rest) = split("password");
        for bad in
            ["", "\r\n", "<html>", "a:b", "ABC:1", &format!("{rest}:x"), &format!("{}:1", "é".repeat(SUFFIX)), &format!("{rest}:1\n<p>")]
        {
            assert_eq!(listed(bad, &rest), None, "{bad}");
        }
    }
}
