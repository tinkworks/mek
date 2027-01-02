//! Sign-up, sign-in, the signed-in account and sign-out (docs/accounts.md).
//!
//! - **No probing for accounts.** A sign-up for an address that has an account answers as one that
//!   made it; a sign-in says only that the address or the password is wrong, after the same Argon2id
//!   work either way.
//! - **Rate limits** per network, and for sign-in per address too ([`Policy`]). A refused try isn't
//!   counted, and a sign-in that succeeds gives its tries back.
//! - **Hashing** runs off the async workers, at most [`Policy::hashing_at_once`] at a time, so a burst
//!   of sign-ins slows sign-ins, never the rest of mek.
//! - **A session** lasts [`Policy::idle`] unused and [`Policy::lifetime`] in all; its last use is
//!   written at most once per [`Policy::seen_every`].
#![deny(clippy::arithmetic_side_effects)]

use crate::address::Email;
use crate::breach::Breaches;
use crate::limit::{Limits, Rate};
use crate::mail::{Letters, Mail, Mailer};
use crate::password::{self, Cost, Hash, PARAMS, Weak};
use crate::seal::SealKey;
use crate::store::{Account, Challenge, EventKind, MailToken, Purpose, Session, Store, StoreError};
use crate::token::{self, Token};
use mek_core::clock::SharedClock;
use mek_ux::term::Term;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// The limits and lifetimes. [`Policy::default`] is what mek serves.
#[derive(Clone, Debug)]
pub struct Policy {
    pub idle: Duration,
    pub lifetime: Duration,
    pub seen_every: Duration,
    pub sign_in_per_network: Rate,
    pub sign_in_per_address: Rate,
    pub sign_up_per_network: Rate,
    /// Keys each rate limit keeps in memory.
    pub max_keys: usize,
    pub hashing_at_once: usize,
    pub cost: Cost,
    /// Second-factor codes per account: a 6-digit code is guessable, so few.
    pub code_per_account: Rate,
    /// How long a sign-in waits for its second factor.
    pub challenge_life: Duration,
    /// How long sudo mode lasts after the person proves it is them.
    pub sudo_for: Duration,
    /// How long a link that verifies an address works.
    pub verify_life: Duration,
    /// How long a link that resets a password works.
    pub reset_life: Duration,
    /// Mail mek sends an address on request (a link, or the notice of a second sign-up), so no one
    /// floods a stranger's mailbox through mek.
    pub mail_per_address: Rate,
    /// Password resets asked from one network.
    pub reset_per_network: Rate,
    /// New passwords tried with an account's reset links: each asks another service about it.
    pub reset_tries_per_account: Rate,
    /// How long a passkey challenge can be answered.
    pub passkey_life: Duration,
    /// Passkey sign-ins started from one network.
    pub passkey_per_network: Rate,
    /// Passkeys one account may have.
    pub max_passkeys: usize,
    /// How long the security log keeps an entry, and how long a browser stays known: a sign-in from one
    /// not seen in this time mails the owner.
    pub log_keep: Duration,
    /// How long a command line's sign-in waits for its person (RFC 8628's `expires_in`).
    pub device_life: Duration,
    /// How often the command line may ask whether it was approved (`interval`).
    pub device_interval: Duration,
    /// Command line sign-ins started per network.
    pub device_per_network: Rate,
    /// Codes looked up or decided on, per account: a guess at someone else's code is one of these.
    pub device_per_account: Rate,
}

const DAY: Duration = Duration::from_hours(24);

impl Default for Policy {
    fn default() -> Self {
        Policy {
            idle: DAY.saturating_mul(14),
            lifetime: DAY.saturating_mul(90),
            seen_every: Duration::from_secs(60),
            sign_in_per_network: Rate { burst: 20, every: Duration::from_secs(30) },
            sign_in_per_address: Rate { burst: 10, every: Duration::from_mins(5) },
            sign_up_per_network: Rate { burst: 5, every: Duration::from_mins(10) },
            max_keys: 100_000,
            hashing_at_once: 4,
            cost: PARAMS,
            code_per_account: Rate { burst: 5, every: Duration::from_mins(1) },
            challenge_life: Duration::from_mins(5),
            sudo_for: Duration::from_hours(2),
            verify_life: DAY,
            reset_life: Duration::from_hours(1),
            mail_per_address: Rate { burst: 3, every: Duration::from_mins(20) },
            reset_per_network: Rate { burst: 5, every: Duration::from_mins(10) },
            reset_tries_per_account: Rate { burst: 10, every: Duration::from_mins(1) },
            passkey_life: Duration::from_mins(5),
            passkey_per_network: Rate { burst: 20, every: Duration::from_secs(30) },
            max_passkeys: 20,
            log_keep: DAY.saturating_mul(90),
            device_life: Duration::from_mins(15),
            device_interval: Duration::from_secs(5),
            device_per_network: Rate { burst: 5, every: Duration::from_mins(2) },
            device_per_account: Rate { burst: 10, every: Duration::from_mins(1) },
        }
    }
}

/// Why a request was refused. Each says no more than the person may know.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error(transparent)]
    Address(#[from] crate::address::NotAnAddress),
    #[error(transparent)]
    Weak(#[from] Weak),
    /// The address has no account, or the password is not its own: never which.
    #[error("the email address or the password is wrong")]
    Wrong,
    #[error("too many tries; try again in {} seconds", .0.as_secs())]
    Slow(Duration),
    /// A second-factor code that is wrong, or was used.
    #[error("the code is wrong, or was already used")]
    Code,
    /// The second step of a sign-in came too late, or without its first.
    #[error("sign in again: the code came too late")]
    Expired,
    #[error("sign in first")]
    SignedOut,
    /// A change that needs the person to prove it is them again.
    #[error("confirm your password or a code first")]
    Sudo,
    #[error("two-factor is off")]
    NotOn,
    /// A mailed link that isn't one, was used, or is too old.
    #[error("the link is wrong, used or too old: ask for a new one")]
    Link,
    /// A passkey that isn't this account's, didn't verify, or answered a challenge mek didn't ask.
    #[error("the passkey didn't work: try again")]
    Passkey,
    /// The server doesn't know its public address, which passkeys are bound to.
    #[error("passkeys aren't available on this server")]
    NoPasskeys,
    /// The account has as many passkeys as it may.
    #[error("remove a passkey first: an account has at most {0}")]
    TooManyPasskeys(usize),
    /// What was typed to confirm a change isn't what it asked for.
    #[error("type the account's email address to confirm")]
    Confirm,
    /// The server has no `MEK_ACCOUNTS_KEY`, so it can't keep an authenticator app's secret.
    #[error("two-factor isn't available on this server")]
    NoKey,
    /// The store or the system failed; the text is for the log, never for the person.
    #[error("{0}")]
    Failed(String),
}

impl From<StoreError> for Refused {
    fn from(e: StoreError) -> Self {
        match e {
            // Whoever asked proved who they are before the password was reset.
            StoreError::Superseded => Refused::SignedOut,
            e => Refused::Failed(e.to_string()),
        }
    }
}

/// What a right password leads to.
#[derive(Debug)]
#[expect(clippy::large_enum_variant, reason = "one per sign-in, moved once, never stored")]
pub enum SignIn {
    /// A session.
    Done(SignedIn),
    /// The account has two-factor on: a challenge to hand the person, which a code turns into a session.
    Code { challenge: Token },
}

/// A new session: its token, to hand the person once, and the account.
#[derive(Debug)]
pub struct SignedIn {
    pub token: Token,
    pub account: Account,
    pub session: Session,
}

/// What a network is, as the limits key it: an IPv4 address, or an IPv6 address's /64, which one
/// person usually holds all of.
pub fn network(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.to_string();
            }
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
    }
}

/// Accounts and their sessions.
pub struct Accounts {
    pub(crate) store: Arc<dyn Store>,
    clock: SharedClock,
    pub(crate) policy: Policy,
    dummy: Hash,
    hashing: Semaphore,
    sign_in_network: Limits,
    pub(crate) sign_in_address: Limits,
    sign_up_network: Limits,
    pub(crate) codes: Limits,
    pub(crate) seal: Option<SealKey>,
    pub(crate) post: Option<Post>,
    pub(crate) mails: Limits,
    pub(crate) reset_network: Limits,
    pub(crate) reset_account: Limits,
    pub(crate) passkey_network: Limits,
    pub(crate) device_network: Limits,
    pub(crate) device_polls: Limits,
    pub(crate) device_account: Limits,
    pub(crate) rp: Option<crate::webauthn::RelyingParty>,
    pub(crate) breaches: Option<Arc<dyn Breaches>>,
}

/// What sends the letters, in the background.
#[derive(Clone)]
pub(crate) struct Post {
    pub(crate) mailer: Arc<dyn Mailer>,
    pub(crate) letters: Letters,
}

impl Post {
    /// Sends a mail without waiting for it; a failure is logged, without the mail.
    pub(crate) fn send(&self, mail: Mail) {
        let sending = self.mailer.send(mail);
        tokio::spawn(async move {
            if let Err(error) = sending.await {
                tracing::warn!(%error, "a mail to a person wasn't sent");
            }
        });
    }
}

impl Accounts {
    /// Makes the dummy hash, a few tens of milliseconds of one core at mek's cost.
    pub fn new(store: Arc<dyn Store>, clock: SharedClock, policy: Policy) -> Result<Self, Refused> {
        let dummy = password::dummy(policy.cost).map_err(|e| Refused::Failed(e.to_string()))?;
        let limits = |rate| Limits::new(rate, policy.max_keys, clock.clone());
        Ok(Accounts {
            sign_in_network: limits(policy.sign_in_per_network),
            sign_in_address: limits(policy.sign_in_per_address),
            sign_up_network: limits(policy.sign_up_per_network),
            codes: limits(policy.code_per_account),
            mails: limits(policy.mail_per_address),
            reset_network: limits(policy.reset_per_network),
            reset_account: limits(policy.reset_tries_per_account),
            passkey_network: limits(policy.passkey_per_network),
            device_network: limits(policy.device_per_network),
            device_polls: limits(Rate { burst: 1, every: policy.device_interval }),
            device_account: limits(policy.device_per_account),
            rp: None,
            breaches: None,
            seal: None,
            post: None,
            hashing: Semaphore::new(policy.hashing_at_once.max(1)),
            store,
            clock,
            policy,
            dummy,
        })
    }

    /// With the key that seals authenticator apps' secrets: two-factor can be turned on.
    #[must_use]
    pub fn with_seal(mut self, key: SealKey) -> Self {
        self.seal = Some(key);
        self
    }

    /// With what sends mail, and mek's address for the links in it (`https://mek.example`).
    #[must_use]
    pub fn with_mail(mut self, mailer: Arc<dyn Mailer>, base: &str) -> Self {
        self.post = Some(Post { mailer, letters: Letters::new(base) });
        self
    }

    /// With mek's public address, which passkeys are bound to.
    #[must_use]
    pub fn with_relying_party(mut self, rp: crate::webauthn::RelyingParty) -> Self {
        self.rp = Some(rp);
        self
    }

    /// With what lists breached passwords: a new password found there is refused.
    #[must_use]
    pub fn with_breaches(mut self, breaches: Arc<dyn Breaches>) -> Self {
        self.breaches = Some(breaches);
        self
    }

    /// Sends the letter `write` makes, if mek sends mail.
    pub(crate) fn notify(&self, write: impl FnOnce(&Letters) -> Mail) {
        if let Some(post) = &self.post {
            post.send(write(&post.letters));
        }
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub(crate) fn now_ms(&self) -> u64 {
        u64::try_from(self.clock.unix().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn now_secs(&self) -> u64 {
        self.clock.unix().as_secs()
    }

    pub(crate) async fn off_workers<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> Result<T, Refused> {
        let _permit = self.hashing.acquire().await.map_err(|e| Refused::Failed(e.to_string()))?;
        tokio::task::spawn_blocking(work).await.map_err(|e| Refused::Failed(e.to_string()))
    }

    /// Makes an account, unverified, and mails the link that verifies it. If the address has one, answers
    /// the same and changes nothing, and its owner hears of it by mail.
    pub async fn sign_up(&self, email: &str, password: &str, network: &str) -> Result<(), Refused> {
        self.sign_up_with(email, password, network, None).await
    }

    /// [`Accounts::sign_up`], with the answer to the sign-up's question: what the person calls a
    /// proposed change. It is kept only on an account this makes; a taken address changes nothing.
    pub async fn sign_up_with(&self, email: &str, password: &str, network: &str, term: Option<Term>) -> Result<(), Refused> {
        self.sign_up_network.take(network).map_err(Refused::Slow)?;
        let checked =
            Email::parse(email).map_err(Refused::from).and_then(|e| password::check(password, &e).map(|()| e).map_err(Refused::from));
        let email = match checked {
            Ok(email) => email,
            Err(refused) => {
                // A typo costs no try: nothing was hashed.
                self.sign_up_network.give_back(network);
                return Err(refused);
            }
        };
        // Before the address is looked up, so it says nothing of an account. It keeps the try: another service was asked.
        self.not_breached(password).await?;
        let (cost, typed) = (self.policy.cost, password.to_owned());
        let hash = self.off_workers(move || password::hash_with(cost, &typed)).await?.map_err(|e| Refused::Failed(e.to_string()))?;
        let account = Account {
            id: token::id().map_err(|e| Refused::Failed(e.to_string()))?,
            email,
            password: hash,
            created_ms: self.now_ms(),
            verified_ms: None,
            generation: 0,
        };
        // Both answers mail the address once, under the same limit, so neither says which it was.
        let mail = self.mails.take(account.email.as_str()).is_ok();
        let made = self.store.create(&account).await;
        // A preference: if it isn't kept, the app asks again after sign-in, and the account still
        // gets its verification mail.
        if made.is_ok()
            && let Some(term) = term
            && let Err(e) = self.store.set_term(&account.id, term).await
        {
            tracing::warn!(account = %account.id, error = %e, "the sign-up's term wasn't kept");
        }
        match made {
            Ok(()) if mail => self.mail_verify(&account).await,
            Err(StoreError::Taken) if mail => {
                self.notify(|l| l.sign_up_again(&account.email));
                Ok(())
            }
            Ok(()) | Err(StoreError::Taken) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Mails a new link that verifies the account's address.
    pub(crate) async fn mail_verify(&self, account: &Account) -> Result<(), Refused> {
        let Some(post) = &self.post else { return Ok(()) };
        let link = Token::new().map_err(|e| Refused::Failed(e.to_string()))?;
        let kept = MailToken { digest: link.digest(), account: account.id.clone(), purpose: Purpose::Verify, created_ms: self.now_ms() };
        self.store.mail_token(&kept).await?;
        post.send(post.letters.verify(&account.email, link.reveal(), self.policy.verify_life.as_secs() / 3600));
        Ok(())
    }

    /// Checks an address and a password, and starts a session, or with two-factor on a challenge for
    /// the code.
    pub async fn sign_in(&self, email: &str, password: &str, network: &str) -> Result<SignIn, Refused> {
        self.sign_in_network.take(network).map_err(Refused::Slow)?;
        let Ok(email) = Email::parse(email) else { return Err(Refused::Wrong) };
        if let Err(wait) = self.sign_in_address.take(email.as_str()) {
            self.sign_in_network.give_back(network);
            return Err(Refused::Slow(wait));
        }
        let account = self.store.by_email(&email).await?;
        let hash = account.as_ref().map_or_else(|| self.dummy.clone(), |a| a.password.clone());
        let typed = password.to_owned();
        let right = self.off_workers(move || password::verify(&hash, &typed)).await?;
        let owner = account.as_ref().map(|a| a.id.clone());
        let Some(account) = account.filter(|_| right) else {
            if let Some(owner) = owner {
                // After the answer, so its timing doesn't say the account exists.
                self.record_later(&owner, EventKind::SignInFailed, Some(network));
            }
            return Err(Refused::Wrong);
        };
        self.sign_in_network.give_back(network);
        self.sign_in_address.give_back(email.as_str());
        let account = self.upgrade(account, password).await;
        if self.store.totp(&account.id).await?.sealed.is_some() {
            let challenge = Token::new().map_err(|e| Refused::Failed(e.to_string()))?;
            let (id, generation) = (account.id.clone(), account.generation);
            let c = Challenge { digest: challenge.digest(), account: id, created_ms: self.now_ms(), generation };
            if let Err(e) = self.store.challenge(&c).await {
                return Err(if e == StoreError::Superseded { Refused::Wrong } else { e.into() });
            }
            return Ok(SignIn::Code { challenge });
        }
        let started = self.start(account).await;
        Ok(SignIn::Done(started.map_err(|e| if e == Refused::SignedOut { Refused::Wrong } else { e })?))
    }

    /// The account, if its password wasn't reset since `generation`, which a proof was read with.
    pub(crate) async fn account_at(&self, id: &str, generation: u64) -> Result<Option<Account>, Refused> {
        Ok(self.store.by_id(id).await?.filter(|a| a.generation == generation))
    }

    /// A new session for an account whose person just proved it is them: sudo mode starts with it. `account` was read
    /// before the proof or with it: [`Refused::SignedOut`] if its password was reset since.
    pub(crate) async fn start(&self, account: Account) -> Result<SignedIn, Refused> {
        self.start_as(account, false).await
    }

    /// A new session, a browser's or, with `cli`, the command line's, which never has sudo mode.
    pub(crate) async fn start_as(&self, account: Account, cli: bool) -> Result<SignedIn, Refused> {
        let token = Token::new().map_err(|e| Refused::Failed(e.to_string()))?;
        let now = self.now_ms();
        let session = Session {
            digest: token.session_digest(cli),
            account: account.id.clone(),
            created_ms: now,
            seen_ms: now,
            sudo_ms: (!cli).then_some(now),
            agent: None,
            network: None,
            cli,
            generation: account.generation,
        };
        self.store.start(&session).await?;
        Ok(SignedIn { token, account, session })
    }

    /// Checks a password for an account already known, under the sign-in limits per address.
    pub(crate) async fn password_is(&self, account: &Account, password: &str) -> Result<bool, Refused> {
        self.sign_in_address.take(account.email.as_str()).map_err(Refused::Slow)?;
        let (hash, typed) = (account.password.clone(), password.to_owned());
        let right = self.off_workers(move || password::verify(&hash, &typed)).await?;
        if right {
            self.sign_in_address.give_back(account.email.as_str());
        }
        Ok(right)
    }

    /// Keeps a hash at today's cost, now that the password is known to be right. A failure keeps the old
    /// one, which still verifies.
    async fn upgrade(&self, mut account: Account, password: &str) -> Account {
        if !account.password.outdated(self.policy.cost) {
            return account;
        }
        let (cost, typed) = (self.policy.cost, password.to_owned());
        if let Ok(Ok(hash)) = self.off_workers(move || password::hash_with(cost, &typed)).await
            && self.store.set_password(&account.id, &hash, account.generation).await.is_ok()
        {
            account.password = hash;
        }
        account
    }

    /// The account a token signs in, if its session is current. One that has lapsed is ended.
    pub async fn current(&self, token: &str) -> Result<Option<(Account, Session)>, Refused> {
        self.current_as(token, false).await
    }

    /// [`Accounts::current`] for a session of the command line's (`cli`) or a browser's: one of the other
    /// kind is no session here.
    pub(crate) async fn current_as(&self, token: &str, cli: bool) -> Result<Option<(Account, Session)>, Refused> {
        let Some(token) = Token::presented(token) else { return Ok(None) };
        let digest = token.session_digest(cli);
        let Some(mut session) = self.store.session(&digest).await?.filter(|s| s.cli == cli) else { return Ok(None) };
        let now = self.now_ms();
        let since = |at: u64| Duration::from_millis(now.saturating_sub(at));
        if since(session.seen_ms) > self.policy.idle || since(session.created_ms) > self.policy.lifetime {
            self.store.end(&digest).await?;
            return Ok(None);
        }
        let Some(account) = self.account_at(&session.account, session.generation).await? else {
            self.store.end(&digest).await?;
            return Ok(None);
        };
        if since(session.seen_ms) >= self.policy.seen_every {
            self.store.seen(&digest, now).await?;
            session.seen_ms = now;
        }
        Ok(Some((account, session)))
    }

    /// What the account calls a proposed change; `None` until its person picks.
    pub async fn term(&self, account: &Account) -> Result<Option<Term>, Refused> {
        Ok(self.store.term(&account.id).await?)
    }

    /// Keeps what the signed-in person calls a proposed change. A preference, not a security
    /// change: no sudo mode, no mail.
    pub async fn set_term(&self, token: &str, term: Term) -> Result<(), Refused> {
        let (account, _) = self.current(token).await?.ok_or(Refused::SignedOut)?;
        Ok(self.store.set_term(&account.id, term).await?)
    }

    /// Ends the session a token holds, if any.
    pub async fn sign_out(&self, token: &str) -> Result<(), Refused> {
        let Some(token) = Token::presented(token) else { return Ok(()) };
        if let Some(session) = self.store.session(&token.digest()).await? {
            self.store.end(&session.digest).await?;
            self.record(&session.account, EventKind::SignOut, session.network.as_deref(), session.agent.as_deref()).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;
    use mek_core::clock::Fake;

    const NET: &str = "192.0.2.1";
    const PASSWORD: &str = "correct horse battery";

    fn cheap() -> Policy {
        Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() }
    }

    /// The session of a sign-in that needs no code.
    async fn signed(a: &Accounts, email: &str, password: &str, net: &str) -> Result<SignedIn, Refused> {
        match a.sign_in(email, password, net).await? {
            SignIn::Done(s) => Ok(s),
            SignIn::Code { .. } => panic!("asked for a code"),
        }
    }

    fn accounts(policy: Policy) -> (Accounts, Arc<MemStore>, Fake) {
        let store = Arc::new(MemStore::new());
        let clock = Fake::default();
        (Accounts::new(store.clone(), Arc::new(clock.clone()), policy).expect("accounts"), store, clock)
    }

    #[tokio::test]
    async fn sign_up_then_sign_in_then_out() {
        let (a, store, _) = accounts(cheap());
        a.sign_up(" Ada@Example.com ", PASSWORD, NET).await.expect("sign up");
        let kept = store.by_email(&Email::parse("ada@example.com").expect("addr")).await.expect("store").expect("an account");
        assert_eq!(kept.verified_ms, None, "unverified until an email shows it");
        assert!(!kept.password.as_str().contains(PASSWORD));
        let signed = signed(&a, "ADA@example.com", PASSWORD, NET).await.expect("sign in");
        assert_eq!(signed.account.id, kept.id);
        assert_eq!(store.session(&signed.token.digest()).await.expect("store").map(|s| s.account), Some(kept.id.clone()));
        let (who, _) = a.current(signed.token.reveal()).await.expect("current").expect("signed in");
        assert_eq!(who.email.as_str(), "ada@example.com");
        a.sign_out(signed.token.reveal()).await.expect("sign out");
        assert!(a.current(signed.token.reveal()).await.expect("current").is_none());
    }

    /// The sign-up's question: the answer is kept on the account it made, changes after, and a
    /// sign-up for a taken address changes no one's.
    #[tokio::test]
    async fn the_term_picked_at_sign_up_is_kept_and_changed() {
        let (a, _, _) = accounts(cheap());
        a.sign_up_with("ada@example.com", PASSWORD, NET, Some(Term::PullRequest)).await.expect("sign up");
        let ada = signed(&a, "ada@example.com", PASSWORD, NET).await.expect("sign in");
        assert_eq!(a.term(&ada.account).await, Ok(Some(Term::PullRequest)));
        a.sign_up_with("ada@example.com", "another long passphrase", NET, Some(Term::ChangeRequest)).await.expect("answers the same");
        assert_eq!(a.term(&ada.account).await, Ok(Some(Term::PullRequest)), "a taken address changes nothing");
        a.set_term(ada.token.reveal(), Term::ChangeRequest).await.expect("settings");
        assert_eq!(a.term(&ada.account).await, Ok(Some(Term::ChangeRequest)));
        assert_eq!(a.set_term("not a session", Term::PullRequest).await, Err(Refused::SignedOut));
        a.sign_up("grace@example.com", PASSWORD, NET).await.expect("sign up");
        let grace = signed(&a, "grace@example.com", PASSWORD, NET).await.expect("sign in");
        assert_eq!(a.term(&grace.account).await, Ok(None), "not asked yet: the app asks");
    }

    #[tokio::test]
    async fn a_taken_address_answers_as_a_new_one_and_keeps_its_password() {
        let (a, _, _) = accounts(cheap());
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        assert_eq!(a.sign_up("ada@example.com", "another long passphrase", NET).await, Ok(()));
        assert_eq!(signed(&a, "ada@example.com", "another long passphrase", NET).await.err(), Some(Refused::Wrong));
        assert!(signed(&a, "ada@example.com", PASSWORD, NET).await.is_ok());
    }

    #[tokio::test]
    async fn a_wrong_password_and_an_unknown_address_answer_alike() {
        let (a, _, _) = accounts(cheap());
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        assert_eq!(signed(&a, "ada@example.com", "wrong horse battery", NET).await.err(), Some(Refused::Wrong));
        assert_eq!(signed(&a, "nobody@example.com", PASSWORD, NET).await.err(), Some(Refused::Wrong));
        assert_eq!(signed(&a, "not an address", PASSWORD, NET).await.err(), Some(Refused::Wrong));
    }

    #[tokio::test]
    async fn sign_up_says_what_is_wrong_with_the_form() {
        let (a, _, _) = accounts(cheap());
        assert_eq!(a.sign_up("ada", PASSWORD, NET).await, Err(Refused::Address(crate::address::NotAnAddress)));
        assert_eq!(a.sign_up("ada@example.com", "short", NET).await, Err(Refused::Weak(Weak::TooShort)));
        for _ in 0..10 {
            assert!(a.sign_up("ada", PASSWORD, NET).await.is_err());
        }
        assert_eq!(a.sign_up("ada@example.com", PASSWORD, NET).await, Ok(()), "typos cost no tries");
    }

    /// Only the first 5 digits of the SHA-1 are asked for; a taken address gets the same answer.
    #[tokio::test]
    async fn sign_up_refuses_a_breached_password() {
        let (a, store, _) = accounts(cheap());
        let breaches = Arc::new(crate::breach::tests::Fake::new(&["breached horse battery"]));
        let a = a.with_breaches(breaches.clone());
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        for email in ["ada@example.com", "grace@example.com"] {
            assert_eq!(a.sign_up(email, "breached horse battery", NET).await, Err(Refused::Weak(Weak::Breached)), "{email}");
        }
        assert!(store.by_email(&Email::parse("grace@example.com").expect("addr")).await.expect("store").is_none());
        assert_eq!(a.sign_up("ada@example.com", "short", NET).await, Err(Refused::Weak(Weak::TooShort)));
        let asked = mek_core::clock::lock(&breaches.asked).clone();
        assert_eq!(asked.len(), 3, "a password the rule refuses is never asked about");
        assert!(asked.iter().all(|p| p.len() == 5), "{asked:?}");
    }

    #[tokio::test]
    async fn a_password_that_cant_be_checked_is_allowed() {
        let (a, _, _) = accounts(cheap());
        let a = a.with_breaches(Arc::new(crate::breach::tests::Fake { down: true, ..crate::breach::tests::Fake::new(&[PASSWORD]) }));
        assert_eq!(a.sign_up("ada@example.com", PASSWORD, NET).await, Ok(()));
        assert!(signed(&a, "ada@example.com", PASSWORD, NET).await.is_ok());
    }

    #[tokio::test]
    async fn guessing_one_address_is_slowed_and_the_owner_still_gets_in_later() {
        let (a, _, clock) = accounts(cheap());
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        for i in 0..10 {
            let net = format!("198.51.100.{i}");
            assert_eq!(signed(&a, "ada@example.com", "guess guess guess", &net).await.err(), Some(Refused::Wrong));
        }
        assert!(matches!(signed(&a, "ada@example.com", PASSWORD, "203.0.113.9").await, Err(Refused::Slow(_))), "the address is slowed");
        assert!(signed(&a, "ada@example.com", PASSWORD, "203.0.113.9").await.is_err());
        clock.advance(Duration::from_mins(5));
        assert!(signed(&a, "ada@example.com", PASSWORD, "203.0.113.9").await.is_ok(), "one try back after five minutes");
    }

    #[tokio::test]
    async fn one_network_is_slowed_across_addresses() {
        let (a, _, _) = accounts(cheap());
        for i in 0..20 {
            assert_eq!(signed(&a, &format!("user{i}@example.com"), PASSWORD, NET).await.err(), Some(Refused::Wrong));
        }
        assert!(matches!(signed(&a, "user99@example.com", PASSWORD, NET).await, Err(Refused::Slow(_))));
        for _ in 0..5 {
            a.sign_up(&format!("new{}@example.com", 0), PASSWORD, "192.0.2.200").await.expect("sign up");
        }
        assert!(matches!(a.sign_up("new@example.com", PASSWORD, "192.0.2.200").await, Err(Refused::Slow(_))));
    }

    #[tokio::test]
    async fn successful_sign_ins_cost_no_tries() {
        let (a, _, _) = accounts(cheap());
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        for _ in 0..30 {
            signed(&a, "ada@example.com", PASSWORD, NET).await.expect("sign in");
        }
    }

    #[tokio::test]
    async fn a_session_lapses_idle_or_old() {
        let (a, store, clock) = accounts(cheap());
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let idle = signed(&a, "ada@example.com", PASSWORD, NET).await.expect("sign in");
        clock.advance(DAY.saturating_mul(14));
        assert!(a.current(idle.token.reveal()).await.expect("current").is_some(), "14 days to the second");
        clock.advance(DAY.saturating_mul(14).saturating_add(Duration::from_secs(1)));
        assert!(a.current(idle.token.reveal()).await.expect("current").is_none(), "used 14 days ago, and a second");
        assert!(store.session(&idle.token.digest()).await.expect("store").is_none(), "and ended");

        let used = signed(&a, "ada@example.com", PASSWORD, NET).await.expect("sign in");
        for _ in 0..9 {
            clock.advance(DAY.saturating_mul(10));
            assert!(a.current(used.token.reveal()).await.expect("current").is_some());
        }
        clock.advance(DAY);
        assert!(a.current(used.token.reveal()).await.expect("current").is_none(), "91 days in all");
    }

    #[tokio::test]
    async fn last_use_is_written_once_a_minute() {
        let (a, store, clock) = accounts(cheap());
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let s = signed(&a, "ada@example.com", PASSWORD, NET).await.expect("sign in");
        let seen = || async { store.session(&s.token.digest()).await.expect("store").map(|s| s.seen_ms) };
        let first = seen().await;
        clock.advance(Duration::from_secs(59));
        a.current(s.token.reveal()).await.expect("current");
        assert_eq!(seen().await, first);
        clock.advance(Duration::from_secs(1));
        a.current(s.token.reveal()).await.expect("current");
        assert_eq!(seen().await, first.map(|ms| ms.saturating_add(60_000)));
    }

    #[tokio::test]
    async fn an_outdated_hash_is_replaced_at_sign_in() {
        let (a, store, _) = accounts(cheap());
        let old = password::hash_with(Cost { memory_kib: 32, passes: 1, lanes: 1 }, PASSWORD).expect("hash");
        let email = Email::parse("ada@example.com").expect("addr");
        store
            .create(&Account {
                id: "old".into(),
                email: email.clone(),
                password: old.clone(),
                created_ms: 0,
                verified_ms: None,
                generation: 0,
            })
            .await
            .expect("create");
        signed(&a, "ada@example.com", PASSWORD, NET).await.expect("sign in");
        let now = store.by_id("old").await.expect("store").expect("account").password;
        assert_ne!(now, old);
        assert!(!now.outdated(cheap().cost));
        assert!(signed(&a, "ada@example.com", PASSWORD, NET).await.is_ok());
    }

    /// A sign-in that read the account, then waits to hash while the password is reset: no session, no challenge and not
    /// the old hash again.
    #[tokio::test]
    async fn a_sign_in_under_way_ends_with_a_reset() {
        for two_factor in [false, true] {
            let (a, store, _) = accounts(cheap());
            let old = password::hash_with(Cost { memory_kib: 32, passes: 1, lanes: 1 }, PASSWORD).expect("hash");
            let email = Email::parse("ada@example.com").expect("addr");
            let ada = Account { id: "a1".into(), email, password: old, created_ms: 0, verified_ms: None, generation: 0 };
            store.create(&ada).await.expect("create");
            if two_factor {
                store.enable_totp("a1", b"sealed", 1, 1, &[], 0).await.expect("enable");
            }
            let busy = a.hashing.acquire_many(4).await.expect("every permit");
            let mut signing = Box::pin(a.sign_in("ada@example.com", PASSWORD, NET));
            let polled = std::future::poll_fn(|cx| std::task::Poll::Ready(signing.as_mut().poll(cx).is_pending())).await;
            assert!(polled, "waiting to hash");
            let link = Token::new().expect("token").digest();
            let kept = MailToken { digest: link.clone(), account: "a1".into(), purpose: Purpose::Reset, created_ms: 0 };
            store.mail_token(&kept).await.expect("keep");
            let new = password::hash_with(cheap().cost, "a new and longer password").expect("hash");
            assert_eq!(store.reset("a1", &new, &link, 1).await, Ok(Some(0)));
            drop(busy);
            assert_eq!(signing.await.err(), Some(Refused::Wrong), "two-factor: {two_factor}");
            assert_eq!(store.sessions("a1").await, Ok(vec![]));
            assert_eq!(store.by_id("a1").await.expect("read").expect("there").password, new);
        }
    }

    #[tokio::test]
    async fn what_isnt_a_token_signs_no_one_in() {
        let (a, _, _) = accounts(cheap());
        for t in ["", "x", &"a".repeat(43)] {
            assert!(a.current(t).await.expect("current").is_none(), "{t}");
            a.sign_out(t).await.expect("sign out");
        }
    }

    #[test]
    fn networks() {
        assert_eq!(network("192.0.2.7".parse().expect("ip")), "192.0.2.7");
        assert_eq!(network("2001:db8:1:2:3:4:5:6".parse().expect("ip")), "2001:db8:1:2::/64");
        assert_eq!(network("::ffff:192.0.2.7".parse().expect("ip")), "192.0.2.7");
    }
}
