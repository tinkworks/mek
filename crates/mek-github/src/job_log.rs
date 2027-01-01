//! The end of a failed job's log from GitHub, for the issue about a red main (`red_main.rs`).
//!
//! GitHub answers with a URL on its storage host that lets anyone who has it read the log for a minute: mek sends
//! no token there, and never logs the URL or an error that may quote it. At most [`MAX`] bytes are read, the log's
//! last ones, whatever its length.

use crate::api::{Github, InstallationApi};
use http::{HeaderName, HeaderValue, Method, StatusCode, header};
use mek_client::Response;
use mek_core::span;

/// The most of a log read: its end, where the step that failed is.
const MAX: usize = 512 << 10;

/// The end of job `job`'s log without GitHub's timestamps; `None`, and a line in mek's own log, when it can't be had.
pub(crate) async fn read(github: &Github, api: &InstallationApi<'_>, job: u64) -> Option<String> {
    let url = match api.job_log_url(job).await {
        Ok(url) => url,
        Err(error) => {
            tracing::warn!(job, %error, "the log of a red main's job can't be read");
            return None;
        }
    };
    let read = stored(github, &url).await;
    if read.is_none() {
        tracing::warn!(job, "GitHub's storage gave no log for a red main's job");
    }
    read.map(|(bytes, whole)| text(&bytes, whole))
}

/// The log's last [`MAX`] bytes, and whether that is all of it.
async fn stored(github: &Github, url: &str) -> Option<(Vec<u8>, bool)> {
    let first = get(github, url, 0, MAX.checked_sub(1)).await?;
    let length = match first.status {
        // The storage ignored the range: this is the whole log.
        StatusCode::OK => return Some(end(&first.body)),
        StatusCode::PARTIAL_CONTENT => {
            first.headers.get(header::CONTENT_RANGE)?.to_str().ok()?.rsplit_once('/')?.1.parse::<usize>().ok()?
        }
        _ => return None,
    };
    let Some(from) = length.checked_sub(MAX).filter(|from| *from > 0) else { return Some(end(&first.body)) };
    // The storage takes no range that counts from the end.
    let last = get(github, url, from, None).await?;
    (last.status == StatusCode::PARTIAL_CONTENT).then(|| (end(&last.body).0, false))
}

fn end(body: &[u8]) -> (Vec<u8>, bool) {
    let from = body.len().saturating_sub(MAX);
    (body.get(from..).unwrap_or_default().to_vec(), from == 0)
}

async fn get(github: &Github, url: &str, from: usize, to: Option<usize>) -> Option<Response> {
    let to = to.map_or_else(String::new, |to| to.to_string());
    let range = HeaderValue::from_str(&format!("bytes={from}-{to}")).ok()?;
    let headers: [(HeaderName, HeaderValue); 2] = [(header::USER_AGENT, HeaderValue::from_static("mek")), (header::RANGE, range)];
    // The span names nothing of the URL, which opens the log.
    let span = span::open("github.storage GET log");
    let answer = span.around(github.http.send(Method::GET, url, &headers, None)).await.ok();
    match &answer {
        Some(answer) => {
            span.note("status", answer.status.as_u16());
            span.note("received", answer.body.len());
        }
        None => span.note("failed", true),
    }
    answer
}

/// The log as text, without the timestamp GitHub puts before each line (`2027-01-01T14:05:09.1234567Z `). Unless it
/// is `whole`, its first line is left out: a secret cut in two there would not be masked.
fn text(log: &[u8], whole: bool) -> String {
    let log = String::from_utf8_lossy(log);
    let log = log.strip_prefix('\u{feff}').unwrap_or(&log);
    let log = if whole { log } else { log.split_once('\n').map_or("", |(_, rest)| rest) };
    log.split_inclusive('\n').map(without_timestamp).collect()
}

fn without_timestamp(line: &str) -> &str {
    const SHAPE: &str = "0000-00-00T00:00:00.0000000Z ";
    let Some((stamp, rest)) = line.split_at_checked(SHAPE.len()) else { return line };
    let stamped = stamp.bytes().zip(SHAPE.bytes()).all(|(b, shape)| if shape == b'0' { b.is_ascii_digit() } else { b == shape });
    if stamped { rest } else { line }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeGithub, INSTALLATION, repository};
    use mek_core::clock::{Fake, SharedClock};
    use std::sync::Arc;

    async fn read_back(log: &str) -> Option<String> {
        let pem = mek_testkit::rsa_key();
        let clock: SharedClock = Arc::new(Fake::default());
        let fake = Arc::new(FakeGithub::new(&pem, clock.clone()));
        fake.jobs(7, &[("rust", "failure")]);
        if !log.is_empty() {
            fake.failed_logs(7, log);
        }
        let settings = FakeGithub::settings(&pem, "https://api.github.com");
        let github = Github::new(fake, settings.api, settings.app_id, settings.key, clock);
        let repository = repository();
        let api = github.installation_with(INSTALLATION, &repository, crate::red_main::PERMISSIONS).await.expect("a token");
        let job = api.failed_job_list(7).await.expect("jobs")[0].id;
        read(&github, &api, job).await
    }

    /// The fake's storage refuses a request with a token, as it would leak there.
    #[tokio::test]
    async fn a_log_is_read_without_its_timestamps() {
        let log = "\u{feff}2027-01-01T18:48:39.1828670Z error: one\n2027-01-01T18:48:39.1828671Z \nno stamp\n";
        assert_eq!(read_back(log).await.as_deref(), Some("error: one\n\nno stamp\n"));
        assert_eq!(read_back("").await, None, "GitHub has no log");
    }

    #[tokio::test]
    async fn only_the_end_of_a_long_log_is_read_from_a_whole_line_on() {
        let log: String = (0..100_000).map(|n| format!("line {n}\n")).collect();
        let read = read_back(&log).await.expect("a log");
        assert!(read.len() <= MAX && read.len() > MAX - 20, "{}", read.len());
        assert!(read.starts_with("line ") && read.ends_with("line 99999\n"));
        assert!(log.contains(&format!("\n{}", read.lines().next().expect("a line"))), "the first line is whole");
    }
}
