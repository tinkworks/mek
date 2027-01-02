//! Postgres [`Store`], over `mek-db`'s pool (migration `000014_accounts`). The address's uniqueness is
//! the table's: two sign-ups racing for one address make one account.

use super::{
    Account, Ceremony, Challenge, DeviceGrant, Event, EventKind, Grant, MailToken, Passkey, PasskeyChallenge, Purpose, Session, Store,
    StoreError, TotpState,
};
use crate::address::Email;
use crate::grants::{CliSession, Role, RoleChange, TenantRole, Written, account_name};
use crate::password::Hash;
use crate::token::Digest;
use crate::webauthn::PublicKey;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mek_core::cache::BoxFut;
use mek_db::pg::Pool;
use mek_db::pg::tokio_postgres::{Row, Transaction};
use mek_ux::term::Term;

pub struct PgStore {
    pool: Pool,
}

fn store(e: impl std::fmt::Display) -> StoreError {
    StoreError::Store(e.to_string())
}

fn ms(v: u64) -> Result<i64, StoreError> {
    i64::try_from(v).map_err(store)
}

fn back(v: i64) -> Result<u64, StoreError> {
    u64::try_from(v).map_err(store)
}

impl PgStore {
    pub fn new(pool: Pool) -> Self {
        PgStore { pool }
    }
}

const ACCOUNT: &str = "SELECT id, email, password, created_ms, verified_ms, generation FROM mek_account";

fn account(row: &Row) -> Result<Account, StoreError> {
    let email: String = row.get("email");
    let password: String = row.get("password");
    Ok(Account {
        id: row.get("id"),
        email: Email::parse(&email).map_err(|_| store("a kept address doesn't read"))?,
        password: Hash::parse(&password).map_err(|_| store("a kept password hash doesn't read"))?,
        created_ms: back(row.get("created_ms"))?,
        verified_ms: row.get::<_, Option<i64>>("verified_ms").map(back).transpose()?,
        generation: back(row.get("generation"))?,
    })
}

fn session(row: &Row) -> Result<Session, StoreError> {
    Ok(Session {
        digest: Digest::stored(row.get("digest")),
        account: row.get("account"),
        created_ms: back(row.get("created_ms"))?,
        seen_ms: back(row.get("seen_ms"))?,
        sudo_ms: row.get::<_, Option<i64>>("sudo_ms").map(back).transpose()?,
        agent: row.get("agent"),
        network: row.get("network"),
        cli: row.get("cli"),
        generation: back(row.get("generation"))?,
    })
}

/// A session, with its account's generation, read in the same statement: a reset between two would say the new one.
const SESSION: &str = "SELECT digest, account, created_ms, seen_ms, sudo_ms, agent, network, cli, \
    (SELECT generation FROM mek_account WHERE id = account) AS generation FROM mek_account_session";

const DEVICE: &str = "SELECT digest, user_code, created_ms, network, agent, state, account, \
    (SELECT generation FROM mek_account WHERE id = account) AS generation FROM mek_account_device";

/// Waits for a reset of the account's password under way, then refuses if `generation` is no longer the account's. It
/// stays so until the transaction ends.
async fn still(tx: &Transaction<'_>, account: &str, generation: u64) -> Result<(), StoreError> {
    let row = tx.query_opt("SELECT generation FROM mek_account WHERE id = $1 FOR SHARE", &[&account]).await.map_err(store)?;
    let now: i64 = row.ok_or_else(|| store(format!("no account {account}")))?.get("generation");
    if back(now)? == generation { Ok(()) } else { Err(StoreError::Superseded) }
}

fn grant_columns(grant: &Grant) -> (&'static str, Option<&str>) {
    match grant {
        Grant::Waiting => ("waiting", None),
        Grant::Approved { account, .. } => ("approved", Some(account.as_str())),
        Grant::Denied => ("denied", None),
    }
}

fn device(row: &Row) -> Result<DeviceGrant, StoreError> {
    let state: String = row.get("state");
    let account: Option<String> = row.get("account");
    let grant = match (state.as_str(), account) {
        ("waiting", _) => Grant::Waiting,
        ("approved", Some(account)) => Grant::Approved { account, generation: back(row.get("generation"))? },
        ("denied", _) => Grant::Denied,
        _ => return Err(store("a kept sign-in's state doesn't read")),
    };
    Ok(DeviceGrant {
        digest: Digest::stored(row.get("digest")),
        user_code: row.get("user_code"),
        created_ms: back(row.get("created_ms"))?,
        network: row.get("network"),
        agent: row.get("agent"),
        grant,
    })
}

const PASSKEY: &str = "SELECT id, account, public_key, counter, name, created_ms, used_ms FROM mek_account_passkey";

fn passkey(row: &Row) -> Result<Passkey, StoreError> {
    let key: String = row.get("public_key");
    Ok(Passkey {
        id: row.get("id"),
        account: row.get("account"),
        key: PublicKey::from_stored(&key).ok_or_else(|| store("a kept passkey's key doesn't read"))?,
        counter: u32::try_from(row.get::<_, i64>("counter")).map_err(store)?,
        name: row.get("name"),
        created_ms: back(row.get("created_ms"))?,
        used_ms: row.get::<_, Option<i64>>("used_ms").map(back).transpose()?,
    })
}

fn mail_token(row: &Row, purpose: Purpose) -> Result<MailToken, StoreError> {
    let created_ms = back(row.get("created_ms"))?;
    Ok(MailToken { digest: Digest::stored(row.get("digest")), account: row.get("account"), purpose, created_ms })
}

fn role(name: &str) -> Result<Role, StoreError> {
    Role::parse(name).ok_or_else(|| store("a kept role doesn't read"))
}

/// The lock's first half: changes of accounts' roles. The second is the tenant's hash.
const LOCK: i32 = 1_505_733_267;

/// Waits for the tenant's other changes of roles, then says whether `by` may make one: always without one, else if its
/// session is there and its account an admin. The session stays until the transaction ends, and with it the account.
async fn may_change(tx: &Transaction<'_>, tenant: &str, by: Option<&CliSession>) -> Result<bool, StoreError> {
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&LOCK, &tenant]).await.map_err(store)?;
    let Some(by) = by else { return Ok(true) };
    let session = "SELECT 1 FROM mek_account_session WHERE digest = $1 AND account = $2 FOR SHARE";
    if tx.query_opt(session, &[&by.session.as_str(), &by.account]).await.map_err(store)?.is_none() {
        return Ok(false);
    }
    let admin = "SELECT 1 FROM mek_account_grant WHERE account = $1 AND tenant = $2 AND role = 'admin'";
    Ok(tx.query_opt(admin, &[&by.account, &tenant]).await.map_err(store)?.is_some())
}

const LOG_ROLE: &str = "INSERT INTO mek_account_grant_log (tenant, account, role, actor, at_ms) VALUES ($1, $2, $3, $4, $5)";

fn sealed(text: Option<String>) -> Result<Option<Vec<u8>>, StoreError> {
    text.map(|t| STANDARD.decode(t).map_err(|_| store("a sealed secret isn't base64"))).transpose()
}

impl Store for PgStore {
    fn create<'a>(&'a self, a: &'a Account) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let verified = a.verified_ms.map(ms).transpose()?;
            let client = self.pool.get().await.map_err(store)?;
            let made = client
                .execute(
                    "INSERT INTO mek_account (id, email, password, created_ms, verified_ms, generation) VALUES ($1, $2, $3, $4, $5, $6) \
                     ON CONFLICT DO NOTHING",
                    &[&a.id, &a.email.as_str(), &a.password.as_str(), &ms(a.created_ms)?, &verified, &ms(a.generation)?],
                )
                .await
                .map_err(store)?;
            if made == 0 { Err(StoreError::Taken) } else { Ok(()) }
        })
    }

    fn by_email<'a>(&'a self, email: &'a Email) -> BoxFut<'a, Result<Option<Account>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client.query_opt(&format!("{ACCOUNT} WHERE email = $1"), &[&email.as_str()]).await.map_err(store)?;
            row.as_ref().map(account).transpose()
        })
    }

    fn by_id<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Account>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client.query_opt(&format!("{ACCOUNT} WHERE id = $1"), &[&id]).await.map_err(store)?;
            row.as_ref().map(account).transpose()
        })
    }

    fn set_password<'a>(&'a self, id: &'a str, hash: &'a Hash, generation: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let set = "UPDATE mek_account SET password = $2 WHERE id = $1 AND generation = $3";
            let n = client.execute(set, &[&id, &hash.as_str(), &ms(generation)?]).await.map_err(store)?;
            if n == 0 { Err(StoreError::Superseded) } else { Ok(()) }
        })
    }

    fn reset<'a>(&'a self, id: &'a str, hash: &'a Hash, link: &'a Digest, at_ms: u64) -> BoxFut<'a, Result<Option<u64>, StoreError>> {
        Box::pin(async move {
            let at = ms(at_ms)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            let changed = tx
                .query_opt(
                    "UPDATE mek_account SET password = $2, verified_ms = LEAST(COALESCE(verified_ms, $3), $3), \
                     generation = generation + 1 WHERE id = $1 RETURNING verified_ms",
                    &[&id, &hash.as_str(), &at],
                )
                .await
                .map_err(store)?;
            let Some(row) = changed else { return Ok(None) };
            let verified: i64 = row.get("verified_ms");
            let taken = "DELETE FROM mek_account_mail_token WHERE digest = $1 AND account = $2 AND purpose = 'reset'";
            if tx.execute(taken, &[&link.as_str(), &id]).await.map_err(store)? == 0 {
                // Used by another reset meanwhile: the transaction is dropped, and with it the change.
                return Ok(None);
            }
            for gone in [
                "DELETE FROM mek_account_session WHERE account = $1",
                "DELETE FROM mek_account_challenge WHERE account = $1",
                "DELETE FROM mek_account_passkey_challenge WHERE account = $1",
                "DELETE FROM mek_account_device WHERE account = $1",
                "DELETE FROM mek_account_mail_token WHERE account = $1 AND purpose = 'reset'",
            ] {
                tx.execute(gone, &[&id]).await.map_err(store)?;
            }
            let passkeys = tx
                .execute("DELETE FROM mek_account_passkey WHERE account = $1 AND created_ms <= $2", &[&id, &verified])
                .await
                .map_err(store)?;
            tx.commit().await.map_err(store)?;
            Ok(Some(passkeys))
        })
    }

    fn start<'a>(&'a self, s: &'a Session) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            still(&tx, &s.account, s.generation).await?;
            tx.execute(
                "INSERT INTO mek_account_session (digest, account, created_ms, seen_ms, sudo_ms, agent, network, cli) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[
                    &s.digest.as_str(),
                    &s.account,
                    &ms(s.created_ms)?,
                    &ms(s.seen_ms)?,
                    &s.sudo_ms.map(ms).transpose()?,
                    &s.agent,
                    &s.network,
                    &s.cli,
                ],
            )
            .await
            .map_err(store)?;
            tx.commit().await.map_err(store)
        })
    }

    fn session<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<Option<Session>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client.query_opt(&format!("{SESSION} WHERE digest = $1"), &[&digest.as_str()]).await.map_err(store)?;
            row.as_ref().map(session).transpose()
        })
    }

    fn seen<'a>(&'a self, digest: &'a Digest, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute(
                    "UPDATE mek_account_session SET seen_ms = GREATEST(seen_ms, $2) WHERE digest = $1",
                    &[&digest.as_str(), &ms(at_ms)?],
                )
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn end<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client.execute("DELETE FROM mek_account_session WHERE digest = $1", &[&digest.as_str()]).await.map_err(store)?;
            Ok(())
        })
    }

    fn end_all<'a>(&'a self, account: &'a str, keep: Option<&'a Digest>) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let keep = keep.map(Digest::as_str);
            client
                .execute("DELETE FROM mek_account_session WHERE account = $1 AND ($2::text IS NULL OR digest <> $2)", &[&account, &keep])
                .await
                .map_err(store)
        })
    }

    fn sudo<'a>(&'a self, digest: &'a Digest, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute("UPDATE mek_account_session SET sudo_ms = $2 WHERE digest = $1", &[&digest.as_str(), &ms(at_ms)?])
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn totp<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<TotpState, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_opt("SELECT sealed, pending, last_step, enabled_ms FROM mek_account_totp WHERE account = $1", &[&account])
                .await
                .map_err(store)?;
            let Some(row) = row else { return Ok(TotpState::default()) };
            Ok(TotpState {
                sealed: sealed(row.get("sealed"))?,
                pending: sealed(row.get("pending"))?,
                last_step: row.get::<_, Option<i64>>("last_step").map(back).transpose()?,
                enabled_ms: row.get::<_, Option<i64>>("enabled_ms").map(back).transpose()?,
            })
        })
    }

    fn set_pending_totp<'a>(&'a self, account: &'a str, sealed: &'a [u8]) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute(
                    "INSERT INTO mek_account_totp (account, pending) VALUES ($1, $2) ON CONFLICT (account) DO UPDATE SET pending = EXCLUDED.pending",
                    &[&account, &STANDARD.encode(sealed)],
                )
                .await
                .map_err(store)?;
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
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            still(&tx, account, generation).await?;
            tx.execute(
                "INSERT INTO mek_account_totp (account, sealed, pending, last_step, enabled_ms) VALUES ($1, $2, NULL, $3, $4) \
                 ON CONFLICT (account) DO UPDATE SET sealed = EXCLUDED.sealed, pending = NULL, last_step = EXCLUDED.last_step, \
                 enabled_ms = EXCLUDED.enabled_ms",
                &[&account, &STANDARD.encode(sealed), &ms(step)?, &ms(at_ms)?],
            )
            .await
            .map_err(store)?;
            tx.execute("DELETE FROM mek_account_recovery WHERE account = $1", &[&account]).await.map_err(store)?;
            for code in recovery {
                tx.execute("INSERT INTO mek_account_recovery (account, digest) VALUES ($1, $2)", &[&account, &code.as_str()])
                    .await
                    .map_err(store)?;
            }
            tx.commit().await.map_err(store)
        })
    }

    fn use_step<'a>(&'a self, account: &'a str, step: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let n = client
                .execute(
                    "UPDATE mek_account_totp SET last_step = $2 WHERE account = $1 AND sealed IS NOT NULL \
                     AND (last_step IS NULL OR last_step < $2)",
                    &[&account, &ms(step)?],
                )
                .await
                .map_err(store)?;
            Ok(n == 1)
        })
    }

    fn disable_two_factor<'a>(&'a self, account: &'a str, generation: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            still(&tx, account, generation).await?;
            tx.execute("DELETE FROM mek_account_totp WHERE account = $1", &[&account]).await.map_err(store)?;
            tx.execute("DELETE FROM mek_account_recovery WHERE account = $1", &[&account]).await.map_err(store)?;
            tx.commit().await.map_err(store)
        })
    }

    fn set_recovery<'a>(&'a self, account: &'a str, codes: &'a [Digest], generation: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            still(&tx, account, generation).await?;
            tx.execute("DELETE FROM mek_account_recovery WHERE account = $1", &[&account]).await.map_err(store)?;
            for code in codes {
                tx.execute("INSERT INTO mek_account_recovery (account, digest) VALUES ($1, $2)", &[&account, &code.as_str()])
                    .await
                    .map_err(store)?;
            }
            tx.commit().await.map_err(store)
        })
    }

    fn use_recovery<'a>(&'a self, account: &'a str, code: &'a Digest) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let n = client
                .execute("DELETE FROM mek_account_recovery WHERE account = $1 AND digest = $2", &[&account, &code.as_str()])
                .await
                .map_err(store)?;
            Ok(n == 1)
        })
    }

    fn recovery_left<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<u64, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row =
                client.query_one("SELECT count(*) AS n FROM mek_account_recovery WHERE account = $1", &[&account]).await.map_err(store)?;
            back(row.get("n"))
        })
    }

    fn challenge<'a>(&'a self, c: &'a Challenge) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            still(&tx, &c.account, c.generation).await?;
            tx.execute(
                "INSERT INTO mek_account_challenge (digest, account, created_ms) VALUES ($1, $2, $3)",
                &[&c.digest.as_str(), &c.account, &ms(c.created_ms)?],
            )
            .await
            .map_err(store)?;
            tx.commit().await.map_err(store)
        })
    }

    fn take_challenge<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<Option<Challenge>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_opt(
                    "DELETE FROM mek_account_challenge WHERE digest = $1 RETURNING digest, account, created_ms, \
                     (SELECT generation FROM mek_account WHERE id = account) AS generation",
                    &[&digest.as_str()],
                )
                .await
                .map_err(store)?;
            row.map(|r| {
                Ok(Challenge {
                    digest: Digest::stored(r.get("digest")),
                    account: r.get("account"),
                    created_ms: back(r.get("created_ms"))?,
                    generation: back(r.get("generation"))?,
                })
            })
            .transpose()
        })
    }

    fn set_verified<'a>(&'a self, id: &'a str, at_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute("UPDATE mek_account SET verified_ms = LEAST(COALESCE(verified_ms, $2), $2) WHERE id = $1", &[&id, &ms(at_ms)?])
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn mail_token<'a>(&'a self, t: &'a MailToken) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute(
                    "INSERT INTO mek_account_mail_token (digest, account, purpose, created_ms) VALUES ($1, $2, $3, $4)",
                    &[&t.digest.as_str(), &t.account, &t.purpose.as_str(), &ms(t.created_ms)?],
                )
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn find_mail_token<'a>(&'a self, digest: &'a Digest, purpose: Purpose) -> BoxFut<'a, Result<Option<MailToken>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let find = "SELECT digest, account, created_ms FROM mek_account_mail_token WHERE digest = $1 AND purpose = $2";
            let row = client.query_opt(find, &[&digest.as_str(), &purpose.as_str()]).await.map_err(store)?;
            row.map(|r| mail_token(&r, purpose)).transpose()
        })
    }

    fn take_mail_token<'a>(&'a self, digest: &'a Digest, purpose: Purpose) -> BoxFut<'a, Result<Option<MailToken>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_opt(
                    "DELETE FROM mek_account_mail_token WHERE digest = $1 AND purpose = $2 RETURNING digest, account, created_ms",
                    &[&digest.as_str(), &purpose.as_str()],
                )
                .await
                .map_err(store)?;
            row.map(|r| mail_token(&r, purpose)).transpose()
        })
    }

    fn drop_mail_tokens<'a>(&'a self, account: &'a str, purpose: Purpose) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute("DELETE FROM mek_account_mail_token WHERE account = $1 AND purpose = $2", &[&account, &purpose.as_str()])
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn term<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<Option<Term>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client.query_opt("SELECT term FROM mek_account_term WHERE account = $1", &[&account]).await.map_err(store)?;
            row.map(|r| {
                let id: String = r.get("term");
                Term::parse(&id).ok_or_else(|| store("a kept term doesn't read"))
            })
            .transpose()
        })
    }

    fn set_term<'a>(&'a self, account: &'a str, term: Term) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute(
                    "INSERT INTO mek_account_term (account, term) VALUES ($1, $2) ON CONFLICT (account) DO UPDATE SET term = EXCLUDED.term",
                    &[&account, &term.id()],
                )
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn add_passkey<'a>(&'a self, p: &'a Passkey, generation: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let used = p.used_ms.map(ms).transpose()?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            still(&tx, &p.account, generation).await?;
            let made = tx
                .execute(
                    "INSERT INTO mek_account_passkey (id, account, public_key, counter, name, created_ms, used_ms) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
                    &[&p.id, &p.account, &p.key.stored(), &i64::from(p.counter), &p.name, &ms(p.created_ms)?, &used],
                )
                .await
                .map_err(store)?;
            if made == 0 { Err(StoreError::Taken) } else { tx.commit().await.map_err(store) }
        })
    }

    fn passkeys<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<Vec<Passkey>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let rows = client.query(&format!("{PASSKEY} WHERE account = $1 ORDER BY created_ms, id"), &[&account]).await.map_err(store)?;
            rows.iter().map(passkey).collect()
        })
    }

    fn passkey<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Passkey>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client.query_opt(&format!("{PASSKEY} WHERE id = $1"), &[&id]).await.map_err(store)?;
            row.as_ref().map(passkey).transpose()
        })
    }

    fn remove_passkey<'a>(&'a self, account: &'a str, id: &'a str) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let n =
                client.execute("DELETE FROM mek_account_passkey WHERE account = $1 AND id = $2", &[&account, &id]).await.map_err(store)?;
            Ok(n > 0)
        })
    }

    fn use_passkey<'a>(&'a self, id: &'a str, counter: u32, at_ms: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let n = client
                .execute(
                    "UPDATE mek_account_passkey SET counter = $2, used_ms = $3 \
                     WHERE id = $1 AND (counter < $2 OR (counter = 0 AND $2 = 0))",
                    &[&id, &i64::from(counter), &ms(at_ms)?],
                )
                .await
                .map_err(store)?;
            Ok(n > 0)
        })
    }

    fn passkey_challenge<'a>(&'a self, c: &'a PasskeyChallenge, stale_before_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute("DELETE FROM mek_account_passkey_challenge WHERE created_ms < $1", &[&ms(stale_before_ms)?])
                .await
                .map_err(store)?;
            client
                .execute(
                    "INSERT INTO mek_account_passkey_challenge (digest, account, ceremony, created_ms) VALUES ($1, $2, $3, $4)",
                    &[&c.digest.as_str(), &c.account, &c.ceremony.as_str(), &ms(c.created_ms)?],
                )
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn take_passkey_challenge<'a>(&'a self, digest: &'a Digest) -> BoxFut<'a, Result<Option<PasskeyChallenge>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_opt(
                    "DELETE FROM mek_account_passkey_challenge WHERE digest = $1 RETURNING digest, account, ceremony, created_ms",
                    &[&digest.as_str()],
                )
                .await
                .map_err(store)?;
            row.map(|r| {
                let ceremony: String = r.get("ceremony");
                Ok(PasskeyChallenge {
                    digest: Digest::stored(r.get("digest")),
                    account: r.get("account"),
                    ceremony: Ceremony::parse(&ceremony).ok_or_else(|| store("a kept ceremony doesn't read"))?,
                    created_ms: back(r.get("created_ms"))?,
                })
            })
            .transpose()
        })
    }

    fn sessions<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<Vec<Session>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let rows = client
                .query(&format!("{SESSION} WHERE account = $1 ORDER BY created_ms DESC, digest"), &[&account])
                .await
                .map_err(store)?;
            rows.iter().map(session).collect()
        })
    }

    fn describe<'a>(&'a self, digest: &'a Digest, agent: &'a str, network: &'a str) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client
                .execute("UPDATE mek_account_session SET agent = $2, network = $3 WHERE digest = $1", &[&digest.as_str(), &agent, &network])
                .await
                .map_err(store)?;
            Ok(())
        })
    }

    fn log<'a>(&'a self, e: &'a Event, stale_before_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let at = ms(e.at_ms)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            tx.execute("DELETE FROM mek_account_event WHERE account = $1 AND at_ms < $2", &[&e.account, &ms(stale_before_ms)?])
                .await
                .map_err(store)?;
            if e.kind == EventKind::SignInFailed {
                // One at a time per account, so that two at once are one entry too.
                tx.execute("SELECT 1 FROM mek_account WHERE id = $1 FOR NO KEY UPDATE", &[&e.account]).await.map_err(store)?;
                let joined = tx
                    .execute(
                        "UPDATE mek_account_event SET count = count + 1, first_ms = LEAST(COALESCE(first_ms, at_ms), $2), \
                         at_ms = GREATEST(at_ms, $2), network = CASE WHEN network = $3 THEN network END \
                         WHERE kind = $4 AND id = (SELECT id FROM mek_account_event WHERE account = $1 ORDER BY at_ms DESC, id DESC LIMIT 1)",
                        &[&e.account, &at, &e.network, &e.kind.as_str()],
                    )
                    .await
                    .map_err(store)?;
                if joined > 0 {
                    return tx.commit().await.map_err(store);
                }
            }
            tx.execute(
                "INSERT INTO mek_account_event (account, at_ms, kind, network, agent) VALUES ($1, $2, $3, $4, $5)",
                &[&e.account, &at, &e.kind.as_str(), &e.network, &e.agent],
            )
            .await
            .map_err(store)?;
            tx.commit().await.map_err(store)
        })
    }

    fn events<'a>(&'a self, account: &'a str, limit: u32) -> BoxFut<'a, Result<Vec<Event>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let rows = client
                .query(
                    "SELECT account, at_ms, kind, network, agent, count, COALESCE(first_ms, at_ms) AS first_ms FROM mek_account_event WHERE account = $1 \
                     ORDER BY at_ms DESC, id DESC LIMIT $2",
                    &[&account, &i64::from(limit)],
                )
                .await
                .map_err(store)?;
            rows.iter()
                .map(|r| {
                    let kind: String = r.get("kind");
                    Ok(Event {
                        account: r.get("account"),
                        at_ms: back(r.get("at_ms"))?,
                        kind: EventKind::parse(&kind).ok_or_else(|| store("a kept event kind doesn't read"))?,
                        network: r.get("network"),
                        agent: r.get("agent"),
                        count: back(r.get("count"))?,
                        first_ms: back(r.get("first_ms"))?,
                    })
                })
                .collect()
        })
    }

    fn known_agent<'a>(&'a self, account: &'a str, agent: &'a str, since_ms: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM mek_account_event WHERE account = $1 AND kind = 'signin' AND agent = $2 AND at_ms >= $3) AS known",
                    &[&account, &agent, &ms(since_ms)?],
                )
                .await
                .map_err(store)?;
            Ok(row.get("known"))
        })
    }

    fn device_start<'a>(&'a self, g: &'a DeviceGrant, stale_before_ms: u64) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            client.execute("DELETE FROM mek_account_device WHERE created_ms < $1", &[&ms(stale_before_ms)?]).await.map_err(store)?;
            let (state, account) = grant_columns(&g.grant);
            let n = client
                .execute(
                    "INSERT INTO mek_account_device (digest, user_code, created_ms, network, agent, state, account) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
                    &[&g.digest.as_str(), &g.user_code, &ms(g.created_ms)?, &g.network, &g.agent, &state, &account],
                )
                .await
                .map_err(store)?;
            if n == 0 { Err(StoreError::Taken) } else { Ok(()) }
        })
    }

    fn device_by_code<'a>(&'a self, user_code: &'a str, stale_before_ms: u64) -> BoxFut<'a, Result<Option<DeviceGrant>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_opt(&format!("{DEVICE} WHERE user_code = $1 AND created_ms >= $2"), &[&user_code, &ms(stale_before_ms)?])
                .await
                .map_err(store)?;
            row.as_ref().map(device).transpose()
        })
    }

    fn device_decide<'a>(&'a self, user_code: &'a str, grant: &'a Grant, stale_before_ms: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            if let Grant::Approved { account, generation } = grant {
                still(&tx, account, *generation).await?;
            }
            let (state, account) = grant_columns(grant);
            let n = tx
                .execute(
                    "UPDATE mek_account_device SET state = $2, account = $3 \
                     WHERE user_code = $1 AND created_ms >= $4 AND state = 'waiting'",
                    &[&user_code, &state, &account, &ms(stale_before_ms)?],
                )
                .await
                .map_err(store)?;
            tx.commit().await.map_err(store)?;
            Ok(n > 0)
        })
    }

    fn device_poll<'a>(&'a self, digest: &'a Digest, stale_before_ms: u64) -> BoxFut<'a, Result<Option<DeviceGrant>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let since = ms(stale_before_ms)?;
            // A decided one is taken in the same statement, so two asks can't both have it.
            let taken = client
                .query_opt(
                    "DELETE FROM mek_account_device WHERE digest = $1 AND created_ms >= $2 AND state <> 'waiting' \
                     RETURNING digest, user_code, created_ms, network, agent, state, account, \
                     (SELECT generation FROM mek_account WHERE id = account) AS generation",
                    &[&digest.as_str(), &since],
                )
                .await
                .map_err(store)?;
            let row = match taken {
                Some(row) => Some(row),
                None => client
                    .query_opt(
                        &format!("{DEVICE} WHERE digest = $1 AND created_ms >= $2 AND state = 'waiting'"),
                        &[&digest.as_str(), &since],
                    )
                    .await
                    .map_err(store)?,
            };
            row.as_ref().map(device).transpose()
        })
    }

    fn role<'a>(&'a self, account: &'a str, tenant: &'a str) -> BoxFut<'a, Result<Option<Role>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_opt("SELECT role FROM mek_account_grant WHERE account = $1 AND tenant = $2", &[&account, &tenant])
                .await
                .map_err(store)?;
            row.map(|r| role(r.get("role"))).transpose()
        })
    }

    fn has_role<'a>(&'a self, account: &'a str) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let row = client
                .query_one("SELECT EXISTS (SELECT 1 FROM mek_account_grant WHERE account = $1) AS any_role", &[&account])
                .await
                .map_err(store)?;
            Ok(row.get("any_role"))
        })
    }

    fn give_role<'a>(&'a self, g: &'a TenantRole, by: Option<&'a CliSession>) -> BoxFut<'a, Result<Written, StoreError>> {
        Box::pin(async move {
            let at = ms(g.at_ms)?;
            let role = g.role.as_str();
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            if !may_change(&tx, &g.tenant, by).await? {
                return Ok(Written::NotAdmin);
            }
            let n = tx
                .execute(
                    "INSERT INTO mek_account_grant AS g (account, tenant, role, actor, at_ms) VALUES ($1, $2, $3, $4, $5) \
                     ON CONFLICT (account, tenant) DO UPDATE SET role = EXCLUDED.role, actor = EXCLUDED.actor, at_ms = EXCLUDED.at_ms \
                     WHERE g.role <> EXCLUDED.role",
                    &[&g.account, &g.tenant, &role, &g.actor, &at],
                )
                .await
                .map_err(store)?;
            if n > 0 {
                tx.execute(LOG_ROLE, &[&g.tenant, &g.account, &Some(role), &g.actor, &at]).await.map_err(store)?;
            }
            tx.commit().await.map_err(store)?;
            Ok(if n > 0 { Written::Changed } else { Written::Same })
        })
    }

    fn take_role<'a>(
        &'a self,
        tenant: &'a str,
        change: &'a RoleChange,
        by: Option<&'a CliSession>,
    ) -> BoxFut<'a, Result<Written, StoreError>> {
        Box::pin(async move {
            let at = ms(change.at_ms)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            if !may_change(&tx, tenant, by).await? {
                return Ok(Written::NotAdmin);
            }
            let n = tx
                .execute("DELETE FROM mek_account_grant WHERE account = $1 AND tenant = $2", &[&change.account, &tenant])
                .await
                .map_err(store)?;
            if n > 0 {
                tx.execute(LOG_ROLE, &[&tenant, &change.account, &None::<&str>, &change.actor, &at]).await.map_err(store)?;
            }
            tx.commit().await.map_err(store)?;
            Ok(if n > 0 { Written::Changed } else { Written::Same })
        })
    }

    fn roles_in<'a>(&'a self, tenant: &'a str) -> BoxFut<'a, Result<Vec<TenantRole>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let rows = client
                .query("SELECT account, tenant, role, actor, at_ms FROM mek_account_grant WHERE tenant = $1 ORDER BY account", &[&tenant])
                .await
                .map_err(store)?;
            rows.iter()
                .map(|r| {
                    Ok(TenantRole {
                        account: r.get("account"),
                        tenant: r.get("tenant"),
                        role: role(r.get("role"))?,
                        actor: r.get("actor"),
                        at_ms: back(r.get("at_ms"))?,
                    })
                })
                .collect()
        })
    }

    fn role_log<'a>(&'a self, tenant: &'a str, limit: u32) -> BoxFut<'a, Result<Vec<RoleChange>, StoreError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(store)?;
            let rows = client
                .query(
                    "SELECT account, role, actor, at_ms FROM mek_account_grant_log WHERE tenant = $1 ORDER BY id DESC LIMIT $2",
                    &[&tenant, &i64::from(limit)],
                )
                .await
                .map_err(store)?;
            rows.iter()
                .map(|r| {
                    Ok(RoleChange {
                        account: r.get("account"),
                        role: r.get::<_, Option<&str>>("role").map(role).transpose()?,
                        actor: r.get("actor"),
                        at_ms: back(r.get("at_ms"))?,
                    })
                })
                .collect()
        })
    }

    fn delete_account<'a>(&'a self, id: &'a str, at_ms: u64) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let at = ms(at_ms)?;
            let mut client = self.pool.get().await.map_err(store)?;
            let tx = client.transaction().await.map_err(store)?;
            // Locked first, so that no new role is given to it meanwhile and lost without a log entry.
            if tx.query_opt("SELECT 1 FROM mek_account WHERE id = $1 FOR UPDATE", &[&id]).await.map_err(store)?.is_none() {
                return Ok(false);
            }
            let roles = tx.query("DELETE FROM mek_account_grant WHERE account = $1 RETURNING tenant", &[&id]).await.map_err(store)?;
            for role in roles {
                let tenant: String = role.get("tenant");
                tx.execute(LOG_ROLE, &[&tenant, &id, &None::<&str>, &account_name(id), &at]).await.map_err(store)?;
            }
            // Every other table kept for an account references it ON DELETE CASCADE.
            tx.execute("DELETE FROM mek_account WHERE id = $1", &[&id]).await.map_err(store)?;
            tx.commit().await.map_err(store)?;
            Ok(true)
        })
    }
}
