//! People's accounts on mek (owner, 2026-12-18; docs/accounts.md): sign-up and sign-in with an email
//! address and a password, as GitHub and Cloudflare offer, beside sign-in with GitHub.
//!
//! - [`password`]: the rule a new password meets, and Argon2id hashes in the PHC string format.
//! - [`breach`]: whether a new password is in a known breach, asked without sending it.
//! - [`address`]: an email address, checked and folded to the form accounts are found by.
//! - [`token`]: a session's secret, and the digest that is all a store keeps of it.
//! - [`limit`]: token buckets per key (a network, an address), bounded in memory.
//! - [`store`]: where accounts and sessions are kept: in memory, or Postgres (feature `postgres`).
//! - [`service`]: sign-up, sign-in, the signed-in account and sign-out, over a store and a clock.
//! - [`two_factor`]: an authenticator app, recovery codes and sudo mode.
//! - [`webauthn`], [`cbor`] and [`passkeys`]: passkeys, checked on `ring`.
//! - [`security`] and [`device`]: devices and their sign-out, the security log, account deletion.
//! - [`grants`]: the role an account has in a tenant.
//! - [`mail`] and [`links`]: the letters mek mails, and the links in them that verify an address and
//!   reset a password.
//!
//! `mek serve` serves these only with `MEK_ACCOUNTS=on` (docs/accounts.md).

pub mod address;
pub mod breach;
pub mod cbor;
pub mod cli_login;
pub mod device;
pub mod grants;
pub mod limit;
pub mod links;
pub mod mail;
pub mod passkeys;
pub mod password;
pub mod qr;
pub mod recovery;
pub mod seal;
pub mod security;
pub mod service;
pub mod store;
pub mod token;
pub mod totp;
pub mod two_factor;
pub mod webauthn;

pub use address::Email;
pub use breach::Breaches;
pub use mail::{Mail, Mailer, Outbox};
pub use service::{Accounts, Policy, Refused, SignIn, SignedIn};
pub use store::{Account, MemStore, Session, Store, StoreError};
pub use token::Token;
