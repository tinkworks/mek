//! Two-factor (docs/accounts.md, step 3): an authenticator app's codes and recovery codes at sign-in,
//! and sudo mode, the fresh proof that sensitive changes ask for, as on GitHub.
//!
//! - **Sign-in** with two-factor on hands back a challenge ([`SignIn::Code`](crate::SignIn::Code)), not a
//!   session; [`Accounts::sign_in_code`] turns it and a code into one within
//!   [`Policy::challenge_life`](crate::Policy::challenge_life). A wrong code leaves the challenge for
//!   another try; the codes per account are few ([`Policy::code_per_account`](crate::Policy::code_per_account)).
//! - **A code** is an app's (one step either side, never a step twice: [`crate::totp`]) or a recovery
//!   code, used up ([`crate::recovery`]).
//! - **Turning it on** is two calls: [`Accounts::totp_start`] shows a secret, and
//!   [`Accounts::totp_confirm`] takes a code from it, turns two-factor on and answers ten recovery codes,
//!   shown once. Both, turning it off, and new recovery codes need sudo mode: a sign-in or
//!   [`Accounts::sudo`] within [`Policy::sudo_for`](crate::Policy::sudo_for).
//! - **The secret** is sealed with the server's key ([`crate::seal`]); without one, two-factor can't be
//!   turned on, and an account that has it can't finish signing in ([`Refused::NoKey`]).
#![deny(clippy::arithmetic_side_effects)]

use crate::recovery;
use crate::seal::SealKey;
use crate::service::{Accounts, Refused, SignedIn};
use crate::store::{Account, Session};
use crate::token::Token;
use crate::totp::Totp;
use std::time::Duration;

/// What a person sees of their account's security.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Security {
    pub two_factor: bool,
    pub recovery_left: u64,
    /// Whether the session is in sudo mode now.
    pub sudo: bool,
}

/// A secret being set up: what the person types or scans.
#[derive(Clone, Debug)]
pub struct Setup {
    pub secret: String,
    pub uri: String,
}

fn failed(e: impl std::fmt::Display) -> Refused {
    Refused::Failed(e.to_string())
}

impl Accounts {
    fn key(&self) -> Result<&SealKey, Refused> {
        self.seal.as_ref().ok_or(Refused::NoKey)
    }

    pub(crate) fn since_ms(&self, at: u64) -> Duration {
        Duration::from_millis(self.now_ms().saturating_sub(at))
    }

    /// The signed-in session, or [`Refused::SignedOut`].
    pub(crate) async fn signed_in(&self, token: &str) -> Result<(Account, Session), Refused> {
        self.current(token).await?.ok_or(Refused::SignedOut)
    }

    /// The signed-in session, in sudo mode, or why not.
    pub(crate) async fn in_sudo(&self, token: &str) -> Result<(Account, Session), Refused> {
        let (account, session) = self.signed_in(token).await?;
        match session.sudo_ms {
            Some(at) if self.since_ms(at) <= self.policy.sudo_for => Ok((account, session)),
            _ => Err(Refused::Sudo),
        }
    }

    /// Checks a code, an app's or a recovery code, for an account with two-factor on, and uses it up.
    async fn code_is(&self, account: &Account, code: &str) -> Result<bool, Refused> {
        self.codes.take(&account.id).map_err(Refused::Slow)?;
        let right = if let Some(digest) = recovery::of(code) {
            self.store.use_recovery(&account.id, &digest).await?
        } else {
            let state = self.store.totp(&account.id).await?;
            let Some(sealed) = state.sealed else { return Err(Refused::NotOn) };
            let totp = Totp::from_bytes(self.key()?.open(&sealed, &account.id).map_err(failed)?);
            match totp.check(code, self.now_secs(), state.last_step) {
                Some(step) => self.store.use_step(&account.id, step).await?,
                None => false,
            }
        };
        if right {
            self.codes.give_back(&account.id);
        }
        Ok(right)
    }

    /// The second step of a sign-in: the challenge [`SignIn::Code`](crate::SignIn::Code) handed back,
    /// and a code. A wrong code keeps the challenge for another try, until it is too old.
    pub async fn sign_in_code(&self, challenge: &str, code: &str) -> Result<SignedIn, Refused> {
        let Some(token) = Token::presented(challenge) else { return Err(Refused::Expired) };
        let Some(c) = self.store.take_challenge(&token.digest()).await? else { return Err(Refused::Expired) };
        if self.since_ms(c.created_ms) > self.policy.challenge_life {
            return Err(Refused::Expired);
        }
        let Some(account) = self.account_at(&c.account, c.generation).await? else { return Err(Refused::Expired) };
        match self.code_is(&account, code).await {
            Ok(true) => self.start(account).await,
            refused => {
                // Another try with the same challenge, still bound to when it began.
                if let Err(e) = self.store.challenge(&c).await {
                    return Err(if e == crate::store::StoreError::Superseded { Refused::Expired } else { e.into() });
                }
                Err(refused.err().unwrap_or(Refused::Code))
            }
        }
    }

    /// Sudo mode for the session: the password, or with two-factor on a code instead.
    pub async fn sudo(&self, token: &str, password: Option<&str>, code: Option<&str>) -> Result<(), Refused> {
        let (account, session) = self.signed_in(token).await?;
        let right = match (password, code) {
            (Some(p), _) => self.password_is(&account, p).await?,
            (None, Some(c)) => self.code_is(&account, c).await?,
            (None, None) => false,
        };
        if !right {
            return Err(if code.is_some() && password.is_none() { Refused::Code } else { Refused::Wrong });
        }
        Ok(self.store.sudo(&session.digest, self.now_ms()).await?)
    }

    /// What the session's person sees of their account's security.
    pub async fn security(&self, account: &Account, session: &Session) -> Result<Security, Refused> {
        let two_factor = self.store.totp(&account.id).await?.sealed.is_some();
        let recovery_left = if two_factor { self.store.recovery_left(&account.id).await? } else { 0 };
        let sudo = session.sudo_ms.is_some_and(|at| self.since_ms(at) <= self.policy.sudo_for);
        Ok(Security { two_factor, recovery_left, sudo })
    }

    /// Shows a new secret for an authenticator app, in place of any shown before. Two-factor stays as it
    /// is until [`Accounts::totp_confirm`].
    pub async fn totp_start(&self, token: &str) -> Result<Setup, Refused> {
        let (account, _) = self.in_sudo(token).await?;
        let key = self.key()?;
        let totp = Totp::new().map_err(failed)?;
        self.store.set_pending_totp(&account.id, &key.seal(totp.bytes(), &account.id).map_err(failed)?).await?;
        Ok(Setup { secret: totp.base32(), uri: totp.uri(account.email.as_str()) })
    }

    /// Turns two-factor on with the secret [`Accounts::totp_start`] showed, given a code from it, and
    /// answers ten new recovery codes, to show once.
    pub async fn totp_confirm(&self, token: &str, code: &str) -> Result<Vec<String>, Refused> {
        let (account, _) = self.in_sudo(token).await?;
        let key = self.key()?;
        let Some(pending) = self.store.totp(&account.id).await?.pending else { return Err(Refused::Expired) };
        self.codes.take(&account.id).map_err(Refused::Slow)?;
        let totp = Totp::from_bytes(key.open(&pending, &account.id).map_err(failed)?);
        let Some(step) = totp.check(code, self.now_secs(), None) else { return Err(Refused::Code) };
        self.codes.give_back(&account.id);
        let (codes, digests) = recovery::generate().map_err(failed)?;
        let sealed = key.seal(totp.bytes(), &account.id).map_err(failed)?;
        self.store.enable_totp(&account.id, &sealed, step, self.now_ms(), &digests, account.generation).await?;
        self.notify(|l| l.two_factor_on(&account.email));
        self.record(&account.id, crate::store::EventKind::TwoFactorOn, None, None).await;
        Ok(codes)
    }

    /// Turns two-factor off.
    pub async fn two_factor_off(&self, token: &str) -> Result<(), Refused> {
        let (account, _) = self.in_sudo(token).await?;
        self.store.disable_two_factor(&account.id, account.generation).await?;
        self.notify(|l| l.two_factor_off(&account.email));
        self.record(&account.id, crate::store::EventKind::TwoFactorOff, None, None).await;
        Ok(())
    }

    /// Ten new recovery codes in place of the old, to show once.
    pub async fn new_recovery_codes(&self, token: &str) -> Result<Vec<String>, Refused> {
        let (account, _) = self.in_sudo(token).await?;
        if self.store.totp(&account.id).await?.sealed.is_none() {
            return Err(Refused::NotOn);
        }
        let (codes, digests) = recovery::generate().map_err(failed)?;
        self.store.set_recovery(&account.id, &digests, account.generation).await?;
        self.notify(|l| l.recovery_codes(&account.email));
        self.record(&account.id, crate::store::EventKind::RecoveryCodes, None, None).await;
        Ok(codes)
    }
}

#[cfg(test)]
mod tests {
    use crate::password::Cost;
    use crate::seal::SealKey;
    use crate::service::{Accounts, Policy, Refused, SignIn};
    use crate::store::MemStore;
    use crate::totp::{STEP, Totp};
    use mek_core::clock::Fake;
    use std::sync::Arc;
    use std::time::Duration;

    const NET: &str = "192.0.2.1";
    const PASSWORD: &str = "correct horse battery";

    fn accounts() -> (Accounts, Fake) {
        let clock = Fake::default();
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let key = SealKey::from_base64(&SealKey::generate().expect("key")).expect("key");
        (Accounts::new(Arc::new(MemStore::new()), Arc::new(clock.clone()), policy).expect("accounts").with_seal(key), clock)
    }

    /// An account with two-factor on: its session token, the app's secret and the recovery codes.
    async fn with_two_factor(a: &Accounts, clock: &Fake) -> (String, Totp, Vec<String>) {
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let SignIn::Done(s) = a.sign_in("ada@example.com", PASSWORD, NET).await.expect("sign in") else { panic!("a code") };
        let token = s.token.reveal().to_owned();
        let setup = a.totp_start(&token).await.expect("start");
        assert!(setup.uri.starts_with("otpauth://totp/mek:ada@example.com?secret="), "{}", setup.uri);
        let totp = Totp::from_base32(&setup.secret).expect("base32");
        let now = clock.unix_secs();
        assert_eq!(a.totp_confirm(&token, "000000").await.err().filter(|_| totp.code(now / STEP) != "000000"), Some(Refused::Code));
        let codes = a.totp_confirm(&token, &totp.code(now / STEP)).await.expect("confirm");
        (token, totp, codes)
    }

    trait UnixSecs {
        fn unix_secs(&self) -> u64;
    }
    impl UnixSecs for Fake {
        fn unix_secs(&self) -> u64 {
            mek_core::clock::Clock::unix(self).as_secs()
        }
    }

    async fn challenge(a: &Accounts) -> String {
        match a.sign_in("ada@example.com", PASSWORD, NET).await.expect("sign in") {
            SignIn::Code { challenge } => challenge.reveal().to_owned(),
            SignIn::Done(_) => panic!("no code asked"),
        }
    }

    #[tokio::test]
    async fn sign_in_asks_for_a_code_once_two_factor_is_on() {
        let (a, clock) = accounts();
        let (token, totp, codes) = with_two_factor(&a, &clock).await;
        assert_eq!(codes.len(), 10);
        let (me, s) = a.current(&token).await.expect("current").expect("signed in");
        let sec = a.security(&me, &s).await.expect("security");
        assert_eq!((sec.two_factor, sec.recovery_left, sec.sudo), (true, 10, true));

        clock.advance(Duration::from_secs(STEP));
        let c = challenge(&a).await;
        assert_eq!(
            a.sign_in_code(&c, "123 456").await.err().filter(|_| totp.code(clock.unix_secs() / STEP) != "123456"),
            Some(Refused::Code)
        );
        let s = a.sign_in_code(&c, &totp.code(clock.unix_secs() / STEP)).await.expect("the second try");
        assert!(a.current(s.token.reveal()).await.expect("current").is_some());
        assert_eq!(
            a.sign_in_code(&c, &totp.code(clock.unix_secs() / STEP)).await.err(),
            Some(Refused::Expired),
            "a challenge is used once"
        );

        let c = challenge(&a).await;
        assert_eq!(a.sign_in_code(&c, &totp.code(clock.unix_secs() / STEP)).await.err(), Some(Refused::Code), "a code is used once");
        let s = a.sign_in_code(&c, &codes[0].to_uppercase()).await.expect("a recovery code");
        let sec = a.security(&s.account, &s.session).await.expect("security");
        assert_eq!(sec.recovery_left, 9);
        let c = challenge(&a).await;
        assert_eq!(a.sign_in_code(&c, &codes[0]).await.err(), Some(Refused::Code), "a recovery code is used once");
    }

    #[tokio::test]
    async fn a_challenge_lapses_and_guessing_is_slowed() {
        let (a, clock) = accounts();
        let (_, totp, _) = with_two_factor(&a, &clock).await;
        let c = challenge(&a).await;
        clock.advance(Duration::from_secs(5 * 60 + 1));
        assert_eq!(a.sign_in_code(&c, &totp.code(clock.unix_secs() / STEP)).await.err(), Some(Refused::Expired));
        assert_eq!(a.sign_in_code("not a challenge", "123456").await.err(), Some(Refused::Expired));

        let c = challenge(&a).await;
        let wrong = |n: u64| format!("{:06}", (n * 7919) % 1_000_000);
        let mut slowed = false;
        for n in 0..10 {
            let guess = wrong(n);
            if guess == totp.code(clock.unix_secs() / STEP) {
                continue;
            }
            if matches!(a.sign_in_code(&c, &guess).await, Err(Refused::Slow(_))) {
                slowed = true;
                break;
            }
        }
        assert!(slowed, "five wrong codes a minute");
    }

    #[tokio::test]
    async fn changes_need_sudo_mode() {
        let (a, clock) = accounts();
        let (token, totp, _) = with_two_factor(&a, &clock).await;
        clock.advance(Duration::from_secs(2 * 60 * 60 + 1));
        assert_eq!(a.two_factor_off(&token).await.err(), Some(Refused::Sudo));
        assert_eq!(a.new_recovery_codes(&token).await.err(), Some(Refused::Sudo));
        assert_eq!(a.totp_start(&token).await.err(), Some(Refused::Sudo));
        assert_eq!(a.sudo(&token, Some("wrong horse battery"), None).await.err(), Some(Refused::Wrong));
        assert_eq!(a.sudo(&token, None, None).await.err(), Some(Refused::Wrong));
        a.sudo(&token, None, Some(&totp.code(clock.unix_secs() / STEP))).await.expect("sudo by code");
        let codes = a.new_recovery_codes(&token).await.expect("new codes");
        assert_eq!(codes.len(), 10);
        clock.advance(Duration::from_secs(2 * 60 * 60 + 1));
        a.sudo(&token, Some(PASSWORD), None).await.expect("sudo by password");
        a.two_factor_off(&token).await.expect("off");
        assert!(matches!(a.sign_in("ada@example.com", PASSWORD, NET).await, Ok(SignIn::Done(_))), "no code once it is off");
        assert_eq!(a.new_recovery_codes(&token).await.err(), Some(Refused::NotOn));
        assert_eq!(a.totp_confirm(&token, "123456").await.err(), Some(Refused::Expired), "nothing pending");
    }

    #[tokio::test]
    async fn without_a_key_two_factor_cant_start_and_signed_out_is_refused() {
        let clock = Fake::default();
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let a = Accounts::new(Arc::new(MemStore::new()), Arc::new(clock), policy).expect("accounts");
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let SignIn::Done(s) = a.sign_in("ada@example.com", PASSWORD, NET).await.expect("sign in") else { panic!("a code") };
        assert_eq!(a.totp_start(s.token.reveal()).await.err(), Some(Refused::NoKey));
        assert_eq!(a.totp_start("nobody").await.err(), Some(Refused::SignedOut));
    }

    #[tokio::test]
    async fn the_owner_is_mailed_of_each_change() {
        let clock = Fake::default();
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let key = SealKey::from_base64(&SealKey::generate().expect("key")).expect("key");
        let outbox = Arc::new(crate::mail::Outbox::new());
        let a = Accounts::new(Arc::new(MemStore::new()), Arc::new(clock.clone()), policy)
            .expect("accounts")
            .with_seal(key)
            .with_mail(outbox.clone(), "https://mek.example");
        let (token, _, _) = with_two_factor(&a, &clock).await;
        a.new_recovery_codes(&token).await.expect("codes");
        a.two_factor_off(&token).await.expect("off");
        let subjects: Vec<String> = outbox.take().into_iter().map(|m| m.subject).collect();
        assert_eq!(
            subjects,
            [
                "Verify your email address for mek",
                "Two-factor is on for your mek account",
                "New recovery codes for your mek account",
                "Two-factor is off for your mek account",
            ]
        );
    }
}
