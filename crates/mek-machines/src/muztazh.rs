//! Crates through [muztazh](https://github.com/tinkworks/muztazh) (#704): a proxy in front of crates.io that holds back
//! versions that are too new or known to be bad. docs/machines.md, "Crates through muztazh".
//!
//! mek holds a secret that can only ask for tokens ([`SECRET_ENV`]). For a job whose spec names [`Crates`] it asks for one
//! that reads crates, for some minutes ([`Muztazh::ask`]), and gives it to the job's machine once, over a route of its own
//! ([`Board::crates_answer`](crate::board::Board::crates_answer)). So the token is in no spec, and `mek job` gives it to
//! cargo for the fetch alone (`apps/mek/src/cmd/job/muztazh.rs`).
#![deny(clippy::arithmetic_side_effects)]

use std::time::Duration;

use bytes::Bytes;
use http::{HeaderValue, Method, StatusCode, header};
use mek_client::{ClientOptions, HttpClient};
use serde::{Deserialize, Serialize};

/// The variable with mek's secret for muztazh. There is no default: without it every job fetches from crates.io.
pub const SECRET_ENV: &str = "MEK_MUZTAZH_SECRET";

/// Where muztazh is.
pub const URL: &str = "https://muztazh.com";

/// What every token of a job begins with. All of a line from here on is masked in what cargo prints.
pub const TOKEN_PREFIX: &str = "mzj_";

/// What mek's secret begins with.
const SECRET_PREFIX: &str = "mzt_";

/// In an answer: a version that muztazh doesn't let through yet, or not at all. Nothing may be fetched from elsewhere then.
pub const HELD: &str = "muztazh-held:";

/// In an answer: muztazh refuses the repository or what was asked for.
pub const REFUSED: &str = "muztazh-refused:";

/// How long a token is good: a machine's start, the source and the fetch.
const LIFE_SECS: u64 = 900;

/// How long mek waits for a token.
const WAIT: Duration = Duration::from_secs(3);

/// A job's crates come through muztazh: what its spec says, which has no secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crates {
    /// Whose job it is, `owner/name`.
    pub repository: String,
    /// The index, as cargo names it.
    pub index: String,
}

impl Crates {
    /// For a job of `repository`, from the muztazh at `url`.
    #[must_use]
    pub fn at(url: &str, repository: &str) -> Crates {
        Crates { repository: repository.to_owned(), index: format!("sparse+{url}/cargo/index/") }
    }

    /// What every address of a crate or of its index begins with.
    #[must_use]
    pub fn base(&self) -> Option<&str> {
        self.index.strip_prefix("sparse+")?.strip_suffix("index/")
    }
}

/// What came of asking for a job's token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Answer {
    Token {
        token: String,
    },
    /// muztazh can't now, so the job fetches from crates.io. `setup`: it never can until someone changes the set-up.
    Down {
        why: String,
        setup: bool,
    },
    /// muztazh said no: the job fails.
    Refused {
        why: String,
    },
}

impl std::fmt::Debug for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Answer::Token { .. } => f.write_str("Token"),
            Answer::Down { why, setup } => f.debug_struct("Down").field("why", why).field("setup", setup).finish(),
            Answer::Refused { why } => f.debug_struct("Refused").field("why", why).finish(),
        }
    }
}

/// Asks muztazh for jobs' tokens.
pub struct Muztazh {
    url: String,
    auth: HeaderValue,
    http: HttpClient,
}

impl std::fmt::Debug for Muztazh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Muztazh").field("url", &self.url).finish_non_exhaustive()
    }
}

impl Muztazh {
    /// With `secret`, at the muztazh at `url`. `None` for a secret that can't be one.
    #[must_use]
    pub fn new(url: &str, secret: &str) -> Option<Muztazh> {
        let rest = secret.strip_prefix(SECRET_PREFIX)?;
        if !(32..=512).contains(&rest.len()) || !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return None;
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {secret}")).ok()?;
        auth.set_sensitive(true);
        let http = HttpClient::new(ClientOptions { timeout: WAIT, max_body: Some(4 << 10), ..ClientOptions::default() }).ok()?;
        Some(Muztazh { url: url.to_owned(), auth, http })
    }

    /// A token for the fetch of a job of `repository`.
    pub async fn ask(&self, repository: &str) -> Answer {
        let body = serde_json::json!({ "repository": repository, "seconds": LIFE_SECS }).to_string();
        let headers = [(header::AUTHORIZATION, self.auth.clone()), (header::CONTENT_TYPE, HeaderValue::from_static("application/json"))];
        let answer = match self.http.send(Method::POST, &format!("{}/token", self.url), &headers, Some(Bytes::from(body))).await {
            Ok(r) => read(r.status, &r.text()),
            Err(error) => Answer::Down { why: format!("it gave no token: {error}"), setup: false },
        };
        match &answer {
            Answer::Token { .. } => {}
            Answer::Down { setup: true, why } => {
                tracing::error!(repository, why, variable = SECRET_ENV, "muztazh doesn't take mek's secret: crates come from crates.io");
            }
            Answer::Down { why, .. } => tracing::warn!(repository, why, "muztazh is down: a job's crates come from crates.io"),
            Answer::Refused { why } => tracing::error!(repository, why, "muztazh refused a job's token: the job fails"),
        }
        answer
    }
}

/// What muztazh's answer to a request for a token means.
fn read(status: StatusCode, body: &str) -> Answer {
    let said = first_line(body);
    match status {
        StatusCode::OK => {
            let token = body.strip_suffix('\n').unwrap_or(body);
            let fits = token.starts_with(TOKEN_PREFIX) && token.len() <= 1024 && token.bytes().all(|b| b.is_ascii_graphic());
            if fits {
                Answer::Token { token: token.to_owned() }
            } else {
                // Not what it says: it may be half a token.
                Answer::Refused { why: "muztazh's answer to mek isn't a token".to_owned() }
            }
        }
        StatusCode::UNAUTHORIZED => Answer::Down { why: format!("it doesn't take mek's secret ({SECRET_ENV})"), setup: true },
        status if status.is_server_error() && !body.contains(HELD) => {
            Answer::Down { why: format!("it gave no token: {status} {said}"), setup: false }
        }
        status => Answer::Refused { why: format!("muztazh gave no token: {status} {said}") },
    }
}

/// The first line of what muztazh said, for a log: short, and printable.
#[must_use]
pub fn first_line(text: &str) -> String {
    text.trim().lines().next().unwrap_or_default().chars().filter(|c| !c.is_control()).take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "mzt_0123456789abcdef0123456789abcdef";

    #[test]
    fn a_secret_that_cant_be_one_is_none_and_no_secret_is_shown() {
        assert!(Muztazh::new(URL, SECRET).is_some());
        for bad in
            ["", "mzt_", "mzt_short", "0123456789abcdef0123456789abcdef0123", "mzt_0123456789abcdef 0123456789abcdef", &"mzt_a".repeat(200)]
        {
            assert!(Muztazh::new(URL, bad).is_none(), "{bad}");
        }
        assert!(!format!("{:?}", Muztazh::new(URL, SECRET)).contains("0123"));
        assert!(!format!("{:?}", Answer::Token { token: "mzj_secret".to_owned() }).contains("mzj_"));
    }

    /// Only an outage and a secret that isn't good lead to crates.io.
    #[test]
    fn each_answer_is_read_for_what_it_is() {
        let down = |status: u16, body: &str| match read(StatusCode::from_u16(status).expect("a status"), body) {
            Answer::Down { setup, .. } => Some(setup),
            Answer::Refused { .. } => None,
            Answer::Token { .. } => panic!("{status} {body}"),
        };
        assert_eq!(read(StatusCode::OK, "mzj_1_mek+o/r_ab\n"), Answer::Token { token: "mzj_1_mek+o/r_ab".to_owned() });
        assert_eq!(down(401, "no"), Some(true));
        assert_eq!((down(503, "the body didn't come\n"), down(502, "")), (Some(false), Some(false)));
        for (status, body) in [
            (200, ""),
            (200, "<html>"),
            (200, "mzj_a\nmzj_b\n"),
            (400, "x"),
            (403, "muztazh-refused: x"),
            (404, ""),
            (302, ""),
            (502, "muztazh-held: x"),
        ] {
            assert_eq!(down(status, body), None, "{status} {body}");
        }
        let Answer::Refused { why } = read(StatusCode::OK, "mzj_half a token") else { panic!("refused") };
        assert!(!why.contains("mzj_"));
    }

    #[test]
    fn a_job_is_told_the_index_and_its_base() {
        let crates = Crates::at(URL, "o/r");
        assert_eq!(crates.index, "sparse+https://muztazh.com/cargo/index/");
        assert_eq!(crates.base(), Some("https://muztazh.com/cargo/"));
    }

    /// A job's token is asked for once, while its machine starts or when it asks, and given once.
    #[tokio::test]
    async fn a_jobs_token_is_given_once_and_is_not_in_its_spec() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut from, _)) = listener.accept().await {
                let mut request = String::new();
                while !request.ends_with('}') {
                    let mut buf = [0u8; 1024];
                    let n = from.read(&mut buf).await.expect("a request");
                    request.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                mek_core::clock::lock(&requests).push(request);
                let _ = from.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nmzj_1_ab\n").await;
            }
        });
        let board = crate::board::Board::new(b"0123456789".to_vec()).with_muztazh(Muztazh::new(&url, SECRET).expect("a secret"));
        let spec = |id: &str, crates: Option<Crates>| {
            let mut spec = crate::dispatch::tests::request(60).spec;
            spec.id = id.to_owned();
            spec.fetch.muztazh = crates;
            spec
        };
        for (id, ahead) in [("aaaaaaa1", true), ("aaaaaaa2", false)] {
            let _posted = board.post(spec(id, Some(Crates::at(URL, "octo/repo"))));
            if ahead {
                board.ask_ahead(id);
                board.ask_ahead(id);
            }
            assert_eq!(board.crates_answer(id).await, Some(Answer::Token { token: "mzj_1_ab".to_owned() }));
            assert_eq!(board.crates_answer(id).await, None, "a second time");
            let kept = serde_json::to_string(&board.spec(id)).expect("json");
            assert!(kept.contains("octo/repo") && !kept.contains("mzj_") && !kept.contains("mzt_"), "{kept}");
        }
        // One that said it needs none gets none, asked for already or not. mek's request may have gone out by then.
        for (id, ahead) in [("aaaaaaa5", true), ("aaaaaaa6", false)] {
            let _posted = board.post(spec(id, Some(Crates::at(URL, "octo/repo"))));
            if ahead {
                board.ask_ahead(id);
            }
            board.no_crates_answer(id);
            board.ask_ahead(id);
            assert_eq!(board.crates_answer(id).await, None, "{id}");
        }
        let _posted = board.post(spec("aaaaaaa3", None));
        board.ask_ahead("aaaaaaa3");
        assert_eq!((board.crates_answer("aaaaaaa3").await, board.crates_answer("aaaaaaa4").await), (None, None));
        // Nor does one that an earlier mek started, with its log handed over or not.
        for (id, log) in [("aaaaaaa7", None), ("aaaaaaa8", Some(Vec::new()))] {
            if let Some(log) = log {
                board.hand(id.to_owned(), crate::board::Left { log, dropped: 0, kept_ms: None });
            }
            let _posted = board.post_again(spec(id, Some(Crates::at(URL, "octo/repo"))));
            assert!(board.ask(id).is_some(), "its machine may ask for the spec again");
            board.ask_ahead(id);
            assert_eq!(board.crates_answer(id).await, None, "{id}");
        }
        let asked = mek_core::clock::lock(&asked).clone();
        assert!((2..=3).contains(&asked.len()), "{asked:?}");
        let lower = asked[0].to_ascii_lowercase();
        assert!(lower.starts_with("post /token ") && lower.contains(&format!("authorization: bearer {SECRET}")), "{lower}");
        assert!(asked[0].ends_with(r#"{"repository":"octo/repo","seconds":900}"#), "{}", asked[0]);
    }
}
