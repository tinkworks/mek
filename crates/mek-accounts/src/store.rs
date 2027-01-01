//! Where accounts and their sessions are kept: [`MemStore`], or Postgres with feature `postgres`
//! ([`PgStore`], migration `000014_accounts`). [`conformance`] is the contract both keep.
#![deny(clippy::arithmetic_side_effects)]

use crate::address::Email;
use crate::grants::{CliSession, Role, RoleChange, TenantRole, Written, account_name};
use crate::password::Hash;
use crate::token::Digest;
use crate::webauthn::PublicKey;
use mek_core::cache::BoxFut;
use mek_core::clock::lock;
use mek_ux::term::Term;
use std::collections::HashMap;
use std::sync::Mutex;

#[cfg(feature = "postgres")]
mod pg;
#[cfg(feature = "postgres")]
pub use pg::PgStore;

/// A person's account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub email: Email,
    pub password: Hash,
    pub created_ms: u64,
    /// When the address was shown to receive mail. `None` until then.
    pub verified_ms: Option<u64>,
    /// How many times its password was reset by a mailed link. What a person proved before the latest ([`Session`],
    /// [`Challenge`], an approval) has an earlier one, and a write that names it is [`StoreError::Superseded`].
    pub generation: u64,
}

/// A signed-in browser or device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    /// The token's digest; never the token.
    pub digest: Digest,
    pub account: String,
    pub created_ms: u64,
    /// When it was last used, to the minute (docs/accounts.md).
    pub seen_ms: u64,
    /// When its person last proved it was them, by password or second factor: sudo mode.
    pub sudo_ms: Option<u64>,
    /// The browser and system it signed in from, as a short label (`Firefox on macOS`).
    pub agent: Option<String>,
    /// The network it signed in from: an IPv4 address or an IPv6 /64.
    pub network: Option<String>,
    /// Whether the command line holds it (`mek auth login`), as a bearer token. A browser's cookie never
    /// carries one, so it can't change the account.
    pub cli: bool,
    /// The account's [`Account::generation`], read with the session: a reset ends every session.
    pub generation: u64,
}

/// Where a command line's sign-in stands (RFC 8628).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grant {
    Waiting,
    /// The account's person approved it, at this [`Account::generation`].
    Approved {
        account: String,
        generation: u64,
    },
    Denied,
}

/// A command line waiting for its person to approve it on mek's pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceGrant {
    /// The device code's digest; never the code.
    pub digest: Digest,
    /// What the person types: `XXXX-XXXX`.
    pub user_code: String,
    pub created_ms: u64,
    /// Where the command line asked from.
    pub network: String,
    pub agent: Option<String>,
    pub grant: Grant,
}

/// What the security log records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EventKind {
    SignIn,
    /// A wrong password for the account.
    SignInFailed,
    SignOut,
    /// A session ended from another, or every other ended.
    SessionEnded,
    Verified,
    PasswordChanged,
    TwoFactorOn,
    TwoFactorOff,
    RecoveryCodes,
    PasskeyAdded,
    PasskeyRemoved,
}

impl EventKind {
    const ALL: [EventKind; 11] = [
        EventKind::SignIn,
        EventKind::SignInFailed,
        EventKind::SignOut,
        EventKind::SessionEnded,
        EventKind::Verified,
        EventKind::PasswordChanged,
        EventKind::TwoFactorOn,
        EventKind::TwoFactorOff,
        EventKind::RecoveryCodes,
        EventKind::PasskeyAdded,
        EventKind::PasskeyRemoved,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::SignIn => "signin",
            EventKind::SignInFailed => "signin_failed",
            EventKind::SignOut => "signout",
            EventKind::SessionEnded => "session_ended",
            EventKind::Verified => "verified",
            EventKind::PasswordChanged => "password_changed",
            EventKind::TwoFactorOn => "two_factor_on",
            EventKind::TwoFactorOff => "two_factor_off",
            EventKind::RecoveryCodes => "recovery_codes",
            EventKind::PasskeyAdded => "passkey_added",
            EventKind::PasskeyRemoved => "passkey_removed",
        }
    }

    pub fn parse(s: &str) -> Option<EventKind> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// One entry of an account's security log. Wrong passwords in a row, with nothing else between them, are one entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub account: String,
    /// The last time.
    pub at_ms: u64,
    pub kind: EventKind,
    /// `None` for wrong passwords from several networks.
    pub network: Option<String>,
    pub agent: Option<String>,
    /// How many times, and the first of them.
    pub count: u64,
    pub first_ms: u64,
}

/// An account's authenticator app. Its secrets are sealed ([`crate::seal`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TotpState {
    /// The secret codes are checked against. `None`: two-factor is off.
    pub sealed: Option<Vec<u8>>,
    /// A secret shown to the person and not yet confirmed with a code.
    pub pending: Option<Vec<u8>>,
    /// The step of the last code accepted; no code of it or before is accepted again.
    pub last_step: Option<u64>,
    pub enabled_ms: Option<u64>,
}

/// A sign-in that passed the password and waits for the second factor. Its token is a short-lived
/// cookie; the store keeps the digest, and a challenge is taken once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Challenge {
    pub digest: Digest,
    pub account: String,
    pub created_ms: u64,
    /// The account's [`Account::generation`], read with the challenge: a reset ends every one.
    pub generation: u64,
}

/// What a link mailed to a person does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Purpose {
    /// Shows the address receives mail.
    Verify,
    /// Sets a new password.
    Reset,
}

impl Purpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Purpose::Verify => "verify",
            Purpose::Reset => "reset",
        }
    }
}

/// A link mailed to a person: the store keeps its token's digest, and a link is taken once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailToken {
    pub digest: Digest,
    pub account: String,
    pub purpose: Purpose,
    pub created_ms: u64,
}

/// A passkey: the key an authenticator made for mek, and what a sign-in with it last said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Passkey {
    /// The credential's id, in base64url: unique across accounts.
    pub id: String,
    pub account: String,
    pub key: PublicKey,
    /// The authenticator's signature counter; 0 if it keeps none.
    pub counter: u32,
    /// What its person calls it.
    pub name: String,
    pub created_ms: u64,
    pub used_ms: Option<u64>,
}

/// What a passkey challenge was issued for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ceremony {
    /// Adding a passkey.
    Register,
    /// Signing in with a passkey alone.
    SignIn,
    /// The second step of a sign-in with a password.
    Second,
    /// Sudo mode.
    Sudo,
}

impl Ceremony {
    pub fn as_str(self) -> &'static str {
        match self {
            Ceremony::Register => "register",
            Ceremony::SignIn => "signin",
            Ceremony::Second => "second",
            Ceremony::Sudo => "sudo",
        }
    }

    pub fn parse(s: &str) -> Option<Ceremony> {
        [Ceremony::Register, Ceremony::SignIn, Ceremony::Second, Ceremony::Sudo].into_iter().find(|c| c.as_str() == s)
    }
}

/// A WebAuthn challenge mek issued, by its SHA-256: taken once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasskeyChallenge {
    pub digest: Digest,
    /// The account it is for; `None` for a sign-in that names no one until the passkey does.
    pub account: Option<String>,
    pub ceremony: Ceremony,
    pub created_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// Another account has the address.
    #[error("the address has an account")]
    Taken,
    /// The account's password was reset after the proof the write goes by. Nothing was written.
    #[error("the account's password was reset meanwhile")]
    Superseded,
    #[error("accounts store: {0}")]
    Store(String),
}

/// Where accounts and sessions are kept. A session goes with its account.
///
/// A write that names a generation (its own argument, or its record's) is [`StoreError::Superseded`] unless it is the
/// account's: checked with the write, one at a time with [`Store::reset`].
pub trait Store: Send + Sync {
    /// Keeps a new account; [`StoreError::Taken`] if its address has one.
    fn create<'a>(&'a self, account: &'a Account) -> BoxFut<'a, Result<(), StoreError>>;

    fn by_email<'a>(&'a self, email: &'a Email) -> BoxFut<'a, Result<Option<Account>, StoreError>>;

    fn by_id<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Account>, StoreError>>;

    /// Replaces an account's password hash with a stronger one of the same password.
    fn set_password<'a>(&'a self, id: &'a str, hash: &'a Hash, generation: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// A password reset at `at_ms` by the mailed link `link`, all at once: the new hash, the address verified, the next
    /// generation, and every session, sign-in waiting for a code, passkey challenge, approved command line and reset link
    /// of the account gone, with the passkeys added before its address was verified. Answers how many passkeys went, or
    /// `None`, with nothing changed, if the link isn't there any more.
    fn reset<'a>(&'a self, id: &'a str, hash: &'a Hash, link: &'a Digest, at_ms: u64) -> BoxFut<'a, Result<Option<u64>, StoreError>>;

    fn start<'a>(&'a self, session: &'a Session) -> BoxFut<'a, Result<(), StoreError>>;

    fn session<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<Option<Session>, StoreError>>;

    /// Notes that a session was used at `at_ms`.
    fn seen<'a>(&'a self, digest: &'a Digest, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// Ends one session. Ending one that isn't there is no error.
    fn end<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<(), StoreError>>;

    /// Ends every session of an account but `keep`, as after a new password. Answers how many ended.
    fn end_all<'a>(&'a self, account: &'a str, keep: Option<&'a Digest>) -> BoxFut<'a, Result<u64, StoreError>>;

    /// Notes that a session's person proved it was them at `at_ms`.
    fn sudo<'a>(&'a self, digest: &'a Digest, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// The account's authenticator app; the default if it never had one.
    fn totp<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<TotpState, StoreError>>;

    /// Keeps a secret shown to the person, in place of any shown before. An active one stays.
    fn set_pending_totp<'a>(&'a self, account: &'a str, sealed: &'a [u8]) -> BoxFut<'a, Result<(), StoreError>>;

    /// Turns two-factor on with `sealed`, the confirmed secret, whose code was of `step`, and replaces
    /// the recovery codes with `recovery`, all at once. The pending secret goes.
    fn enable_totp<'a>(
        &'a self,
        account: &'a str,
        sealed: &'a [u8],
        step: u64,
        at_ms: u64,
        recovery: &'a [Digest],
        generation: u64,
    ) -> BoxFut<'a, Result<(), StoreError>>;

    /// Accepts a code's step if it is later than the last accepted, at once, so two sign-ins racing
    /// with one code can't both pass. Answers whether it was accepted.
    fn use_step<'a>(&'a self, account: &'a str, step: u64) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Turns two-factor off: the secrets and the recovery codes go.
    fn disable_two_factor<'a>(&'a self, account: &'a str, generation: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// Replaces the recovery codes.
    fn set_recovery<'a>(&'a self, account: &'a str, codes: &'a [Digest], generation: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// Uses a recovery code: answers whether it was one, and it is gone either way.
    fn use_recovery<'a>(&'a self, account: &'a str, code: &'a Digest) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Recovery codes not yet used.
    fn recovery_left<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<u64, StoreError>>;

    fn challenge<'a>(&'a self, challenge: &'a Challenge) -> BoxFut<'a, Result<(), StoreError>>;

    /// Takes a challenge: it is gone after this, whatever comes next.
    fn take_challenge<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<Option<Challenge>, StoreError>>;

    /// Notes that the account's address was shown to receive mail at `at_ms`; a later time changes nothing.
    fn set_verified<'a>(&'a self, id: &'a str, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    fn mail_token<'a>(&'a self, token: &'a MailToken) -> BoxFut<'a, Result<(), StoreError>>;

    /// A mailed link's token of `purpose`, left where it is.
    fn find_mail_token<'a>(&'a self, digest: &'a Digest, purpose: Purpose) -> BoxFut<'a, Result<Option<MailToken>, StoreError>>;

    /// Takes a mailed link's token of `purpose`: it is gone after this. One of another purpose stays.
    fn take_mail_token<'a>(&'a self, digest: &'a Digest, purpose: Purpose) -> BoxFut<'a, Result<Option<MailToken>, StoreError>>;

    /// Drops every link of `purpose` mailed for an account, as once one of them was used.
    fn drop_mail_tokens<'a>(&'a self, account: &'a str, purpose: Purpose) -> BoxFut<'a, Result<(), StoreError>>;

    /// What the account calls a proposed change; `None` until its person picks (migration
    /// `000018_account_term`).
    fn term<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<Option<Term>, StoreError>>;

    /// Keeps what the account calls a proposed change, in place of any picked before.
    fn set_term<'a>(&'a self, account: &'a str, term: Term) -> BoxFut<'a, Result<(), StoreError>>;

    /// Keeps a new passkey; [`StoreError::Taken`] if its credential id is kept already.
    fn add_passkey<'a>(&'a self, passkey: &'a Passkey, generation: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// An account's passkeys, oldest first.
    fn passkeys<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<Vec<Passkey>, StoreError>>;

    fn passkey<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Passkey>, StoreError>>;

    /// Removes an account's passkey; answers whether it had it.
    fn remove_passkey<'a>(&'a self, account: &'a str, id: &'a str) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Notes a sign-in with a passkey whose counter is now `counter`, at once, so two sign-ins racing with
    /// one counter can't both pass: only if it went forward, or stays 0 for one that keeps none.
    fn use_passkey<'a>(&'a self, id: &'a str, counter: u32, at_ms: u64) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Keeps a challenge, and drops those issued before `stale_before_ms`, which no one can use now.
    fn passkey_challenge<'a>(&'a self, challenge: &'a PasskeyChallenge, stale_before_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// Takes a challenge: it is gone after this.
    fn take_passkey_challenge<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<Option<PasskeyChallenge>, StoreError>>;

    /// An account's sessions, newest first.
    fn sessions<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<Vec<Session>, StoreError>>;

    /// Notes where a session signed in from.
    fn describe<'a>(&'a self, digest: &'a Digest, agent: &'a str, network: &'a str) -> BoxFut<'a, Result<(), StoreError>>;

    /// Adds to the security log, one time (`count` and `first_ms` aren't read): a wrong password joins the account's
    /// latest entry if that is one too. Drops the account's entries from before `stale_before_ms`.
    fn log<'a>(&'a self, event: &'a Event, stale_before_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// The account's latest `limit` entries, newest first.
    fn events<'a>(&'a self, account: &'a str, limit: u32) -> BoxFut<'a, Result<Vec<Event>, StoreError>>;

    /// Whether the account signed in from `agent` since `since_ms`.
    fn known_agent<'a>(&'a self, account: &'a str, agent: &'a str, since_ms: u64) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Keeps a command line's new sign-in, and drops those from before `stale_before_ms`. `Taken` if a
    /// live one has the same user code.
    fn device_start<'a>(&'a self, grant: &'a DeviceGrant, stale_before_ms: u64) -> BoxFut<'a, Result<(), StoreError>>;

    /// The live sign-in a user code names.
    fn device_by_code<'a>(&'a self, user_code: &'a str, stale_before_ms: u64) -> BoxFut<'a, Result<Option<DeviceGrant>, StoreError>>;

    /// Approves or denies a waiting sign-in. Answers whether one was waiting.
    fn device_decide<'a>(&'a self, user_code: &'a str, grant: &'a Grant, stale_before_ms: u64) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Where the sign-in a device code names stands. A decided one is taken: the next ask finds nothing.
    fn device_poll<'a>(&'a self, digest: &'a Digest, stale_before_ms: u64) -> BoxFut<'a, Result<Option<DeviceGrant>, StoreError>>;

    /// The account's role in a tenant; `None` until it is given one (migration `000036_account_grants`).
    fn role<'a>(&'a self, account: &'a str, tenant: &'a str) -> BoxFut<'a, Result<Option<Role>, StoreError>>;

    /// Whether the account has a role in any tenant.
    fn has_role<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<bool, StoreError>>;

    /// Gives a role, in place of the account's own in that tenant, and logs it, at once. For `by`, in the same
    /// transaction, that session has to be there and its account an admin of the tenant: a request can wait for its body
    /// after the server checked it. Changes in one tenant run one at a time.
    fn give_role<'a>(&'a self, given: &'a TenantRole, by: Option<&'a CliSession>) -> BoxFut<'a, Result<Written, StoreError>>;

    /// Takes `change.account`'s role away and logs it, checked as [`Store::give_role`] is. `change.role` is `None`.
    fn take_role<'a>(
        &'a self,
        tenant: &'a str,
        change: &'a RoleChange,
        by: Option<&'a CliSession>,
    ) -> BoxFut<'a, Result<Written, StoreError>>;

    /// Who has a role in a tenant, by account id.
    fn roles_in<'a>(&'a self, tenant: &'a str) -> BoxFut<'a, Result<Vec<TenantRole>, StoreError>>;

    /// The tenant's latest `limit` changes of a role, newest first. They outlive the accounts they name.
    fn role_log<'a>(&'a self, tenant: &'a str, limit: u32) -> BoxFut<'a, Result<Vec<RoleChange>, StoreError>>;

    /// Deletes an account and everything kept for it; the log says at `at_ms` that it gave up each role it had.
    /// Answers whether it was there.
    fn delete_account<'a>(&'a self, id: &'a str, at_ms: u64) -> BoxFut<'a, Result<bool, StoreError>>;
}

/// Accounts in memory, for tests and a server without a database: lost on a restart.
#[derive(Default)]
pub struct MemStore {
    inner: Mutex<Mem>,
}

#[derive(Default)]
struct Mem {
    accounts: HashMap<String, Account>,
    sessions: HashMap<Digest, Session>,
    totp: HashMap<String, TotpState>,
    recovery: HashMap<String, Vec<Digest>>,
    challenges: HashMap<Digest, Challenge>,
    mail_tokens: HashMap<Digest, MailToken>,
    terms: HashMap<String, Term>,
    passkeys: Vec<Passkey>,
    passkey_challenges: HashMap<Digest, PasskeyChallenge>,
    events: Vec<Event>,
    devices: HashMap<Digest, DeviceGrant>,
    roles: Vec<TenantRole>,
    /// By tenant, oldest first.
    role_log: Vec<(String, RoleChange)>,
}

impl Mem {
    /// Whether `generation` is still the account's.
    fn still(&self, account: &str, generation: u64) -> Result<(), StoreError> {
        match self.accounts.get(account) {
            None => Err(StoreError::Store(format!("no account {account}"))),
            Some(a) if a.generation != generation => Err(StoreError::Superseded),
            Some(_) => Ok(()),
        }
    }

    /// Whether the session is there and its account an admin of `tenant`.
    fn is_admin(&self, by: &CliSession, tenant: &str) -> bool {
        self.sessions.get(&by.session).is_some_and(|s| s.account == by.account)
            && self.roles.iter().any(|r| r.account == by.account && r.tenant == tenant && r.role == Role::Admin)
    }
}

impl MemStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Store for MemStore {
    fn create<'a>(&'a self, account: &'a Account) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            if m.accounts.values().any(|a| a.email == account.email) || m.accounts.contains_key(&account.id) {
                return Err(StoreError::Taken);
            }
            m.accounts.insert(account.id.clone(), account.clone());
            Ok(())
        })
    }

    fn by_email<'a>(&'a self, email: &'a Email) -> BoxFut<'a, Result<Option<Account>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).accounts.values().find(|a| &a.email == email).cloned()) })
    }

    fn by_id<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Account>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).accounts.get(id).cloned()) })
    }

    fn set_password<'a>(&'a self, id: &'a str, hash: &'a Hash, generation: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            m.still(id, generation)?;
            if let Some(a) = m.accounts.get_mut(id) {
                a.password = hash.clone();
            }
            Ok(())
        })
    }

    fn reset<'a>(&'a self, id: &'a str, hash: &'a Hash, link: &'a Digest, at_ms: u64) -> BoxFut<'a, Result<Option<u64>, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            if !m.mail_tokens.get(link).is_some_and(|t| t.account == id && t.purpose == Purpose::Reset) {
                return Ok(None);
            }
            let Some(a) = m.accounts.get_mut(id) else { return Ok(None) };
            a.generation = a.generation.saturating_add(1);
            a.password = hash.clone();
            let verified = a.verified_ms.map_or(at_ms, |was| was.min(at_ms));
            a.verified_ms = Some(verified);
            m.sessions.retain(|_, s| s.account != id);
            m.challenges.retain(|_, c| c.account != id);
            m.passkey_challenges.retain(|_, c| c.account.as_deref() != Some(id));
            m.devices.retain(|_, d| !matches!(&d.grant, Grant::Approved { account, .. } if account == id));
            m.mail_tokens.retain(|_, t| t.account != id || t.purpose != Purpose::Reset);
            let before = m.passkeys.len();
            m.passkeys.retain(|p| p.account != id || p.created_ms > verified);
            Ok(Some(u64::try_from(before.saturating_sub(m.passkeys.len())).unwrap_or(u64::MAX)))
        })
    }

    fn start<'a>(&'a self, session: &'a Session) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            m.still(&session.account, session.generation)?;
            m.sessions.insert(session.digest.clone(), session.clone());
            Ok(())
        })
    }

    fn session<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<Option<Session>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).sessions.get(digest).cloned()) })
    }

    fn seen<'a>(&'a self, digest: &'a Digest, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if let Some(s) = lock(&self.inner).sessions.get_mut(digest) {
                s.seen_ms = s.seen_ms.max(at_ms);
            }
            Ok(())
        })
    }

    fn end<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            lock(&self.inner).sessions.remove(digest);
            Ok(())
        })
    }

    fn end_all<'a>(&'a self, account: &'a str, keep: Option<&'a Digest>) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            let before = m.sessions.len();
            m.sessions.retain(|d, s| s.account != account || Some(d) == keep);
            Ok(u64::try_from(before.saturating_sub(m.sessions.len())).unwrap_or(u64::MAX))
        })
    }

    fn sudo<'a>(&'a self, digest: &'a Digest, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if let Some(s) = lock(&self.inner).sessions.get_mut(digest) {
                s.sudo_ms = Some(at_ms);
            }
            Ok(())
        })
    }

    fn totp<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<TotpState, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).totp.get(account).cloned().unwrap_or_default()) })
    }

    fn set_pending_totp<'a>(&'a self, account: &'a str, sealed: &'a [u8]) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            lock(&self.inner).totp.entry(account.to_owned()).or_default().pending = Some(sealed.to_vec());
            Ok(())
        })
    }

    fn enable_totp<'a>(
        &'a self,
        account: &'a str,
        sealed: &'a [u8],
        step: u64,
        at_ms: u64,
        recovery: &'a [Digest],
        generation: u64,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            m.still(account, generation)?;
            m.totp.insert(
                account.to_owned(),
                TotpState { sealed: Some(sealed.to_vec()), pending: None, last_step: Some(step), enabled_ms: Some(at_ms) },
            );
            m.recovery.insert(account.to_owned(), recovery.to_vec());
            Ok(())
        })
    }

    fn use_step<'a>(&'a self, account: &'a str, step: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            let Some(t) = m.totp.get_mut(account).filter(|t| t.sealed.is_some()) else { return Ok(false) };
            if t.last_step.is_some_and(|last| last >= step) {
                return Ok(false);
            }
            t.last_step = Some(step);
            Ok(true)
        })
    }

    fn disable_two_factor<'a>(&'a self, account: &'a str, generation: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            m.still(account, generation)?;
            m.totp.remove(account);
            m.recovery.remove(account);
            Ok(())
        })
    }

    fn set_recovery<'a>(&'a self, account: &'a str, codes: &'a [Digest], generation: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            m.still(account, generation)?;
            m.recovery.insert(account.to_owned(), codes.to_vec());
            Ok(())
        })
    }

    fn use_recovery<'a>(&'a self, account: &'a str, code: &'a Digest) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            let Some(codes) = m.recovery.get_mut(account) else { return Ok(false) };
            let before = codes.len();
            codes.retain(|c| c != code);
            Ok(codes.len() < before)
        })
    }

    fn recovery_left<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).recovery.get(account).map_or(0, |c| u64::try_from(c.len()).unwrap_or(u64::MAX))) })
    }

    fn challenge<'a>(&'a self, challenge: &'a Challenge) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            m.still(&challenge.account, challenge.generation)?;
            m.challenges.insert(challenge.digest.clone(), challenge.clone());
            Ok(())
        })
    }

    fn take_challenge<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<Option<Challenge>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).challenges.remove(digest)) })
    }

    fn set_verified<'a>(&'a self, id: &'a str, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if let Some(a) = lock(&self.inner).accounts.get_mut(id) {
                a.verified_ms = Some(a.verified_ms.map_or(at_ms, |was| was.min(at_ms)));
            }
            Ok(())
        })
    }

    fn mail_token<'a>(&'a self, token: &'a MailToken) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            if !m.accounts.contains_key(&token.account) {
                return Err(StoreError::Store(format!("no account {}", token.account)));
            }
            m.mail_tokens.insert(token.digest.clone(), token.clone());
            Ok(())
        })
    }

    fn find_mail_token<'a>(&'a self, digest: &'a Digest, purpose: Purpose) -> BoxFut<'a, Result<Option<MailToken>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).mail_tokens.get(digest).filter(|t| t.purpose == purpose).cloned()) })
    }

    fn take_mail_token<'a>(&'a self, digest: &'a Digest, purpose: Purpose) -> BoxFut<'a, Result<Option<MailToken>, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            if m.mail_tokens.get(digest).is_some_and(|t| t.purpose == purpose) { Ok(m.mail_tokens.remove(digest)) } else { Ok(None) }
        })
    }

    fn drop_mail_tokens<'a>(&'a self, account: &'a str, purpose: Purpose) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            lock(&self.inner).mail_tokens.retain(|_, t| t.account != account || t.purpose != purpose);
            Ok(())
        })
    }

    fn term<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<Option<Term>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).terms.get(account).copied()) })
    }

    fn set_term<'a>(&'a self, account: &'a str, term: Term) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            if !m.accounts.contains_key(account) {
                return Err(StoreError::Store(format!("no account {account}")));
            }
            m.terms.insert(account.to_owned(), term);
            Ok(())
        })
    }

    fn add_passkey<'a>(&'a self, passkey: &'a Passkey, generation: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            m.still(&passkey.account, generation)?;
            if m.passkeys.iter().any(|p| p.id == passkey.id) {
                return Err(StoreError::Taken);
            }
            m.passkeys.push(passkey.clone());
            Ok(())
        })
    }

    fn passkeys<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<Vec<Passkey>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).passkeys.iter().filter(|p| p.account == account).cloned().collect()) })
    }

    fn passkey<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Passkey>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).passkeys.iter().find(|p| p.id == id).cloned()) })
    }

    fn remove_passkey<'a>(&'a self, account: &'a str, id: &'a str) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            let before = m.passkeys.len();
            m.passkeys.retain(|p| p.account != account || p.id != id);
            Ok(m.passkeys.len() < before)
        })
    }

    fn use_passkey<'a>(&'a self, id: &'a str, counter: u32, at_ms: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            let Some(p) = m.passkeys.iter_mut().find(|p| p.id == id) else { return Ok(false) };
            if counter > p.counter || (counter == 0 && p.counter == 0) {
                p.counter = counter;
                p.used_ms = Some(at_ms);
                return Ok(true);
            }
            Ok(false)
        })
    }

    fn passkey_challenge<'a>(&'a self, challenge: &'a PasskeyChallenge, stale_before_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            m.passkey_challenges.retain(|_, c| c.created_ms >= stale_before_ms);
            m.passkey_challenges.insert(challenge.digest.clone(), challenge.clone());
            Ok(())
        })
    }

    fn take_passkey_challenge<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<Option<PasskeyChallenge>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).passkey_challenges.remove(digest)) })
    }

    fn sessions<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<Vec<Session>, StoreError>> {
        Box::pin(async move {
            let mut list: Vec<Session> = lock(&self.inner).sessions.values().filter(|s| s.account == account).cloned().collect();
            list.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then_with(|| a.digest.as_str().cmp(b.digest.as_str())));
            Ok(list)
        })
    }

    fn describe<'a>(&'a self, digest: &'a Digest, agent: &'a str, network: &'a str) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if let Some(s) = lock(&self.inner).sessions.get_mut(digest) {
                s.agent = Some(agent.to_owned());
                s.network = Some(network.to_owned());
            }
            Ok(())
        })
    }

    fn log<'a>(&'a self, event: &'a Event, stale_before_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            if !m.accounts.contains_key(&event.account) {
                return Err(StoreError::Store(format!("no account {}", event.account)));
            }
            m.events.retain(|e| e.account != event.account || e.at_ms >= stale_before_ms);
            // The last of the latest, as Postgres orders them.
            let latest = m.events.iter_mut().filter(|e| e.account == event.account).max_by_key(|e| e.at_ms);
            if let Some(e) = latest.filter(|e| e.kind == EventKind::SignInFailed && e.kind == event.kind) {
                e.count = e.count.saturating_add(1);
                e.first_ms = e.first_ms.min(event.at_ms);
                e.at_ms = e.at_ms.max(event.at_ms);
                if e.network != event.network {
                    e.network = None;
                }
            } else {
                m.events.push(Event { count: 1, first_ms: event.at_ms, ..event.clone() });
            }
            Ok(())
        })
    }

    fn events<'a>(&'a self, account: &'a str, limit: u32) -> BoxFut<'a, Result<Vec<Event>, StoreError>> {
        Box::pin(async move {
            let m = lock(&self.inner);
            let take = usize::try_from(limit).unwrap_or(usize::MAX);
            let mut list: Vec<Event> = m.events.iter().rev().filter(|e| e.account == account).cloned().collect();
            list.sort_by_key(|e| std::cmp::Reverse(e.at_ms));
            list.truncate(take);
            Ok(list)
        })
    }

    fn known_agent<'a>(&'a self, account: &'a str, agent: &'a str, since_ms: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            Ok(lock(&self.inner)
                .events
                .iter()
                .any(|e| e.account == account && e.kind == EventKind::SignIn && e.at_ms >= since_ms && e.agent.as_deref() == Some(agent)))
        })
    }

    fn device_start<'a>(&'a self, grant: &'a DeviceGrant, stale_before_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            m.devices.retain(|_, d| d.created_ms >= stale_before_ms);
            if m.devices.values().any(|d| d.user_code == grant.user_code) || m.devices.contains_key(&grant.digest) {
                return Err(StoreError::Taken);
            }
            m.devices.insert(grant.digest.clone(), grant.clone());
            Ok(())
        })
    }

    fn device_by_code<'a>(&'a self, user_code: &'a str, stale_before_ms: u64) -> BoxFut<'a, Result<Option<DeviceGrant>, StoreError>> {
        Box::pin(async move {
            Ok(lock(&self.inner).devices.values().find(|d| d.user_code == user_code && d.created_ms >= stale_before_ms).cloned())
        })
    }

    fn device_decide<'a>(&'a self, user_code: &'a str, grant: &'a Grant, stale_before_ms: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            if let Grant::Approved { account, generation } = grant {
                m.still(account, *generation)?;
            }
            let found =
                m.devices.values_mut().find(|d| d.user_code == user_code && d.created_ms >= stale_before_ms && d.grant == Grant::Waiting);
            Ok(found.map(|d| d.grant = grant.clone()).is_some())
        })
    }

    fn device_poll<'a>(&'a self, digest: &'a Digest, stale_before_ms: u64) -> BoxFut<'a, Result<Option<DeviceGrant>, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            let Some(found) = m.devices.get(digest).filter(|d| d.created_ms >= stale_before_ms).cloned() else { return Ok(None) };
            if found.grant != Grant::Waiting {
                m.devices.remove(digest);
            }
            Ok(Some(found))
        })
    }

    fn role<'a>(&'a self, account: &'a str, tenant: &'a str) -> BoxFut<'a, Result<Option<Role>, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).roles.iter().find(|r| r.account == account && r.tenant == tenant).map(|r| r.role)) })
    }

    fn has_role<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move { Ok(lock(&self.inner).roles.iter().any(|r| r.account == account)) })
    }

    fn give_role<'a>(&'a self, g: &'a TenantRole, by: Option<&'a CliSession>) -> BoxFut<'a, Result<Written, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            if by.is_some_and(|by| !m.is_admin(by, &g.tenant)) {
                return Ok(Written::NotAdmin);
            }
            if !m.accounts.contains_key(&g.account) {
                return Err(StoreError::Store(format!("no account {}", g.account)));
            }
            let mine = |r: &TenantRole| r.account == g.account && r.tenant == g.tenant;
            if m.roles.iter().any(|r| mine(r) && r.role == g.role) {
                return Ok(Written::Same);
            }
            m.roles.retain(|r| !mine(r));
            m.roles.push(g.clone());
            let change = RoleChange { account: g.account.clone(), role: Some(g.role), actor: g.actor.clone(), at_ms: g.at_ms };
            m.role_log.push((g.tenant.clone(), change));
            Ok(Written::Changed)
        })
    }

    fn take_role<'a>(
        &'a self,
        tenant: &'a str,
        change: &'a RoleChange,
        by: Option<&'a CliSession>,
    ) -> BoxFut<'a, Result<Written, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            if by.is_some_and(|by| !m.is_admin(by, tenant)) {
                return Ok(Written::NotAdmin);
            }
            let before = m.roles.len();
            m.roles.retain(|r| !(r.account == change.account && r.tenant == tenant));
            if m.roles.len() == before {
                return Ok(Written::Same);
            }
            m.role_log.push((tenant.to_owned(), change.clone()));
            Ok(Written::Changed)
        })
    }

    fn roles_in<'a>(&'a self, tenant: &'a str) -> BoxFut<'a, Result<Vec<TenantRole>, StoreError>> {
        Box::pin(async move {
            let mut found: Vec<TenantRole> = lock(&self.inner).roles.iter().filter(|r| r.tenant == tenant).cloned().collect();
            found.sort_by(|a, b| a.account.cmp(&b.account));
            Ok(found)
        })
    }

    fn role_log<'a>(&'a self, tenant: &'a str, limit: u32) -> BoxFut<'a, Result<Vec<RoleChange>, StoreError>> {
        Box::pin(async move {
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            Ok(lock(&self.inner).role_log.iter().rev().filter(|(t, _)| t == tenant).take(limit).map(|(_, c)| c.clone()).collect())
        })
    }

    fn delete_account<'a>(&'a self, id: &'a str, at_ms: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut m = lock(&self.inner);
            let was = m.accounts.remove(id).is_some();
            m.sessions.retain(|_, s| s.account != id);
            m.totp.remove(id);
            m.recovery.remove(id);
            m.challenges.retain(|_, c| c.account != id);
            m.mail_tokens.retain(|_, t| t.account != id);
            m.terms.remove(id);
            m.passkeys.retain(|p| p.account != id);
            m.passkey_challenges.retain(|_, c| c.account.as_deref() != Some(id));
            m.events.retain(|e| e.account != id);
            m.devices.retain(|_, d| !matches!(&d.grant, Grant::Approved { account, .. } if account == id));
            let given_up: Vec<TenantRole> = m.roles.extract_if(.., |r| r.account == id).collect();
            for r in given_up {
                m.role_log.push((r.tenant, RoleChange { account: r.account, role: None, actor: account_name(id), at_ms }));
            }
            Ok(was)
        })
    }
}

/// The store's contract, for the memory store here and Postgres in the e2e tests.
#[cfg(any(test, feature = "conformance"))]
pub mod conformance {
    use super::{
        Account, Ceremony, Challenge, CliSession, MailToken, Passkey, PasskeyChallenge, Purpose, Role, RoleChange, Session, Store,
        StoreError, TenantRole, TotpState, Written,
    };
    use crate::address::Email;
    use crate::password::Hash;
    use crate::token::Digest;
    use crate::webauthn::PublicKey;

    const HASH: &str = "$argon2id$v=19$m=64,t=1,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc";
    const OTHER: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc";

    fn account(id: &str, email: &str) -> Account {
        Account {
            id: id.into(),
            email: Email::parse(email).expect("an address"),
            password: Hash::parse(HASH).expect("a hash"),
            created_ms: 1_000,
            verified_ms: None,
            generation: 0,
        }
    }

    /// `digest` is one letter, made 64 long as a real one is.
    fn session(digest: &str, account: &str) -> Session {
        Session {
            digest: Digest::stored(digest.repeat(64)),
            account: account.into(),
            created_ms: 2_000,
            seen_ms: 2_000,
            sudo_ms: None,
            agent: None,
            network: None,
            cli: false,
            generation: 0,
        }
    }

    pub async fn run(store: &dyn Store) {
        an_address_has_one_account(store).await;
        a_password_is_replaced(store).await;
        sessions_start_are_seen_and_end(store).await;
        two_factor_turns_on_and_off(store).await;
        a_code_is_accepted_once(store).await;
        a_challenge_is_taken_once(store).await;
        a_mailed_link_is_taken_once_for_its_purpose(store).await;
        an_address_is_verified_once(store).await;
        a_term_is_picked_and_changed(store).await;
        passkeys_are_kept_counted_and_removed(store).await;
        a_passkey_challenge_is_taken_once_and_stale_ones_go(store).await;
        sessions_are_listed_and_described(store).await;
        the_security_log_keeps_recent_entries(store).await;
        wrong_passwords_in_a_row_are_one_entry(store).await;
        a_reset_ends_what_came_before_it(store).await;
        what_was_proved_before_a_reset_writes_nothing_after(store).await;
        a_write_racing_a_reset_never_outlives_it(store).await;
        an_account_is_deleted_with_everything_kept_for_it(store).await;
        a_role_is_one_tenants_and_every_change_is_logged(store).await;
        a_change_by_an_account_needs_its_session_and_admin(store).await;
        a_command_lines_sign_in_is_decided_once_and_taken_once(store).await;
    }

    /// A credential id is kept once across accounts; a counter only goes forward, or stays 0.
    pub async fn passkeys_are_kept_counted_and_removed(store: &dyn Store) {
        store.create(&account("p1a1", "pat@example.com")).await.expect("create");
        store.create(&account("p1a2", "quinn@example.com")).await.expect("create");
        let key = |b: u8| PublicKey::Ed25519(vec![b; 32]);
        let passkey = |id: &str, account: &str, counter| Passkey {
            id: id.into(),
            account: account.into(),
            key: key(7),
            counter,
            name: "laptop".into(),
            created_ms: 3_000,
            used_ms: None,
        };
        store.add_passkey(&passkey("cred-a", "p1a1", 5), 0).await.expect("add");
        store.add_passkey(&passkey("cred-z", "p1a1", 0), 0).await.expect("add");
        assert_eq!(store.add_passkey(&passkey("cred-a", "p1a2", 0), 0).await, Err(StoreError::Taken), "an id is one passkey's");
        assert_eq!(store.passkeys("p1a1").await.expect("list").len(), 2);
        assert_eq!(store.passkeys("p1a2").await.expect("list"), []);
        assert_eq!(store.passkey("cred-a").await.expect("read"), Some(passkey("cred-a", "p1a1", 5)));

        assert!(!store.use_passkey("cred-a", 5, 4_000).await.expect("use"), "not forward");
        assert!(store.use_passkey("cred-a", 6, 4_000).await.expect("use"));
        let used = store.passkey("cred-a").await.expect("read").expect("there");
        assert_eq!((used.counter, used.used_ms), (6, Some(4_000)));
        assert!(store.use_passkey("cred-z", 0, 4_100).await.expect("use"), "keeps none");
        assert!(store.use_passkey("cred-z", 0, 4_200).await.expect("use"), "still none");
        assert!(!store.use_passkey("nope", 9, 4_000).await.expect("use"));

        assert!(!store.remove_passkey("p1a2", "cred-a").await.expect("remove"), "another account's");
        assert!(store.remove_passkey("p1a1", "cred-a").await.expect("remove"));
        assert_eq!(store.passkey("cred-a").await.expect("read"), None);
    }

    pub async fn a_passkey_challenge_is_taken_once_and_stale_ones_go(store: &dyn Store) {
        store.create(&account("p2a1", "rae@example.com")).await.expect("create");
        let challenge = |d: &str, account: Option<&str>, at| PasskeyChallenge {
            digest: Digest::stored(d.repeat(64)),
            account: account.map(str::to_owned),
            ceremony: Ceremony::Sudo,
            created_ms: at,
        };
        store.passkey_challenge(&challenge("e", Some("p2a1"), 1_000), 0).await.expect("keep");
        store.passkey_challenge(&challenge("f", None, 9_000), 5_000).await.expect("keep, dropping the stale");
        assert_eq!(store.take_passkey_challenge(&challenge("e", None, 0).digest).await.expect("take"), None, "stale, dropped");
        assert_eq!(store.take_passkey_challenge(&challenge("f", None, 0).digest).await.expect("take"), Some(challenge("f", None, 9_000)));
        assert_eq!(store.take_passkey_challenge(&challenge("f", None, 0).digest).await.expect("take"), None, "taken once");
    }

    /// No word until its person picks one; a new pick replaces the old, and never another account's.
    pub async fn a_term_is_picked_and_changed(store: &dyn Store) {
        use mek_ux::term::Term;
        store.create(&account("t1a1", "rosalind@example.com")).await.expect("create");
        store.create(&account("t1a2", "dorothy@example.com")).await.expect("create");
        assert_eq!(store.term("t1a1").await.expect("read"), None);
        store.set_term("t1a1", Term::PullRequest).await.expect("pick");
        assert_eq!(store.term("t1a1").await.expect("read"), Some(Term::PullRequest));
        store.set_term("t1a1", Term::ChangeRequest).await.expect("change");
        assert_eq!(store.term("t1a1").await.expect("read"), Some(Term::ChangeRequest));
        assert_eq!(store.term("t1a2").await.expect("read"), None, "another account's stays unpicked");
        assert!(store.set_term("t1a9", Term::PullRequest).await.is_err(), "no account");
    }

    /// A link is taken once and only for what it was sent for; dropping an account's links of one
    /// purpose leaves the other's.
    pub async fn a_mailed_link_is_taken_once_for_its_purpose(store: &dyn Store) {
        store.create(&account("m1a1", "mary@example.com")).await.expect("create");
        let link =
            |d: &str, purpose| MailToken { digest: Digest::stored(d.repeat(64)), account: "m1a1".into(), purpose, created_ms: 5_000 };
        store.mail_token(&link("a", Purpose::Verify)).await.expect("keep");
        store.mail_token(&link("b", Purpose::Reset)).await.expect("keep");
        store.mail_token(&link("c", Purpose::Reset)).await.expect("keep");
        assert_eq!(
            store.take_mail_token(&link("a", Purpose::Verify).digest, Purpose::Reset).await.expect("take"),
            None,
            "not a reset link"
        );
        assert_eq!(
            store.take_mail_token(&link("a", Purpose::Verify).digest, Purpose::Verify).await.expect("take"),
            Some(link("a", Purpose::Verify))
        );
        assert_eq!(store.take_mail_token(&link("a", Purpose::Verify).digest, Purpose::Verify).await.expect("take"), None, "taken once");
        store.mail_token(&link("d", Purpose::Verify)).await.expect("keep");
        store.drop_mail_tokens("m1a1", Purpose::Reset).await.expect("drop");
        assert_eq!(store.take_mail_token(&link("b", Purpose::Reset).digest, Purpose::Reset).await.expect("take"), None, "dropped");
        assert_eq!(store.take_mail_token(&link("c", Purpose::Reset).digest, Purpose::Reset).await.expect("take"), None, "dropped");
        assert!(store.take_mail_token(&link("d", Purpose::Verify).digest, Purpose::Verify).await.expect("take").is_some(), "kept");
    }

    /// The first verification is the one kept.
    pub async fn an_address_is_verified_once(store: &dyn Store) {
        store.create(&account("v1a1", "vera@example.com")).await.expect("create");
        store.set_verified("v1a1", 7_000).await.expect("verify");
        store.set_verified("v1a1", 9_000).await.expect("verify again");
        assert_eq!(store.by_id("v1a1").await.expect("read").expect("there").verified_ms, Some(7_000));
    }

    /// A pending secret, then the confirmed one with its recovery codes; off takes both.
    pub async fn two_factor_turns_on_and_off(store: &dyn Store) {
        store.create(&account("c4a1", "katherine@example.com")).await.expect("create");
        assert_eq!(store.totp("c4a1").await.expect("totp"), TotpState::default());
        store.set_pending_totp("c4a1", b"first").await.expect("pending");
        store.set_pending_totp("c4a1", b"second").await.expect("pending");
        let t = store.totp("c4a1").await.expect("totp");
        assert_eq!((t.sealed, t.pending.as_deref()), (None, Some(&b"second"[..])));
        let codes = [Digest::stored("1".repeat(64)), Digest::stored("2".repeat(64))];
        store.enable_totp("c4a1", b"second", 7, 3_000, &codes, 0).await.expect("enable");
        let on = store.totp("c4a1").await.expect("totp");
        assert_eq!(on, TotpState { sealed: Some(b"second".to_vec()), pending: None, last_step: Some(7), enabled_ms: Some(3_000) });
        assert_eq!(store.recovery_left("c4a1").await.expect("left"), 2);
        assert!(store.use_recovery("c4a1", &codes[0]).await.expect("use"));
        assert!(!store.use_recovery("c4a1", &codes[0]).await.expect("use"), "once");
        assert!(!store.use_recovery("c4a2", &codes[1]).await.expect("use"), "another account's");
        assert_eq!(store.recovery_left("c4a1").await.expect("left"), 1);
        store.set_recovery("c4a1", &[Digest::stored("3".repeat(64))], 0).await.expect("set");
        assert!(!store.use_recovery("c4a1", &codes[1]).await.expect("use"), "replaced");
        let mut s = session("e", "c4a1");
        store.start(&s).await.expect("start");
        store.sudo(&s.digest, 4_000).await.expect("sudo");
        s.sudo_ms = Some(4_000);
        assert_eq!(store.session(&s.digest).await.expect("session"), Some(s));
        store.disable_two_factor("c4a1", 0).await.expect("disable");
        assert_eq!(store.totp("c4a1").await.expect("totp"), TotpState::default());
        assert_eq!(store.recovery_left("c4a1").await.expect("left"), 0);
    }

    /// A step is accepted once, and none before the last; never without two-factor on.
    pub async fn a_code_is_accepted_once(store: &dyn Store) {
        store.create(&account("c5a1", "margaret@example.com")).await.expect("create");
        assert!(!store.use_step("c5a1", 10).await.expect("step"), "off");
        store.enable_totp("c5a1", b"s", 10, 1, &[], 0).await.expect("enable");
        assert!(!store.use_step("c5a1", 10).await.expect("step"), "the confirming code's step");
        assert!(store.use_step("c5a1", 11).await.expect("step"));
        assert!(!store.use_step("c5a1", 11).await.expect("step"));
        assert!(!store.use_step("c5a1", 9).await.expect("step"));
    }

    pub async fn a_challenge_is_taken_once(store: &dyn Store) {
        store.create(&account("c6a1", "frances@example.com")).await.expect("create");
        let c = Challenge { digest: Digest::stored("f".repeat(64)), account: "c6a1".into(), created_ms: 5, generation: 0 };
        store.challenge(&c).await.expect("challenge");
        assert_eq!(store.take_challenge(&c.digest).await.expect("take"), Some(c.clone()));
        assert_eq!(store.take_challenge(&c.digest).await.expect("take"), None);
    }

    /// An account is found by its address and its id; a second one with the same address is refused.
    pub async fn an_address_has_one_account(store: &dyn Store) {
        let ada = account("c1a1", "ada@example.com");
        store.create(&ada).await.expect("create");
        assert_eq!(store.by_email(&ada.email).await.expect("by email"), Some(ada.clone()));
        assert_eq!(store.by_id("c1a1").await.expect("by id"), Some(ada.clone()));
        assert_eq!(store.create(&account("c1a2", "ada@example.com")).await, Err(StoreError::Taken));
        assert!(store.by_id("c1a2").await.expect("by id").is_none());
        assert!(store.by_email(&Email::parse("bob@example.com").expect("an address")).await.expect("by email").is_none());
        let mut verified = account("c1a3", "grace@example.com");
        verified.verified_ms = Some(5_000);
        store.create(&verified).await.expect("create");
        assert_eq!(store.by_id("c1a3").await.expect("by id"), Some(verified));
    }

    pub async fn a_password_is_replaced(store: &dyn Store) {
        store.create(&account("c2a1", "alan@example.com")).await.expect("create");
        let other = Hash::parse(OTHER).expect("a hash");
        store.set_password("c2a1", &other, 0).await.expect("set");
        assert_eq!(store.by_id("c2a1").await.expect("by id").map(|a| a.password), Some(other));
    }

    /// A session is found by its digest, notes when it was used, ends alone or with all its account's
    /// but one, and never touches another account's.
    pub async fn sessions_start_are_seen_and_end(store: &dyn Store) {
        store.create(&account("c3a1", "edsger@example.com")).await.expect("create");
        store.create(&account("c3a2", "barbara@example.com")).await.expect("create");
        let (a, b, c, other) = (session("a", "c3a1"), session("b", "c3a1"), session("c", "c3a1"), session("d", "c3a2"));
        for s in [&a, &b, &c, &other] {
            store.start(s).await.expect("start");
        }
        assert_eq!(store.session(&a.digest).await.expect("session"), Some(a.clone()));
        store.seen(&a.digest, 9_000).await.expect("seen");
        assert_eq!(store.session(&a.digest).await.expect("session").map(|s| s.seen_ms), Some(9_000));
        store.end(&b.digest).await.expect("end");
        store.end(&b.digest).await.expect("ending twice is no error");
        assert!(store.session(&b.digest).await.expect("session").is_none());
        assert_eq!(store.end_all("c3a1", Some(&a.digest)).await.expect("end all"), 1, "c ended, a kept");
        assert!(store.session(&a.digest).await.expect("session").is_some());
        assert!(store.session(&c.digest).await.expect("session").is_none());
        assert!(store.session(&other.digest).await.expect("session").is_some(), "another account's stays");
        assert_eq!(store.end_all("c3a1", None).await.expect("end all"), 1);
        assert!(store.session(&a.digest).await.expect("session").is_none());
    }

    /// Sessions are listed per account and say where they signed in from.
    pub async fn sessions_are_listed_and_described(store: &dyn Store) {
        store.create(&account("s5a1", "hedy@example.com")).await.expect("create");
        store.create(&account("s5a2", "mae@example.com")).await.expect("create");
        let mut later = session("g", "s5a1");
        later.created_ms = 3_000;
        for s in [&session("f", "s5a1"), &later, &session("h", "s5a2")] {
            store.start(s).await.expect("start");
        }
        store.describe(&later.digest, "Firefox on macOS", "192.0.2.7").await.expect("describe");
        let list = store.sessions("s5a1").await.expect("list");
        assert_eq!(list.iter().map(|s| s.created_ms).collect::<Vec<_>>(), [3_000, 2_000], "newest first, this account's");
        assert_eq!((list[0].agent.as_deref(), list[0].network.as_deref()), (Some("Firefox on macOS"), Some("192.0.2.7")));
        assert_eq!(list[1].agent, None);
    }

    /// The log keeps an account's entries, newest first, drops stale ones, and knows an agent seen.
    pub async fn the_security_log_keeps_recent_entries(store: &dyn Store) {
        store.create(&account("l6a1", "lin@example.com")).await.expect("create");
        let event = |at, kind, agent: Option<&str>| super::Event {
            account: "l6a1".into(),
            at_ms: at,
            kind,
            network: Some("192.0.2.8".into()),
            agent: agent.map(str::to_owned),
            count: 1,
            first_ms: at,
        };
        store.log(&event(1_000, super::EventKind::SignIn, Some("Safari on iOS")), 0).await.expect("log");
        store.log(&event(5_000, super::EventKind::SignIn, Some("Chrome on Windows")), 0).await.expect("log");
        store.log(&event(6_000, super::EventKind::PasswordChanged, None), 2_000).await.expect("log, dropping the stale");
        let list = store.events("l6a1", 10).await.expect("events");
        assert_eq!(list.iter().map(|e| e.at_ms).collect::<Vec<_>>(), [6_000, 5_000], "newest first, the stale gone");
        assert_eq!(list[0], event(6_000, super::EventKind::PasswordChanged, None));
        assert_eq!(store.events("l6a1", 1).await.expect("events").len(), 1);
        assert!(store.known_agent("l6a1", "Chrome on Windows", 4_000).await.expect("known"));
        assert!(!store.known_agent("l6a1", "Chrome on Windows", 5_001).await.expect("known"), "before the window");
        assert!(!store.known_agent("l6a1", "Safari on iOS", 0).await.expect("known"), "dropped");
        assert!(store.log(&event(7_000, super::EventKind::SignIn, None), 0).await.is_ok());
    }

    /// Wrong passwords join while nothing else comes between them, and never another account's.
    pub async fn wrong_passwords_in_a_row_are_one_entry(store: &dyn Store) {
        use super::EventKind::{SignIn, SignInFailed};
        store.create(&account("w7a1", "wrong-1@example.com")).await.expect("create");
        store.create(&account("w7a2", "wrong-2@example.com")).await.expect("create");
        let event = |account: &str, at, kind, network: Option<&str>, count, first| super::Event {
            account: account.into(),
            at_ms: at,
            kind,
            network: network.map(str::to_owned),
            agent: None,
            count,
            first_ms: first,
        };
        let (a, b) = (Some("192.0.2.8"), Some("198.51.100.4"));
        let log = async |account: &str, at, kind, network, stale| {
            store.log(&event(account, at, kind, network, 1, at), stale).await.expect("log");
        };
        log("w7a1", 1_000, SignInFailed, a, 0).await;
        log("w7a2", 1_500, SignInFailed, b, 0).await;
        log("w7a1", 3_000, SignInFailed, a, 0).await;
        // Written in the background, so an earlier one can come later.
        log("w7a1", 2_000, SignInFailed, a, 0).await;
        assert_eq!(store.events("w7a1", 10).await.expect("events"), [event("w7a1", 3_000, SignInFailed, a, 3, 1_000)]);
        assert_eq!(store.events("w7a2", 10).await.expect("events"), [event("w7a2", 1_500, SignInFailed, b, 1, 1_500)]);

        log("w7a1", 4_000, SignIn, a, 0).await;
        log("w7a1", 5_000, SignIn, a, 0).await;
        log("w7a1", 6_000, SignInFailed, b, 0).await;
        log("w7a1", 7_000, SignInFailed, a, 0).await;
        log("w7a1", 8_000, SignInFailed, a, 0).await;
        let want = [
            event("w7a1", 8_000, SignInFailed, None, 3, 6_000),
            event("w7a1", 5_000, SignIn, a, 1, 5_000),
            event("w7a1", 4_000, SignIn, a, 1, 4_000),
            event("w7a1", 3_000, SignInFailed, a, 3, 1_000),
        ];
        assert_eq!(store.events("w7a1", 10).await.expect("events"), want);
        // An entry is as old as its last time.
        log("w7a1", 9_000, SignInFailed, a, 7_000).await;
        assert_eq!(store.events("w7a1", 10).await.expect("events"), [event("w7a1", 9_000, SignInFailed, None, 4, 6_000)]);
    }

    /// A reset verifies the address, ends what was signed in or about to be, and removes the passkeys from before the
    /// address was verified; another account keeps everything.
    pub async fn a_reset_ends_what_came_before_it(store: &dyn Store) {
        use super::{DeviceGrant, Grant};
        // Verified at 5_000, never, and not reset.
        for (id, email, letter) in
            [("z2a1", "reset-1@example.com", "1"), ("z2a2", "reset-2@example.com", "2"), ("z2a3", "reset-3@example.com", "3")]
        {
            store.create(&account(id, email)).await.expect("create");
            let digest = |kind: &str| Digest::stored(format!("{kind}{letter}").repeat(32));
            store.start(&Session { digest: digest("a"), ..session("a", id) }).await.expect("start");
            store
                .challenge(&Challenge { digest: digest("b"), account: id.into(), created_ms: 6_000, generation: 0 })
                .await
                .expect("challenge");
            let asked = PasskeyChallenge { digest: digest("c"), account: Some(id.into()), ceremony: Ceremony::Register, created_ms: 9_000 };
            store.passkey_challenge(&asked, 0).await.expect("challenge");
            let code = format!("code-{letter}");
            let grant = DeviceGrant {
                digest: digest("d"),
                user_code: code.clone(),
                created_ms: 30_000,
                network: "192.0.2.9".into(),
                agent: None,
                grant: Grant::Waiting,
            };
            store.device_start(&grant, 0).await.expect("start");
            assert!(store.device_decide(&code, &Grant::Approved { account: id.into(), generation: 0 }, 0).await.expect("decide"));
            let link = MailToken { digest: digest("e"), account: id.into(), purpose: Purpose::Reset, created_ms: 6_000 };
            store.mail_token(&link).await.expect("keep");
            for created_ms in [4_000, 6_000] {
                let passkey = Passkey {
                    id: format!("{id}-{created_ms}"),
                    account: id.into(),
                    key: PublicKey::Ed25519(vec![7; 32]),
                    counter: 0,
                    name: "laptop".into(),
                    created_ms,
                    used_ms: None,
                };
                store.add_passkey(&passkey, 0).await.expect("add");
            }
        }
        store.set_verified("z2a1", 5_000).await.expect("verify");
        let other = Hash::parse(OTHER).expect("a hash");
        let (one, two) = (Digest::stored("e1".repeat(32)), Digest::stored("e2".repeat(32)));
        assert_eq!(store.reset("z2a3", &other, &one, 7_000).await, Ok(None), "another account's link");
        assert_eq!(store.find_mail_token(&one, Purpose::Verify).await, Ok(None), "not for that");
        assert!(store.find_mail_token(&one, Purpose::Reset).await.expect("read").is_some(), "left where it is");
        assert_eq!(store.reset("z2a1", &other, &one, 7_000).await, Ok(Some(1)), "the one from before it was verified");
        assert_eq!(store.reset("z2a1", &other, &one, 7_000).await, Ok(None), "once");
        assert_eq!(store.reset("z2a2", &other, &two, 7_000).await, Ok(Some(2)), "never verified: both");
        for (id, letter, verified_ms, reset, kept) in [
            ("z2a1", "1", Some(5_000), true, &["z2a1-6000"][..]),
            ("z2a2", "2", Some(7_000), true, &[]),
            ("z2a3", "3", None, false, &["z2a3-4000", "z2a3-6000"]),
        ] {
            let digest = |kind: &str| Digest::stored(format!("{kind}{letter}").repeat(32));
            let a = store.by_id(id).await.expect("read").expect("there");
            assert_eq!((a.verified_ms, a.password == other, a.generation), (verified_ms, reset, u64::from(reset)), "{id}");
            let passkeys = store.passkeys(id).await.expect("list");
            assert_eq!(passkeys.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), kept, "{id}");
            assert_eq!(store.session(&digest("a")).await.expect("session").is_none(), reset, "{id}");
            assert_eq!(store.take_challenge(&digest("b")).await.expect("take").is_none(), reset, "{id}");
            assert_eq!(store.take_passkey_challenge(&digest("c")).await.expect("take").is_none(), reset, "{id}");
            assert_eq!(store.device_poll(&digest("d"), 0).await.expect("poll").is_none(), reset, "{id}");
            assert_eq!(store.take_mail_token(&digest("e"), Purpose::Reset).await.expect("take").is_none(), reset, "{id}");
        }
    }

    /// Resets the password of `id` by a new link.
    async fn reset(store: &dyn Store, id: &str, n: u64) {
        let link = MailToken { digest: Digest::stored(format!("{n:064}")), account: id.into(), purpose: Purpose::Reset, created_ms: 1 };
        store.mail_token(&link).await.expect("keep");
        let gone = store.reset(id, &Hash::parse(OTHER).expect("a hash"), &link.digest, 7_000).await.expect("reset");
        assert!(gone.is_some(), "the link was there");
    }

    fn a_passkey(id: &str, account: &str) -> Passkey {
        let key = PublicKey::Ed25519(vec![7; 32]);
        Passkey { id: id.into(), account: account.into(), key, counter: 0, name: "laptop".into(), created_ms: 1_000, used_ms: None }
    }

    fn a_device(code: &str) -> super::DeviceGrant {
        super::DeviceGrant {
            digest: Digest::stored(code.repeat(8)),
            user_code: code.into(),
            created_ms: 30_000,
            network: "192.0.2.9".into(),
            agent: None,
            grant: super::Grant::Waiting,
        }
    }

    /// Every write that goes by an earlier proof is refused once the password was reset; one at the new generation isn't.
    pub async fn what_was_proved_before_a_reset_writes_nothing_after(store: &dyn Store) {
        use super::Grant;
        let id = "g1a1";
        store.create(&account(id, "gen-1@example.com")).await.expect("create");
        store.enable_totp(id, b"kept", 1, 1, &[Digest::stored("4".repeat(64))], 0).await.expect("enable");
        store.device_start(&a_device("gen-dev1"), 0).await.expect("start");
        reset(store, id, 9_001).await;
        let (s, mine) = (session("m", id), Digest::stored("n".repeat(64)));
        let c = Challenge { digest: mine.clone(), account: id.into(), created_ms: 5, generation: 0 };
        let approved = |generation| Grant::Approved { account: id.into(), generation };
        let old = Hash::parse(HASH).expect("a hash");
        let refused = Err(StoreError::Superseded);
        assert_eq!(store.start(&s).await, refused);
        assert_eq!(store.challenge(&c).await, refused);
        assert_eq!(store.add_passkey(&a_passkey("gen-1", id), 0).await, refused);
        assert_eq!(store.set_password(id, &old, 0).await, refused);
        assert_eq!(store.enable_totp(id, b"other", 2, 2, &[], 0).await, refused);
        assert_eq!(store.disable_two_factor(id, 0).await, refused);
        assert_eq!(store.set_recovery(id, &[], 0).await, refused);
        assert_eq!(store.device_decide("gen-dev1", &approved(0), 0).await, Err(StoreError::Superseded));

        assert_eq!(store.session(&s.digest).await, Ok(None));
        assert_eq!(store.take_challenge(&mine).await, Ok(None));
        assert_eq!(store.passkeys(id).await, Ok(vec![]));
        assert_ne!(store.by_id(id).await.expect("read").expect("there").password, old);
        assert_eq!(store.totp(id).await.expect("totp").sealed.as_deref(), Some(&b"kept"[..]));
        assert_eq!(store.recovery_left(id).await, Ok(1));
        assert_eq!(store.device_by_code("gen-dev1", 0).await.expect("read").map(|d| d.grant), Some(Grant::Waiting));

        // A record read back says the generation it is of.
        let (s, c) = (Session { generation: 1, ..s }, Challenge { generation: 1, ..c });
        store.start(&s).await.expect("start");
        assert_eq!(store.session(&s.digest).await, Ok(Some(s.clone())));
        assert_eq!(store.sessions(id).await, Ok(vec![s]));
        store.challenge(&c).await.expect("challenge");
        assert_eq!(store.take_challenge(&mine).await, Ok(Some(c)));
        store.add_passkey(&a_passkey("gen-1", id), 1).await.expect("add");
        store.set_password(id, &old, 1).await.expect("set");
        assert_eq!(store.device_decide("gen-dev1", &approved(1), 0).await, Ok(true));
        assert_eq!(store.device_by_code("gen-dev1", 0).await.expect("read").map(|d| d.grant), Some(approved(1)));
        let polled = store.device_poll(&a_device("gen-dev1").digest, 0).await.expect("poll");
        assert_eq!(polled.map(|d| d.grant), Some(approved(1)));
    }

    /// Writes at the same time as a reset: each is refused, or is gone with the rest. Whichever comes first, nothing of
    /// before the reset is left.
    pub async fn a_write_racing_a_reset_never_outlives_it(store: &dyn Store) {
        use super::Grant;
        let id = "g2a1";
        store.create(&account(id, "gen-2@example.com")).await.expect("create");
        let old = Hash::parse(HASH).expect("a hash");
        for round in 0..20_u64 {
            let s = Session { generation: round, ..session("o", id) };
            let c = Challenge { digest: Digest::stored("o".repeat(64)), account: id.into(), created_ms: 5, generation: round };
            let (passkey, code) = (a_passkey("gen-2", id), format!("gen-r{round:03}"));
            store.device_start(&a_device(&code), 0).await.expect("start");
            let approved = Grant::Approved { account: id.into(), generation: round };
            let (started, asked, added, set, decided, ()) = tokio::join!(
                store.start(&s),
                store.challenge(&c),
                store.add_passkey(&passkey, round),
                store.set_password(id, &old, round),
                store.device_decide(&code, &approved, 0),
                reset(store, id, round),
            );
            for written in [started, asked, added, set, decided.map(|_| ())] {
                assert!(matches!(written, Ok(()) | Err(StoreError::Superseded)), "round {round}: {written:?}");
            }
            let a = store.by_id(id).await.expect("read").expect("there");
            assert_eq!((a.generation, a.password.as_str()), (round.saturating_add(1), OTHER), "round {round}");
            assert_eq!(store.sessions(id).await, Ok(vec![]), "round {round}");
            assert_eq!(store.take_challenge(&c.digest).await, Ok(None), "round {round}");
            assert_eq!(store.passkeys(id).await, Ok(vec![]), "round {round}");
            let left = store.device_by_code(&code, 0).await.expect("read").map(|d| d.grant);
            assert!(!matches!(left, Some(Grant::Approved { .. })), "round {round}: {left:?}");
        }
    }

    /// A command line's sign-in: one live per user code, decided once while it waits, and taken by the first
    /// ask after it is decided. Stale ones are neither found nor decided.
    pub async fn a_command_lines_sign_in_is_decided_once_and_taken_once(store: &dyn Store) {
        use super::{DeviceGrant, Grant};
        store.create(&account("v8a1", "rosa@example.com")).await.expect("create");
        let grant = |d: &str, code: &str, at| DeviceGrant {
            digest: Digest::stored(d.repeat(64)),
            user_code: code.into(),
            created_ms: at,
            network: "192.0.2.9".into(),
            agent: Some("mek on macOS".into()),
            grant: Grant::Waiting,
        };
        store.device_start(&grant("p", "BCDF-GHJK", 1_000), 0).await.expect("start");
        assert_eq!(store.device_start(&grant("q", "BCDF-GHJK", 1_000), 0).await, Err(StoreError::Taken), "a live code is one sign-in's");
        store.device_start(&grant("r", "LMNP-QRST", 5_000), 0).await.expect("start");
        assert_eq!(store.device_by_code("BCDF-GHJK", 0).await.expect("read"), Some(grant("p", "BCDF-GHJK", 1_000)));
        assert_eq!(store.device_by_code("BCDF-GHJK", 2_000).await.expect("read"), None, "stale");
        assert_eq!(store.device_by_code("ZZZZ-ZZZZ", 0).await.expect("read"), None);

        let p = Digest::stored("p".repeat(64));
        assert_eq!(store.device_poll(&p, 0).await.expect("poll").map(|g| g.grant), Some(Grant::Waiting), "waiting stays");
        assert!(!store.device_decide("BCDF-GHJK", &Grant::Denied, 2_000).await.expect("decide"), "stale");
        let approved = Grant::Approved { account: "v8a1".into(), generation: 0 };
        assert!(store.device_decide("BCDF-GHJK", &approved, 0).await.expect("decide"));
        assert!(!store.device_decide("BCDF-GHJK", &Grant::Denied, 0).await.expect("decide"), "decided once");
        assert_eq!(store.device_poll(&p, 0).await.expect("poll").map(|g| g.grant), Some(approved), "taken");
        assert_eq!(store.device_poll(&p, 0).await.expect("poll"), None, "taken once");

        let r = Digest::stored("r".repeat(64));
        assert!(store.device_decide("LMNP-QRST", &Grant::Denied, 0).await.expect("decide"));
        assert_eq!(store.device_poll(&r, 0).await.expect("poll").map(|g| g.grant), Some(Grant::Denied));
        // A new start drops the stale: the old code is free again.
        store.device_start(&grant("s", "VWXZ-BCDF", 9_000), 0).await.expect("start");
        store.device_start(&grant("t", "VWXZ-BCDF", 20_000), 10_000).await.expect("the stale one went");
    }

    /// A role counts in its tenant only, one per account; each change is logged once, and the log stays when the
    /// account goes.
    pub async fn a_role_is_one_tenants_and_every_change_is_logged(store: &dyn Store) {
        let given = |account: &str, tenant: &str, role, at_ms| TenantRole {
            account: account.into(),
            tenant: tenant.into(),
            role,
            actor: "user:op".into(),
            at_ms,
        };
        store.create(&account("r9a1", "radia@example.com")).await.expect("create");
        store.create(&account("r9a2", "frances.a@example.com")).await.expect("create");
        assert_eq!(store.role("r9a1", "acme").await.expect("role"), None, "none until given");
        assert!(!store.has_role("r9a1").await.expect("any"));
        assert!(store.give_role(&given("r9a9", "acme", Role::Read, 1), None).await.is_err(), "no account");

        assert_eq!(store.give_role(&given("r9a1", "acme", Role::Read, 1), None).await, Ok(Written::Changed));
        assert_eq!(store.give_role(&given("r9a1", "acme", Role::Read, 2), None).await, Ok(Written::Same));
        assert_eq!(store.give_role(&given("r9a1", "acme", Role::Admin, 3), None).await, Ok(Written::Changed));
        assert_eq!(store.give_role(&given("r9a2", "acme", Role::Write, 4), None).await, Ok(Written::Changed));
        assert_eq!(store.role("r9a1", "acme").await.expect("role"), Some(Role::Admin));
        assert_eq!(store.role("r9a1", "other").await.expect("role"), None, "another tenant");
        assert!(store.has_role("r9a1").await.expect("any"));
        let all = [given("r9a1", "acme", Role::Admin, 3), given("r9a2", "acme", Role::Write, 4)];
        assert_eq!(store.roles_in("acme").await.expect("list"), all);
        assert_eq!(store.roles_in("other").await.expect("list"), []);

        let taken = |actor: &str, at_ms| RoleChange { account: "r9a1".into(), role: None, actor: actor.into(), at_ms };
        assert_eq!(store.take_role("other", &taken("user:op", 5), None).await, Ok(Written::Same), "another tenant's");
        assert_eq!(store.take_role("acme", &taken("account:r9a2", 6), None).await, Ok(Written::Changed));
        assert_eq!(store.take_role("acme", &taken("user:op", 7), None).await, Ok(Written::Same), "gone");
        assert_eq!(store.role("r9a1", "acme").await.expect("role"), None);
        assert!(!store.has_role("r9a1").await.expect("any"));

        assert!(store.delete_account("r9a2", 8).await.expect("delete"));
        assert_eq!(store.role("r9a2", "acme").await.expect("role"), None, "its role goes with it");
        assert_eq!(store.roles_in("acme").await.expect("list"), []);
        let log = store.role_log("acme", 10).await.expect("log");
        let read: Vec<_> = log.iter().map(|c| (c.account.as_str(), c.role, c.actor.as_str(), c.at_ms)).collect();
        assert_eq!(
            read,
            [
                ("r9a2", None, "account:r9a2", 8),
                ("r9a1", None, "account:r9a2", 6),
                ("r9a2", Some(Role::Write), "user:op", 4),
                ("r9a1", Some(Role::Admin), "user:op", 3),
                ("r9a1", Some(Role::Read), "user:op", 1),
            ]
        );
        assert_eq!(store.role_log("acme", 1).await.expect("log").len(), 1);
        assert_eq!(store.role_log("other", 10).await.expect("log"), []);
    }

    /// An account's change is checked as it is written: its session still there and its own, its role still `admin` in
    /// that tenant.
    pub async fn a_change_by_an_account_needs_its_session_and_admin(store: &dyn Store) {
        store.create(&account("x1a1", "annie@example.com")).await.expect("create");
        store.create(&account("x1a2", "evelyn@example.com")).await.expect("create");
        let (mine, other) = (session("x", "x1a1"), session("y", "x1a2"));
        store.start(&mine).await.expect("start");
        store.start(&other).await.expect("start");
        let given = |account: &str, tenant: &str, role| TenantRole {
            account: account.into(),
            tenant: tenant.into(),
            role,
            actor: "user:op".into(),
            at_ms: 1,
        };
        let taken = RoleChange { account: "x1a2".into(), role: None, actor: "account:x1a1".into(), at_ms: 2 };
        let by = |session: &Session| CliSession { account: "x1a1".into(), session: session.digest.clone() };
        let refused = async |tenant: &str, by: &CliSession, why: &str| {
            assert_eq!(store.give_role(&given("x1a2", tenant, Role::Write), Some(by)).await, Ok(Written::NotAdmin), "{why}");
            assert_eq!(store.take_role(tenant, &taken, Some(by)).await, Ok(Written::NotAdmin), "{why}");
        };
        refused("bell", &by(&mine), "no role").await;
        store.give_role(&given("x1a1", "bell", Role::Maintain), None).await.expect("give");
        refused("bell", &by(&mine), "too low").await;
        store.give_role(&given("x1a1", "bell", Role::Admin), None).await.expect("give");
        refused("labs", &by(&mine), "another tenant").await;
        refused("bell", &by(&other), "another account's session").await;
        assert_eq!(store.give_role(&given("x1a2", "bell", Role::Write), Some(&by(&mine))).await, Ok(Written::Changed));
        assert_eq!(store.take_role("bell", &taken, Some(&by(&mine))).await, Ok(Written::Changed));
        store.end(&mine.digest).await.expect("end");
        refused("bell", &by(&mine), "signed out").await;
        assert_eq!(store.role("x1a2", "bell").await, Ok(None));
    }

    /// Deleting an account takes everything with it.
    pub async fn an_account_is_deleted_with_everything_kept_for_it(store: &dyn Store) {
        store.create(&account("d7a1", "joan@example.com")).await.expect("create");
        store.start(&session("k", "d7a1")).await.expect("start");
        let ev = super::Event {
            account: "d7a1".into(),
            at_ms: 1,
            kind: super::EventKind::SignIn,
            network: None,
            agent: None,
            count: 1,
            first_ms: 1,
        };
        store.log(&ev, 0).await.expect("log");
        assert!(store.delete_account("d7a1", 9).await.expect("delete"));
        assert!(!store.delete_account("d7a1", 9).await.expect("delete again"));
        assert_eq!(store.by_id("d7a1").await.expect("read"), None);
        assert_eq!(store.session(&session("k", "d7a1").digest).await.expect("read"), None);
        assert_eq!(store.events("d7a1", 10).await.expect("events"), []);
        let email = Email::parse("joan@example.com").expect("an address");
        assert_eq!(store.by_email(&email).await.expect("read"), None);
        store.create(&account("d7a2", "joan@example.com")).await.expect("the address is free again");
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn the_memory_store_keeps_its_contract() {
        super::conformance::run(&super::MemStore::new()).await;
    }
}
