//! The mail mek sends a person (docs/accounts.md, step 2): what each says ([`Letters`]), and the
//! [`Mailer`] that carries it, Cloudflare Email in `mek serve` or an [`Outbox`] in tests.
//!
//! A link carries its token after `#`, so it never reaches a server's log or another site's `Referer`;
//! the page it opens posts the token back. Every letter says what to do if the person didn't ask for it,
//! and none holds a password, a code or anything the link doesn't need.

use crate::address::Email;
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use std::sync::Mutex;

/// One email.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mail {
    pub to: Email,
    pub subject: String,
    pub text: String,
    pub html: String,
}

/// What sends mail. The future owns what it needs, so it can be sent in the background: a person's
/// answer never waits on mail, and never says by its timing whether any was sent.
pub trait Mailer: Send + Sync + 'static {
    /// Sends one mail, or says why not. The reason is logged: it never quotes the mail or the address.
    fn send(&self, mail: Mail) -> BoxFut<'static, Result<(), String>>;
}

/// Keeps what is sent, for tests.
#[derive(Default)]
pub struct Outbox {
    sent: Mutex<Vec<Mail>>,
}

impl Outbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// The mail sent so far, and none after.
    pub fn take(&self) -> Vec<Mail> {
        std::mem::take(&mut *lock(&self.sent))
    }
}

impl Mailer for Outbox {
    fn send(&self, mail: Mail) -> BoxFut<'static, Result<(), String>> {
        lock(&self.sent).push(mail);
        Box::pin(async { Ok(()) })
    }
}

impl<M: Mailer + ?Sized> Mailer for std::sync::Arc<M> {
    fn send(&self, mail: Mail) -> BoxFut<'static, Result<(), String>> {
        (**self).send(mail)
    }
}

/// The letters, with links to mek's pages at `base` (`https://mek.example`, no trailing slash).
#[derive(Clone, Debug)]
pub struct Letters {
    base: String,
}

/// The line every letter ends with.
const NOT_YOU: &str = "If this wasn't you, reset your password and turn on two-factor.";

impl Letters {
    pub fn new(base: &str) -> Self {
        Letters { base: base.trim_end_matches('/').to_owned() }
    }

    fn link(&self, page: &str, token: &str) -> String {
        format!("{}/account/{page}#{token}", self.base)
    }

    fn letter(to: &Email, subject: &str, lines: &[&str], link: Option<(&str, &str)>) -> Mail {
        let mut text = lines.join("\n\n");
        let mut html: String = lines.iter().map(|l| format!("<p>{}</p>", escape(l))).collect();
        if let Some((label, url)) = link {
            text = format!("{text}\n\n{label}: {url}");
            html = format!("{html}<p><a href=\"{}\">{}</a></p>", escape(url), escape(label));
        }
        Mail { to: to.clone(), subject: subject.to_owned(), text, html }
    }

    /// The link that shows the address receives mail.
    pub fn verify(&self, to: &Email, token: &str, hours: u64) -> Mail {
        let valid = format!("The link works once, for {hours} hours.");
        Self::letter(
            to,
            "Verify your email address for mek",
            &[
                "Someone made a mek account with this address. Open the link to show it is yours.",
                &valid,
                "If this wasn't you, ignore this email: the account stays unverified.",
            ],
            Some(("Verify your address", &self.link("verify", token))),
        )
    }

    /// The link that sets a new password.
    pub fn reset(&self, to: &Email, token: &str, minutes: u64) -> Mail {
        let valid = format!("The link works once, for {minutes} minutes. Two-factor, if it is on, still asks for its code.");
        Self::letter(
            to,
            "Reset your mek password",
            &[
                "Someone asked to reset the password of the mek account with this address.",
                &valid,
                "If this wasn't you, ignore this email: the password stays as it is.",
            ],
            Some(("Choose a new password", &self.link("reset", token))),
        )
    }

    /// A sign-up for an address that has an account: its owner hears of it, and nothing changes.
    pub fn sign_up_again(&self, to: &Email) -> Mail {
        Self::letter(
            to,
            "Someone tried to sign up to mek with your address",
            &[
                "Someone tried to make a mek account with this address, which already has one. Nothing changed.",
                "If it was you and you forgot your password, reset it. If it wasn't, ignore this email.",
            ],
            Some(("Reset your password", &format!("{}/account/reset", self.base))),
        )
    }

    /// The password was changed, and with it `passkeys` passkeys removed.
    pub fn password_changed(&self, to: &Email, passkeys: u64) -> Mail {
        let mut lines = vec!["The password of your mek account was changed, and every device was signed out."];
        if passkeys > 0 {
            lines.push("The passkeys added before this address was verified were removed. Add yours again in the security settings.");
        }
        lines.push(NOT_YOU);
        Self::letter(to, "Your mek password was changed", &lines, None)
    }

    pub fn two_factor_on(&self, to: &Email) -> Mail {
        Self::letter(
            to,
            "Two-factor is on for your mek account",
            &["Two-factor was turned on for your mek account. Keep your recovery codes somewhere safe.", NOT_YOU],
            None,
        )
    }

    pub fn two_factor_off(&self, to: &Email) -> Mail {
        Self::letter(to, "Two-factor is off for your mek account", &["Two-factor was turned off for your mek account.", NOT_YOU], None)
    }

    /// A sign-in from a browser the account hasn't signed in from lately.
    pub fn new_sign_in(&self, to: &Email, agent: &str, network: &str) -> Mail {
        let line = format!("Your mek account was signed in from {agent}, on the network {network}.");
        Self::letter(to, "A new sign-in to your mek account", &[&line, "If this was you, there is nothing to do.", NOT_YOU], None)
    }

    /// The account is gone.
    pub fn account_deleted(&self, to: &Email) -> Mail {
        Self::letter(
            to,
            "Your mek account was deleted",
            &[
                "Your mek account and everything kept for it were deleted. You can sign up again with this address.",
                "If this wasn't you, write to mek's owner: the account can't be brought back.",
            ],
            None,
        )
    }

    pub fn passkey_added(&self, to: &Email, name: &str) -> Mail {
        let line = format!("A passkey named \"{name}\" was added to your mek account. It can sign in without a password.");
        Self::letter(to, "A passkey was added to your mek account", &[&line, NOT_YOU], None)
    }

    pub fn passkey_removed(&self, to: &Email, name: &str) -> Mail {
        let line = format!("The passkey named \"{name}\" was removed from your mek account.");
        Self::letter(to, "A passkey was removed from your mek account", &[&line, NOT_YOU], None)
    }

    pub fn recovery_codes(&self, to: &Email) -> Mail {
        Self::letter(
            to,
            "New recovery codes for your mek account",
            &["New recovery codes were made for your mek account; the old ones no longer work.", NOT_YOU],
            None,
        )
    }
}

/// Text made safe for HTML, in an element or an attribute.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ada() -> Email {
        Email::parse("ada@example.com").expect("an address")
    }

    #[test]
    fn a_link_carries_its_token_after_the_hash() {
        let mail = Letters::new("https://mek.example/").verify(&ada(), "tok_en-1", 24);
        assert!(mail.text.contains("https://mek.example/account/verify#tok_en-1"), "{}", mail.text);
        assert!(mail.html.contains("href=\"https://mek.example/account/verify#tok_en-1\""), "{}", mail.html);
        assert!(mail.text.contains("24 hours"), "{}", mail.text);
        assert_eq!(mail.to, ada());
    }

    #[test]
    fn html_is_escaped() {
        assert_eq!(escape(r#"<a href="x">&'</a>"#), "&lt;a href=&quot;x&quot;&gt;&amp;&#39;&lt;/a&gt;");
        let mail = Letters::new("https://mek.example/<b>").reset(&ada(), "t", 60);
        assert!(!mail.html.contains("<b>"), "{}", mail.html);
    }

    #[test]
    fn every_notice_says_what_to_do_if_it_wasnt_you() {
        let l = Letters::new("https://mek.example");
        for mail in [
            l.password_changed(&ada(), 0),
            l.password_changed(&ada(), 2),
            l.two_factor_on(&ada()),
            l.two_factor_off(&ada()),
            l.recovery_codes(&ada()),
            l.passkey_added(&ada(), "<b>"),
            l.passkey_removed(&ada(), "laptop"),
        ] {
            assert!(mail.text.contains(NOT_YOU), "{}", mail.subject);
        }
    }

    #[tokio::test]
    async fn the_outbox_keeps_what_was_sent() {
        let outbox = Outbox::new();
        outbox.send(Letters::new("https://mek.example").two_factor_off(&ada())).await.expect("sent");
        assert_eq!(outbox.take().len(), 1);
        assert_eq!(outbox.take(), []);
    }
}
