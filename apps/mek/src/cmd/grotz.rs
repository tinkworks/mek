//! `mek grotz login` and, for mek's operator, `mek grotz assign` (docs/settings.md).
//!
//! `login` lets this checkout's Bazel use the tenant's grotz (docs/bazel.md, #272).
//!
//! It asks the `grotz` command on this computer for the address and the key of a tenant that is a repository
//! (`grotz tenant show OWNER/NAME`), and reads those of one with an app of its own where grotz's `tenant.sh` keeps them
//! (`~/.config/grotz/tenants/TENANT`, or in `$GROTZ_TENANT_DIR`). It puts them
//! into `user.bazelrc` at the top of the checkout, between two marks, and leaves every other
//! line of that file alone; or into the file `--output` names, for a repository whose scripts give Bazel one file for
//! every checkout on the computer. It asks no server, and says neither the address nor the key: whoever knows the address
//! can wake the machine, and the key runs programs on it. So in a checkout it writes only what git
//! ignores.

use anyhow::{Context as _, bail, ensure};
use std::fs::File;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};

/// The file Bazel's `try-import %workspace%/user.bazelrc` reads.
const FILE: &str = "user.bazelrc";

const BEGIN: &str = "# mek grotz login: begin. Written again by each login; never commit it.";
const END: &str = "# mek grotz login: end";

/// Far more than a tenant's file or a `user.bazelrc` holds.
const MAX_FILE: u64 = 1 << 20;

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Write a tenant's grotz address and key to this checkout's `user.bazelrc`.
    Login(LoginArgs),
    /// For mek's operator, where the server runs: make a grotz app a tenant's own, and its `grotz` setting.
    Assign(AssignArgs),
}

#[derive(clap::Args)]
#[command(group = clap::ArgGroup::new("which").required(true))]
pub(crate) struct AssignArgs {
    /// The tenant, a GitHub owner.
    #[arg(long)]
    tenant: String,
    /// The app, `grotz-*`, in mek's own Fly organization.
    #[arg(long, group = "which")]
    app: Option<String>,
    /// The shared app, which `GROTZ_APP` names: its name is a secret, so don't write it here.
    #[arg(long, group = "which")]
    shared: bool,
    #[command(flatten)]
    db: crate::backend::DbArgs,
}

#[derive(clap::Args)]
pub(crate) struct LoginArgs {
    /// The tenant: a repository, OWNER/NAME, or the name `tenant.sh` gave one with an app of its own. Default: the
    /// repository.
    #[arg(long)]
    tenant: Option<String>,
    /// Who builds here. A lane (an agent's checkout) reads the cache and doesn't upload what it built itself.
    #[arg(long, value_enum, default_value_t = Client::Laptop)]
    client: Client,
    /// The repository, OWNER/NAME, for grotz's history and as the default of --tenant. Default: the git remote.
    #[arg(long)]
    repo: Option<String>,
    /// The checkout. Default: the current directory's.
    #[arg(long)]
    worktree: Option<PathBuf>,
    /// Write to this file instead of the checkout's `user.bazelrc`.
    #[arg(long)]
    output: Option<PathBuf>,
}

/// The last part of `x-grotz-client`, of those a computer of yours may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum Client {
    Laptop,
    Lane,
}

/// Claims the app for the tenant and stores the tenant's setting. What it prints never has the app's name.
pub(crate) async fn assign(a: AssignArgs) -> anyhow::Result<()> {
    use mek_settings::store::{Actor, Scope};
    ensure!(a.db.database_url.is_some(), "set --database-url / DATABASE_URL: the settings are in the server's database");
    let (app, from) = match a.app {
        Some(app) => (app, "--app"),
        None => (std::env::var("GROTZ_APP").ok().filter(|v| !v.is_empty()).context("GROTZ_APP isn't set here")?, "GROTZ_APP"),
    };
    ensure!(mek_core::grotz::valid_app(&app), "{from} isn't a tenant's app name: `grotz-`, then lowercase letters, digits and hyphens");
    let tenant = Scope::tenant(&a.tenant)?;
    let store = crate::backend::settings_store(&a.db)?;
    let at_ms = u64::try_from(mek_core::clock::Clock::unix(&mek_core::clock::System).as_millis())?;
    mek_github::grotz::claims::assign(store.as_ref(), &tenant, &app, &Actor::new("operator")?, at_ms).await?;
    println!("the app is {tenant}'s, and its `grotz` setting");
    Ok(())
}

pub(crate) fn login(a: LoginArgs) -> anyhow::Result<()> {
    let start = a.worktree.unwrap_or_else(|| PathBuf::from("."));
    let named = a.repo.is_some() || a.tenant.is_some();
    let repository = match a.repo {
        Some(repo) => repo,
        None => mek_cli::daemon::remote_repo(&start)?,
    };
    let repository = mek_cli::Repository::parse(&repository).context("the repository isn't OWNER/NAME: name it with --repo")?;
    // What a checkout from elsewhere builds could read the key of the repository on GitHub with the same name.
    ensure!(
        named || mek_cli::daemon::remote_is_github(&start)?,
        "this checkout's remote isn't on github.com: name its tenant with --tenant"
    );
    let tenant = a.tenant.unwrap_or_else(|| repository.to_string());
    let access = if tenant.contains('/') { Access::ask(&tenant)? } else { Access::read(&tenants_dir()?, &tenant)? };
    let path = match a.output {
        Some(path) => path,
        None => user_bazelrc(&start)?,
    };
    write(&path, &access.block(&repository, a.client))?;
    eprintln!("{} has grotz's address and key for tenant {}, for Bazel's configs `cache` and `rbe`.", path.display(), tenant);
    if access.tenant.is_some() {
        eprintln!(
            "The project's execution platform has to name the tenant too, exec_properties = {{\"grotz-tenant\": \"{tenant}\"}}: without it \
             grotz stores no result and runs no action (grotz's README, \"A key for each repository\")."
        );
    }
    Ok(())
}

/// Where `tenant.sh` keeps its tenants.
fn tenants_dir() -> anyhow::Result<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    var("GROTZ_TENANT_DIR")
        .or_else(|| Some(var("HOME")?.join(".config/grotz/tenants")))
        .context("no home directory is set: set GROTZ_TENANT_DIR to where grotz's tenant.sh keeps its tenants")
}

/// What opens a tenant's grotz. It has no `Debug`: neither part is for a log.
struct Access {
    app: String,
    key: String,
    /// The tenant to name beside the key, for one that shares its app with others.
    tenant: Option<String>,
}

impl Access {
    /// Asks the `grotz` command, which works out a tenant's key from the root that this computer keeps.
    #[expect(clippy::disallowed_methods, reason = "one call in a command a person runs")]
    fn ask(tenant: &str) -> anyhow::Result<Access> {
        let tenant = mek_cli::Repository::parse(tenant).context("the tenant isn't OWNER/NAME")?.to_string();
        // What goes wrong it says itself, without the address or the key.
        let out = std::process::Command::new("grotz")
            .args(["tenant", "show", &tenant])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .output();
        let out = match out {
            Ok(out) => out,
            Err(e) if e.kind() == ErrorKind::NotFound => bail!(
                "there is no `grotz` command on this computer, which has the keys of its tenants: install it \
                 (https://github.com/tinkworks/grotz, \"One for each tenant\"), or use the key you were given (docs/bazel.md)"
            ),
            Err(e) => return Err(e).context("starting grotz"),
        };
        ensure!(
            out.status.success(),
            "`grotz tenant show {tenant}` failed. `grotz tenant list` has the tenants: upper and lower case differ there, and \
             --tenant takes the right name. `grotz tenant add {tenant}` makes a new one"
        );
        Access::shown(&String::from_utf8_lossy(&out.stdout), &tenant)
    }

    /// Reads what `grotz tenant show` prints. No error quotes it.
    fn shown(text: &str, tenant: &str) -> anyhow::Result<Access> {
        ensure!(
            text.trim_end() != format!("{tenant}: revoked"),
            "the key of {tenant} is revoked: `grotz tenant add {tenant}` gives a new one"
        );
        let value = |before: &str| text.lines().find_map(|l| l.strip_prefix(before)).unwrap_or_default();
        let app = value("build:fly --remote_executor=grpcs://").strip_suffix(".fly.dev").unwrap_or_default();
        let key = value("key: ");
        let ok = value("tenant: ") == tenant && host_label(app) && !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric());
        ensure!(ok, "`grotz tenant show {tenant}` printed no address and key that mek can read");
        Ok(Access { app: app.to_owned(), key: key.to_owned(), tenant: Some(tenant.to_owned()) })
    }

    /// Reads `tenant`'s file in `dir`. No error quotes the file.
    fn read(dir: &Path, tenant: &str) -> anyhow::Result<Access> {
        // tenant.sh's own rule. It also keeps the name inside `dir`.
        let named = tenant.len() <= 64
            && tenant.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && tenant.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
        ensure!(named, "a tenant's name is lowercase letters, digits, `-` and `_`, at most 64");
        let path = dir.join(tenant);
        let Some(text) = read(&path)? else {
            bail!("this computer keeps no grotz tenant named {tenant}: {} isn't there", path.display());
        };
        let value = |name: &str| text.lines().filter_map(|l| l.strip_prefix(name)?.strip_prefix('=')).next_back().unwrap_or_default();
        let (app, key) = (value("app"), value("key"));
        // Both go into a file Bazel splits as a shell does, so nothing in them may mean anything there.
        let ok = mek_core::grotz::valid_app(app) && !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric());
        ensure!(ok, "{} has no grotz app and key that mek can read", path.display());
        Ok(Access { app: app.to_owned(), key: key.to_owned(), tenant: None })
    }

    /// The lines between the marks, and the marks. `rbe` includes `cache` in each repository's `.bazelrc`.
    fn block(&self, repository: &mek_cli::Repository, client: Client) -> String {
        let Access { app, key, tenant } = self;
        let named = tenant.as_ref().map_or_else(String::new, |t| format!("build:cache --remote_header=x-grotz-tenant={t}\n"));
        let (kind, reads_only) = match client {
            Client::Laptop => ("laptop", ""),
            Client::Lane => ("lane", "build:cache --noremote_upload_local_results\n"),
        };
        format!(
            "{BEGIN}\n\
             build:cache --remote_cache=grpcs://{app}.fly.dev\n\
             {named}\
             build:cache --remote_header=x-grotz-key={key}\n\
             build:cache --remote_header=x-grotz-client={repository}/{kind}\n\
             {reads_only}\
             build:rbe --remote_executor=grpcs://{app}.fly.dev\n\
             {END}\n"
        )
    }
}

/// Whether `name` is one part of a hostname. The shared app's name has no rule but Fly's.
fn host_label(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The `user.bazelrc` of the checkout `start` is in.
fn user_bazelrc(start: &Path) -> anyhow::Result<PathBuf> {
    let top = git(start, &["rev-parse", "--show-toplevel"]).context("not in a git checkout: name one with --worktree")?;
    Ok(PathBuf::from(top).join(FILE))
}

/// Puts `block` in the file at `path`, for this user alone. Where `path` is a link, that is the file it leads to: several
/// checkouts may share one.
fn write(path: &Path, block: &str) -> anyhow::Result<()> {
    let target = if path.is_symlink() {
        path.canonicalize().with_context(|| format!("{} is a link that leads nowhere", path.display()))?
    } else {
        path.to_owned()
    };
    let path = target.as_path();
    let name = path.file_name().and_then(|n| n.to_str()).context("the file to write has no name")?;
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    private_dir(dir).with_context(|| format!("making {}", dir.display()))?;
    let beside = if let Some(git_dir) = git(dir, &["rev-parse", "--absolute-git-dir"]) {
        // A tracked file counts as not ignored, whatever .gitignore says.
        ensure!(
            git(dir, &["check-ignore", "--quiet", "--", name]).is_some(),
            "git doesn't ignore {name} here, so the key could be committed: add it to .gitignore first"
        );
        // Git never commits its own directory, so what a killed run leaves there isn't in the checkout.
        PathBuf::from(git_dir)
    } else {
        // Git also fails in a checkout it doesn't trust or can't read, and then nothing says what it ignores.
        let dir = dir.canonicalize().with_context(|| format!("reading {}", dir.display()))?;
        let checkout = dir.ancestors().find(|d| d.join(".git").exists());
        ensure!(checkout.is_none(), "git can't say what it ignores in {}, so the key could be committed", dir.display());
        dir
    };
    let old = read(path)?.unwrap_or_default();
    let new = with_block(&old, block).with_context(|| path.display().to_string())?;
    let beside = beside.join(format!("mek-{name}.{}", std::process::id()));
    let done = write_private(&beside, new.as_bytes()).and_then(|()| std::fs::rename(&beside, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&beside);
    }
    done.with_context(|| format!("writing {}", path.display()))
}

/// Makes the folder `dir` if it isn't there, for this user alone. One that is there stays as it is.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// `old` with `block` in place of the one an earlier login wrote, else after its last line.
fn with_block(old: &str, block: &str) -> anyhow::Result<String> {
    let (before, after) = match old.split_once(BEGIN) {
        None => (old, ""),
        Some((before, rest)) => {
            let (_, after) =
                rest.split_once(END).context("the end of what an earlier `mek grotz login` wrote is missing: remove its lines")?;
            (before, after.strip_prefix('\n').unwrap_or(after))
        }
    };
    // Bazel sends a header once for each line that sets it, and grotz's proxy would see two keys.
    ensure!(
        ![before, after].iter().any(|part| part.contains("x-grotz-") || part.contains(BEGIN)),
        "it already has grotz lines that `mek grotz login` didn't write: remove them, then run it again"
    );
    let newline = if before.is_empty() || before.ends_with('\n') { "" } else { "\n" };
    Ok(format!("{before}{newline}{block}{after}"))
}

/// The text of the file at `path`, or `None` if there is none.
fn read(path: &Path) -> anyhow::Result<Option<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut text = String::new();
    file.take(MAX_FILE.saturating_add(1)).read_to_string(&mut text).with_context(|| format!("reading {}", path.display()))?;
    ensure!(u64::try_from(text.len()).is_ok_and(|len| len <= MAX_FILE), "{} is too large", path.display());
    Ok(Some(text))
}

/// Makes the file at `path`, which isn't there yet, for this user alone.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// What `git` says in `dir`, or `None` if it fails. Of the repository `dir` is in, also when a hook runs this with
/// another one in its environment.
#[expect(clippy::disallowed_methods, reason = "only git knows what it ignores; a few calls in a command a person runs")]
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut command = std::process::Command::new("git");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"] {
        command.env_remove(name);
    }
    let out = command.arg("-C").arg(dir).args(args).stdin(std::process::Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mek_testkit::Scratch;

    const APP: &str = "grotz-0123456789ab";
    const KEY: &str = "00aa11bb22cc33dd";

    fn repository() -> mek_cli::Repository {
        mek_cli::Repository::parse("acme/widgets").expect("a repository")
    }

    fn access(key: &str) -> Access {
        Access { app: APP.to_owned(), key: key.to_owned(), tenant: None }
    }

    /// `mek grotz login` in `start`.
    fn login(start: &Path) -> anyhow::Result<PathBuf> {
        let path = user_bazelrc(start)?;
        write(&path, &access(KEY).block(&repository(), Client::Laptop))?;
        Ok(path)
    }

    /// A checkout whose `.gitignore` is `ignored`, and a folder in it.
    fn checkout(scratch: &Scratch, ignored: &str) -> (PathBuf, PathBuf) {
        let top = scratch.path().join("checkout");
        let folder = top.join("a folder");
        std::fs::create_dir_all(&folder).expect("folder");
        git(&top, &["init", "--quiet"]).expect("git init");
        // Not what this computer's user ignores everywhere.
        git(&top, &["config", "core.excludesFile", "none"]).expect("git config");
        std::fs::write(top.join(".gitignore"), ignored).expect("ignore");
        (top, folder)
    }

    #[test]
    fn a_tenants_file_is_read_as_tenant_sh_writes_it() {
        let scratch = Scratch::new("grotz-tenants");
        let write = |text: &str| std::fs::write(scratch.path().join("acme"), text).expect("write");
        write(&format!("app={APP}\nkey={KEY}\nexecutors=grotz-exec-1,grotz-exec-2\n"));
        let Ok(read) = Access::read(scratch.path(), "acme") else { panic!("not read") };
        assert_eq!((read.app.as_str(), read.key.as_str()), (APP, KEY));

        let refused = |tenant: &str| Access::read(scratch.path(), tenant).err().expect("refused").to_string();
        assert!(refused("other").contains("no grotz tenant named other"));
        for name in ["", "../acme", "Acme", "a/b", "-a", ".", &"a".repeat(65)] {
            assert!(refused(name).starts_with("a tenant's name is"), "{name:?}");
        }
        for text in [
            String::new(),
            format!("app={APP}\n"),
            format!("key={KEY}\n"),
            format!("app=elsewhere\nkey={KEY}\n"),
            format!("app={APP}\nkey={KEY} --config=evil\n"),
            format!("app={APP}\nkey={KEY}#\n"),
        ] {
            write(&text);
            let error = refused("acme");
            assert!(error.contains("no grotz app and key") && !error.contains(APP) && !error.contains(KEY), "{error}");
        }
    }

    #[test]
    fn a_key_is_read_as_grotz_shows_it() {
        // As grotz's `report` in crates/grotz/src/tenant.rs writes it.
        let shown = |address: &str, key: &str| {
            format!(
                "tenant: acme/widgets\nkey: {key}\nbuild:fly --remote_executor=grpcs://{address}\n\
                 build:fly --remote_header=x-grotz-tenant=acme/widgets\nbuild:fly --remote_header=x-grotz-key={key}\n"
            )
        };
        let Ok(read) = Access::shown(&shown(&format!("{APP}.fly.dev"), KEY), "acme/widgets") else { panic!("not read") };
        assert_eq!(
            read.block(&repository(), Client::Laptop),
            format!(
                "{BEGIN}\nbuild:cache --remote_cache=grpcs://{APP}.fly.dev\n\
                 build:cache --remote_header=x-grotz-tenant=acme/widgets\nbuild:cache --remote_header=x-grotz-key={KEY}\n\
                 build:cache --remote_header=x-grotz-client=acme/widgets/laptop\nbuild:rbe --remote_executor=grpcs://{APP}.fly.dev\n{END}\n"
            )
        );
        let refused = |text: &str| Access::shown(text, "acme/widgets").err().expect("refused").to_string();
        assert!(refused("acme/widgets: revoked\n").contains("`grotz tenant add acme/widgets` gives a new one"));
        for text in [
            String::new(),
            shown("elsewhere.example", KEY),
            shown(&format!("{APP}.fly.dev --config=evil"), KEY),
            shown(&format!("a b{APP}.fly.dev"), KEY),
            shown(&format!("{APP}.fly.dev"), &format!("{KEY} --config=evil")),
        ] {
            let error = refused(&text);
            assert!(error.contains("no address and key") && !error.contains(APP) && !error.contains(KEY), "{error}");
        }
    }

    #[test]
    fn a_laptop_uploads_what_it_builds_and_a_lane_does_not() {
        let laptop = access(KEY).block(&repository(), Client::Laptop);
        assert_eq!(
            laptop,
            format!(
                "{BEGIN}\nbuild:cache --remote_cache=grpcs://{APP}.fly.dev\nbuild:cache --remote_header=x-grotz-key={KEY}\n\
                 build:cache --remote_header=x-grotz-client=acme/widgets/laptop\nbuild:rbe --remote_executor=grpcs://{APP}.fly.dev\n{END}\n"
            )
        );
        let lane = access(KEY).block(&repository(), Client::Lane);
        assert!(lane.contains("x-grotz-client=acme/widgets/lane\nbuild:cache --noremote_upload_local_results\n"), "{lane}");
    }

    #[test]
    fn a_login_changes_its_own_lines_only() {
        let (one, two) = (access("one").block(&repository(), Client::Laptop), access("two").block(&repository(), Client::Lane));
        assert_eq!(with_block("", &one).expect("new"), one);
        assert_eq!(with_block("build --jobs=4", &one).expect("added"), format!("build --jobs=4\n{one}"));
        let around = |block: &str| format!("build --jobs=4\n{block}test --test_output=all\n");
        assert_eq!(with_block(&around(&one), &two).expect("replaced"), around(&two));
        assert_eq!(with_block(&around(&two), &two).expect("again"), around(&two));
    }

    #[test]
    fn lines_a_login_did_not_write_are_never_doubled_or_guessed_at() {
        let block = access(KEY).block(&repository(), Client::Laptop);
        let by_hand = "build:cache --remote_header=x-grotz-key=older\n";
        for old in [by_hand.to_owned(), format!("{by_hand}{block}"), format!("{block}{by_hand}"), format!("{block}{block}")] {
            let error = with_block(&old, &block).expect_err("two keys").to_string();
            assert!(error.contains("didn't write") && !error.contains("older"), "{error}");
        }
        let cut = block.split_once(END).expect("an end").0;
        assert!(with_block(cut, &block).expect_err("cut").to_string().contains("is missing"));
    }

    #[test]
    fn the_file_is_at_the_top_for_this_user_alone_and_nothing_is_left_beside_it() {
        let scratch = Scratch::new("grotz-login");
        let (top, folder) = checkout(&scratch, "/user.bazelrc\n");
        std::fs::write(top.join(FILE), "build --jobs=4\n").expect("older");
        let path = login(&folder).expect("login");
        assert_eq!(path.canonicalize().expect("path"), top.join(FILE).canonicalize().expect("path"));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.starts_with("build --jobs=4\n") && text.contains(KEY), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777, 0o600);
        }
        login(&folder).expect("again");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), text);
        assert_eq!(git(&top, &["status", "--porcelain"]).as_deref(), Some("?? .gitignore"), "git sees no key");
        let left = std::fs::read_dir(top.join(".git"))
            .expect("list")
            .filter(|e| e.as_ref().is_ok_and(|e| e.file_name().to_string_lossy().starts_with("mek-")));
        assert_eq!(left.count(), 0);
    }

    #[test]
    fn a_checkout_that_could_commit_the_key_gets_none() {
        let scratch = Scratch::new("grotz-tracked");
        let (top, folder) = checkout(&scratch, "/other\n");
        let refused = || login(&folder).expect_err("refused").to_string();
        assert!(refused().contains("could be committed"));
        assert!(!top.join(FILE).exists());
        // Ignored, but tracked already.
        std::fs::write(top.join(FILE), "build --jobs=4\n").expect("write");
        git(&top, &["add", FILE]).expect("git add");
        std::fs::write(top.join(".gitignore"), "/user.bazelrc\n").expect("ignore");
        assert!(refused().contains("could be committed"));
        assert_eq!(std::fs::read_to_string(top.join(FILE)).expect("read"), "build --jobs=4\n");
    }

    #[test]
    fn an_output_outside_a_checkout_is_this_users_alone_in_a_folder_made_for_it() {
        let scratch = Scratch::new("grotz-output");
        assert_eq!(git(scratch.path(), &["rev-parse", "--git-dir"]), None, "scratch is outside every checkout");
        let path = scratch.path().join("config/acme/grotz.bazelrc");
        let block = access(KEY).block(&repository(), Client::Laptop);
        for _ in 0..2 {
            write(&path, &block).expect("write");
            assert_eq!(std::fs::read_to_string(&path).expect("read"), block);
        }
        let folder = path.parent().expect("a folder");
        assert_eq!(std::fs::read_dir(folder).expect("list").count(), 1, "nothing is left beside it");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).expect("metadata").permissions().mode() & 0o777;
            assert_eq!((mode(folder), mode(&path)), (0o700, 0o600));
        }
    }

    #[test]
    fn an_output_in_a_checkout_must_be_ignored_too() {
        let scratch = Scratch::new("grotz-output-in");
        let (_, folder) = checkout(&scratch, "/user.bazelrc\n");
        let path = folder.join("grotz.bazelrc");
        let error = write(&path, "x").expect_err("refused").to_string();
        assert!(error.contains("could be committed"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn a_checkout_git_cannot_read_gets_no_key() {
        let scratch = Scratch::new("grotz-broken");
        let (top, folder) = checkout(&scratch, "/user.bazelrc\n");
        std::fs::write(top.join(".git/config"), "[broken").expect("break");
        let path = folder.join("grotz.bazelrc");
        let error = write(&path, "x").expect_err("refused").to_string();
        assert!(error.contains("can't say what it ignores"), "{error}");
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_stays_and_the_file_it_leads_to_gets_the_key() {
        let scratch = Scratch::new("grotz-link");
        let (top, folder) = checkout(&scratch, "/user.bazelrc\n");
        let shared = scratch.path().join("shared.bazelrc");
        std::os::unix::fs::symlink(&shared, top.join(FILE)).expect("link");
        assert!(login(&folder).expect_err("nothing there").to_string().contains("leads nowhere"));
        std::fs::write(&shared, "build --jobs=4\n").expect("shared");
        login(&folder).expect("login");
        assert!(top.join(FILE).is_symlink());
        let text = std::fs::read_to_string(&shared).expect("read");
        assert!(text.starts_with("build --jobs=4\n") && text.contains(KEY), "{text}");

        // The file it leads to is one git would commit.
        let open = top.join("open.bazelrc");
        std::fs::write(&open, "").expect("open");
        std::fs::remove_file(top.join(FILE)).expect("unlink");
        std::os::unix::fs::symlink(&open, top.join(FILE)).expect("link");
        assert!(login(&folder).expect_err("refused").to_string().contains("could be committed"));
        assert_eq!(std::fs::read_to_string(&open).expect("read"), "");
    }
}
