//! What an account may do in a tenant (docs/accounts.md, "Roles in a tenant"): one [`Role`] per tenant, none until
//! someone gives it, read from the store on every request so that taking it away counts at once.
//!
//! Who may give one is the server's to decide (`mek_server::grants`); this keeps it and logs who did. Only an
//! account whose address is verified gets a role: another person's address, mistyped at sign-up, could otherwise
//! take the account, role and all, with a password reset.
#![deny(clippy::arithmetic_side_effects)]

use crate::service::{Accounts, Refused};
use std::fmt;

/// What a person may do in a tenant: GitHub's fixed repository roles, lowest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Read,
    Triage,
    Write,
    Maintain,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Read => "read",
            Role::Triage => "triage",
            Role::Write => "write",
            Role::Maintain => "maintain",
            Role::Admin => "admin",
        }
    }

    /// The role of exactly this name.
    pub fn parse(name: &str) -> Option<Role> {
        [Role::Read, Role::Triage, Role::Write, Role::Maintain, Role::Admin].into_iter().find(|r| r.as_str() == name)
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An account's role in a tenant, and who gave it when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TenantRole {
    pub account: String,
    pub tenant: String,
    pub role: Role,
    /// Who gave it, as the audit logs name them: `user:NAME` or `account:ID`.
    pub actor: String,
    pub at_ms: u64,
}

/// One change of a role, in the order they were made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleChange {
    pub account: String,
    /// `None`: it was taken away.
    pub role: Option<Role>,
    pub actor: String,
    pub at_ms: u64,
}

/// What giving a role came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gave {
    Changed,
    /// The account has that role already: nothing is logged.
    Same,
    NoAccount,
    /// The account's address isn't verified.
    Unverified,
}

impl Accounts {
    /// The account's role in `tenant`, a lowercase GitHub owner.
    pub async fn role(&self, account: &str, tenant: &str) -> Result<Option<Role>, Refused> {
        Ok(self.store.role(account, tenant).await?)
    }

    /// Whether the account has a role in any tenant.
    pub async fn has_role(&self, account: &str) -> Result<bool, Refused> {
        Ok(self.store.has_role(account).await?)
    }

    /// Gives an account a role in `tenant`, in place of the one it had. The caller checked that `actor` may.
    pub async fn give_role(&self, account: &str, tenant: &str, role: Role, actor: &str) -> Result<Gave, Refused> {
        let Some(found) = self.store.by_id(account).await? else { return Ok(Gave::NoAccount) };
        if found.verified_ms.is_none() {
            return Ok(Gave::Unverified);
        }
        let given = TenantRole { account: found.id, tenant: tenant.to_owned(), role, actor: actor.to_owned(), at_ms: self.now_ms() };
        Ok(if self.store.give_role(&given).await? { Gave::Changed } else { Gave::Same })
    }

    /// Takes an account's role in `tenant` away. Answers whether it had one.
    pub async fn take_role(&self, account: &str, tenant: &str, actor: &str) -> Result<bool, Refused> {
        Ok(self.store.take_role(account, tenant, actor, self.now_ms()).await?)
    }

    /// Who has a role in `tenant`, and the latest `limit` changes, newest first.
    pub async fn roles_in(&self, tenant: &str, limit: u32) -> Result<(Vec<TenantRole>, Vec<RoleChange>), Refused> {
        Ok((self.store.roles_in(tenant).await?, self.store.role_log(tenant, limit).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::password::{Cost, Hash};
    use crate::service::Policy;
    use crate::store::{Account, MemStore, Store};
    use mek_core::clock::Fake;
    use std::sync::Arc;

    #[test]
    fn a_role_reads_back_and_nothing_else_is_one() {
        for role in [Role::Read, Role::Triage, Role::Write, Role::Maintain, Role::Admin] {
            assert_eq!(Role::parse(&role.to_string()), Some(role));
        }
        for bad in ["", "Admin", "owner", "admin ", "settings:write"] {
            assert_eq!(Role::parse(bad), None, "{bad:?}");
        }
    }

    #[tokio::test]
    async fn only_a_verified_account_gets_a_role() {
        let store = Arc::new(MemStore::new());
        let cost = Cost { memory_kib: 64, passes: 1, lanes: 1 };
        let a = Accounts::new(store.clone(), Arc::new(Fake::default()), Policy { cost, ..Policy::default() }).expect("accounts");
        let account = Account {
            id: "a1".into(),
            email: crate::Email::parse("ada@example.com").expect("an address"),
            password: Hash::parse("$argon2id$v=19$m=64,t=1,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc").expect("a hash"),
            created_ms: 1,
            verified_ms: None,
        };
        store.create(&account).await.expect("create");
        assert_eq!(a.give_role("nope", "acme", Role::Read, "user:op").await, Ok(Gave::NoAccount));
        assert_eq!(a.give_role("a1", "acme", Role::Read, "user:op").await, Ok(Gave::Unverified));
        assert_eq!(a.role("a1", "acme").await, Ok(None));
        store.set_verified("a1", 2).await.expect("verify");
        assert_eq!(a.give_role("a1", "acme", Role::Read, "user:op").await, Ok(Gave::Changed));
        assert_eq!(a.give_role("a1", "acme", Role::Read, "user:op").await, Ok(Gave::Same));
        assert_eq!(a.role("a1", "acme").await, Ok(Some(Role::Read)));
    }
}
