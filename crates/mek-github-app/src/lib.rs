//! The part of a GitHub App that mek and waaagh share (README.md): a webhook's signature, checked before
//! its body is parsed, and the App's key with the tokens it makes.
//!
//! - [`WebhookSecret`] checks a [`Signature`] over the exact bytes received, in constant time.
//! - [`AppKey`] reads the App's private key and signs the App's token (JWT) with it.
//! - [`Secret`] holds a token.
//!
//! **Credentials stay here.** The webhook secret, the App's key and the tokens show nothing in `Debug`, have
//! no `Display`, and this crate logs nothing: it depends on no crate that logs, and on no other mek crate
//! (`border::tests`).
#![deny(clippy::arithmetic_side_effects)]

#[cfg(test)]
mod border;
mod credentials;
mod signature;

pub use credentials::{AppKey, Secret};
pub use signature::{MIN_SECRET, Signature, WebhookSecret};
