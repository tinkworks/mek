//! The first owner of a tenant: whoever installs the App (owner decision of 2026-12-20, mek#75 and
//! mek#476; docs/platform.md). An `installation` delivery with the action `created` says who, and the
//! trust store (`mek_settings::trust`) records the first owner once and refuses a second. For an organization the
//! delivery's sender is only who clicked: an owner, or a member whose request an owner approved, and GitHub is
//! asked whether they are an active owner (`Github::installer`) before anyone is recorded.
//!
//! **What the store keys on:** a person's lowercased login, as everywhere in `mek_settings::trust`, and beside
//! it GitHub's numeric ids (mek#509): the account's and the sender's are recorded with the first owner. A
//! delivery for a tenant whose login another account founded (the org renamed or deleted, and its login
//! taken) records nobody ([`Recorded::OtherAccount`]). The ids are also used to check the delivery against
//! itself (the sender is the account, for a personal one).

use mek_settings::action::Name;
use mek_settings::trust::{Account, AccountStore, ChangeError, GithubId, Refused};
use serde::Deserialize;

/// The action of an `installation` delivery that makes an owner: the others (`deleted`, `suspend`,
/// `unsuspend`, `new_permissions_accepted`) change no one's level.
const CREATED: &str = "created";

#[derive(Deserialize)]
pub(crate) struct InstallationEvent {
    action: String,
    #[serde(default)]
    installation: Option<InstalledApp>,
    /// Who made the installation, as GitHub says: the person who clicked "Install", or who approved a request.
    #[serde(default)]
    sender: Option<Actor>,
    /// Who asked an organization's owner to install it, when that is how it came to be. Not the installer:
    /// they could not install it.
    #[serde(default)]
    requester: Option<Actor>,
}

#[derive(Deserialize)]
struct InstalledApp {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    app_id: Option<u64>,
    #[serde(default)]
    account: Option<Actor>,
}

/// An account, a user or an App, as GitHub names it in a delivery.
#[derive(Deserialize)]
struct Actor {
    #[serde(default)]
    login: Option<String>,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

/// What an `installation` delivery comes to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Founder {
    /// Not an installation that was created: nothing to record.
    NotCreated,
    /// Created, but who installed it can't be told: nobody is recorded. The reason has no names in it.
    Unknown(&'static str),
    /// The person, and the tenant they installed it on, both as accounts the trust store takes: a login and
    /// its id. For an organization, GitHub is asked first (`organization`, with the installation's id): see
    /// `Github::installer`.
    Owner { tenant: Account, owner: Account, organization: Option<u64> },
}

impl InstallationEvent {
    /// Who founds which tenant, if the delivery says. `app_id` is this App's: a delivery about another App's
    /// installation is no one's founding.
    pub(crate) fn founder(&self, app_id: u64) -> Founder {
        if self.action != CREATED {
            return Founder::NotCreated;
        }
        let Some(installation) = &self.installation else { return Founder::Unknown("no installation") };
        if installation.app_id.is_some_and(|id| id != app_id) {
            return Founder::Unknown("another App's installation");
        }
        let (Some(account), Some(sender)) = (&installation.account, &self.sender) else { return Founder::Unknown("no account or sender") };
        // An App or a bot installs nothing a person decided on.
        if sender.kind.as_deref() != Some("User") {
            return Founder::Unknown("the sender is not a user");
        }
        match account.kind.as_deref() {
            // A personal account is installed on by its own person: anything else is a delivery that isn't
            // what GitHub documents, and records nobody.
            Some("User") if account.id.is_none() || account.id != sender.id => return Founder::Unknown("the sender is not the account"),
            // An organization's App is installed by whoever GitHub lets: an owner, or a repository admin when the
            // App asks for no organization permission. mek's asks for "Members: read", so only an owner can, but
            // the delivery doesn't say who the sender is: GitHub is asked (`Receiver`).
            // With a `requester`, the sender approved it and the requester is not recorded.
            Some("Organization") if installation.id.is_none() => return Founder::Unknown("no installation id"),
            Some("User" | "Organization") => {}
            _ => return Founder::Unknown("the account is not a user or an organization"),
        }
        let (Some(tenant), Some(owner)) = (account.login.as_deref(), sender.login.as_deref()) else {
            return Founder::Unknown("no login");
        };
        if !is_account_login(tenant) || !is_account_login(owner) {
            return Founder::Unknown("a login is not one GitHub makes");
        }
        // `is_account_login` is stricter than `Name`, so these only fail if the store's rules change.
        let (Ok(tenant), Ok(owner)) = (Name::new(tenant), Name::new(owner)) else { return Founder::Unknown("a login is not a name") };
        // The ids the store records beside the logins: without them nobody is, since a login alone can be the next holder's.
        let (Some(tenant_id), Some(owner_id)) = (account.id.and_then(GithubId::new), sender.id.and_then(GithubId::new)) else {
            return Founder::Unknown("no account id");
        };
        let organization = if account.kind.as_deref() == Some("Organization") { installation.id } else { None };
        Founder::Owner { tenant: Account::new(tenant, tenant_id), owner: Account::new(owner, owner_id), organization }
    }

    /// Whether the delivery names a requester other than its sender. For the log: no names.
    pub(crate) fn approved_for_another(&self) -> bool {
        match (&self.requester, &self.sender) {
            (Some(requester), Some(sender)) => requester.id != sender.id,
            _ => false,
        }
    }
}

/// Whether `login` can be a GitHub account's: 1 to 39 letters, digits and hyphens. GitHub's rule is single
/// hyphens, none at either end, but accounts made under older rules may have `--` or a last `-`, and refusing
/// one would leave its tenant with no owner, so only the characters and the length are checked
/// ([`crate::is_login`] is the stricter check for what mek puts in a URL).
fn is_account_login(login: &str) -> bool {
    (1..=39).contains(&login.len()) && login.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// How recording a founder went.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Recorded {
    /// The tenant has its first owner now.
    New,
    /// The tenant had one, or a level of anyone: a repeat, or a later installation. Nothing changed.
    Kept,
    /// The tenant's login was founded by another GitHub account (mek#509): the login was renamed or given up and
    /// taken by this one. Nothing changed, and it gets none of that tenant's levels.
    OtherAccount,
    /// The store failed: GitHub may deliver again.
    Failed,
}

pub(crate) async fn record(store: &dyn AccountStore, tenant: &Account, owner: &Account) -> Recorded {
    match store.found(tenant, owner).await {
        Ok(_) => Recorded::New,
        Err(ChangeError::Refused(Refused::OtherTenant(_))) => Recorded::OtherAccount,
        // A refusal other than `Founded` can't come from names that passed `is_account_login`; it is not worth a retry.
        Err(ChangeError::Refused(_)) => Recorded::Kept,
        Err(ChangeError::Store(_)) => Recorded::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::installation_event;
    use serde_json::{Value, json};

    const APP: u64 = crate::fake::APP_ID;

    fn founder(event: &Value) -> Founder {
        serde_json::from_value::<InstallationEvent>(event.clone()).expect("an event").founder(APP)
    }

    fn name(text: &str) -> Name {
        Name::new(text).expect("a name")
    }

    fn acct(login: &str, id: u64) -> Account {
        Account::new(name(login), GithubId::new(id).expect("an id"))
    }

    fn unknown(event: &Value) -> &'static str {
        match founder(event) {
            Founder::Unknown(why) => why,
            other => panic!("expected nobody, got {other:?}"),
        }
    }

    #[test]
    fn the_sender_of_a_created_installation_founds_the_account() {
        let owner = Founder::Owner { tenant: acct("acme", 1), owner: acct("olive", 2), organization: Some(crate::fake::INSTALLATION) };
        assert_eq!(founder(&installation_event("created")), owner);
        // Logins are case-insensitive: the store's name is lowercase.
        let mut event = installation_event("created");
        event["sender"]["login"] = json!("Olive");
        event["installation"]["account"]["login"] = json!("ACME");
        assert_eq!(founder(&event), owner);
    }

    /// mek#509: the store records the ids beside the logins, so a delivery without them, or with one GitHub
    /// doesn't make, records nobody.
    #[test]
    fn an_installation_without_ids_makes_nobody() {
        for (pointer, value) in [
            ("/installation/account/id", Value::Null),
            ("/sender/id", Value::Null),
            ("/installation/account/id", json!(0)),
            ("/sender/id", json!(0)),
        ] {
            let mut event = installation_event("created");
            *event.pointer_mut(pointer).expect("a field") = value;
            assert_eq!(unknown(&event), "no account id", "{pointer}");
        }
        let mut event = installation_event("created");
        event["sender"]["id"] = json!(u64::MAX);
        assert_eq!(unknown(&event), "no account id");
    }

    #[test]
    fn only_created_makes_an_owner() {
        for action in ["deleted", "suspend", "unsuspend", "new_permissions_accepted", "", "CREATED"] {
            assert_eq!(founder(&installation_event(action)), Founder::NotCreated, "{action}");
        }
    }

    #[test]
    fn a_bot_or_an_app_installs_nobody_s_tenant() {
        for kind in ["Bot", "Organization", "Mannequin", ""] {
            let mut event = installation_event("created");
            event["sender"]["type"] = json!(kind);
            assert_eq!(unknown(&event), "the sender is not a user", "{kind}");
        }
        let mut event = installation_event("created");
        event["sender"] = json!({"login": "dependabot[bot]", "id": 3, "type": "Bot"});
        assert_eq!(unknown(&event), "the sender is not a user");
        // Even one that calls itself a user is no login GitHub makes.
        event["sender"]["type"] = json!("User");
        assert_eq!(unknown(&event), "a login is not one GitHub makes");
    }

    #[test]
    fn an_owner_who_approves_a_request_is_the_installer_not_the_requester() {
        let mut event = installation_event("created");
        event["requester"] = json!({"login": "max", "id": 9, "type": "User"});
        assert_eq!(
            founder(&event),
            Founder::Owner { tenant: acct("acme", 1), owner: acct("olive", 2), organization: Some(crate::fake::INSTALLATION) }
        );
        assert!(serde_json::from_value::<InstallationEvent>(event).expect("an event").approved_for_another());
        assert!(!serde_json::from_value::<InstallationEvent>(installation_event("created")).expect("an event").approved_for_another());
    }

    #[test]
    fn a_personal_account_is_installed_on_by_its_own_person() {
        let mut event = installation_event("created");
        event["installation"]["account"] = json!({"login": "olive", "id": 2, "type": "User"});
        assert_eq!(founder(&event), Founder::Owner { tenant: acct("olive", 2), owner: acct("olive", 2), organization: None });
        // Another sender, or an id that disagrees with the login's (a rename in flight), is not told.
        event["sender"] = json!({"login": "max", "id": 9, "type": "User"});
        assert_eq!(unknown(&event), "the sender is not the account");
        event["sender"] = json!({"login": "olive", "id": 7, "type": "User"});
        assert_eq!(unknown(&event), "the sender is not the account");
        event["installation"]["account"]["id"] = Value::Null;
        assert_eq!(unknown(&event), "the sender is not the account");
    }

    #[test]
    fn another_apps_installation_or_an_unknown_account_makes_nobody() {
        let mut event = installation_event("created");
        event["installation"]["app_id"] = json!(APP + 1);
        assert_eq!(unknown(&event), "another App's installation");
        let mut event = installation_event("created");
        event["installation"]["account"]["type"] = json!("Enterprise");
        assert_eq!(unknown(&event), "the account is not a user or an organization");
    }

    #[test]
    fn missing_fields_and_hostile_logins_make_nobody() {
        for (pointer, value) in [("/installation", Value::Null), ("/sender", Value::Null), ("/installation/account", Value::Null)] {
            let mut event = installation_event("created");
            *event.pointer_mut(pointer).expect("a field") = value;
            assert!(matches!(founder(&event), Founder::Unknown(_)), "{pointer}");
        }
        for login in ["", "o@l", "agent@olive", "ol ive", "olive\n", "ölive", &"a".repeat(40), &"a".repeat(1 << 16)] {
            let mut event = installation_event("created");
            event["sender"]["login"] = json!(login);
            assert!(matches!(founder(&event), Founder::Unknown(_)), "{login:?}");
            let mut event = installation_event("created");
            event["installation"]["account"]["login"] = json!(login);
            assert!(matches!(founder(&event), Founder::Unknown(_)), "{login:?}");
        }
        let mut event = installation_event("created");
        event["sender"]["login"] = Value::Null;
        assert_eq!(unknown(&event), "no login");
    }

    /// Accounts made under older rules may have `--` or a last `-`: they are recorded, lowercased.
    #[test]
    fn a_login_with_old_hyphens_is_recorded() {
        for login in ["ol--ive", "olive-", "-olive"] {
            let mut event = installation_event("created");
            event["sender"]["login"] = json!(login);
            event["installation"]["account"]["login"] = json!("Acme--");
            assert_eq!(
                founder(&event),
                Founder::Owner { tenant: acct("acme--", 1), owner: acct(login, 2), organization: Some(crate::fake::INSTALLATION) },
                "{login}"
            );
        }
    }

    #[test]
    fn wrongly_typed_fields_are_no_event() {
        for (pointer, value) in
            [("/action", json!(1)), ("/sender/login", json!(5)), ("/installation/account/id", json!("1")), ("/sender", json!("olive"))]
        {
            let mut event = installation_event("created");
            *event.pointer_mut(pointer).expect("a field") = value;
            assert!(serde_json::from_value::<InstallationEvent>(event).is_err(), "{pointer}");
        }
    }
}
