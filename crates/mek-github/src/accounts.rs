//! GitHub's ids behind the logins of the trust ladder (mek#509, mek#540; docs/platform.md): what the routes that
//! grant a level ask before they bind the grantee, and an operator's backfill of the owners recorded before the
//! ids were.
//!
//! Every question is asked as the App: its key names the tenant's installation, and a token of that
//! installation that may read metadata alone reads the person's public account.

use crate::api::{Error, Github, Installer};
use mek_settings::action::Name;
use mek_settings::trust::{Account, Bind, GithubId, Ladder, Level, Store, StoreError};
use std::fmt;
use std::sync::Arc;

/// Who the logins are on GitHub now.
pub struct Accounts {
    github: Arc<Github>,
}

/// What a grant's two logins are on GitHub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Looked {
    /// Both accounts.
    Both(Bind),
    /// The App isn't installed on the tenant, or the installation gives it no token: nobody can be looked up
    /// there, as on a mek without an App.
    NoInstallation,
    /// No person on GitHub has the login.
    NoPerson,
}

/// Where the App is installed: GitHub's installation, without what mek doesn't read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Installed {
    pub(crate) id: u64,
    pub(crate) account: Account,
    pub(crate) organization: bool,
}

/// What a backfill did, or with a dry run would do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The owners whose ids, with their tenants', are stored now.
    pub bound: Vec<(Account, Account)>,
    /// The tenants whose owner had them before.
    pub already: usize,
    /// The levels that still have no id, and why.
    pub left: Vec<Left>,
}

/// A level above stranger left without an id, or a tenant without one.
#[derive(Debug, PartialEq, Eq)]
pub struct Left {
    pub tenant: Name,
    pub who: Name,
    pub level: Level,
    pub why: String,
    /// Whether GitHub or the store failed: running it again may bind this one.
    pub failed: bool,
}

/// Why an owner isn't bound.
struct Unbound {
    why: String,
    failed: bool,
}

impl Unbound {
    fn because(why: impl fmt::Display) -> Self {
        Unbound { why: why.to_string(), failed: false }
    }

    fn failed(why: impl fmt::Display) -> Self {
        Unbound { why: why.to_string(), failed: true }
    }
}

/// Why there was no backfill at all.
#[derive(Debug, thiserror::Error)]
pub enum BackfillError {
    #[error("the App's installations can't be listed: {0}")]
    GitHub(#[from] Error),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl Accounts {
    pub(crate) fn of(github: Arc<Github>) -> Self {
        Accounts { github }
    }

    /// For a command, which takes no deliveries: a receiver has its own ([`crate::Receiver::accounts`]).
    pub fn new(settings: crate::Settings, http: Arc<dyn crate::Http>, clock: mek_core::clock::SharedClock) -> Self {
        Accounts::of(Arc::new(Github::new(http, settings.api, settings.app_id, settings.key, clock)))
    }

    /// The accounts behind a tenant's login and a person's, now.
    pub async fn look_up(&self, tenant: &Name, who: &Name) -> Result<Looked, Error> {
        let Some(installed) = self.github.installed_on(tenant).await? else { return Ok(Looked::NoInstallation) };
        let Some(token) = self.github.metadata_token(installed.id).await? else { return Ok(Looked::NoInstallation) };
        Ok(match self.github.person(&token, who).await? {
            Some(person) => Looked::Both(Bind { tenant: installed.account.id, who: person.id }),
            None => Looked::NoPerson,
        })
    }

    /// Binds each tenant's owner who has no id stored, if GitHub confirms them: the App is installed on the
    /// tenant, and the login is a person who is an active owner of the organization, or the account itself
    /// for a personal one. Everyone else above stranger without an id is listed, not guessed. With `dry_run`
    /// it asks GitHub the same and writes nothing. Safe to run again: what is bound is left alone.
    pub async fn backfill(&self, store: &dyn Store, dry_run: bool) -> Result<Report, BackfillError> {
        let ladders = store.ladders().await?;
        let mut report = Report::default();
        // Nothing to bind, nothing to ask.
        let installations = if ladders.iter().any(needs_owner) { self.github.installations().await? } else { Vec::new() };
        for ladder in &ladders {
            if let Some((owner, _)) = ladder.owner() {
                if needs_owner(ladder) {
                    match self.bind_owner(store, ladder, owner, &installations, dry_run).await {
                        Ok(pair) => report.bound.push(pair),
                        Err(Unbound { why, failed }) => {
                            let (tenant, who) = (ladder.tenant.clone(), owner.clone());
                            report.left.push(Left { tenant, who, level: Level::Owner, why, failed });
                        }
                    }
                } else {
                    report.already = report.already.saturating_add(1);
                }
            }
            for (who, level, id) in &ladder.people {
                if id.is_none() && *level > Level::Stranger && *level != Level::Owner {
                    let why = "granted by login alone: lower it a step and grant it again".to_owned();
                    report.left.push(Left { tenant: ladder.tenant.clone(), who: who.clone(), level: *level, why, failed: false });
                }
            }
        }
        Ok(report)
    }

    async fn bind_owner(
        &self,
        store: &dyn Store,
        ladder: &Ladder,
        owner: &Name,
        installations: &[Installed],
        dry_run: bool,
    ) -> Result<(Account, Account), Unbound> {
        let Some(installed) = installations.iter().find(|i| i.account.login == ladder.tenant) else {
            return Err(Unbound::because("the App is not installed on an account with the tenant's login"));
        };
        let token = self.github.metadata_token(installed.id).await.map_err(Unbound::failed)?;
        let token = token.ok_or_else(|| Unbound::because("the installation gives the App no token: it may be suspended"))?;
        let person = self.github.person(&token, owner).await.map_err(Unbound::failed)?;
        let person = person.ok_or_else(|| Unbound::because("no person on GitHub has the login"))?;
        if installed.organization {
            let asked = self.github.installer(installed.id, ladder.tenant.as_str(), owner.as_str()).await.map_err(Unbound::failed)?;
            match asked {
                Installer::Owner => {}
                Installer::NotOwner => return Err(Unbound::because("GitHub says they are not an active owner of the organization")),
                Installer::Unknowable(why) => return Err(Unbound::because(why)),
            }
        } else if person != installed.account {
            return Err(Unbound::because("they are not the personal account the App is installed on"));
        }
        // The same judgment as the store's, for the dry run.
        ladder.may_bind_owner(&installed.account, &person).map_err(Unbound::because)?;
        if !dry_run {
            store.bind_owner(&installed.account, &person).await.map_err(|e| match e {
                mek_settings::trust::ChangeError::Refused(why) => Unbound::because(why),
                e @ mek_settings::trust::ChangeError::Store(_) => Unbound::failed(e),
            })?;
        }
        Ok((installed.account.clone(), person))
    }
}

/// Whether the tenant has an owner who counts for nobody yet: the owner's id or the tenant's is missing.
fn needs_owner(ladder: &Ladder) -> bool {
    ladder.owner().is_some_and(|(_, id)| id.is_none() || ladder.tenant_ids.is_empty())
}

/// An account as GitHub answers it, if it is the one asked for: a login is compared without regard to case.
pub(crate) fn account(login: &str, id: u64) -> Option<Account> {
    Some(Account::new(Name::new(login).ok()?, GithubId::new(id)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeGithub, MembershipTrouble, Trouble};
    use mek_core::clock::{Fake, SharedClock};
    use mek_settings::action::{self, Principal};
    use mek_settings::trust::conformance::VersionBefore as _;
    use mek_settings::trust::{AccountStore as _, MemStore, Refused};

    fn name(text: &str) -> Name {
        Name::new(text).expect("a name")
    }

    fn acct(login: &str, id: u64) -> Account {
        account(login, id).expect("an account")
    }

    struct App {
        accounts: Accounts,
        github: Arc<FakeGithub>,
        store: MemStore,
    }

    /// The App installed on the organization `acme` (1), which `olive` (2) owns; `sam` is 4.
    fn app() -> App {
        static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let pem = KEY.get_or_init(mek_testkit::rsa_key);
        let clock: SharedClock = Arc::new(Fake::default());
        let github = Arc::new(FakeGithub::new(pem, clock.clone()));
        github.account("acme", 1, "Organization");
        github.installed("acme");
        github.account("Olive", 2, "User");
        github.account("sam", 4, "User");
        github.member("acme", "olive", "admin", "active");
        let accounts = Accounts::new(FakeGithub::settings(pem, "https://api.github.com"), github.clone(), clock.clone());
        App { accounts, github, store: MemStore::new(Arc::new(action::MemStore::new(clock))) }
    }

    impl App {
        async fn run(&self, dry_run: bool) -> Report {
            self.accounts.backfill(&self.store, dry_run).await.expect("a report")
        }

        /// The one level left, which must be the only thing the run came to; and nothing was written.
        async fn left(&self) -> Left {
            let before = self.store.ladders().await.expect("ladders");
            let mut report = self.run(false).await;
            assert_eq!((report.bound.len(), report.left.len()), (0, 1), "{report:?}");
            assert_eq!(self.store.ladders().await.expect("ladders"), before);
            report.left.remove(0)
        }
    }

    #[tokio::test]
    async fn a_lookup_gives_both_ids() {
        let app = app();
        let look = async |tenant: &str, who: &str| app.accounts.look_up(&name(tenant), &name(who)).await.expect("an answer");
        let ids = |tenant, who| Looked::Both(Bind { tenant: acct("a", tenant).id, who: acct("a", who).id });
        assert_eq!(look("acme", "olive").await, ids(1, 2), "whatever the case of the login");
        // A personal account's tenant is a user's installation.
        app.github.installed("sam");
        assert_eq!(look("sam", "sam").await, ids(4, 4));
        assert_eq!(look("elsewhere", "olive").await, Looked::NoInstallation);
        // Nobody's login, an organization's, and names that are no login: nobody is asked about the last.
        for who in ["nobody", "acme", "a.b", "waaagh@olive"] {
            assert_eq!(look("acme", who).await, Looked::NoPerson, "{who}");
        }
        // A renamed organization: GitHub points to its new login, which is another tenant.
        app.github.trouble(Trouble::Status(301));
        assert_eq!(look("acme", "olive").await, Looked::NoInstallation);
        app.github.trouble(Trouble::Status(502));
        assert!(app.accounts.look_up(&name("acme"), &name("olive")).await.is_err(), "a failure is not an answer");
    }

    /// mek#540: a founder from before migration 32 keeps Owner for a read that names accounts, once bound; a dry run
    /// says the same and writes nothing; running it again changes nothing; a reused login is refused after it.
    #[tokio::test]
    async fn an_owner_github_confirms_is_bound_once() {
        let app = app();
        let (acme, olive) = (acct("acme", 1), acct("olive", 2));
        app.store.found_before(&acme.login, &olive.login).await.expect("found");
        app.store.change(&acme.login, &Principal::person(olive.login.clone()), &name("sam"), Level::Vetted).await.expect("granted");
        let before = app.store.ladders().await.expect("ladders");

        let dry = app.run(true).await;
        assert_eq!(app.store.ladders().await.expect("ladders"), before, "a dry run writes nothing");
        assert_eq!(app.store.level_of_account(&acme, &olive).await, Err(Refused::Unbound(olive.login.clone()).into()));
        let done = app.run(false).await;
        assert_eq!(dry, done);
        assert_eq!(done.bound, [(acme.clone(), olive.clone())]);
        let left: Vec<_> = done.left.iter().map(|l| (l.who.as_str(), l.level, l.failed)).collect();
        assert_eq!(left, [("sam", Level::Vetted, false)], "granted by login: listed, not guessed");

        assert_eq!(app.store.level_of_account(&acme, &olive).await, Ok(Level::Owner));
        assert_eq!(app.store.level_of_account(&acme, &acct("olive", 7)).await, Err(Refused::OtherAccount(olive.login.clone()).into()));
        assert_eq!(app.store.level_of_account(&acct("acme", 8), &olive).await, Err(Refused::OtherTenant(acme.login.clone()).into()));
        let asked = app.github.requests();
        let again = app.run(false).await;
        assert_eq!((again.bound.len(), again.already, again.left.len()), (0, 1, 1));
        assert_eq!(app.github.requests(), asked, "nothing left to ask");
    }

    #[tokio::test]
    async fn an_owner_github_does_not_confirm_is_listed() {
        let founded = async |owner: &str| {
            let app = app();
            app.store.found_before(&name("acme"), &name(owner)).await.expect("found");
            app
        };
        // Not an owner of the organization now, though the login is a person's.
        let app = founded("sam").await;
        assert!(app.left().await.why.contains("not an active owner"));
        app.github.member("acme", "sam", "admin", "pending");
        assert!(app.left().await.why.contains("not an active owner"));
        // No such person any more.
        assert!(founded("gone").await.left().await.why.contains("no person"));
        // GitHub won't say.
        let app = founded("olive").await;
        app.github.membership_goes_wrong(MembershipTrouble::Forbidden);
        let left = app.left().await;
        assert!(left.why.contains("refuses to say") && !left.failed, "{left:?}");
        // GitHub fails after the installations are listed: said to be worth another run.
        let app = founded("olive").await;
        app.github.trouble(Trouble::Broken("/users/"));
        assert!(app.left().await.failed);
        // The App isn't there.
        let app = founded("olive").await;
        app.store.found_before(&name("elsewhere"), &name("olive")).await.expect("found");
        let report = app.run(false).await;
        assert_eq!((report.bound.len(), report.left.len()), (1, 1));
        assert!(report.left[0].tenant == name("elsewhere") && report.left[0].why.contains("not installed"));
    }

    #[tokio::test]
    async fn a_personal_tenant_is_its_own_persons() {
        let app = app();
        app.github.installed("sam");
        app.store.found_before(&name("sam"), &name("sam")).await.expect("found");
        assert_eq!(app.run(false).await.bound, [(acct("sam", 4), acct("sam", 4))]);
        let app = self::app();
        app.github.installed("sam");
        app.store.found_before(&name("sam"), &name("olive")).await.expect("found");
        assert!(app.left().await.why.contains("personal account"));
    }

    /// A tenant or an owner bound to another account is never bound again.
    #[tokio::test]
    async fn another_accounts_row_is_listed() {
        let app = app();
        // The owner's level was accepted by login alone, in a tenant whose id is another account's.
        let (tenant, max) = (acct("acme", 9), Principal::person(name("max")));
        app.store.found(&tenant, &acct("max", 3)).await.expect("found");
        for to in [Level::Vetted, Level::Contributor, Level::Collaborator, Level::Maintainer] {
            app.store.change(&tenant.login, &max, &name("olive"), to).await.expect("one step");
        }
        app.store.start_transfer(&tenant.login, &max, &name("olive")).await.expect("start");
        app.store.accept_transfer(&tenant.login, &Principal::person(name("olive"))).await.expect("accept");
        assert!(app.left().await.why.contains("another GitHub account"));
    }

    #[tokio::test]
    async fn installations_that_cannot_be_listed_are_an_error() {
        let app = app();
        app.store.found_before(&name("acme"), &name("olive")).await.expect("found");
        app.github.trouble(Trouble::Status(502));
        assert!(matches!(app.accounts.backfill(&app.store, false).await, Err(BackfillError::GitHub(_))));
    }

    /// Every page of installations is read.
    #[tokio::test]
    async fn an_installation_on_a_later_page_is_found() {
        let app = app();
        for n in 0..150_u64 {
            let login = format!("org-{n}");
            app.github.account(&login, 1000 + n, "Organization");
            app.github.installed(&login);
        }
        app.store.found_before(&name("org-149"), &name("olive")).await.expect("found");
        app.github.member("org-149", "olive", "admin", "active");
        assert_eq!(app.run(false).await.bound, [(acct("org-149", 1149), acct("olive", 2))]);
    }
}
