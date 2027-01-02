//! The links mek mails (docs/accounts.md, step 2): one that verifies an address, and one that resets a
//! password.
//!
//! - **A link** is 32 random bytes; the store keeps only its SHA-256, takes it once, and it works for
//!   [`Policy::verify_life`](crate::Policy::verify_life) or [`Policy::reset_life`](crate::Policy::reset_life).
//! - **Asking for a reset** answers the same whether or not the address has an account: the lookup and
//!   the mail happen after the answer, and mail to one address is limited
//!   ([`Policy::mail_per_address`](crate::Policy::mail_per_address)) whoever asks.
//! - **A reset** sets the password, signs every device out, ends sign-ins under way, removes the passkeys added before
//!   the address was verified, and counts as verifying the address, since
//!   the link came to it. It doesn't sign anyone in: with two-factor on, the next sign-in still asks for
//!   a code, so a mailbox alone never opens an account that has it. The owner is told by mail.
#![deny(clippy::arithmetic_side_effects)]

use crate::address::Email;
use crate::password;
use crate::service::{Accounts, Post, Refused};
use crate::store::{Account, EventKind, MailToken, Purpose, Store};
use crate::token::Token;
use std::sync::Arc;
use std::time::Duration;

fn failed(e: impl std::fmt::Display) -> Refused {
    Refused::Failed(e.to_string())
}

impl Accounts {
    /// Takes a mailed link of `purpose`, if it is one and not too old.
    async fn take_link(&self, link: &str, purpose: Purpose, life: Duration) -> Result<MailToken, Refused> {
        let Some(token) = Token::presented(link) else { return Err(Refused::Link) };
        let Some(kept) = self.store.take_mail_token(&token.digest(), purpose).await? else { return Err(Refused::Link) };
        if Duration::from_millis(self.now_ms().saturating_sub(kept.created_ms)) > life {
            return Err(Refused::Link);
        }
        Ok(kept)
    }

    /// Verifies the address a link was mailed to. The account's other such links stop working.
    pub async fn verify(&self, link: &str) -> Result<(), Refused> {
        let kept = self.take_link(link, Purpose::Verify, self.policy.verify_life).await?;
        self.store.set_verified(&kept.account, self.now_ms()).await?;
        self.record(&kept.account, crate::store::EventKind::Verified, None, None).await;
        self.store.drop_mail_tokens(&kept.account, Purpose::Verify).await?;
        Ok(())
    }

    /// Mails the signed-in account a new link that verifies its address, unless it is verified.
    pub async fn resend_verification(&self, session: &str) -> Result<(), Refused> {
        let (account, _) = self.current(session).await?.ok_or(Refused::SignedOut)?;
        if account.verified_ms.is_some() {
            return Ok(());
        }
        self.mails.take(account.email.as_str()).map_err(Refused::Slow)?;
        self.mail_verify(&account).await
    }

    /// Mails a link that resets the password of the account with this address, if there is one. Answers
    /// before it looks.
    pub fn reset_start(&self, email: &str, network: &str) -> Result<(), Refused> {
        self.reset_network.take(network).map_err(Refused::Slow)?;
        let email = match Email::parse(email) {
            Ok(email) => email,
            Err(e) => {
                self.reset_network.give_back(network);
                return Err(e.into());
            }
        };
        // Over the limit: the mailbox has links enough. The answer is the same.
        let (Ok(()), Some(post)) = (self.mails.take(email.as_str()), self.post.clone()) else { return Ok(()) };
        let (store, now, minutes) = (self.store.clone(), self.now_ms(), self.policy.reset_life.as_secs() / 60);
        tokio::spawn(async move {
            if let Err(error) = mail_reset(store, &post, &email, now, minutes).await {
                tracing::warn!(%error, "a reset link wasn't mailed");
            }
        });
        Ok(())
    }

    /// Sets a new password with a reset link, and signs every device out ([`Store::reset`]). A password mek refuses
    /// keeps the link for another try.
    pub async fn reset(&self, link: &str, new_password: &str) -> Result<(), Refused> {
        let Some(token) = Token::presented(link) else { return Err(Refused::Link) };
        // Left where it is until the reset takes it, so nothing that goes wrong before loses it.
        let Some(kept) = self.store.find_mail_token(&token.digest(), Purpose::Reset).await? else { return Err(Refused::Link) };
        if self.since_ms(kept.created_ms) > self.policy.reset_life {
            return Err(Refused::Link);
        }
        let Some(account) = self.store.by_id(&kept.account).await? else { return Err(Refused::Link) };
        self.may_reset_to(&account, new_password).await?;
        let (cost, typed) = (self.policy.cost, new_password.to_owned());
        let hash = self.off_workers(move || password::hash_with(cost, &typed)).await?.map_err(failed)?;
        let reset = self.store.reset(&account.id, &hash, &kept.digest, self.now_ms()).await?;
        let Some(passkeys) = reset else { return Err(Refused::Link) };
        self.sign_in_address.give_back(account.email.as_str());
        self.notify(|l| l.password_changed(&account.email, passkeys));
        self.record(&account.id, EventKind::PasswordChanged, None, None).await;
        if passkeys > 0 {
            self.record(&account.id, EventKind::PasskeyRemoved, None, None).await;
        }
        tracing::info!(account = %account.id, "password reset");
        Ok(())
    }

    /// Whether `new_password` may be the account's: the rule, then known breaches, a few asked a minute.
    async fn may_reset_to(&self, account: &Account, new_password: &str) -> Result<(), Refused> {
        password::check(new_password, &account.email)?;
        if self.breaches.is_some() {
            self.reset_account.take(&account.id).map_err(Refused::Slow)?;
        }
        self.not_breached(new_password).await
    }
}

/// Looks the address up and mails it a reset link if it has an account. Runs after the answer.
async fn mail_reset(store: Arc<dyn Store>, post: &Post, email: &Email, now: u64, minutes: u64) -> Result<(), Refused> {
    let Some(account) = store.by_email(email).await? else { return Ok(()) };
    let link = Token::new().map_err(failed)?;
    store.mail_token(&MailToken { digest: link.digest(), account: account.id.clone(), purpose: Purpose::Reset, created_ms: now }).await?;
    post.send(post.letters.reset(&account.email, link.reveal(), minutes));
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::address::Email;
    use crate::mail::{Mail, Outbox};
    use crate::password::{Cost, Weak};
    use crate::service::{Accounts, Policy, Refused, SignIn};
    use crate::store::{EventKind, MemStore, Passkey};
    use mek_core::clock::Fake;
    use std::sync::Arc;
    use std::time::Duration;

    const NET: &str = "192.0.2.1";
    const PASSWORD: &str = "correct horse battery";
    const NEW: &str = "a new and longer password";

    fn accounts() -> (Accounts, Arc<Outbox>, Fake) {
        let clock = Fake::default();
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let outbox = Arc::new(Outbox::new());
        let a = Accounts::new(Arc::new(MemStore::new()), Arc::new(clock.clone()), policy)
            .expect("accounts")
            .with_mail(outbox.clone(), "https://mek.example");
        (a, outbox, clock)
    }

    /// The mail sent so far, once what was sent in the background has run.
    async fn mail(outbox: &Outbox) -> Vec<Mail> {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        outbox.take()
    }

    /// The token in a mail's link.
    fn link(mail: &Mail) -> String {
        let (_, after) = mail.text.split_once('#').expect("a link");
        after.split_whitespace().next().expect("a token").to_owned()
    }

    async fn verified(a: &Accounts) -> bool {
        let SignIn::Done(s) = a.sign_in("ada@example.com", PASSWORD, NET).await.expect("sign in") else { panic!("a code") };
        s.account.verified_ms.is_some()
    }

    #[tokio::test]
    async fn sign_up_mails_a_link_that_verifies_once() {
        let (a, outbox, _) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let sent = mail(&outbox).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to.as_str(), "ada@example.com");
        assert!(sent[0].text.contains("https://mek.example/account/verify#"), "{}", sent[0].text);
        assert!(!verified(&a).await);
        a.verify(&link(&sent[0])).await.expect("verify");
        assert!(verified(&a).await);
        assert_eq!(a.verify(&link(&sent[0])).await, Err(Refused::Link), "once");
        assert_eq!(a.verify("not a link").await, Err(Refused::Link));
    }

    #[tokio::test]
    async fn a_verify_link_is_too_old_after_a_day() {
        let (a, outbox, clock) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let sent = mail(&outbox).await;
        clock.advance(Duration::from_hours(24) + Duration::from_secs(1));
        assert_eq!(a.verify(&link(&sent[0])).await, Err(Refused::Link));
    }

    #[tokio::test]
    async fn a_second_sign_up_tells_the_owner_and_changes_nothing() {
        let (a, outbox, _) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        mail(&outbox).await;
        a.sign_up("ada@example.com", "another password, longer", "192.0.2.9").await.expect("answers the same");
        let sent = mail(&outbox).await;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].subject.contains("tried to sign up"), "{}", sent[0].subject);
        assert!(!sent[0].text.contains('#'), "no link that does anything: {}", sent[0].text);
        assert!(!verified(&a).await, "the password is still the first");
    }

    #[tokio::test]
    async fn resending_a_verify_link_is_limited_and_stops_once_verified() {
        let (a, outbox, _) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let SignIn::Done(s) = a.sign_in("ada@example.com", PASSWORD, NET).await.expect("sign in") else { panic!("a code") };
        let session = s.token.reveal().to_owned();
        a.resend_verification(&session).await.expect("again");
        a.resend_verification(&session).await.expect("and again");
        assert!(matches!(a.resend_verification(&session).await, Err(Refused::Slow(_))), "three mails, then a wait");
        let sent = mail(&outbox).await;
        assert_eq!(sent.len(), 3);
        a.verify(&link(&sent[2])).await.expect("the newest works");
        assert_eq!(a.verify(&link(&sent[0])).await, Err(Refused::Link), "the others stop working");
        assert_eq!(a.resend_verification("not a session").await, Err(Refused::SignedOut));
    }

    #[tokio::test]
    async fn a_reset_sets_the_password_signs_out_everywhere_and_tells_the_owner() {
        let (a, outbox, _) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let SignIn::Done(s) = a.sign_in("ada@example.com", PASSWORD, NET).await.expect("sign in") else { panic!("a code") };
        mail(&outbox).await;
        a.reset_start("Ada@Example.com", NET).expect("asked");
        let sent = mail(&outbox).await;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].text.contains("https://mek.example/account/reset#"), "{}", sent[0].text);
        let token = link(&sent[0]);
        assert!(matches!(a.reset(&token, "short").await, Err(Refused::Weak(_))));
        a.reset(&token, NEW).await.expect("the link survived the weak password");
        assert_eq!(a.reset(&token, NEW).await, Err(Refused::Link), "once");
        assert!(a.current(s.token.reveal()).await.expect("current").is_none(), "signed out");
        assert_eq!(a.sign_in("ada@example.com", PASSWORD, NET).await.err(), Some(Refused::Wrong));
        let SignIn::Done(s) = a.sign_in("ada@example.com", NEW, NET).await.expect("sign in") else { panic!("a code") };
        assert!(s.account.verified_ms.is_some(), "the link came to the address");
        let sent = mail(&outbox).await;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].subject.contains("password was changed"), "{}", sent[0].subject);
    }

    /// The link survives a breached password, and the tries are limited.
    #[tokio::test]
    async fn a_reset_refuses_a_breached_password_and_keeps_the_link() {
        let (a, outbox, clock) = accounts();
        let a = a.with_breaches(Arc::new(crate::breach::tests::Fake::new(&[NEW])));
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        a.reset_start("ada@example.com", NET).expect("asked");
        let token = link(mail(&outbox).await.last().expect("a reset link"));
        for _ in 0..10 {
            assert_eq!(a.reset(&token, NEW).await, Err(Refused::Weak(Weak::Breached)));
        }
        assert!(matches!(a.reset(&token, "yet another password").await, Err(Refused::Slow(_))));
        clock.advance(Duration::from_mins(1));
        a.reset(&token, "yet another password").await.expect("the link still works");
    }

    /// The owner hears of it, and the log shows it.
    #[tokio::test]
    async fn a_reset_removes_passkeys_from_before_the_address_was_verified() {
        let (a, outbox, _) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let email = Email::parse("ada@example.com").expect("an address");
        let account = a.store.by_email(&email).await.expect("read").expect("there").id;
        let key = crate::webauthn::PublicKey::Ed25519(vec![7; 32]);
        let passkey =
            Passkey { id: "cred".into(), account: account.clone(), key, counter: 0, name: "laptop".into(), created_ms: 0, used_ms: None };
        a.store.add_passkey(&passkey, 0).await.expect("add");
        a.reset_start("ada@example.com", NET).expect("asked");
        a.reset(&link(mail(&outbox).await.last().expect("a reset link")), NEW).await.expect("reset");
        assert_eq!(a.store.passkeys(&account).await.expect("list"), []);
        let sent = mail(&outbox).await;
        assert!(sent[0].text.contains("passkeys"), "{}", sent[0].text);
        let kinds: Vec<_> = a.store.events(&account, 10).await.expect("events").iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [EventKind::PasskeyRemoved, EventKind::PasswordChanged]);
    }

    #[tokio::test]
    async fn a_reset_for_no_account_answers_the_same_and_mails_nothing() {
        let (a, outbox, _) = accounts();
        a.reset_start("nobody@example.com", NET).expect("the same answer");
        assert_eq!(mail(&outbox).await, []);
        assert!(matches!(a.reset_start("not an address", NET), Err(Refused::Address(_))));
    }

    #[tokio::test]
    async fn reset_mail_to_one_address_is_limited_whoever_asks() {
        let (a, outbox, _) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        mail(&outbox).await;
        for i in 0..5 {
            a.reset_start("ada@example.com", &format!("198.51.100.{i}")).expect("the same answer");
        }
        // The sign-up's link took one of three.
        assert_eq!(mail(&outbox).await.len(), 2);
    }

    #[tokio::test]
    async fn a_reset_link_is_too_old_after_an_hour() {
        let (a, outbox, clock) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        mail(&outbox).await;
        a.reset_start("ada@example.com", NET).expect("asked");
        let sent = mail(&outbox).await;
        clock.advance(Duration::from_mins(61));
        assert_eq!(a.reset(&link(&sent[0]), NEW).await, Err(Refused::Link));
        assert_eq!(a.verify(&link(&sent[0])).await, Err(Refused::Link), "a reset link verifies nothing");
    }

    #[tokio::test]
    async fn without_a_mailer_nothing_is_sent_and_sign_up_still_works() {
        let clock = Fake::default();
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let a = Accounts::new(Arc::new(MemStore::new()), Arc::new(clock), policy).expect("accounts");
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        a.reset_start("ada@example.com", NET).expect("asked");
        assert!(!verified(&a).await);
    }
}
