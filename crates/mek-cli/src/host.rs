//! Which server and repository a question is about: the flags, else the environment, else the git
//! remote. Never a guess: a repository that is on another server than the one chosen is an error.
//!
//! A host is GitHub's (github.com, `SUBDOMAIN.ghe.com`, an Enterprise Server) or mek's own server: the
//! word `mek`, or the host of `MEK_URL` (else of <https://mek.fly.dev>), however it was named.

use crate::error::Error;
use std::fmt;

/// What the program can see of the machine it runs on; the tests have one of their own.
pub trait Surroundings: Send + Sync {
    /// An environment variable.
    fn var(&self, name: &str) -> Option<String>;
    /// The current checkout's remotes: their names and URLs.
    fn remotes(&self) -> Vec<(String, String)>;
    /// The token `gh` has stored for exactly this host.
    fn gh_token(&self, host: &str) -> Option<String>;
    /// Whether the program's input is a terminal, where a person types.
    fn terminal(&self) -> bool;
}

/// [`Surroundings`] of the running program.
#[derive(Clone, Copy, Debug)]
pub struct Machine;

impl Surroundings for Machine {
    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
    }

    fn remotes(&self) -> Vec<(String, String)> {
        remotes(&run("git", &["remote", "-v"]).unwrap_or_default())
    }

    fn gh_token(&self, host: &str) -> Option<String> {
        // Asked for `x.github.com`, gh gives github.com's token, and for `x.acme.ghe.com` acme's. Only its
        // configuration takes a host's name as it is, and has a user for each host signed in to.
        if host != "github.com" {
            run("gh", &["config", "get", "user", "--host", host])?;
        }
        run("gh", &["auth", "token", "--hostname", host])
    }

    fn terminal(&self) -> bool {
        std::io::IsTerminal::is_terminal(&std::io::stdin())
    }
}

/// The output of a program the user has installed, or `None` if it is missing or fails. What it says
/// on stderr is dropped.
#[expect(clippy::disallowed_methods, reason = "gh alone can read the token it stored, and git its remotes; each runs once")]
fn run(program: &str, args: &[&str]) -> Option<String> {
    let mut command = std::process::Command::new(program);
    command.args(args).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // With one of these set, gh answers it for any host it is asked about, instead of what it stored.
    for name in crate::token::VARIABLES {
        command.env_remove(name);
    }
    let out = command.output().ok().filter(|out| out.status.success())?;
    Some(String::from_utf8(out.stdout).ok()?.trim().to_owned()).filter(|text| !text.is_empty())
}

/// Reads `git remote -v`.
fn remotes(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| line.strip_suffix(" (fetch)")?.split_once('\t'))
        .map(|(name, url)| (name.to_owned(), url.to_owned()))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// mek itself.
    Mek,
    /// github.com.
    GitHub,
    /// GitHub with data residency: `SUBDOMAIN.ghe.com`.
    Residency,
    /// GitHub Enterprise Server: any other host.
    Enterprise,
}

/// mek's own server when `MEK_URL` names none.
pub(crate) const MEK_DEFAULT: &str = "https://mek.fly.dev";

/// mek's server: `MEK_URL`, else <https://mek.fly.dev>, without a final slash.
pub fn mek_server(around: &dyn Surroundings) -> Result<String, Error> {
    let url = match around.var("MEK_URL") {
        Some(url) => mek_url(&url, "MEK_URL")?,
        None => MEK_DEFAULT.to_owned(),
    };
    conflict(&url, around)?;
    Ok(url)
}

/// A URL of mek's server, from `source`. `MEK_TOKEN` goes there, so it is never one of GitHub's. What
/// can't be read as a host is refused too.
pub(crate) fn mek_url(url: &str, source: &str) -> Result<String, Error> {
    let not_mek = || Error::Usage(format!("{source} isn't mek's server: write https://HOST, or http:// for one on this machine"));
    let (host, _) = endpoint(url).ok_or_else(not_mek)?;
    let github = ["github.com", "ghe.com"].iter().any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
    if github {
        return Err(Error::Usage(format!("{source} is GitHub's, not mek's server: mek's token never goes to GitHub")));
    }
    crate::daemon::server_url(url).map_err(|_| not_mek())
}

/// Where a URL goes: its host, lowercase and without a final dot, and its port, the scheme's if none is
/// written. `https://Mek.example.:443/x` and `https://mek.example` are the same server.
pub(crate) fn endpoint(url: &str) -> Option<(String, u16)> {
    let uri: http::Uri = url.parse().ok()?;
    let default = match uri.scheme_str()? {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let host = uri.host()?.to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    (!host.is_empty()).then(|| (host.to_owned(), uri.port_u16().unwrap_or(default)))
}

/// mek's server `url` that is also the Enterprise Server whose token is set: which one it is isn't
/// mek's to guess, since either guess sends one of the tokens to the other's server.
fn conflict(url: &str, around: &dyn Surroundings) -> Result<(), Error> {
    let Some(token) = crate::token::VARIABLES[2..].iter().find(|name| around.var(name).is_some()) else { return Ok(()) };
    let Some(named) = around.var("GH_HOST").and_then(|name| Host::parse(&name)).filter(|host| host.kind == Kind::Enterprise) else {
        return Ok(());
    };
    if endpoint(&named.api()).is_some_and(|server| Some(server) == endpoint(url)) {
        return Err(Error::Usage(format!(
            "MEK_URL and GH_HOST name the same server, {named}, and {token} is set for it: unset one, since mek's token and GitHub's never go to the same server"
        )));
    }
    Ok(())
}

/// A server to ask, by the name people use for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    name: String,
    pub(crate) kind: Kind,
}

impl Host {
    /// mek's own server.
    pub(crate) fn mek() -> Host {
        Host { name: "mek".to_owned(), kind: Kind::Mek }
    }

    /// The same host, as mek's own if it is where `MEK_URL` points ([`endpoint`]): whoever names it, its
    /// token is `MEK_TOKEN` and never GitHub's.
    fn known(self, mek: Option<&(String, u16)>) -> Host {
        let at_mek = mek.is_some_and(|mek| endpoint(&self.api()).as_ref() == Some(mek));
        if self.kind == Kind::Enterprise && at_mek { Host::mek() } else { self }
    }

    /// Reads `mek`, `github.com`, `acme.ghe.com` or an Enterprise Server's `host[:port]`.
    pub fn parse(text: &str) -> Option<Host> {
        let name = text.to_ascii_lowercase();
        let (host, port) = name.split_once(':').map_or((name.as_str(), None), |(host, port)| (host, Some(port)));
        let label = |l: &str| !l.is_empty() && !l.starts_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !host.split('.').all(label) || port.is_some_and(|p| p.parse::<u16>().is_err()) {
            return None;
        }
        let github = |name: &str, kind| Host { name: name.to_owned(), kind };
        Some(match host {
            "mek" => github("mek", Kind::Mek),
            "github.com" | "www.github.com" | "api.github.com" | "ssh.github.com" => github("github.com", Kind::GitHub),
            // Any other is no server of GitHub's for repositories, and no Enterprise Server either.
            _ if host.ends_with(".github.com") => return None,
            _ => match host.strip_prefix("api.").unwrap_or(host).strip_suffix(".ghe.com") {
                Some(subdomain) if !subdomain.contains('.') => github(&format!("{subdomain}.ghe.com"), Kind::Residency),
                Some(_) => return None,
                None => github(&name, Kind::Enterprise),
            },
        })
    }

    /// Where its API is, without a final slash. Over TLS, but for a server on this very machine.
    pub(crate) fn api(&self) -> String {
        match self.kind {
            Kind::Mek => String::new(),
            Kind::GitHub | Kind::Residency => format!("https://api.{}", self.name),
            Kind::Enterprise => {
                let local = matches!(self.name.split(':').next(), Some("127.0.0.1" | "localhost"));
                format!("{}://{}/api/v3", if local { "http" } else { "https" }, self.name)
            }
        }
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

/// A repository, as `owner/name`. Its characters are safe in a URL's path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository(String);

impl Repository {
    pub fn parse(text: &str) -> Option<Repository> {
        let (owner, name) = text.split_once('/')?;
        let ok = |part: &str| {
            !part.is_empty()
                && !part.chars().all(|c| c == '.')
                && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        (ok(owner) && ok(name)).then(|| Repository(text.to_owned()))
    }
}

impl fmt::Display for Repository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What was asked on the command line: `--host` and `--repo [HOST/]OWNER/NAME`.
#[derive(Clone, Debug, Default)]
pub struct Asked {
    pub host: Option<String>,
    pub repo: Option<String>,
}

/// The server to ask, and the repository if one is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: Host,
    pub repo: Option<Repository>,
}

impl Target {
    pub fn choose(asked: &Asked, around: &dyn Surroundings) -> Result<Target, Error> {
        // A malformed MEK_URL is an error only where mek's server is asked; here it matches no host.
        let mek = around.var("MEK_URL").map_or_else(|| Ok(MEK_DEFAULT.to_owned()), |url| mek_url(&url, "MEK_URL")).ok();
        if let Some(url) = &mek {
            conflict(url, around)?;
        }
        let mek = mek.as_deref().and_then(endpoint);
        let mek = mek.as_ref();
        let host_in = |source: &str, text: String| {
            Host::parse(&text)
                .map(|host| host.known(mek))
                .ok_or_else(|| Error::Usage(format!("{source} isn't a host name, such as github.com, github.example.com or mek")))
        };
        let repo_in = |source: &str, text: &str| {
            specified(text)
                .map(|(host, repo)| (host.map(|host| host.known(mek)), repo))
                .ok_or_else(|| Error::Usage(format!("{source} isn't a repository: write OWNER/NAME or HOST/OWNER/NAME")))
        };
        let spec = match (&asked.repo, around.var("GH_REPO")) {
            (Some(text), _) => Some(repo_in("--repo", text)?),
            (None, Some(text)) => Some(repo_in("GH_REPO", &text)?),
            (None, None) => None,
        };
        let (spec_host, spec_repo) = spec.map_or((None, None), |(host, repo)| (host, Some(repo)));
        let named = match (&asked.host, &spec_host, around.var("GH_HOST")) {
            (Some(text), _, _) => Some(host_in("--host", text.clone())?),
            (None, Some(host), _) => Some(host.clone()),
            (None, None, Some(text)) => Some(host_in("GH_HOST", text)?),
            (None, None, None) => None,
        };
        let remote = if named.is_some() && spec_repo.is_some() { None } else { remote(&around.remotes()) };
        let remote = remote.map(|(host, repo)| (host.known(mek), repo));
        let host = named.or_else(|| Some(remote.as_ref()?.0.clone())).unwrap_or(Host { name: "github.com".into(), kind: Kind::GitHub });
        // mek's repositories are GitHub's: there the repository may be on any host.
        let here = |on: &Host| *on == host || host.kind == Kind::Mek;
        let repo = match (spec_repo, spec_host) {
            (Some(_), Some(on)) if !here(&on) => {
                return Err(Error::Usage(format!("the repository is on {on}, but the host asked for is {host}")));
            }
            (Some(repo), _) => Some(repo),
            (None, _) => remote.filter(|(on, _)| here(on)).map(|(_, repo)| repo),
        };
        Ok(Target { host, repo })
    }
}

/// Reads `[HOST/]OWNER/NAME`.
fn specified(text: &str) -> Option<(Option<Host>, Repository)> {
    match text.split('/').count() {
        2 => Some((None, Repository::parse(text)?)),
        3 => {
            let (host, repo) = text.split_once('/')?;
            Some((Some(Host::parse(host)?), Repository::parse(repo)?))
        }
        _ => None,
    }
}

/// The remote that has the pull requests: `upstream` in a fork's checkout, else `origin`, else the only
/// one.
fn remote(remotes: &[(String, String)]) -> Option<(Host, Repository)> {
    let named = |name: &str| remotes.iter().find(|(n, _)| n == name);
    let (_, url) = named("upstream").or_else(|| named("origin")).or(if let [only] = remotes { Some(only) } else { None })?;
    from_url(url)
}

/// Reads a remote's URL, in any form git takes. One with a password in it isn't shown anywhere.
pub(crate) fn from_url(url: &str) -> Option<(Host, Repository)> {
    let (authority, path, web) = if let Some((scheme, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        (authority, path, matches!(scheme, "https" | "http"))
    } else {
        // git@github.com:owner/name.git
        let (authority, path) = url.split_once(':')?;
        (authority, path.trim_start_matches('/'), false)
    };
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    // SSH has a port of its own, which says nothing about the API's.
    let host = if web { host } else { host.split(':').next()? };
    let path = path.trim_end_matches('/');
    Some((Host::parse(host)?, Repository::parse(path.strip_suffix(".git").unwrap_or(path))?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Around;

    fn choose(host: Option<&str>, repo: Option<&str>, around: &Around) -> Result<(String, Option<String>), String> {
        let asked = Asked { host: host.map(str::to_owned), repo: repo.map(str::to_owned) };
        Target::choose(&asked, around).map(|t| (t.host.to_string(), t.repo.map(|r| r.to_string()))).map_err(|e| e.to_string())
    }

    fn found(host: &str, repo: &str) -> (String, Option<String>) {
        (host.to_owned(), Some(repo.to_owned()))
    }

    #[test]
    fn each_kind_of_host_has_its_api() {
        for (name, shown, api) in [
            ("github.com", "github.com", "https://api.github.com"),
            ("WWW.GitHub.com", "github.com", "https://api.github.com"),
            ("acme.ghe.com", "acme.ghe.com", "https://api.acme.ghe.com"),
            ("api.acme.ghe.com", "acme.ghe.com", "https://api.acme.ghe.com"),
            ("github.example.com", "github.example.com", "https://github.example.com/api/v3"),
            ("git.example.com:8443", "git.example.com:8443", "https://git.example.com:8443/api/v3"),
            ("127.0.0.1:4000", "127.0.0.1:4000", "http://127.0.0.1:4000/api/v3"),
            ("127.0.0.1.example.com", "127.0.0.1.example.com", "https://127.0.0.1.example.com/api/v3"),
            ("notghe.com", "notghe.com", "https://notghe.com/api/v3"),
        ] {
            let host = Host::parse(name).expect(name);
            assert_eq!((host.to_string().as_str(), host.api().as_str()), (shown, api));
        }
        for bad in [
            "",
            "-x",
            "--hostname",
            "a b",
            "a/b",
            "a@b",
            "a..b",
            "x:y",
            "x:99999",
            "a.b.ghe.com",
            "foo.github.com",
            "a.b.GitHub.com:443",
            "https://github.com",
            "é.com",
        ] {
            assert_eq!(Host::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn remotes_are_read_in_every_form() {
        for (url, host, repo) in [
            ("https://github.com/o/r.git", "github.com", "o/r"),
            ("https://github.com/o/r/", "github.com", "o/r"),
            ("https://user:secret@github.example.com:8443/o/r.git", "github.example.com:8443", "o/r"),
            ("git@github.com:o/r.git", "github.com", "o/r"),
            ("acme@acme.ghe.com:o/r.name.git", "acme.ghe.com", "o/r.name"),
            ("ssh://git@ssh.github.com:443/o/r.git", "github.com", "o/r"),
            ("ssh://git@github.example.com:2222/o/r", "github.example.com", "o/r"),
        ] {
            let (h, r) = from_url(url).expect(url);
            assert_eq!((h.to_string().as_str(), r.to_string().as_str()), (host, repo), "{url}");
        }
        for bad in [
            "",
            "https://foo.github.com/o/r",
            "git@foo.github.com:o/r",
            "/srv/git/r.git",
            "../r",
            "https://github.com/o",
            "https://github.com/o/r/x",
            "https://github.com/o/..",
            "file:///o/r",
        ] {
            assert_eq!(from_url(bad), None, "{bad:?}");
        }
        let listed = "origin\tgit@github.com:o/r.git (fetch)\norigin\tgit@github.com:o/r.git (push)\n";
        assert_eq!(remotes(listed), [("origin".to_owned(), "git@github.com:o/r.git".to_owned())]);
    }

    #[test]
    fn the_flag_wins_over_the_environment_and_that_over_the_remote() {
        let nothing = Around::default();
        let checkout = Around::default().remote("origin", "git@github.com:o/r.git");
        let env = checkout.clone().var("GH_HOST", "git.example.com").var("GH_REPO", "e/r");

        assert_eq!(choose(None, None, &nothing), Ok(("github.com".into(), None)));
        assert_eq!(choose(None, Some("a/b"), &nothing), Ok(found("github.com", "a/b")));
        assert_eq!(choose(None, None, &checkout), Ok(found("github.com", "o/r")));
        assert_eq!(choose(None, None, &env), Ok(found("git.example.com", "e/r")));
        assert_eq!(choose(Some("github.com"), None, &env), Ok(found("github.com", "e/r")));
        assert_eq!(choose(None, Some("acme.ghe.com/a/b"), &env), Ok(found("acme.ghe.com", "a/b")));
        assert_eq!(
            choose(None, Some("a/b"), &Around::default().remote("origin", "https://git.example.com/o/r")),
            Ok(found("git.example.com", "a/b"))
        );
    }

    #[test]
    fn a_forks_checkout_means_upstream() {
        let fork = Around::default().remote("origin", "https://github.com/me/r").remote("upstream", "https://github.com/o/r");
        assert_eq!(choose(None, None, &fork), Ok(found("github.com", "o/r")));
        let one = Around::default().remote("github", "https://github.com/o/r");
        assert_eq!(choose(None, None, &one), Ok(found("github.com", "o/r")));
        assert_eq!(choose(None, None, &one.remote("other", "https://github.com/x/r")), Ok(("github.com".into(), None)), "two: no guess");
    }

    #[test]
    fn a_repository_is_never_looked_for_on_another_host() {
        let checkout = Around::default().remote("origin", "git@github.com:o/r.git");
        assert_eq!(choose(Some("git.example.com"), None, &checkout), Ok(("git.example.com".into(), None)));
        let clash = choose(Some("git.example.com"), Some("github.com/o/r"), &checkout).expect_err("two hosts");
        assert_eq!(clash, "the repository is on github.com, but the host asked for is git.example.com");
        assert_eq!(choose(Some("mek"), None, &checkout), Ok(found("mek", "o/r")), "mek's repositories are GitHub's");
        assert_eq!(choose(Some("mek"), Some("github.com/a/b"), &checkout), Ok(found("mek", "a/b")));
    }

    /// Each shape of input, with the flag before the environment and that before the remote, for a host of
    /// GitHub's and for mek's.
    #[test]
    fn every_shape_names_a_host_in_the_same_order() {
        let remote = Around::default().remote("origin", "https://github.com/o/r");
        let env = remote.clone().var("GH_HOST", "mek");
        // HOST/OWNER/NAME
        assert_eq!(choose(None, Some("mek/a/b"), &remote), Ok(found("mek", "a/b")));
        assert_eq!(choose(None, Some("github.com/a/b"), &env), Ok(found("github.com", "a/b")), "the flag's host, not GH_HOST");
        // OWNER/NAME with --host, else GH_HOST, else the remote's host
        assert_eq!(choose(Some("github.com"), Some("a/b"), &env), Ok(found("github.com", "a/b")));
        assert_eq!(choose(None, Some("a/b"), &env), Ok(found("mek", "a/b")));
        assert_eq!(choose(None, Some("a/b"), &remote), Ok(found("github.com", "a/b")));
        // Nothing named: the remote, on the host named if there is one
        assert_eq!(choose(None, None, &env), Ok(found("mek", "o/r")));
        assert_eq!(choose(Some("github.com"), None, &env), Ok(found("github.com", "o/r")));
        assert_eq!(choose(None, None, &remote), Ok(found("github.com", "o/r")));
        // GH_REPO is a repository in the environment: after --repo, before the remote
        let repo_env = remote.var("GH_REPO", "mek/e/r");
        assert_eq!(choose(None, None, &repo_env), Ok(found("mek", "e/r")));
        assert_eq!(choose(None, Some("a/b"), &repo_env), Ok(found("github.com", "a/b")));
    }

    /// mek's server is mek's however it is named, so it gets `MEK_TOKEN` and never a GitHub token.
    #[test]
    fn mek_s_server_is_mek_by_any_name() {
        let local = Around::default().var("MEK_URL", "http://127.0.0.1:4000/");
        assert_eq!(choose(Some("127.0.0.1:4000"), Some("o/r"), &local), Ok(found("mek", "o/r")));
        assert_eq!(choose(None, Some("127.0.0.1:4000/o/r"), &local), Ok(found("mek", "o/r")));
        assert_eq!(choose(None, Some("o/r"), &local.clone().var("GH_HOST", "127.0.0.1:4000")), Ok(found("mek", "o/r")));
        assert_eq!(choose(None, None, &local.clone().remote("origin", "http://127.0.0.1:4000/o/r.git")), Ok(found("mek", "o/r")));
        assert_eq!(choose(Some("127.0.0.1:4001"), None, &local), Ok(("127.0.0.1:4001".into(), None)), "another port: not mek");
        // Without MEK_URL, mek's own.
        assert_eq!(choose(None, Some("MEK.fly.dev/o/r"), &Around::default()), Ok(found("mek", "o/r")));
        assert_eq!(choose(Some("mek.fly.dev"), None, &local), Ok(("mek.fly.dev".into(), None)), "MEK_URL moved it");
        // A malformed MEK_URL names no host, and asking GitHub doesn't fail on it.
        let broken = Around::default().var("MEK_URL", "mek.example").remote("origin", "https://github.com/o/r");
        assert_eq!(choose(None, None, &broken), Ok(found("github.com", "o/r")));
        assert!(mek_server(&broken).expect_err("no scheme").to_string().starts_with("MEK_URL isn't mek's server"));
    }

    #[test]
    fn mek_s_server_is_never_one_of_github_s() {
        for url in ["https://github.com", "https://api.github.com/", "https://api.acme.ghe.com", "https://x@github.com"] {
            let error = mek_url(url, "MEK_URL").expect_err(url).to_string();
            assert_eq!(error, "MEK_URL is GitHub's, not mek's server: mek's token never goes to GitHub", "{url}");
        }
        for url in ["http://mek.example", "mek.example", "ftp://mek.example", ""] {
            assert!(mek_url(url, "--server").expect_err(url).to_string().starts_with("--server isn't mek's server"), "{url}");
        }
        assert_eq!(mek_url("https://mek.example/", "MEK_URL").ok(), Some("https://mek.example".to_owned()));
        assert_eq!(mek_url("http://localhost:8080", "MEK_URL").ok(), Some("http://localhost:8080".to_owned()));
        assert_eq!(mek_server(&Around::default()).ok(), Some(MEK_DEFAULT.to_owned()));
    }

    /// Review of #102, finding 1: hosts of GitHub's that `Host::parse` can't read were taken for mek's.
    #[test]
    fn mek_token_never_goes_to_a_github_host_that_parse_cannot_read() {
        for url in [
            "https://uploads.github.com",
            "https://gist.github.com/x",
            "https://api.github.com.",
            "https://API.GitHub.COM:443",
            "https://github.com.:8443",
            "https://x.SUB.ghe.com",
            "https://api.x.acme.ghe.com",
            "https://ghe.com",
        ] {
            for source in ["MEK_URL", "--server"] {
                let error = mek_url(url, source).expect_err(url).to_string();
                assert_eq!(error, format!("{source} is GitHub's, not mek's server: mek's token never goes to GitHub"), "{url}");
            }
        }
        assert!(mek_url("https://", "MEK_URL").is_err(), "no host: refused");
        for url in ["https://notgithub.com", "https://github.community.example", "http://[::1]:4000"] {
            assert!(mek_url(url, "MEK_URL").is_ok(), "{url}");
        }
    }

    /// Review of #102, finding 2: a default port or a final dot made mek's server another host, and gave it
    /// GitHub's Enterprise token.
    #[test]
    fn mek_s_server_is_mek_with_a_default_port_or_a_final_dot() {
        for url in ["https://mek.example:443", "https://MEK.example./", "https://mek.example.:443/x"] {
            let around = Around::default().var("MEK_URL", url).var("GH_HOST", "mek.example");
            assert_eq!(choose(None, Some("o/r"), &around), Ok(found("mek", "o/r")), "{url}");
            assert_eq!(choose(Some("mek.example:443"), Some("o/r"), &around), Ok(found("mek", "o/r")), "{url}");
        }
        let local = Around::default().var("MEK_URL", "http://localhost:80");
        assert_eq!(choose(Some("localhost"), Some("o/r"), &local), Ok(found("mek", "o/r")));
        let https = Around::default().var("MEK_URL", "https://mek.example:80");
        assert_eq!(choose(Some("mek.example"), None, &https), Ok(("mek.example".into(), None)), "another port: not mek");
    }

    /// Review of #102, finding 3: `MEK_URL` on the Enterprise Server whose token is set is refused, not guessed.
    #[test]
    fn mek_url_on_the_enterprise_server_with_its_token_is_refused() {
        for token in ["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"] {
            let around = Around::default().var("MEK_URL", "https://ghe.corp:443").var("GH_HOST", "GHE.corp").var(token, "t");
            let error = format!(
                "MEK_URL and GH_HOST name the same server, ghe.corp, and {token} is set for it: unset one, since mek's token and \
                 GitHub's never go to the same server"
            );
            assert_eq!(choose(None, Some("o/r"), &around), Err(error.clone()));
            assert_eq!(choose(Some("mek"), Some("o/r"), &around), Err(error.clone()), "settings ask mek");
            assert_eq!(mek_server(&around).map_err(|e| e.to_string()), Err(error));
        }
        // Without the token, or with GH_HOST elsewhere, mek's server is mek.
        let around = Around::default().var("MEK_URL", "https://ghe.corp").var("GH_HOST", "ghe.corp");
        assert_eq!(choose(None, Some("o/r"), &around), Ok(found("mek", "o/r")));
        let elsewhere = around.var("GH_HOST", "git.corp").var("GH_ENTERPRISE_TOKEN", "t");
        assert_eq!(choose(None, Some("o/r"), &elsewhere), Ok(found("git.corp", "o/r")));
    }

    #[test]
    fn bad_names_are_refused_by_where_they_came_from() {
        let env = |name, value| choose(None, None, &Around::default().var(name, value)).expect_err(value);
        assert!(env("GH_HOST", "https://x").starts_with("GH_HOST isn't a host name"));
        assert!(env("GH_REPO", "just-a-name").starts_with("GH_REPO isn't a repository"));
        assert!(choose(Some("a b"), None, &Around::default()).expect_err("host").starts_with("--host"));
        assert!(choose(None, Some("a/b/c/d"), &Around::default()).expect_err("repo").starts_with("--repo"));
        // A file in the repository can't be reached through its name.
        assert!(choose(None, Some("o/r?x=1"), &Around::default()).is_err());
    }
}
