//! Why a question has no answer. Nothing here quotes what a host answered, a token or a URL.

use crate::time;

/// What went wrong, in a form a person, a script ([`Error::exit`]) and an agent ([`Error::code`]) can
/// each act on.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Usage(String),
    #[error("not signed in to {host}: {hint}")]
    SignIn { host: String, hint: String },
    #[error("{host} refuses the token: it is wrong, expired or revoked")]
    BadToken { host: String },
    #[error("{host} doesn't let this token do that{}", needs.as_ref().map_or(String::new(), |n| format!(": it needs {n}")))]
    Forbidden { host: String, needs: Option<String> },
    #[error("{what}: not found on {host}, or this token may not see it")]
    NotFound { what: &'static str, host: String },
    #[error("{what}: gone from {host}")]
    Gone { what: &'static str, host: String },
    #[error("the job isn't finished: {host} has its log when it is")]
    Unfinished { host: String },
    #[error("{host} allows no more requests for now; {}", resets.map_or("it doesn't say for how long".to_owned(), |(at, now)| {
        format!("ask again at {}, in {}", time::utc(at), time::span(at.saturating_sub(now)))
    }))]
    RateLimited {
        host: String,
        /// When the limit ends and what time it is now, in seconds since the Unix epoch.
        resets: Option<(u64, u64)>,
    },
    #[error("mek {rule}; ask again at {}, in {}", time::utc(*at), time::span(at.saturating_sub(*now)))]
    TooFast { rule: String, at: u64, now: u64 },
    #[error("{host} has {remaining} of {limit} requests left until {}, and an agent leaves the last fifth to the person's other tools; ask again in {}", time::utc(*at), time::span(at.saturating_sub(*now)))]
    Reserved { host: String, remaining: u64, limit: u64, at: u64, now: u64 },
    #[error("an agent or a script may rerun or cancel {of} at most {times} times in {}; try again at {}, in {}", time::span(*within), time::utc(*at), time::span(at.saturating_sub(*now)))]
    TooOften {
        of: &'static str,
        times: usize,
        /// In seconds.
        within: u64,
        /// When it is allowed and what time it is now, in seconds since the Unix epoch.
        at: u64,
        now: u64,
    },
    #[error("an agent or a script may rerun or cancel only what mek can count, and it can't{}: {why}. Reading still works", path.as_ref().map_or(String::new(), |path| format!(" in {path}")))]
    Uncounted { path: Option<String>, why: String },
    #[error(
        "the run has had {attempts} attempts, so it doesn't fail by chance: an agent or a script can't start another. Look at why it fails"
    )]
    TooManyAttempts { attempts: u64 },
    #[error("this is about attempt {asked}, but the run is at attempt {now}, so mek left it alone: look at it again")]
    OtherAttempt { asked: u64, now: u64 },
    #[error("only {only}; this one: {state}")]
    WrongState { only: &'static str, state: &'static str },
    #[error("{what}: {host} didn't confirm it. It may have happened: look at the run before you ask again")]
    Unsure { what: &'static str, host: String },
    #[error("{host} can't {operation}: {why}")]
    Unsupported { host: String, operation: &'static str, why: &'static str },
    #[error("`{command}` isn't built yet{}", instead.map_or(String::new(), |gh| format!(". On GitHub, use `{gh}`")))]
    NotBuilt { command: String, instead: Option<&'static str> },
    #[error("{what}: more than {limit}, which mek doesn't read; open it in a browser")]
    TooMuch { what: &'static str, limit: String },
    #[error("{what}: {host} didn't answer: {why}")]
    Unreachable { what: &'static str, host: String, why: String },
    #[error("{what}: {host} answered {status}")]
    Status { what: &'static str, host: String, status: u16 },
    #[error("{host} refused it ({status}): {why}")]
    Refused { host: String, status: u16, why: String },
    #[error("{what}: {host}'s answer isn't what GitHub documents")]
    Answer { what: &'static str, host: String },
}

/// Why a host gave no answer, for [`Error::Unreachable`]: the cause, such as a refused connection, and never the URL.
pub(crate) fn why_unreachable(error: &mek_client::Error) -> String {
    match error {
        mek_client::Error::Timeout(after) => format!("nothing within {} s", after.as_secs()),
        // Its own text can hold the URL, and a log's URL is a password for that log.
        mek_client::Error::Url(..) => "not a URL".to_owned(),
        mek_client::Error::Request(e) => std::error::Error::source(e).map_or_else(|| "no connection".to_owned(), ToString::to_string),
        mek_client::Error::Dial(e) => why_unreachable(e),
        other => other.to_string(),
    }
}

impl Error {
    /// A stable name.
    pub fn code(&self) -> &'static str {
        match self {
            Error::Usage(_) => "usage",
            Error::SignIn { .. } => "not_signed_in",
            Error::BadToken { .. } => "bad_token",
            Error::Forbidden { .. } => "forbidden",
            Error::NotFound { .. } => "not_found",
            Error::Gone { .. } => "gone",
            Error::Unfinished { .. } => "unfinished",
            Error::RateLimited { .. } => "rate_limited",
            Error::TooFast { .. } => "too_fast",
            Error::Reserved { .. } => "reserved",
            Error::TooOften { .. } => "too_often",
            Error::Uncounted { .. } => "uncounted",
            Error::TooManyAttempts { .. } => "too_many_attempts",
            Error::OtherAttempt { .. } => "other_attempt",
            Error::WrongState { .. } => "wrong_state",
            Error::Unsure { .. } => "unsure",
            Error::Unsupported { .. } | Error::NotBuilt { .. } => "unsupported",
            Error::TooMuch { .. } => "too_much",
            Error::Unreachable { .. } => "unreachable",
            Error::Status { .. } => "status",
            Error::Refused { .. } => "refused",
            Error::Answer { .. } => "bad_answer",
        }
    }

    /// The program's exit code (docs/cli.md).
    pub fn exit(&self) -> u8 {
        match self {
            Error::Usage(_) => 2,
            Error::SignIn { .. } | Error::BadToken { .. } | Error::Forbidden { .. } | Error::Refused { status: 401 | 403, .. } => 4,
            Error::NotFound { .. } | Error::Gone { .. } | Error::Refused { status: 404, .. } => 5,
            Error::TooMuch { .. }
            | Error::Unreachable { .. }
            | Error::Status { .. }
            | Error::Answer { .. }
            | Error::Unsure { .. }
            | Error::Refused { .. } => 3,
            Error::RateLimited { .. }
            | Error::TooFast { .. }
            | Error::Reserved { .. }
            | Error::TooOften { .. }
            | Error::Uncounted { .. }
            | Error::TooManyAttempts { .. } => 6,
            Error::Unsupported { .. } | Error::NotBuilt { .. } => 7,
            Error::Unfinished { .. } => 8,
            Error::OtherAttempt { .. } | Error::WrongState { .. } => 9,
        }
    }

    /// When the host may be asked again, if it or mek said so.
    pub(crate) fn ask_again(&self) -> Option<u64> {
        match self {
            Error::RateLimited { resets: Some((at, _)), .. } | Error::TooFast { at, .. } | Error::Reserved { at, .. } => Some(*at),
            _ => None,
        }
    }

    /// Whether the same question may have an answer a moment later.
    pub(crate) fn is_transient(&self) -> bool {
        match self {
            Error::Unreachable { .. } => true,
            Error::Status { status, .. } => *status >= 500,
            _ => false,
        }
    }
}
