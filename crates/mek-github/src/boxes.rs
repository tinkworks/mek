//! Box runs (#277, #278, #279): a developer's command on a warm machine of their own, over their working tree.
//!
//! A box is a warm slot ([`mek_machines::slots`]) keyed `box:<owner>/<name>`, apart from the repository's CI slots, so
//! uncommitted code never warms or poisons a CI build. Its run is a [`Spec`] like a pipeline job's: the base commit's
//! source from GitHub, then the overlay of the files that differ from it, then the developer's command, with the
//! network (the owner's decision, 2026-12-19). It is booked against the tenant's box budget, `box:<owner>` in the
//! ledger, apart from its CI budget (the owner's decision, 2026-12-19).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use mek_machines::Size;
use mek_machines::job::{Network, OverlayFile, Source, Spec};
use mek_machines::provider::{Pool, Wait};

use crate::api::Github;
use crate::machines::{Machines, Resumed, Running};
use crate::settings::Repository;

/// The longest a box run's command may run, in seconds, and its default.
pub const MAX_LIMIT_SECS: u64 = 3600;
pub const DEFAULT_LIMIT_SECS: u64 = 1800;

/// The most arguments a box run's command may have, and the most bytes in all.
pub const MAX_ARGS: usize = 256;
pub const MAX_ARGV_BYTES: usize = 64 << 10;

/// The ledger's tenant a box run of `repository` (`owner/name`) is booked against: `box:<owner>`, lowercase.
#[must_use]
pub fn tenant(repository: &str) -> String {
    let owner = repository.split('/').next().unwrap_or_default();
    format!("box:{}", owner.to_ascii_lowercase())
}

/// The slot key of `repository`'s box: `box:<owner>/<name>`, lowercase. One box per repository until per-developer
/// sign-in (#284) names whose it is.
#[must_use]
pub fn slot(repository: &str) -> String {
    format!("box:{}", repository.to_ascii_lowercase())
}

/// What a developer asks a box to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// `owner/name`.
    pub repository: String,
    /// The commit the overlay is over: one GitHub has, so the machine can fetch it.
    pub base: String,
    /// The files that differ from `base`.
    pub overlay: Vec<OverlayFile>,
    /// The command, with no shell.
    pub argv: Vec<String>,
    /// The machine.
    pub size: Size,
    /// The longest the command may run.
    pub limit_secs: u64,
    /// The run's id: in the command's environment as `MEK_BOX_RUN`, and part of what names its booking.
    pub run: String,
    /// What the command may reach (#288); `full` unless the developer asks for less.
    pub tier: mek_machines::net::Tier,
}

/// Why a box run didn't start.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// The repository has no box (`MEK_BOXES`).
    #[error("{0} has no box on this mek")]
    NoBox(String),
    /// The request isn't one mek runs; the text says what.
    #[error("{0}")]
    Invalid(String),
    /// GitHub didn't give a token for the repository.
    #[error("couldn't read {0} from GitHub: {1}")]
    Github(String, String),
    /// The settings store didn't say which packages the repository names.
    #[error("couldn't read the `packages` setting of {0}")]
    Settings(String),
}

/// A started box run: the job's id on the machine (its log is read by it while it runs) and its end.
pub struct Started {
    pub job: String,
    pub running: Running,
}

/// Whether a person with GitHub role `role` may use a box when the `boxes` setting is `setting` (`off`, `maintain`,
/// `write`). A custom role counts as nothing: it may not, until GitHub says it is a writer's.
#[must_use]
pub fn allows(setting: &str, role: &str) -> bool {
    match setting {
        "write" => matches!(role, "admin" | "maintain" | "write"),
        "maintain" => matches!(role, "admin" | "maintain"),
        _ => false,
    }
}

/// The box runs a mek starts.
pub struct Boxes {
    github: Arc<Github>,
    machines: Arc<dyn Machines>,
    /// The repositories with a box, lowercase, and each box's volume in GB.
    repositories: BTreeMap<String, u32>,
    /// grotz, read as a remote cache by a box run's Bazel as by `bazel()`'s (#281): never written.
    grotz: Option<Arc<mek_machines::grotz::Grotz>>,
    /// The `packages` setting: a box sees what its repository's jobs see.
    packages: Option<Arc<crate::packages::SettingsPackages>>,
}

impl Boxes {
    pub(crate) fn new(github: Arc<Github>, machines: Arc<dyn Machines>, repositories: BTreeMap<String, u32>) -> Self {
        let repositories = repositories.into_iter().map(|(repo, gb)| (repo.to_ascii_lowercase(), gb)).collect();
        Boxes { github, machines, repositories, grotz: None, packages: None }
    }

    /// Box runs read `grotz` as Bazel's remote cache, as the repository's pull requests do: through `mek job`'s
    /// socket, with grotz's key added outside the command, and never an action result written.
    #[must_use]
    pub(crate) fn with_grotz(mut self, grotz: Option<Arc<mek_machines::grotz::Grotz>>) -> Self {
        self.grotz = grotz;
        self
    }

    /// Box runs see the packages of mek's list that `packages` says their repository names, as its jobs do (#164).
    #[must_use]
    pub(crate) fn with_packages(mut self, packages: Option<Arc<crate::packages::SettingsPackages>>) -> Self {
        self.packages = packages;
        self
    }

    /// Whether `repository` has a box.
    #[must_use]
    pub fn has(&self, repository: &str) -> bool {
        self.repositories.contains_key(&repository.to_ascii_lowercase())
    }

    /// The GitHub login and id a person's own token belongs to (`mek box login`'s App user token). One call to GitHub; the
    /// token is used for nothing else and kept nowhere.
    ///
    /// # Errors
    /// [`Refused::Github`] when GitHub doesn't take the token.
    pub async fn who(&self, github_token: &str) -> Result<(String, u64), Refused> {
        self.github.user(github_token).await.map_err(|e| Refused::Github("who signed in".to_owned(), e.to_string()))
    }

    /// What `login` may do in `repository` now, as GitHub's role name (`admin`, `maintain`, `write`, `triage`, `read`,
    /// `none`, or a custom role's), and `none` if GitHub's id for it isn't `id`: asked at every run, so a person whose access is taken away loses the box at once.
    ///
    /// # Errors
    /// [`Refused::NoBox`] for a repository without a box, [`Refused::Github`] when GitHub doesn't answer.
    pub async fn role(&self, repository: &str, login: &str, id: u64) -> Result<String, Refused> {
        if !self.has(repository) {
            return Err(Refused::NoBox(repository.to_owned()));
        }
        let parsed = Repository::parse(repository).ok_or_else(|| Refused::NoBox(repository.to_owned()))?;
        let github_error = |e: crate::api::Error| Refused::Github(repository.to_owned(), e.to_string());
        let installation = self.github.installation_of(&parsed).await.map_err(github_error)?;
        self.github.installation(installation, &parsed).await.map_err(github_error)?.role_of(login, id).await.map_err(github_error)
    }

    /// Starts `request` on its repository's box. What it refuses starts nothing.
    ///
    /// # Errors
    /// [`Refused`]: no box, a request mek doesn't run, or no token from GitHub.
    pub async fn start(&self, request: Request) -> Result<Started, Refused> {
        let spec = self.spec(&request).await?;
        let tenant = tenant(&request.repository);
        let job = crate::machines::booking_id(&tenant, request.size, &spec);
        let running = self.machines.run(tenant, Some(pool(&request.repository)), name(&request.run), request.size, spec);
        Ok(Started { job, running })
    }

    /// Goes on with `request`, which an earlier mek started as job `job`: its machine's report is waited for. Its
    /// command never runs twice. If no machine was made for it yet, one starts only when `fresh`.
    ///
    /// # Errors
    /// As [`Boxes::start`]; nothing was done then.
    pub async fn resume(&self, request: &Request, job: String, fresh: bool) -> Result<Running, Refused> {
        // Under the id it has, whatever an id is made of now. A machine that hasn't asked for its spec yet gets this one.
        let spec = Spec { id: job, ..self.spec(request).await? };
        let (tenant, pool, job) = (tenant(&request.repository), Some(pool(&request.repository)), name(&request.run));
        Ok(self.machines.resume(Resumed { tenant, pool, job, size: request.size, spec, fresh }))
    }

    /// Ends what is left of job `job`, whose end is known, and gives what it cost in cents.
    ///
    /// # Errors
    /// Why it couldn't, with no secret in it: the sweep does it later.
    pub async fn settle(&self, job: String) -> Result<u64, String> {
        self.machines.settle(job).await.map(|cents| cents.0)
    }

    /// The spec of `request`, with a new token from GitHub.
    async fn spec(&self, request: &Request) -> Result<Spec, Refused> {
        if !self.has(&request.repository) {
            return Err(Refused::NoBox(request.repository.clone()));
        }
        check(request).map_err(Refused::Invalid)?;
        let repository = Repository::parse(&request.repository).ok_or_else(|| Refused::NoBox(request.repository.clone()))?;
        let github_error = |e: crate::api::Error| Refused::Github(request.repository.clone(), e.to_string());
        let installation = self.github.installation_of(&repository).await.map_err(github_error)?;
        let api = self.github.installation(installation, &repository).await.map_err(github_error)?;
        let token = api.machine_token().await.map_err(github_error)?;
        let mut spec = spec(request, token);
        spec.fetch.remote_cache = match self.grotz.as_deref() {
            Some(grotz) => grotz.remote_cache(&request.repository.to_ascii_lowercase(), false).await,
            None => None,
        };
        if let Some(packages) = &self.packages {
            let named = packages.named(&request.repository).await.map_err(|error| {
                tracing::warn!(error, "a box run's packages");
                Refused::Settings(request.repository.clone())
            })?;
            spec.packages = named.map(|named| named.iter().map(|p| p.name.to_owned()).collect());
        }
        Ok(spec)
    }
}

/// The slot a box run of `repository` waits for.
fn pool(repository: &str) -> Pool {
    Pool { repo: slot(repository), kind: "box".to_owned(), wait: Wait::Always }
}

/// The name of run `run`'s job in its booking.
fn name(run: &str) -> String {
    format!("box-{run}")
}

/// The spec of a box run, with `token` reading the base's tarball.
fn spec(request: &Request, token: String) -> Spec {
    Spec {
        id: String::new(),
        function: "box".to_owned(),
        source: Source::Tarball {
            url: format!("https://api.github.com/repos/{}/tarball/{}", request.repository, request.base),
            token,
            commit: request.base.clone(),
        },
        workspace: String::new(),
        prepare: Vec::new(),
        fetch: mek_machines::fetch::Fetch::default(),
        argv: request.argv.clone(),
        env: BTreeMap::from([("MEK_BOX_RUN".to_owned(), request.run.clone())]),
        time_limit_secs: request.limit_secs,
        overlay: request.overlay.clone(),
        git: false,
        tree: None,
        packages: None,
        network: Network::of(request.tier),
        handoff: None,
        round: 0,
        parts: Vec::new(),
    }
}

/// Whether mek runs `request`: a 40-digit base, a command of at most [`MAX_ARGS`] arguments and [`MAX_ARGV_BYTES`]
/// bytes with no NUL, a limit of 1 to [`MAX_LIMIT_SECS`] seconds, a run id of letters and digits, and an overlay of
/// at most [`mek_machines::job::MAX_OVERLAY`] files with valid paths and hashes, each path once.
fn check(request: &Request) -> Result<(), String> {
    let lower_hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if request.base.len() != 40 || !lower_hex(&request.base) {
        return Err("the base isn't a 40-digit commit".to_owned());
    }
    if request.argv.is_empty() || request.argv.first().is_some_and(String::is_empty) {
        return Err("no command".to_owned());
    }
    let bytes = request.argv.iter().map(String::len).fold(0usize, usize::saturating_add);
    if request.argv.len() > MAX_ARGS || bytes > MAX_ARGV_BYTES || request.argv.iter().any(|a| a.contains('\0')) {
        return Err(format!("the command is over {MAX_ARGS} arguments or {MAX_ARGV_BYTES} bytes, or has a NUL"));
    }
    if !(1..=MAX_LIMIT_SECS).contains(&request.limit_secs) {
        return Err(format!("the limit is 1 to {MAX_LIMIT_SECS} seconds"));
    }
    if request.run.is_empty() || request.run.len() > 64 || !request.run.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("the run's id isn't 1 to 64 letters and digits".to_owned());
    }
    if request.overlay.len() > mek_machines::job::MAX_OVERLAY {
        return Err(format!("the overlay names more than {} files", mek_machines::job::MAX_OVERLAY));
    }
    let mut seen = BTreeSet::new();
    for file in &request.overlay {
        if !mek_machines::job::overlay_path(&file.path) || !seen.insert(file.path.as_str()) {
            return Err(format!("the overlay's path {:?} isn't one mek writes, or is named twice", file.path));
        }
        let fine = match (&file.sha256, file.mode.as_deref()) {
            (None, None) => true,
            (Some(hash), Some("100644" | "100755" | "120000")) => mek_machines::job::hex_sha256(hash),
            _ => false,
        };
        if !fine {
            return Err(format!("the overlay's {:?} has no valid hash and mode", file.path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        Request {
            repository: "Auto-Mobile-OSS/simee".to_owned(),
            base: "a".repeat(40),
            overlay: vec![OverlayFile {
                path: "crates/x/src/lib.rs".to_owned(),
                sha256: Some("b".repeat(64)),
                mode: Some("100644".to_owned()),
            }],
            argv: vec!["cargo".to_owned(), "test".to_owned()],
            size: Size::PERFORMANCE_16X,
            limit_secs: DEFAULT_LIMIT_SECS,
            run: "r1".to_owned(),
            tier: mek_machines::net::Tier::Full,
        }
    }

    #[test]
    fn the_setting_says_which_roles_may_use_a_box_and_off_lets_nobody() {
        for role in ["admin", "maintain", "write", "triage", "read", "none", "custom-writer"] {
            assert!(!allows("off", role), "{role}");
            assert_eq!(allows("maintain", role), matches!(role, "admin" | "maintain"), "{role}");
            assert_eq!(allows("write", role), matches!(role, "admin" | "maintain" | "write"), "{role}");
        }
        assert!(!allows("anything else", "admin"));
    }

    #[test]
    fn a_login_is_what_github_allows() {
        for good in ["kaeawc", "a", "a-b", "A1-b2", &"x".repeat(39)] {
            assert!(crate::api::is_login(good), "{good}");
        }
        for bad in ["", "-a", "a-", "a--b", "a_b", "a/b", "../x", &"x".repeat(40), "a b"] {
            assert!(!crate::api::is_login(bad), "{bad}");
        }
    }

    #[test]
    fn a_box_is_booked_to_its_owners_box_budget_on_its_own_slot() {
        assert_eq!(tenant("Auto-Mobile-OSS/simee"), "box:auto-mobile-oss");
        assert_eq!(slot("Auto-Mobile-OSS/simee"), "box:auto-mobile-oss/simee");
    }

    #[test]
    fn a_box_runs_the_overlay_with_the_network_and_names_its_run() {
        let s = spec(&request(), "t".to_owned());
        assert_eq!(s.network, Network::Full);
        assert_eq!(s.overlay.len(), 1);
        assert_eq!(s.env.get("MEK_BOX_RUN").map(String::as_str), Some("r1"));
        assert!(s.prepare.is_empty(), "the command has the network: nothing to fetch first");
        let Source::Tarball { url, commit, .. } = &s.source;
        assert_eq!(
            (url.as_str(), commit.as_str()),
            (format!("https://api.github.com/repos/Auto-Mobile-OSS/simee/tarball/{}", "a".repeat(40)).as_str(), "a".repeat(40).as_str())
        );
    }

    #[test]
    fn what_mek_refuses_to_run() {
        assert_eq!(check(&request()), Ok(()));
        let bad = |change: fn(&mut Request)| {
            let mut r = request();
            change(&mut r);
            check(&r).is_err()
        };
        assert!(bad(|r| r.base = "main".to_owned()), "a branch, not a commit");
        assert!(bad(|r| r.argv.clear()), "no command");
        assert!(bad(|r| r.argv = vec!["a\0b".to_owned()]), "a NUL");
        assert!(bad(|r| r.limit_secs = MAX_LIMIT_SECS + 1), "over the limit");
        assert!(bad(|r| r.limit_secs = 0), "no time");
        assert!(bad(|r| r.run = "../x".to_owned()), "a run id that isn't one");
        assert!(bad(|r| r.overlay[0].path = "../etc/passwd".to_owned()), "out of the tree");
        assert!(bad(|r| r.overlay[0].path = ".git/hooks/pre-commit".to_owned()), "into .git");
        assert!(bad(|r| r.overlay[0].mode = Some("040000".to_owned())), "a directory's mode");
        assert!(bad(|r| r.overlay[0].sha256 = Some("B".repeat(64))), "uppercase hex");
        assert!(bad(|r| r.overlay.push(r.overlay[0].clone())), "a path twice");
        assert!(!bad(|r| r.overlay[0] = OverlayFile { path: "gone.rs".to_owned(), sha256: None, mode: None }), "a deletion");
    }
}
