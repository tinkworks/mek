//! Signing in the command line (`mek auth login`) by a code its person approves on mek's pages: OAuth's
//! device authorization grant (RFC 8628), for mek's own command line alone.
//!
//! 1. The command line asks for a device code and a user code ([`Accounts::device_start`]), and shows the
//!    person the user code and `/account/device`.
//! 2. There, signed in, the person sees where the request came from, and approves it in sudo mode or
//!    denies it ([`Accounts::device_decide`]).
//! 3. The command line asks every few seconds ([`Accounts::device_poll`]); once approved, it gets a
//!    session of its own, marked as the command line's. That session is a bearer token: a browser's cookie
//!    never carries one, so it can read the account but never change it, and the person sees it with
//!    their other sessions and ends it there.
//!
//! The device code is 32 random bytes, kept as its SHA-256. The user code is 8 letters of 20 consonants,
//! about 34 bits, which is plenty for 15 minutes behind a signed-in person's sudo mode and a limit of 10
//! lookups and decisions a minute per account.
#![deny(clippy::arithmetic_side_effects)]

use crate::service::{Accounts, Refused, SignedIn};
use crate::store::{DeviceGrant, Grant};
use crate::token::Token;
use ring::rand::{SecureRandom, SystemRandom};
use std::time::Duration;

/// The letters of a user code: no vowel, so none spells a word, and none that looks like a digit.
const LETTERS: &[u8; 20] = b"BCDFGHJKLMNPQRSTVWXZ";

/// What the command line shows its person, and what it asks with.
#[derive(Debug)]
pub struct DeviceStart {
    pub device_code: Token,
    pub user_code: String,
    pub expires_in: Duration,
    pub interval: Duration,
}

/// A sign-in waiting, as its person sees it before deciding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceAsk {
    pub user_code: String,
    pub network: String,
    pub agent: Option<String>,
    pub created_ms: u64,
}

/// Where a command line's sign-in stands, as RFC 8628 names it.
#[derive(Debug)]
#[expect(clippy::large_enum_variant, reason = "made once per poll and taken apart at once; boxing buys nothing")]
pub enum Poll {
    /// `authorization_pending`.
    Pending,
    /// `slow_down`: asked sooner than the interval.
    SlowDown,
    /// `access_denied`.
    Denied,
    /// `expired_token`: unknown, stale, or already taken.
    Expired,
    Done(SignedIn),
}

/// A user code as typed: letters only, upper case, as `XXXX-XXXX`. `None` if it can't be one.
pub fn user_code(typed: &str) -> Option<String> {
    let letters: String = typed.chars().filter(char::is_ascii_alphabetic).map(|c| c.to_ascii_uppercase()).collect();
    if letters.len() != 8 || !letters.bytes().all(|b| LETTERS.contains(&b)) {
        return None;
    }
    Some(format!("{}-{}", &letters[..4], &letters[4..]))
}

fn new_user_code() -> Result<String, Refused> {
    let mut bytes = [0_u8; 8];
    SystemRandom::new().fill(&mut bytes).map_err(|_| Refused::Failed("no random bytes".into()))?;
    // 256 is a multiple of neither 20 nor a power of it; the bias of a byte mod 20 is under 7%, and the
    // code lives 15 minutes behind a rate limit and a signed-in person's approval.
    let letters: String = bytes.iter().map(|b| char::from(LETTERS[usize::from(*b % 20)])).collect();
    Ok(format!("{}-{}", &letters[..4], &letters[4..]))
}

impl Accounts {
    fn device_stale(&self) -> u64 {
        self.now_ms().saturating_sub(u64::try_from(self.policy.device_life.as_millis()).unwrap_or(u64::MAX))
    }

    /// Starts a command line's sign-in from `network`. Rate-limited per network.
    pub async fn device_start(&self, network: &str, user_agent: &str) -> Result<DeviceStart, Refused> {
        self.device_network.take(network).map_err(Refused::Slow)?;
        let device_code = Token::new().map_err(|e| Refused::Failed(e.to_string()))?;
        let agent = crate::device::label(user_agent);
        // A clash of live user codes is rare; a few tries make it vanishing.
        for _ in 0..4 {
            let grant = DeviceGrant {
                digest: device_code.digest(),
                user_code: new_user_code()?,
                created_ms: self.now_ms(),
                network: network.to_owned(),
                agent: Some(agent.clone()),
                grant: Grant::Waiting,
            };
            match self.store.device_start(&grant, self.device_stale()).await {
                Ok(()) => {
                    return Ok(DeviceStart {
                        device_code,
                        user_code: grant.user_code,
                        expires_in: self.policy.device_life,
                        interval: self.policy.device_interval,
                    });
                }
                Err(crate::store::StoreError::Taken) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(Refused::Failed("no free user code".into()))
    }

    /// The waiting sign-in a user code names, for the signed-in person to decide on.
    pub async fn device_ask(&self, session: &str, typed: &str) -> Result<Option<DeviceAsk>, Refused> {
        let (account, _) = self.signed_in(session).await?;
        self.device_account.take(&account.id).map_err(Refused::Slow)?;
        let Some(code) = user_code(typed) else { return Ok(None) };
        let found = self.store.device_by_code(&code, self.device_stale()).await?;
        Ok(found.filter(|g| g.grant == Grant::Waiting).map(|g| DeviceAsk {
            user_code: g.user_code,
            network: g.network,
            agent: g.agent,
            created_ms: g.created_ms,
        }))
    }

    /// Approves a waiting sign-in for the signed-in account, in sudo mode, or denies it. Answers whether one
    /// was waiting.
    pub async fn device_decide(&self, session: &str, typed: &str, approve: bool) -> Result<bool, Refused> {
        let (account, _) = if approve { self.in_sudo(session).await? } else { self.signed_in(session).await? };
        self.device_account.take(&account.id).map_err(Refused::Slow)?;
        let Some(code) = user_code(typed) else { return Ok(false) };
        let grant = if approve { Grant::Approved { account: account.id, generation: account.generation } } else { Grant::Denied };
        Ok(self.store.device_decide(&code, &grant, self.device_stale()).await?)
    }

    /// Where the sign-in a device code names stands; once approved, the command line's session.
    pub async fn device_poll(&self, device_code: &str) -> Result<Poll, Refused> {
        let Some(code) = Token::presented(device_code) else { return Ok(Poll::Expired) };
        let digest = code.digest();
        if self.device_polls.take(digest.as_str()).is_err() {
            return Ok(Poll::SlowDown);
        }
        let Some(found) = self.store.device_poll(&digest, self.device_stale()).await? else { return Ok(Poll::Expired) };
        let (account, generation) = match found.grant {
            Grant::Waiting => return Ok(Poll::Pending),
            Grant::Denied => return Ok(Poll::Denied),
            Grant::Approved { account, generation } => (account, generation),
        };
        let Some(account) = self.account_at(&account, generation).await? else { return Ok(Poll::Expired) };
        let signed = match self.start_as(account, true).await {
            Err(Refused::SignedOut) => return Ok(Poll::Expired),
            signed => signed?,
        };
        let agent = found.agent.unwrap_or_else(|| "mek".to_owned());
        self.signed_in_as(&signed, &agent, &found.network).await?;
        Ok(Poll::Done(signed))
    }

    /// The account a command line's token signs in, and its session.
    pub async fn cli_current(&self, token: &str) -> Result<Option<(crate::Account, crate::store::Session)>, Refused> {
        self.current_as(token, true).await
    }

    /// Ends a command line's session (`mek auth logout`). Ending one that isn't there is no error.
    pub async fn cli_sign_out(&self, token: &str) -> Result<(), Refused> {
        if let Some((account, session)) = self.cli_current(token).await? {
            self.store.end(&session.digest).await?;
            self.record(&account.id, crate::store::EventKind::SignOut, session.network.as_deref(), session.agent.as_deref()).await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::password::Cost;
    use crate::service::Policy;
    use crate::store::MemStore;
    use mek_core::clock::Fake;
    use std::sync::Arc;

    const NET: &str = "192.0.2.1";
    const PASSWORD: &str = "correct horse battery";
    const CLI: &str = "mek/0.1.0 (Mac OS X; aarch64)";

    async fn accounts() -> (Accounts, Fake, String) {
        let clock = Fake::default();
        let policy = Policy { cost: Cost { memory_kib: 64, passes: 1, lanes: 1 }, ..Policy::default() };
        let a = Accounts::new(Arc::new(MemStore::new()), Arc::new(clock.clone()), policy).expect("accounts");
        a.sign_up("ada@example.com", PASSWORD, NET).await.expect("sign up");
        let crate::SignIn::Done(s) = a.sign_in("ada@example.com", PASSWORD, NET).await.expect("sign in") else { panic!("a code") };
        (a, clock, s.token.reveal().to_owned())
    }

    #[test]
    fn a_user_code_is_read_as_typed() {
        assert_eq!(user_code("bcdf-ghjk"), Some("BCDF-GHJK".into()));
        assert_eq!(user_code(" BCDF GHJK "), Some("BCDF-GHJK".into()));
        assert_eq!(user_code("BCDFGHJK"), Some("BCDF-GHJK".into()));
        assert_eq!(user_code("ABCD-GHJK"), None, "a vowel is never in one");
        assert_eq!(user_code("BCDF-GHJ"), None);
        assert_eq!(user_code("BCDF-GHJKL"), None);
        for _ in 0..50 {
            let made = new_user_code().expect("made");
            assert_eq!(user_code(&made).as_deref(), Some(made.as_str()));
        }
    }

    #[tokio::test]
    async fn approved_in_sudo_mode_the_command_line_gets_a_session_of_its_own() {
        let (a, clock, browser) = accounts().await;
        clock.advance(Duration::from_hours(3));
        let stale = a.device_start("198.51.100.7", CLI).await.expect("start");
        assert_eq!(a.device_decide(&browser, &stale.user_code, true).await, Err(Refused::Sudo), "approving needs sudo mode");
        a.sudo(&browser, Some(PASSWORD), None).await.expect("sudo");

        let start = a.device_start("198.51.100.7", CLI).await.expect("start");
        let device = start.device_code.reveal().to_owned();
        assert!(matches!(a.device_poll(&device).await, Ok(Poll::Pending)));
        assert!(matches!(a.device_poll(&device).await, Ok(Poll::SlowDown)), "sooner than the interval");
        let ask = a.device_ask(&browser, &start.user_code.to_lowercase()).await.expect("ask").expect("waiting");
        assert_eq!((ask.network.as_str(), ask.agent.as_deref()), ("198.51.100.7", Some("mek on macOS")));
        assert!(a.device_decide(&browser, &start.user_code, true).await.expect("approve"));
        clock.advance(Duration::from_secs(5));
        let Ok(Poll::Done(signed)) = a.device_poll(&device).await else { panic!("not done") };
        assert!(signed.session.cli && signed.session.sudo_ms.is_none());
        let cli = signed.token.reveal();
        assert!(a.cli_current(cli).await.expect("cli").is_some());
        assert!(a.current(cli).await.expect("browser").is_none(), "never a browser's session");
        assert!(a.cli_current(&browser).await.expect("cli").is_none(), "nor the other way");
        clock.advance(Duration::from_secs(5));
        assert!(matches!(a.device_poll(&device).await, Ok(Poll::Expired)), "taken once");
        let devices = a.devices(&browser).await.expect("devices");
        assert!(devices.iter().any(|d| d.agent.as_deref() == Some("mek on macOS")), "{devices:?}");

        a.cli_sign_out(cli).await.expect("sign out");
        assert!(a.cli_current(cli).await.expect("cli").is_none());
    }

    #[tokio::test]
    async fn denied_stale_and_unknown_sign_ins_never_become_sessions() {
        let (a, clock, browser) = accounts().await;
        let start = a.device_start(NET, CLI).await.expect("start");
        assert!(a.device_decide(&browser, &start.user_code, false).await.expect("deny"), "denying needs no sudo mode");
        assert!(matches!(a.device_poll(start.device_code.reveal()).await, Ok(Poll::Denied)));
        assert!(!a.device_decide(&browser, &start.user_code, true).await.expect("decided"), "gone");

        let late = a.device_start(NET, CLI).await.expect("start");
        clock.advance(Duration::from_mins(16));
        assert_eq!(a.device_ask(&browser, &late.user_code).await, Ok(None), "stale");
        assert!(matches!(a.device_poll(late.device_code.reveal()).await, Ok(Poll::Expired)));
        assert!(matches!(a.device_poll("not a code").await, Ok(Poll::Expired)));
        assert_eq!(a.device_ask("nope", "BCDF-GHJK").await, Err(Refused::SignedOut));
    }

    #[tokio::test]
    async fn starts_are_limited_per_network() {
        let (a, _, _) = accounts().await;
        for _ in 0..5 {
            a.device_start(NET, CLI).await.expect("start");
        }
        assert!(matches!(a.device_start(NET, CLI).await, Err(Refused::Slow(_))));
        a.device_start("198.51.100.9", CLI).await.expect("another network");
    }

    #[tokio::test]
    async fn guessing_codes_is_limited_per_account() {
        let (a, clock, browser) = accounts().await;
        for _ in 0..10 {
            assert_eq!(a.device_ask(&browser, "BCDF-GHJK").await, Ok(None));
        }
        assert!(matches!(a.device_ask(&browser, "BCDF-GHJK").await, Err(Refused::Slow(_))));
        assert!(matches!(a.device_decide(&browser, "BCDF-GHJK", false).await, Err(Refused::Slow(_))), "deciding counts too");
        clock.advance(Duration::from_mins(1));
        assert!(!a.device_decide(&browser, "BCDF-GHJK", false).await.expect("again"));
    }

    #[tokio::test]
    async fn a_command_lines_session_is_kept_under_another_digest_than_a_browsers() {
        let (a, _, browser) = accounts().await;
        a.sudo(&browser, Some(PASSWORD), None).await.expect("sudo");
        let start = a.device_start(NET, CLI).await.expect("start");
        assert!(a.device_decide(&browser, &start.user_code, true).await.expect("approve"));
        let Ok(Poll::Done(signed)) = a.device_poll(start.device_code.reveal()).await else { panic!("not done") };
        // A version before command lines looks sessions up by `digest()` alone, and must not find it.
        assert!(a.store.session(&signed.token.digest()).await.expect("store").is_none());
        assert!(a.store.session(&signed.token.cli_digest()).await.expect("store").is_some());
    }
}
