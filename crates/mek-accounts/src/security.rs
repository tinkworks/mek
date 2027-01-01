//! Devices and the security log (docs/accounts.md, step 5), as GitHub's "Sessions" and "Security log".
//!
//! - **A session** notes where it signed in from: a short label for the browser and system
//!   ([`crate::device`]) and the network. Its person sees every session of the account and ends one, or
//!   all but the one they use; no sudo mode needed, since ending a session only takes access away.
//! - **The log** keeps sign-ins, wrong passwords, sign-outs, ended sessions and every security change for
//!   [`Policy::log_keep`](crate::Policy::log_keep). A wrong password is written after the answer, so its
//!   timing doesn't say the account exists, and those in a row are one entry, with their count.
//! - **A new browser**: a sign-in from a label the account hasn't signed in from within that time mails
//!   the owner, except the account's first.
//! - **Deleting the account** takes sudo mode and the account's address typed again, and takes everything
//!   kept for it; the address can sign up again.
#![deny(clippy::arithmetic_side_effects)]

use crate::service::{Accounts, Refused, SignedIn};
use crate::store::{Event, EventKind, Session};
use crate::token::Token;

/// How many log entries a person is shown.
pub const SHOWN: u32 = 100;

/// How long after sign-up a sign-in may count as the account's first, which mails no one.
pub const FIRST: std::time::Duration = std::time::Duration::from_hours(1);

/// A session, as its account's person sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// The first 16 hex digits of the session's digest: enough to name it, never enough to use it.
    pub id: String,
    pub agent: Option<String>,
    pub network: Option<String>,
    pub created_ms: u64,
    pub seen_ms: u64,
    /// Whether it is the session asking.
    pub current: bool,
}

fn short(s: &Session) -> String {
    s.digest.as_str().chars().take(16).collect()
}

impl Accounts {
    fn stale(&self) -> u64 {
        self.now_ms().saturating_sub(u64::try_from(self.policy.log_keep.as_millis()).unwrap_or(u64::MAX))
    }

    /// Adds to the account's log. A failure is logged and changes nothing else: the change it records
    /// is done.
    pub(crate) async fn record(&self, account: &str, kind: EventKind, network: Option<&str>, agent: Option<&str>) {
        let event = Event {
            account: account.to_owned(),
            at_ms: self.now_ms(),
            kind,
            network: network.map(str::to_owned),
            agent: agent.map(str::to_owned),
            count: 1,
            first_ms: self.now_ms(),
        };
        if let Err(error) = self.store.log(&event, self.stale()).await {
            tracing::warn!(%error, account, kind = kind.as_str(), "a security log entry wasn't written");
        }
    }

    /// [`Accounts::record`], in the background.
    pub(crate) fn record_later(&self, account: &str, kind: EventKind, network: Option<&str>) {
        let now = self.now_ms();
        let network = network.map(str::to_owned);
        let event = Event { account: account.to_owned(), at_ms: now, kind, network, agent: None, count: 1, first_ms: now };
        let (store, stale) = (self.store.clone(), self.stale());
        tokio::spawn(async move {
            if let Err(error) = store.log(&event, stale).await {
                tracing::warn!(%error, account = %event.account, kind = event.kind.as_str(), "a security log entry wasn't written");
            }
        });
    }

    /// Notes where a new session signed in from, logs the sign-in, and mails the owner if the browser is
    /// new to the account. Called by the server, which knows the request, after any sign-in.
    pub async fn signed_in_from(&self, signed: &SignedIn, user_agent: &str, network: &str) -> Result<(), Refused> {
        self.signed_in_as(signed, &crate::device::label(user_agent), network).await
    }

    /// [`Accounts::signed_in_from`], with the device's label already made.
    pub(crate) async fn signed_in_as(&self, signed: &SignedIn, agent: &str, network: &str) -> Result<(), Refused> {
        let agent = agent.to_owned();
        let account = &signed.account;
        self.store.describe(&signed.session.digest, &agent, network).await?;
        let known = self.store.known_agent(&account.id, &agent, self.stale()).await?;
        // The sign-in right after sign-up has nothing to compare with: no mail for it. Only within
        // [`FIRST`] of the sign-up, so a log flooded with wrong passwords, trimmed, or not written can't
        // make a later sign-in look like the first.
        let young = self.now_ms().saturating_sub(account.created_ms) < u64::try_from(FIRST.as_millis()).unwrap_or(u64::MAX);
        let first = young && !self.store.events(&account.id, SHOWN).await?.iter().any(|e| e.kind == EventKind::SignIn);
        self.record(&account.id, EventKind::SignIn, Some(network), Some(&agent)).await;
        if !known && !first {
            self.notify(|l| l.new_sign_in(&account.email, &agent, network));
        }
        Ok(())
    }

    /// The account's sessions, the asking one marked.
    pub async fn devices(&self, session: &str) -> Result<Vec<Device>, Refused> {
        let (account, me) = self.signed_in(session).await?;
        Ok(self
            .store
            .sessions(&account.id)
            .await?
            .into_iter()
            .map(|s| Device {
                id: short(&s),
                current: s.digest == me.digest,
                agent: s.agent,
                network: s.network,
                created_ms: s.created_ms,
                seen_ms: s.seen_ms,
            })
            .collect())
    }

    /// Ends one of the account's sessions, by its [`Device::id`]. Answers whether there was one.
    pub async fn end_device(&self, session: &str, id: &str) -> Result<bool, Refused> {
        let (account, _) = self.signed_in(session).await?;
        if id.len() != 16 {
            return Ok(false);
        }
        let Some(found) = self.store.sessions(&account.id).await?.into_iter().find(|s| short(s) == id) else { return Ok(false) };
        self.store.end(&found.digest).await?;
        self.record(&account.id, EventKind::SessionEnded, found.network.as_deref(), found.agent.as_deref()).await;
        Ok(true)
    }

    /// Ends every session of the account but the asking one. Answers how many ended.
    pub async fn end_other_devices(&self, session: &str) -> Result<u64, Refused> {
        let (account, me) = self.signed_in(session).await?;
        let ended = self.store.end_all(&account.id, Some(&me.digest)).await?;
        if ended > 0 {
            self.record(&account.id, EventKind::SessionEnded, None, None).await;
        }
        Ok(ended)
    }

    /// The account's latest log entries, newest first.
    pub async fn security_log(&self, session: &str) -> Result<Vec<Event>, Refused> {
        let (account, _) = self.signed_in(session).await?;
        // Stale entries go when a new one is written; until then they aren't shown either.
        let stale = self.stale();
        Ok(self.store.events(&account.id, SHOWN).await?.into_iter().filter(|e| e.at_ms >= stale).collect())
    }

    /// Deletes the account, in sudo mode, with its address typed again. The owner is mailed.
    pub async fn delete_account(&self, session: &str, typed: &str) -> Result<(), Refused> {
        let (account, _) = self.in_sudo(session).await?;
        if !typed.trim().eq_ignore_ascii_case(account.email.as_str()) {
            return Err(Refused::Confirm);
        }
        self.store.delete_account(&account.id, self.now_ms()).await?;
        self.notify(|l| l.account_deleted(&account.email));
        tracing::info!(account = %account.id, "account deleted");
        Ok(())
    }

    /// Whether a token is a session's, a browser's or a command line's, for tests and the server's sign-out.
    pub async fn is_session(&self, token: &str) -> Result<bool, Refused> {
        let Some(t) = Token::presented(token) else { return Ok(false) };
        Ok(self.store.session(&t.digest()).await?.is_some() || self.store.session(&t.cli_digest()).await?.is_some())
    }
}

#[cfg(test)]
mod tests {
    use crate::mail::Outbox;
    use crate::password::Cost;
    use crate::service::{Accounts, Policy, Refused, SignIn, SignedIn};
    use crate::store::{EventKind, MemStore};
    use mek_core::clock::Fake;
    use std::sync::Arc;
    use std::time::Duration;

    const NET: &str = "192.0.2.1";
    const PASSWORD: &str = "correct horse battery";
    const FIREFOX: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 14.6; rv:133.0) Gecko/20100101 Firefox/133.0";
    const ANDROID: &str =
        "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";

    fn accounts() -> (Accounts, Arc<Outbox>, Fake) {
        let clock = Fake::default();
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let outbox = Arc::new(Outbox::new());
        let a = Accounts::new(Arc::new(MemStore::new()), Arc::new(clock.clone()), policy)
            .expect("accounts")
            .with_mail(outbox.clone(), "https://mek.example");
        (a, outbox, clock)
    }

    async fn sign_in(a: &Accounts, ua: &str, net: &str) -> SignedIn {
        let SignIn::Done(s) = a.sign_in("ada@example.com", PASSWORD, net).await.expect("sign in") else { panic!("a code") };
        a.signed_in_from(&s, ua, net).await.expect("described");
        s
    }

    fn subjects(outbox: &Outbox) -> Vec<String> {
        outbox.take().into_iter().map(|m| m.subject).collect()
    }

    #[tokio::test]
    async fn a_new_browser_mails_the_owner_but_not_the_first_or_a_known_one() {
        let (a, outbox, clock) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        outbox.take();
        sign_in(&a, FIREFOX, NET).await;
        assert_eq!(subjects(&outbox), Vec::<String>::new(), "the first sign-in");
        sign_in(&a, FIREFOX, "198.51.100.4").await;
        assert_eq!(subjects(&outbox), Vec::<String>::new(), "a known browser");
        sign_in(&a, ANDROID, "198.51.100.4").await;
        let mail = outbox.take();
        assert_eq!(mail.len(), 1);
        assert!(mail[0].text.contains("Chrome on Android") && mail[0].text.contains("198.51.100.4"), "{}", mail[0].text);
        clock.advance(Duration::from_hours(24 * 91));
        sign_in(&a, FIREFOX, NET).await;
        assert_eq!(subjects(&outbox), ["A new sign-in to your mek account"], "known no longer after 90 days");
    }

    /// A log with no sign-in, as wrong passwords or trimming leave it, still mails a new browser once the
    /// account is over an hour old.
    #[tokio::test]
    async fn an_old_account_with_no_sign_in_logged_still_mails() {
        let (a, outbox, clock) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        clock.advance(Duration::from_hours(2));
        outbox.take();
        sign_in(&a, FIREFOX, NET).await;
        assert_eq!(subjects(&outbox), ["A new sign-in to your mek account"]);
    }

    #[tokio::test]
    async fn stale_entries_are_not_shown() {
        let (a, _, clock) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        sign_in(&a, FIREFOX, NET).await;
        clock.advance(Duration::from_hours(24 * 80));
        let s = sign_in(&a, FIREFOX, NET).await;
        clock.advance(Duration::from_hours(24 * 11));
        let log = a.security_log(s.token.reveal()).await.expect("log");
        assert_eq!(log.len(), 1, "the entry over 90 days old is hidden");
    }

    #[tokio::test]
    async fn devices_are_listed_and_ended() {
        let (a, _, _) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let laptop = sign_in(&a, FIREFOX, NET).await;
        let phone = sign_in(&a, ANDROID, "198.51.100.4").await;
        let third = sign_in(&a, ANDROID, "198.51.100.5").await;
        let me = laptop.token.reveal();
        let list = a.devices(me).await.expect("devices");
        assert_eq!(list.len(), 3);
        let mine = list.iter().find(|d| d.current).expect("the asking one");
        assert_eq!((mine.agent.as_deref(), mine.network.as_deref()), (Some("Firefox on macOS"), Some(NET)));
        let phone_id = list.iter().find(|d| d.network.as_deref() == Some("198.51.100.4")).expect("the phone").id.clone();
        assert_eq!(phone_id.len(), 16);
        assert!(!a.end_device(me, "0000000000000000").await.expect("end"));
        assert!(a.end_device(me, &phone_id).await.expect("end"));
        assert!(!a.is_session(phone.token.reveal()).await.expect("ended"));
        assert_eq!(a.end_other_devices(me).await.expect("end others"), 1);
        assert!(!a.is_session(third.token.reveal()).await.expect("ended"));
        assert!(a.is_session(me).await.expect("kept"));
        assert_eq!(a.devices("nope").await.err(), Some(Refused::SignedOut));
    }

    #[tokio::test]
    async fn the_log_records_sign_ins_failures_and_changes() {
        let (a, _, _) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        assert_eq!(a.sign_in("ada@example.com", "a wrong password, long", "203.0.113.9").await.err(), Some(Refused::Wrong));
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        let s = sign_in(&a, FIREFOX, NET).await;
        let other = sign_in(&a, ANDROID, NET).await;
        a.sign_out(other.token.reveal()).await.expect("sign out");
        let log = a.security_log(s.token.reveal()).await.expect("log");
        let kinds: Vec<EventKind> = log.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [EventKind::SignOut, EventKind::SignIn, EventKind::SignIn, EventKind::SignInFailed], "newest first");
        assert_eq!(log[3].network.as_deref(), Some("203.0.113.9"));
        assert_eq!(log[2].agent.as_deref(), Some("Firefox on macOS"));
        assert_eq!(log[0].agent.as_deref(), Some("Chrome on Android"), "the session's own");
    }

    /// However many wrong passwords, the sign-in before them is still among the entries shown.
    #[tokio::test]
    async fn wrong_passwords_dont_push_the_rest_out_of_the_log() {
        let (a, _, clock) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let s = sign_in(&a, FIREFOX, NET).await;
        for _ in 0..120 {
            clock.advance(Duration::from_mins(5));
            assert_eq!(a.sign_in("ada@example.com", "a wrong password, long", "203.0.113.9").await.err(), Some(Refused::Wrong));
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
        }
        let log = a.security_log(s.token.reveal()).await.expect("log");
        assert_eq!(log.iter().map(|e| (e.kind, e.count)).collect::<Vec<_>>(), [(EventKind::SignInFailed, 120), (EventKind::SignIn, 1)]);
        assert_eq!(log[0].at_ms - log[0].first_ms, 119 * 5 * 60 * 1000);
        assert_eq!(log[0].network.as_deref(), Some("203.0.113.9"));
    }

    #[tokio::test]
    async fn deleting_needs_sudo_and_the_address_and_takes_everything() {
        let (a, outbox, clock) = accounts();
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let s = sign_in(&a, FIREFOX, NET).await;
        let token = s.token.reveal();
        assert_eq!(a.delete_account(token, "someone@example.com").await, Err(Refused::Confirm));
        clock.advance(Duration::from_hours(3));
        assert_eq!(a.delete_account(token, "ada@example.com").await, Err(Refused::Sudo));
        a.sudo(token, Some(PASSWORD), None).await.expect("sudo");
        outbox.take();
        a.delete_account(token, " Ada@Example.com ").await.expect("deleted");
        assert_eq!(subjects(&outbox), ["Your mek account was deleted"]);
        assert!(!a.is_session(token).await.expect("gone"));
        assert_eq!(a.sign_in("ada@example.com", PASSWORD, NET).await.err(), Some(Refused::Wrong));
        a.sign_up("ada@example.com", PASSWORD, "198.51.100.1").await.expect("the address can sign up again");
    }
}
