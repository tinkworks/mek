//! A job's crates through a muztazh on localhost, by cargo itself where what cargo does is the question.

use std::io::Read;

use axum::extract::{Path as At, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use mek_testkit::Scratch;

use super::*;
use crate::cmd::job::{Host, Mek};

/// The cargo that built these tests. The tests that name `with_cargo_` run it: Bazel, whose build has none, skips them
/// (`BUILD.bazel`).
const CARGO: &str = match option_env!("CARGO") {
    Some(cargo) => cargo,
    None => "cargo",
};

const HEX: &str = "00112233445566778899aabbccddeeff0123456789abcdeffedcba9876543210";

fn token() -> String {
    format!("mzj_1798860000_mek+octo/repo_{HEX}")
}

/// mek and muztazh at one address.
struct World {
    scratch: Scratch,
    host: Host,
    mek: Mek,
    crates: Crates,
    muztazh: Arc<Muztazh>,
}

#[derive(Default)]
struct Muztazh {
    /// What mek answers for the token, once.
    given: Mutex<Option<Answer>>,
    /// The paths asked for below `/cargo/`, with what came as `Authorization`.
    asked: Mutex<Vec<(String, String)>>,
    /// What it answers, by path; 404 for any other.
    files: Mutex<BTreeMap<String, (u16, Vec<u8>)>>,
}

impl Muztazh {
    fn put(&self, path: &str, status: u16, body: impl Into<Vec<u8>>) {
        lock(&self.files).insert(path.to_owned(), (status, body.into()));
    }
}

async fn served(State(muztazh): State<Arc<Muztazh>>, At(path): At<String>, headers: HeaderMap) -> impl IntoResponse {
    let auth = headers.get(header::AUTHORIZATION).map_or_default(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    lock(&muztazh.asked).push((path.clone(), auth.clone()));
    if auth != token() {
        return (StatusCode::UNAUTHORIZED, b"this job's token has ended\n".to_vec());
    }
    let (status, body) = lock(&muztazh.files).get(&path).cloned().unwrap_or((404, Vec::new()));
    (StatusCode::from_u16(status).expect("a status"), body)
}

async fn given(State(muztazh): State<Arc<Muztazh>>) -> axum::response::Response {
    let given = lock(&muztazh.given).take();
    given.map_or_else(|| StatusCode::GONE.into_response(), |given| axum::Json(given).into_response())
}

async fn not_needed(State(muztazh): State<Arc<Muztazh>>) -> StatusCode {
    lock(&muztazh.given).take();
    StatusCode::NO_CONTENT
}

/// A repository with one dependency, `tiny` 1.0.0, which muztazh has, and a token for its job.
async fn world(tag: &str) -> World {
    let scratch = Scratch::new(tag);
    let muztazh = Arc::new(Muztazh { given: Mutex::new(Some(Answer::Token { token: token() })), ..Muztazh::default() });
    let app = axum::Router::new()
        .route("/cargo/{*path}", get(served))
        .route("/machine/jobs/j/crates-token", post(given).delete(not_needed))
        .route("/machine/jobs/j/log", post(async || ()))
        .with_state(muztazh.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let url = format!("http://{}", listener.local_addr().expect("an address"));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let (sum, file) = tiny(&scratch);
    muztazh.put("index/config.json", 200, format!(r#"{{"dl":"{url}/cargo/files/{{crate}}/{{version}}","auth-required":true}}"#));
    muztazh.put(
        "index/ti/ny/tiny",
        200,
        format!(r#"{{"name":"tiny","vers":"1.0.0","deps":[],"cksum":"{sum}","features":{{}},"yanked":false}}"#),
    );
    muztazh.put("files/tiny/1.0.0", 200, file);
    let repo = scratch.path().join("src");
    std::fs::create_dir_all(repo.join("src")).expect("dirs");
    std::fs::write(repo.join("src/lib.rs"), "").expect("a file");
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"own\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ntiny = \"1\"\n[workspace]\n",
    )
    .expect("a manifest");
    let registry = "registry+https://github.com/rust-lang/crates.io-index";
    std::fs::write(
        repo.join("Cargo.lock"),
        format!(
            "version = 4\n\n[[package]]\nname = \"own\"\nversion = \"0.1.0\"\ndependencies = [\n \"tiny\",\n]\n\n\
             [[package]]\nname = \"tiny\"\nversion = \"1.0.0\"\nsource = \"{registry}\"\nchecksum = \"{sum}\"\n"
        ),
    )
    .expect("a lockfile");
    std::fs::create_dir_all(scratch.path().join("home")).expect("a home");
    let host = Host::default();
    World { host, mek: Mek::new(&url, "j", "t").expect("a client"), crates: Crates::at(&url, "octo/repo"), muztazh, scratch }
}

/// `tiny` 1.0.0 as a registry has it, and its SHA-256.
#[expect(clippy::disallowed_methods, reason = "tar makes the crate that cargo unpacks")]
fn tiny(scratch: &Scratch) -> (String, Vec<u8>) {
    let dir = scratch.path().join("made/tiny-1.0.0");
    std::fs::create_dir_all(dir.join("src")).expect("dirs");
    std::fs::write(dir.join("src/lib.rs"), "").expect("a file");
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"tiny\"\nversion = \"1.0.0\"\nedition = \"2021\"\n").expect("a manifest");
    let file = scratch.path().join("made/tiny.crate");
    let made = Command::new("tar").arg("-czf").arg(&file).arg("-C").arg(scratch.path().join("made")).arg("tiny-1.0.0").status();
    assert!(made.expect("tar").success());
    (crate::cmd::job::fetching::sha256(&file).expect("its sum").0, std::fs::read(&file).expect("the file"))
}

impl World {
    fn home(&self) -> PathBuf {
        self.scratch.path().join("home")
    }

    fn repo(&self) -> PathBuf {
        self.scratch.path().join("src")
    }

    /// The fetch by `program`; what came of it, and the job's log.
    async fn fetch(&self, program: &str) -> (Through, anyhow::Result<()>, String) {
        let (home, scratch) = (self.home(), self.scratch.path().join("private"));
        let tools = Tools { host: &self.host, mek: &self.mek, home: &home, scratch: &scratch };
        let mut cargo =
            Cargo::new(&self.crates, &self.repo(), None, program.to_owned(), Duration::from_mins(2), &tools).expect("an empty folder");
        cargo.pause = Duration::ZERO;
        let mut through = Through::default();
        let done = through.with(&cargo, &mut None, &tools).await;
        let log = String::from_utf8_lossy(&lock(&self.mek.held)).into_owned();
        assert_hidden(log.as_bytes());
        (through, done, log)
    }

    /// A cargo that has nothing offline, and then fails and prints `says`.
    #[cfg(unix)]
    fn failing(&self, says: &str, then: &str) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        let (program, text) = (self.scratch.path().join("cargo"), self.scratch.path().join("says"));
        std::fs::write(&text, says).expect("a file");
        let script = format!("#!/bin/sh\ncase \"$*\" in *--offline*) exit 101;; esac\ncat '{}' >&2\n{then}\n", text.display());
        std::fs::write(&program, script).expect("a script");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("executable");
        program.display().to_string()
    }
}

/// What [`ready`] ran for a job whose `prepare` is one command: `offline` and `token` for cargo's fetches, `prepare` for that
/// command, each of the other two with a `!` if it had the token. Then how it ended, and what mek still had for the job.
/// `offline`, `token` and `prepare` are how each ends.
#[cfg(unix)]
async fn ran(tag: &str, restored: bool, [offline, token, prepare]: [&str; 3]) -> (Vec<String>, anyhow::Result<Through>, Option<Answer>) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut world = world(tag).await;
    let (home, scratch) = (world.home(), world.scratch.path().join("private"));
    let (own, second) = (world.scratch.path().join("own"), world.scratch.path().join("second"));
    world.host = crate::cmd::job::tests::host_of_stand_ins(&own, &second);
    let events = world.scratch.path().join("events");
    let script = |at: PathBuf, text: String| {
        std::fs::write(&at, format!("#!/bin/sh\n{text}\n")).expect("a script");
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).expect("executable");
    };
    let (to, has) = (events.display(), format!("${{{TOKEN_ENV}:+!}}"));
    let cargo = format!("case \"$*\" in *--offline*) echo offline{has} >> '{to}'; {offline};; esac\necho token >> '{to}'; {token}");
    script(own.join("cargo"), cargo);
    script(second.join("ready"), format!("echo prepare{has} >> '{to}'; {prepare}"));
    std::fs::create_dir_all(home.join(".cargo/registry")).expect("what was restored");
    let mut spec: Spec = serde_json::from_value(serde_json::json!({
        "id": "j", "function": "test", "source": {"kind": "tarball", "url": "", "token": "", "commit": ""},
        "workspace": "", "prepare": [["ready"]], "argv": [], "env": {"PATH": second.display().to_string()}, "time_limit_secs": 60,
    }))
    .expect("a spec");
    spec.fetch.muztazh = Some(world.crates.clone());
    let tools = Tools { host: &world.host, mek: &world.mek, home: &home, scratch: &scratch };
    let done = ready(&spec, &world.repo(), restored, &tools).await;
    let ran = std::fs::read_to_string(&events).expect("something ran").lines().map(str::to_owned).collect();
    let left = lock(&world.muztazh.given).take();
    (ran, done, left)
}

/// The order that the token counts on, with and without one: every fetch, then the repository's commands.
#[cfg(unix)]
#[tokio::test]
async fn crates_are_fetched_before_the_first_command_and_no_token_is_left_for_it() {
    for (token, restored) in [(true, false), (true, true), (false, false), (false, true)] {
        let offline = if token { "exit 101" } else { "exit 0" };
        let (ran, done, left) = ran("muztazh-order", restored, [offline, "exit 0", "exit 0"]).await;
        assert!(done.expect("ready").may_keep());
        let all: &[&str] = if token { &["offline", "token", "prepare"] } else { &["offline", "prepare"] };
        assert_eq!((ran.as_slice(), left), (all.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>().as_slice(), None));
    }
}

/// With restored crates or without, whether a token was needed or not.
#[cfg(unix)]
#[tokio::test]
async fn nothing_is_fetched_again_once_a_command_of_the_repositorys_failed() {
    for (token, restored) in [(true, true), (false, true), (true, false)] {
        let offline = if token { "exit 101" } else { "exit 0" };
        let (ran, done, left) = ran("muztazh-prepare-fails", restored, [offline, "exit 0", "exit 1"]).await;
        let why = done.expect_err("it failed");
        assert!(why.to_string().contains("preparing with `ready` failed") && !fails_the_check(&why), "{why:#}");
        let all: &[&str] = if token { &["offline", "token", "prepare"] } else { &["offline", "prepare"] };
        assert_eq!((ran, left), (all.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>(), None));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_fetch_that_fails_with_restored_crates_is_tried_without_them_before_any_command() {
    // Its tries fail as long as the restored crates are there.
    let token = "test ! -d \"$CARGO_HOME/registry\" || exit 101";
    let (ran, done, left) = ran("muztazh-again", true, ["exit 101", token, "exit 0"]).await;
    done.expect("ready");
    assert_eq!((ran.join(" ").as_str(), left), ("offline token token offline token prepare", None));
    let (ran, done, _) = self::ran("muztazh-once", false, ["exit 101", token, "exit 0"]).await;
    assert!(fails_the_check(&done.expect_err("failed")));
    assert_eq!(ran.join(" "), "offline token token");
}

/// No piece of the token that says anything is in `text`.
fn assert_hidden(text: &[u8]) {
    let shown = text.windows(PIECE).find(|at| HEX.as_bytes().windows(PIECE).any(|piece| piece == *at));
    assert!(shown.is_none() && !text.windows(4).any(|at| at == b"mzj_"), "{}", String::from_utf8_lossy(text));
}

/// Every file below `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).expect("read").map(|entry| entry.expect("an entry").path());
    entries.flat_map(|path| if path.is_dir() { files(&path) } else { vec![path] }).collect()
}

#[tokio::test]
async fn with_cargo_cargo_gets_its_crates_through_muztazh_and_leaves_no_token() {
    let world = world("muztazh-through").await;
    let (through, done, log) = world.fetch(CARGO).await;
    done.unwrap_or_else(|e| panic!("{e:#}\n{log}"));
    assert!(through.may_keep() && log.contains("every crate came through muztazh"), "{log}");
    let asked = lock(&world.muztazh.asked).clone();
    assert!(asked.iter().any(|(path, auth)| path == "files/tiny/1.0.0" && *auth == token()), "{asked:?}");
    let config = std::fs::read_to_string(world.home().join(".cargo/config.toml")).expect("the settings");
    assert_eq!(
        config,
        format!("[source.crates-io]\nreplace-with = \"muztazh\"\n[registries.muztazh]\nindex = \"{}\"\n", world.crates.index)
    );
    for file in files(&world.home()) {
        assert_hidden(&std::fs::read(&file).expect("a file"));
    }
    assert!(!world.scratch.path().join("private-empty").join("Cargo.toml").exists());

    // The job's own commands, in the repository: no token, no network, and the same crates.
    lock(&world.muztazh.files).clear();
    let fetch: Vec<String> = [CARGO, "fetch", "--locked", "--offline"].map(str::to_owned).to_vec();
    let limit = Duration::from_mins(1);
    let (none, home) = (BTreeMap::new(), world.home());
    let flush = crate::cmd::job::Flush::Later;
    let ran =
        crate::cmd::job::run_logged(&world.host.as_job(&fetch), &fetch, &world.repo(), &none, &home, "", limit, &world.mek, flush, None)
            .await;
    assert_eq!(ran.expect("cargo").exit, Some(0), "{}", String::from_utf8_lossy(&lock(&world.mek.held)));
}

/// What a restore brought is enough: muztazh isn't asked, nor mek.
#[tokio::test]
async fn with_cargo_crates_that_are_here_need_no_token() {
    let world = world("muztazh-here").await;
    world.fetch(CARGO).await.1.expect("fetched");
    std::fs::remove_file(world.home().join(".cargo/config.toml")).expect("the settings");
    lock(&world.muztazh.asked).clear();
    let (_, done, log) = world.fetch(CARGO).await;
    done.expect("there already");
    assert!(lock(&world.muztazh.asked).is_empty(), "{log}");
}

/// A restored index that names another place for the files doesn't send the token there.
#[tokio::test]
async fn with_cargo_a_restored_address_gets_no_token() {
    let (world, other) = (world("muztazh-address").await, world("muztazh-elsewhere").await);
    world.fetch(CARGO).await.1.expect("fetched");
    std::fs::remove_dir_all(world.home().join(".cargo/registry/cache")).expect("the crates");
    std::fs::remove_dir_all(world.home().join(".cargo/registry/src")).expect("the crates");
    std::fs::remove_file(world.home().join(".cargo/config.toml")).expect("the settings");
    let kept = files(&world.home().join(".cargo/registry/index")).into_iter().find(|f| f.ends_with("config.json")).expect("an address");
    let (ours, theirs) = (world.crates.base().expect("a base"), other.crates.base().expect("a base"));
    let text = std::fs::read_to_string(&kept).expect("an address");
    assert!(text.contains(ours), "{text}");
    std::fs::write(&kept, text.replace(ours, theirs)).expect("changed");
    *lock(&world.muztazh.given) = Some(Answer::Token { token: token() });
    world.fetch(CARGO).await.1.expect("fetched");
    assert!(lock(&other.muztazh.asked).is_empty(), "{:?}", lock(&other.muztazh.asked));
}

/// What cargo prints of a manifest or a lockfile that it can't read goes through the mask too.
#[cfg(unix)]
#[tokio::test]
async fn with_cargo_a_manifest_that_cargo_cant_read_shows_no_token() {
    for linked in ["Cargo.toml", "Cargo.lock"] {
        let world = world("muztazh-unreadable").await;
        let environ = if cfg!(target_os = "linux") {
            PathBuf::from("/proc/self/environ")
        } else {
            let file = world.scratch.path().join("environ");
            std::fs::write(&file, format!("CARGO_HOME=/work/home/.cargo\0{TOKEN_ENV}={}\0HOME=/work/home\0", token())).expect("a file");
            file
        };
        std::fs::remove_file(world.repo().join(linked)).expect("gone");
        std::os::unix::fs::symlink(environ, world.repo().join(linked)).expect("a link");
        let (through, done, log) = world.fetch(CARGO).await;
        let why = done.expect_err("no manifest");
        assert!(fails_the_check(&why) && !through.fell_back, "{why:#}");
        assert!(log.contains("CARGO_HOME=") && log.contains("(masked)"), "{linked}: cargo printed the line, or this tests nothing: {log}");
    }
}

/// Cargo's own words for a version that is held, and for one that the index leaves out.
#[tokio::test]
async fn with_cargo_a_held_version_fails_the_job_and_the_check_names_it() {
    let world = world("muztazh-held").await;
    let held = "muztazh-held: tiny 1.0.0 was published at 2027-01-01T10:00:00Z, and muztazh lets this one through at 2027-01-04T10:00:00Z";
    world.muztazh.put("files/tiny/1.0.0", 403, held);
    let (through, done, log) = world.fetch(CARGO).await;
    let why = done.expect_err("held");
    assert!(fails_the_check(&why) && is_sure(&why) && !through.fell_back, "{why:#}");
    let why = why.to_string();
    assert!(why.contains("tiny 1.0.0 was published at") && why.contains("at 2027-01-04T10:00:00Z. Wait"), "{why}\n{log}");

    let world = super::tests::world("muztazh-left-out").await;
    world.muztazh.put(
        "index/ti/ny/tiny",
        200,
        format!(r#"{{"name":"tiny","vers":"0.9.0","deps":[],"cksum":"{HEX}","features":{{}},"yanked":false}}"#),
    );
    let (through, done, _) = world.fetch(CARGO).await;
    let why = done.expect_err("no such version");
    assert!(fails_the_check(&why) && !is_sure(&why) && !through.fell_back, "{why:#}");
    assert!(why.to_string().contains("no matching version, muztazh may be holding"), "{why}");
}

/// Crates.io stands in for an outage and for a token that isn't good, by what muztazh answers mek; cargo's words alone
/// don't bring it about.
#[cfg(unix)]
#[tokio::test]
async fn only_an_outage_or_a_bad_token_leads_to_crates_io() {
    const HELD_DEEP: &str = "upstream failed: muztazh-held: tiny 1.0.0 waits";
    // What the file's address answers, what cargo prints, and whether crates.io stands in.
    for (status, body, says, falls_back) in [
        (502, "upstream", "failed to download from `{file}`", true),
        (503, "", "failed to download from `{file}`, got 503", true),
        (502, HELD_DEEP, "failed to download from `{file}`", false),
        (200, "", "got 503 from `{file}`", false),
        (200, "", "got 502 from `https://elsewhere.invalid/cargo/`", false),
        (404, "", "failed to download from `{file}`", false),
        (403, "muztazh-refused: not a crate", "failed to download from `{file}`", false),
        (200, "", "error: no matching package named `tiny` found", false),
    ] {
        let world = world("muztazh-answers").await;
        world.muztazh.put("files/tiny/1.0.0", status, body);
        let file = format!("{}files/tiny/1.0.0", world.crates.base().expect("a base"));
        let (through, done, log) = world.fetch(&world.failing(&says.replace("{file}", &file), "exit 101")).await;
        assert_eq!((through.fell_back, done.is_ok()), (falls_back, falls_back), "{status} {says}: {log}");
        assert_eq!(log.contains("THIS JOB'S CRATES COME FROM crates.io"), falls_back, "{log}");
        assert!(!world.home().join(".cargo/config.toml").exists(), "no setting for a fetch that failed");
        if let Err(why) = done {
            assert!(fails_the_check(&why), "{why:#}");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_token_that_isnt_good_is_a_setup_error_and_falls_back() {
    let world = world("muztazh-401").await;
    *lock(&world.muztazh.given) = Some(Answer::Token { token: token().replace("1798860000", "1") });
    let (through, done, log) = world.fetch(&world.failing("token rejected for `muztazh`", "exit 101")).await;
    done.expect("crates.io stands in");
    assert!(through.fell_back && !through.may_keep(), "{log}");
    assert!(log.contains("MUZTAZH ISN'T SET UP RIGHT: it answered 401"), "{log}");
}

/// What mek says instead of a token.
#[cfg(unix)]
#[tokio::test]
async fn without_a_token_the_job_does_as_mek_says() {
    let down = |setup| Some(Answer::Down { why: "no answer".to_owned(), setup });
    for (given, says) in [(down(false), "MUZTAZH IS DOWN: no answer"), (down(true), "MUZTAZH ISN'T SET UP RIGHT")] {
        let world = world("muztazh-no-token").await;
        *lock(&world.muztazh.given) = given;
        let (through, done, log) = world.fetch(&world.failing("", "exit 101")).await;
        done.expect("crates.io stands in");
        assert!(through.fell_back && log.contains(says), "{log}");
        assert!(lock(&world.muztazh.asked).is_empty());
    }
    // Given out already: that is no outage of muztazh's.
    let spent = self::world("muztazh-spent").await;
    *lock(&spent.muztazh.given) = None;
    let (through, done, _) = spent.fetch(&spent.failing("", "exit 101")).await;
    let why = done.expect_err("no token");
    assert!(!through.fell_back && !fails_the_check(&why) && why.to_string().contains("out already"), "{why:#}");
    let world = world("muztazh-refused").await;
    *lock(&world.muztazh.given) = Some(Answer::Refused { why: "no line for octo/repo".to_owned() });
    let why = world.fetch(&world.failing("", "exit 101")).await.1.expect_err("refused");
    assert!(is_sure(&why) && why.to_string() == "no line for octo/repo", "{why:#}");
}

/// cargo tries each crate again when nothing answers, for minutes: it is stopped once mek gets no answer either.
#[cfg(unix)]
#[tokio::test]
async fn cargo_is_stopped_when_muztazh_is_gone() {
    let mut world = world("muztazh-gone").await;
    let free = std::net::TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("an address");
    world.crates = Crates::at(&format!("http://{free}"), "octo/repo");
    let (through, done, log) = world.fetch(&world.failing("warning: spurious network error (3 tries remaining)\n", "exec sleep 600")).await;
    done.expect("crates.io stands in");
    assert!(through.fell_back && log.contains("MUZTAZH IS DOWN: it doesn't answer"), "{log}");
}

/// A version that cargo was told is held stays held when muztazh is gone right after, and when another address is down.
#[cfg(unix)]
#[tokio::test]
async fn an_outage_doesnt_hide_a_held_version() {
    let held = "muztazh-held: tiny 1.0.0 waits";
    let mut gone = world("muztazh-held-gone").await;
    let free = std::net::TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("an address");
    gone.crates = Crates::at(&format!("http://{free}"), "octo/repo");
    let says = format!("warning: spurious network error (3 tries remaining): {held}\n");
    let (through, done, log) = gone.fetch(&gone.failing(&says, "exec sleep 600")).await;
    assert!(!through.fell_back && is_sure(&done.expect_err("held")), "{log}");

    let world = world("muztazh-held-beside").await;
    world.muztazh.put("files/tiny/1.0.0", 502, held);
    world.muztazh.put("files/other/1.0.0", 503, "");
    let base = world.crates.base().expect("a base");
    let says = format!("failed: `{base}files/tiny/1.0.0`, `{base}files/other/1.0.0`");
    let (through, done, log) = world.fetch(&world.failing(&says, "exit 101")).await;
    assert!(!through.fell_back && is_sure(&done.expect_err("held")), "{log}");
}

/// Gives `n` bytes at a time.
struct Slow(Vec<u8>, usize);

impl Read for Slow {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.1.min(self.0.len()).min(buf.len());
        buf[..n].copy_from_slice(&self.0[..n]);
        self.0.drain(..n);
        Ok(n)
    }
}

#[test]
fn a_token_is_masked_however_it_is_cut() {
    let (token, mask) = (token(), Arc::new(Mask::new(&token())));
    let whole = format!("one tinkworks octo/repo\n1 | X={token} HOME=/x\ntwo\n");
    let masked = |text: &str, at_once: usize| {
        let to = Arc::new(Mutex::new(Vec::new()));
        read_masked(Slow(text.as_bytes().to_vec(), at_once), mask.clone(), to.clone()).join().expect("read");
        let masked = String::from_utf8(lock(&to).clone()).expect("text");
        assert_hidden(masked.as_bytes());
        masked
    };
    for at_once in 1..=whole.len() {
        assert_eq!(masked(&whole, at_once), "one tinkworks octo/repo\n1 | X=(masked)\ntwo\n", "{at_once}");
    }
    for cut in 0..=token.len() {
        // Without its end, without its start, and as the last line, which has no end.
        masked(&format!("X={}...\n", &token[..cut]), 7);
        masked(&format!("...{} HOME=/x\n", &token[cut..]), 7);
        masked(&token[cut..], 7);
    }
    let long = format!("{}{token}\nnext\n", "x".repeat(MAX_LINE - 90));
    assert!(masked(&long, 4096).ends_with("(masked)\nnext\n"));
    let longer = format!("{}\nnext\n", "x".repeat(MAX_LINE * 2));
    assert!(masked(&longer, 4096).ends_with("x (cut)\nnext\n"));
}

#[test]
fn a_toolchain_is_named_by_its_channel_or_not_at_all() {
    let plain = |channel: &str| Toolchain { channel: channel.to_owned(), ..Toolchain::default() };
    assert_eq!(named("1.101.0\n"), Ok(plain("1.101.0")));
    assert_eq!(named("[toolchain]\nchannel = \"nightly-2026-12-11\"\n"), Ok(plain("nightly-2026-12-11")));
    let full = named(
        "[toolchain]\nchannel = \"1.101.0\"\nprofile = \"minimal\"\ncomponents = [\"clippy\"]\ntargets = [\"wasm32-unknown-unknown\"]\n",
    );
    let install = "rustup toolchain install 1.101.0 --no-self-update --profile minimal --component clippy --target wasm32-unknown-unknown";
    assert_eq!(full.expect("a toolchain").install("rustup".to_owned()).join(" "), install);
    for bad in [
        "",
        "--help",
        "a b",
        "../x",
        "[toolchain]\npath = \"tools\"\n",
        "[toolchain]\nchannel = \"/x\"\n",
        "[toolchain]\n",
        "[toolchain]\nchannel = \"1\"\ncomponents = [\"-x\"]\n",
        "SECRET=x\0y\nz",
    ] {
        let why = named(bad).expect_err(bad);
        assert!(!why.contains("SECRET"), "{why}");
    }
}

#[test]
fn the_nearest_toolchain_file_counts_and_none_outside_the_source() {
    let scratch = Scratch::new("muztazh-toolchain");
    let root = scratch.path().join("src");
    std::fs::create_dir_all(root.join("a/b")).expect("dirs");
    std::fs::write(scratch.path().join("rust-toolchain"), "9.9.9").expect("a file");
    let of = |workspace: &str| toolchain(&root.join(workspace), workspace).map(|t| t.map(|t| t.channel));
    assert_eq!(of("a/b").expect("none"), None, "one above the source isn't the repository's");
    std::fs::write(root.join("rust-toolchain.toml"), "[toolchain]\nchannel = \"1.2.3\"\n").expect("a file");
    assert_eq!(of("a/b").expect("read").as_deref(), Some("1.2.3"));
    std::fs::write(root.join("a/rust-toolchain"), "1.2.4\n").expect("a file");
    assert_eq!((of("a/b").expect("read").as_deref(), of("").expect("read").as_deref()), (Some("1.2.4"), Some("1.2.3")));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(scratch.path().join("rust-toolchain"), root.join("a/b/rust-toolchain")).expect("a link");
        assert!(of("a/b").is_err(), "a link out of the source");
    }
}

#[test]
fn rustup_has_a_toolchain_by_its_whole_name() {
    let scratch = Scratch::new("muztazh-toolchains");
    let host = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
    std::fs::create_dir_all(scratch.path().join(format!("nightly-2026-12-11-{host}"))).expect("dirs");
    let is = |channel: &str| Toolchain { channel: channel.to_owned(), ..Toolchain::default() }.is_in(scratch.path());
    assert!(is("nightly-2026-12-11") && !is("nightly") && !is("nightly-2026-12-1"));
}

#[test]
fn no_slot_and_no_machine_without_a_user_for_jobs_gets_a_token() {
    assert_eq!(not_here(false, true), None);
    assert!(not_here(true, true).is_some_and(|why| why.contains("warm slot")));
    assert!(not_here(false, false).is_some());
}

/// Cargo would read it, above its folder or in its home.
#[tokio::test]
async fn a_configuration_that_cargo_would_read_stops_the_fetch() {
    for at in [".cargo", "home/.cargo"] {
        let world = world("muztazh-config").await;
        std::fs::create_dir_all(world.scratch.path().join(at)).expect("dirs");
        std::fs::write(world.scratch.path().join(at).join("config.toml"), "").expect("a file");
        let (home, scratch) = (world.home(), world.scratch.path().join("private"));
        let tools = Tools { host: &world.host, mek: &world.mek, home: &home, scratch: &scratch };
        let made = Cargo::new(&world.crates, &world.repo(), None, "cargo".to_owned(), Duration::ZERO, &tools);
        assert!(made.is_err_and(|why| why.to_string().contains("cargo would read")), "{at}");
    }
}
