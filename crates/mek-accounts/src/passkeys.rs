//! Passkeys (docs/accounts.md, step 4): added in sudo mode, then used to sign in without a password, as
//! the second step after one, or for sudo mode. The checks are [`crate::webauthn`]'s.
//!
//! - **A challenge** is 32 random bytes, issued for one ceremony and, but for a passwordless sign-in, one
//!   account. mek keeps its SHA-256 and takes it once, within [`Policy::passkey_life`](crate::Policy::passkey_life);
//!   the answer names it, so no cookie is needed.
//! - **Without a password** a passkey must verify its person (a PIN or a biometric): it is then two factors
//!   in one, and the sign-in asks for no code. As a second step or for sudo mode, presence is enough.
//! - **A counter** that doesn't go forward fails the sign-in: the authenticator was cloned.
//! - **The owner is mailed** when one is added or removed.
#![deny(clippy::arithmetic_side_effects)]

use crate::service::{Accounts, Refused, SignedIn};
use crate::store::{Account, Ceremony, Passkey, PasskeyChallenge, StoreError};
use crate::token::Token;
use crate::webauthn::{self, ALGORITHMS, Assertion, Registration, RelyingParty};

fn failed(e: impl std::fmt::Display) -> Refused {
    Refused::Failed(e.to_string())
}

/// What `navigator.credentials.create()` is called with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreationOptions {
    pub challenge: String,
    pub rp_id: String,
    /// The user handle: the account's id in base64url.
    pub user_id: String,
    pub user_name: String,
    pub algorithms: Vec<i64>,
    /// The account's passkeys, so an authenticator doesn't make a second one.
    pub exclude: Vec<String>,
    pub timeout_ms: u64,
}

/// What `navigator.credentials.get()` is called with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestOptions {
    pub challenge: String,
    pub rp_id: String,
    /// The passkeys that may answer; empty: any of mek's (a passwordless sign-in).
    pub allow: Vec<String>,
    /// Whether the passkey must verify its person.
    pub verify: bool,
    pub timeout_ms: u64,
}

/// What asked for a challenge, when it isn't a passwordless sign-in.
pub enum Asker<'a> {
    /// The session, for sudo mode.
    Session(&'a str),
    /// The sign-in waiting for its second step: its challenge cookie.
    SignIn(&'a str),
    /// No one yet: a passwordless sign-in, from this network.
    Network(&'a str),
}

impl Accounts {
    fn rp(&self) -> Result<&RelyingParty, Refused> {
        self.rp.as_ref().ok_or(Refused::NoPasskeys)
    }

    fn timeout_ms(&self) -> u64 {
        u64::try_from(self.policy.passkey_life.as_millis()).unwrap_or(u64::MAX)
    }

    /// Issues a challenge for `ceremony`, for `account` if it names one.
    async fn issue(&self, ceremony: Ceremony, account: Option<&str>) -> Result<Token, Refused> {
        let token = Token::new().map_err(failed)?;
        let now = self.now_ms();
        let stale = now.saturating_sub(u64::try_from(self.policy.passkey_life.as_millis()).unwrap_or(u64::MAX));
        let c = PasskeyChallenge { digest: token.digest(), account: account.map(str::to_owned), ceremony, created_ms: now };
        self.store.passkey_challenge(&c, stale).await?;
        Ok(token)
    }

    /// Takes the challenge a ceremony's client data names, if mek issued it for `ceremony` and it is fresh.
    async fn take(&self, client_data_json: &str, ceremony: Ceremony) -> Result<(String, PasskeyChallenge), Refused> {
        let text = webauthn::challenge_of(client_data_json).ok_or(Refused::Passkey)?;
        let token = Token::presented(&text).ok_or(Refused::Passkey)?;
        let c = self.store.take_passkey_challenge(&token.digest()).await?.ok_or(Refused::Passkey)?;
        if c.ceremony != ceremony || self.since_ms(c.created_ms) > self.policy.passkey_life {
            return Err(Refused::Passkey);
        }
        Ok((text, c))
    }

    /// Options to add a passkey, in sudo mode.
    pub async fn passkey_options(&self, session: &str) -> Result<CreationOptions, Refused> {
        let (account, _) = self.in_sudo(session).await?;
        let rp = self.rp()?.clone();
        let exclude: Vec<String> = self.store.passkeys(&account.id).await?.into_iter().map(|p| p.id).collect();
        if exclude.len() >= self.policy.max_passkeys {
            return Err(Refused::TooManyPasskeys(self.policy.max_passkeys));
        }
        let challenge = self.issue(Ceremony::Register, Some(&account.id)).await?;
        Ok(CreationOptions {
            challenge: challenge.reveal().to_owned(),
            rp_id: rp.id,
            user_id: webauthn::user_handle(&account.id),
            user_name: account.email.as_str().to_owned(),
            algorithms: ALGORITHMS.to_vec(),
            exclude,
            timeout_ms: self.timeout_ms(),
        })
    }

    /// Adds the passkey an authenticator made from [`Accounts::passkey_options`], in sudo mode.
    pub async fn passkey_add(&self, session: &str, made: &Registration, name: &str) -> Result<Passkey, Refused> {
        let (account, _) = self.in_sudo(session).await?;
        let rp = self.rp()?;
        let (challenge, c) = self.take(&made.response.client_data_json, Ceremony::Register).await?;
        if c.account.as_deref() != Some(account.id.as_str()) {
            return Err(Refused::Passkey);
        }
        let new = webauthn::register(made, &challenge, rp, true).map_err(|why| {
            tracing::info!(account = %account.id, %why, "a passkey was refused");
            Refused::Passkey
        })?;
        if self.store.passkeys(&account.id).await?.len() >= self.policy.max_passkeys {
            return Err(Refused::TooManyPasskeys(self.policy.max_passkeys));
        }
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(64).collect();
        let passkey = Passkey {
            id: new.id,
            account: account.id.clone(),
            key: new.key,
            counter: new.counter,
            name: if name.is_empty() { "Passkey".to_owned() } else { name },
            created_ms: self.now_ms(),
            used_ms: None,
        };
        match self.store.add_passkey(&passkey, account.generation).await {
            Ok(()) => {}
            Err(StoreError::Taken) => return Err(Refused::Passkey),
            Err(e) => return Err(e.into()),
        }
        self.notify(|l| l.passkey_added(&account.email, &passkey.name));
        self.record(&account.id, crate::store::EventKind::PasskeyAdded, None, None).await;
        Ok(passkey)
    }

    /// The signed-in account's passkeys.
    pub async fn passkeys(&self, session: &str) -> Result<Vec<Passkey>, Refused> {
        let (account, _) = self.signed_in(session).await?;
        Ok(self.store.passkeys(&account.id).await?)
    }

    /// Removes one of the account's passkeys, in sudo mode. Answers whether it had it.
    pub async fn passkey_remove(&self, session: &str, id: &str) -> Result<bool, Refused> {
        let (account, _) = self.in_sudo(session).await?;
        let Some(passkey) = self.store.passkey(id).await?.filter(|p| p.account == account.id) else { return Ok(false) };
        let removed = self.store.remove_passkey(&account.id, id).await?;
        if removed {
            self.notify(|l| l.passkey_removed(&account.email, &passkey.name));
            self.record(&account.id, crate::store::EventKind::PasskeyRemoved, None, None).await;
        }
        Ok(removed)
    }

    /// A challenge for a passkey to answer: a passwordless sign-in, the second step of one with a
    /// password, or sudo mode.
    pub async fn passkey_challenge(&self, asker: Asker<'_>) -> Result<RequestOptions, Refused> {
        let rp = self.rp()?.clone();
        let (ceremony, account) = match asker {
            Asker::Network(network) => {
                self.passkey_network.take(network).map_err(Refused::Slow)?;
                (Ceremony::SignIn, None)
            }
            Asker::Session(session) => (Ceremony::Sudo, Some(self.signed_in(session).await?.0.id)),
            Asker::SignIn(cookie) => (Ceremony::Second, Some(self.waiting(cookie).await?.id)),
        };
        let allow = match &account {
            Some(id) => self.store.passkeys(id).await?.into_iter().map(|p| p.id).collect(),
            None => Vec::new(),
        };
        if account.is_some() && allow.is_empty() {
            return Err(Refused::Passkey);
        }
        let challenge = self.issue(ceremony, account.as_deref()).await?;
        Ok(RequestOptions {
            challenge: challenge.reveal().to_owned(),
            rp_id: rp.id,
            allow,
            verify: ceremony == Ceremony::SignIn,
            timeout_ms: self.timeout_ms(),
        })
    }

    /// The account a sign-in waiting for its second step is for, leaving the sign-in waiting.
    async fn waiting(&self, cookie: &str) -> Result<Account, Refused> {
        let token = Token::presented(cookie).ok_or(Refused::Expired)?;
        let c = self.store.take_challenge(&token.digest()).await?.ok_or(Refused::Expired)?;
        if let Err(e) = self.store.challenge(&c).await {
            return Err(if e == StoreError::Superseded { Refused::Expired } else { e.into() });
        }
        if self.since_ms(c.created_ms) > self.policy.challenge_life {
            return Err(Refused::Expired);
        }
        self.account_at(&c.account, c.generation).await?.ok_or(Refused::Expired)
    }

    /// Checks an assertion against the challenge it names, for `ceremony`, and for `account` if one is
    /// expected; notes the passkey's use. Answers the passkey's account.
    pub(crate) async fn passkey_is(&self, a: &Assertion, ceremony: Ceremony, account: Option<&str>) -> Result<Account, Refused> {
        let rp = self.rp()?;
        let (challenge, c) = self.take(&a.response.client_data_json, ceremony).await?;
        let id = a.id.trim_end_matches('=');
        let passkey = self.store.passkey(id).await?.ok_or(Refused::Passkey)?;
        let bound = c.account.as_deref().or(account);
        if bound.is_some_and(|want| want != passkey.account) || account.is_some_and(|want| Some(want) != c.account.as_deref()) {
            return Err(Refused::Passkey);
        }
        if a.response.user_handle.as_deref().is_some_and(|h| h != webauthn::user_handle(&passkey.account)) {
            return Err(Refused::Passkey);
        }
        // Before the passkey counts as used, which fails once a reset removed it: so the account's generation is never
        // later than the proof.
        let owner = self.store.by_id(&passkey.account).await?.ok_or(Refused::Passkey)?;
        let verify = ceremony == Ceremony::SignIn;
        let counter = webauthn::assert(a, &challenge, rp, &passkey.key, passkey.counter, verify).map_err(|why| {
            tracing::info!(account = %passkey.account, %why, "a passkey sign-in was refused");
            Refused::Passkey
        })?;
        if !self.store.use_passkey(&passkey.id, counter, self.now_ms()).await? {
            return Err(Refused::Passkey);
        }
        Ok(owner)
    }

    /// Signs in with a passkey alone: it verified its person, so no code is asked.
    pub async fn passkey_sign_in(&self, a: &Assertion) -> Result<SignedIn, Refused> {
        let account = self.passkey_is(a, Ceremony::SignIn, None).await?;
        self.start(account).await
    }

    /// The second step of a sign-in with a password, with a passkey instead of a code.
    pub async fn sign_in_passkey(&self, cookie: &str, a: &Assertion) -> Result<SignedIn, Refused> {
        let account = self.waiting(cookie).await?;
        let token = Token::presented(cookie).ok_or(Refused::Expired)?;
        self.passkey_is(a, Ceremony::Second, Some(&account.id)).await?;
        // Done: the sign-in waits no more.
        self.store.take_challenge(&token.digest()).await?;
        self.start(account).await
    }

    /// Sudo mode for the session, with one of its account's passkeys.
    pub async fn sudo_passkey(&self, session: &str, a: &Assertion) -> Result<(), Refused> {
        let (account, s) = self.signed_in(session).await?;
        self.passkey_is(a, Ceremony::Sudo, Some(&account.id)).await?;
        Ok(self.store.sudo(&s.digest, self.now_ms()).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::Outbox;
    use crate::password::Cost;
    use crate::seal::SealKey;
    use crate::service::{Policy, SignIn};
    use crate::store::MemStore;
    use crate::totp::{STEP, Totp};
    use crate::webauthn::soft::Authenticator;
    use mek_core::clock::{Clock, Fake};
    use std::sync::Arc;
    use std::time::Duration;

    const NET: &str = "192.0.2.1";
    const PASSWORD: &str = "correct horse battery";

    fn rp() -> RelyingParty {
        RelyingParty::from_url("https://mek.example").expect("rp")
    }

    fn accounts() -> (Accounts, Arc<Outbox>, Fake) {
        let clock = Fake::default();
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, max_passkeys: 2, ..Policy::default() };
        let outbox = Arc::new(Outbox::new());
        let key = SealKey::from_base64(&SealKey::generate().expect("key")).expect("key");
        let a = Accounts::new(Arc::new(MemStore::new()), Arc::new(clock.clone()), policy)
            .expect("accounts")
            .with_seal(key)
            .with_mail(outbox.clone(), "https://mek.example")
            .with_relying_party(rp());
        (a, outbox, clock)
    }

    /// A signed-up account's session, in sudo mode.
    async fn session(a: &Accounts, email: &str) -> String {
        a.sign_up(email, PASSWORD, NET).await.expect("sign up");
        let SignIn::Done(s) = a.sign_in(email, PASSWORD, NET).await.expect("sign in") else { panic!("a code") };
        s.token.reveal().to_owned()
    }

    async fn add(a: &Accounts, session: &str, es256: bool) -> Authenticator {
        let auth = Authenticator::new(es256, &rp());
        let options = a.passkey_options(session).await.expect("options");
        a.passkey_add(session, &auth.create(&options.challenge), "laptop").await.expect("added");
        auth
    }

    #[tokio::test]
    async fn a_passkey_signs_in_without_a_password() {
        let (a, outbox, _) = accounts();
        let s = session(&a, "ada@example.com").await;
        let mut auth = add(&a, &s, true).await;
        let subjects: Vec<String> = outbox.take().into_iter().map(|m| m.subject).collect();
        assert_eq!(subjects.last().map(String::as_str), Some("A passkey was added to your mek account"));
        let listed = a.passkeys(&s).await.expect("list");
        assert_eq!((listed.len(), listed[0].name.as_str()), (1, "laptop"));

        let options = a.passkey_challenge(Asker::Network(NET)).await.expect("challenge");
        assert!(options.allow.is_empty() && options.verify, "{options:?}");
        let account_id = listed[0].account.clone();
        let signed = a.passkey_sign_in(&auth.get(&options.challenge, Some(&account_id))).await.expect("signed in");
        assert_eq!(signed.account.email.as_str(), "ada@example.com");
        let again = auth.get(&options.challenge, None);
        assert_eq!(a.passkey_sign_in(&again).await.err(), Some(Refused::Passkey), "a challenge is taken once");
    }

    #[tokio::test]
    async fn adding_needs_sudo_and_the_options_challenge() {
        let (a, _, clock) = accounts();
        let s = session(&a, "ada@example.com").await;
        let auth = Authenticator::new(false, &rp());
        assert_eq!(a.passkey_add(&s, &auth.create("made-up"), "x").await.err(), Some(Refused::Passkey));
        let options = a.passkey_options(&s).await.expect("options");
        assert_eq!(options.user_id, webauthn::user_handle(&a.current(&s).await.expect("me").expect("me").0.id));
        let other = session(&a, "bob@example.com").await;
        let bobs = Authenticator::new(false, &rp());
        assert_eq!(a.passkey_add(&other, &bobs.create(&options.challenge), "x").await.err(), Some(Refused::Passkey), "another account's");
        clock.advance(Duration::from_hours(3));
        assert_eq!(a.passkey_options(&s).await.err(), Some(Refused::Sudo));
    }

    #[tokio::test]
    async fn an_account_has_a_few_passkeys_and_removes_them() {
        let (a, outbox, _) = accounts();
        let s = session(&a, "ada@example.com").await;
        add(&a, &s, true).await;
        add(&a, &s, false).await;
        assert_eq!(a.passkey_options(&s).await.err(), Some(Refused::TooManyPasskeys(2)));
        let first = a.passkeys(&s).await.expect("list")[0].id.clone();
        assert!(!a.passkey_remove(&s, "nope").await.expect("remove"));
        assert!(a.passkey_remove(&s, &first).await.expect("remove"));
        assert_eq!(a.passkeys(&s).await.expect("list").len(), 1);
        let last = outbox.take().pop().expect("a mail");
        assert_eq!(last.subject, "A passkey was removed from your mek account");
    }

    #[tokio::test]
    async fn a_passkey_is_the_second_step_and_sudo() {
        let (a, _, clock) = accounts();
        let s = session(&a, "ada@example.com").await;
        let mut auth = add(&a, &s, true).await;
        let setup = a.totp_start(&s).await.expect("totp");
        let totp = Totp::from_base32(&setup.secret).expect("base32");
        a.totp_confirm(&s, &totp.code(clock.unix().as_secs() / STEP)).await.expect("on");

        let SignIn::Code { challenge } = a.sign_in("ada@example.com", PASSWORD, NET).await.expect("sign in") else { panic!("no code") };
        let options = a.passkey_challenge(Asker::SignIn(challenge.reveal())).await.expect("challenge");
        assert_eq!((options.allow.len(), options.verify), (1, false));
        let assertion = auth.get(&options.challenge, None);
        // An answer to a second-step challenge is no passwordless sign-in.
        assert_eq!(a.passkey_sign_in(&assertion).await.err(), Some(Refused::Passkey));
        let options = a.passkey_challenge(Asker::SignIn(challenge.reveal())).await.expect("challenge");
        let signed = a.sign_in_passkey(challenge.reveal(), &auth.get(&options.challenge, None)).await.expect("signed in");
        assert_eq!(a.sign_in_code(challenge.reveal(), "000000").await.err(), Some(Refused::Expired), "the sign-in is done");

        clock.advance(Duration::from_hours(3));
        let token = signed.token.reveal();
        assert_eq!(a.passkey_options(token).await.err().map(|_| ()), Some(()), "sudo mode has lapsed");
        let options = a.passkey_challenge(Asker::Session(token)).await.expect("challenge");
        a.sudo_passkey(token, &auth.get(&options.challenge, None)).await.expect("sudo");
        a.passkey_options(token).await.expect("in sudo mode");
    }

    #[tokio::test]
    async fn another_accounts_passkey_or_a_cloned_one_is_refused() {
        let (a, _, _) = accounts();
        let ada = session(&a, "ada@example.com").await;
        let bob = session(&a, "bob@example.com").await;
        let mut adas = add(&a, &ada, true).await;
        add(&a, &bob, true).await;
        let options = a.passkey_challenge(Asker::Session(&bob)).await.expect("challenge");
        assert_eq!(a.sudo_passkey(&bob, &adas.get(&options.challenge, None)).await.err(), Some(Refused::Passkey));

        let options = a.passkey_challenge(Asker::Network(NET)).await.expect("challenge");
        a.passkey_sign_in(&adas.get(&options.challenge, None)).await.expect("signed in");
        adas.counter = 0;
        let options = a.passkey_challenge(Asker::Network(NET)).await.expect("challenge");
        assert_eq!(a.passkey_sign_in(&adas.get(&options.challenge, None)).await.err(), Some(Refused::Passkey), "the counter went back");
    }

    #[tokio::test]
    async fn without_a_public_address_there_are_no_passkeys() {
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let a = Accounts::new(Arc::new(MemStore::new()), Arc::new(Fake::default()), policy).expect("accounts");
        let s = session(&a, "ada@example.com").await;
        assert_eq!(a.passkey_options(&s).await.err(), Some(Refused::NoPasskeys));
        assert_eq!(a.passkey_challenge(Asker::Network(NET)).await.err(), Some(Refused::NoPasskeys));
    }

    #[tokio::test]
    async fn a_challenge_lapses() {
        let (a, _, clock) = accounts();
        let s = session(&a, "ada@example.com").await;
        let mut auth = add(&a, &s, false).await;
        let options = a.passkey_challenge(Asker::Network(NET)).await.expect("challenge");
        clock.advance(Duration::from_mins(6));
        assert_eq!(a.passkey_sign_in(&auth.get(&options.challenge, None)).await.err(), Some(Refused::Passkey));
    }
}
