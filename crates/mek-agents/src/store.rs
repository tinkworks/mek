use crate::{By, Claim, Event, Kind, NewClaim, NewEvent, Subject};
use mek_core::cache::BoxFut;
use mek_settings::store::Scope;

/// The most events one read returns.
pub const MAX_PAGE: usize = 100;

/// The most claims held at once in a repository.
pub const MAX_CLAIMS: usize = 200;

/// The most bytes of events one read returns, as [`Caps::bytes`] counts them; a page has one event at least.
pub const MAX_PAGE_BYTES: u64 = 256 << 10;

/// How much of a repository's log is kept. Past either, the oldest events go in the write that adds one, never
/// the new one, and no id is used again. mek serves the repositories it is set up for and no other, so a tenant
/// keeps no more than this for each of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    pub events: u64,
    /// Of an event's text and about 200 more each. At least [`crate::MAX_EVENT_BYTES`].
    pub bytes: u64,
}

impl Caps {
    pub const SERVER: Caps = Caps { events: 10_000, bytes: 16 << 20 };
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// Someone holds it: the claim they have.
    #[error("{} holds `{}`", .0.by, crate::shown_name(&.0.subject))]
    Held(Box<Claim>),
    /// No claim by that id is held: it lapsed, was released, or someone else took it after.
    #[error("that claim is over")]
    Over,
    #[error("that claim is someone else's")]
    NotYours,
    #[error("the repository has {MAX_CLAIMS} claims already")]
    Full,
    #[error("agents store: {0}")]
    Store(String),
}

/// What to read of a repository's log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ask {
    /// Only events with a greater id.
    pub after: u64,
    pub kind: Option<Kind>,
    pub about: Option<String>,
    /// At most [`MAX_PAGE`].
    pub limit: usize,
}

/// A page of a repository's log, oldest first: at most [`MAX_PAGE`] events and [`MAX_PAGE_BYTES`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub events: Vec<Event>,
    /// Where to ask from next: the last event here, or the log's end when nothing more matches up to it.
    pub next: u64,
    /// The log's last id when this was read.
    pub end: u64,
    /// Whether events after the id asked from were dropped ([`Caps`]) before they were read here.
    pub missed: bool,
}

impl Page {
    /// The page `events` are, read after `after` from a log of `oldest` to `end`; `more`: others matched.
    pub(crate) fn of(events: Vec<Event>, more: bool, after: u64, oldest: u64, end: u64) -> Page {
        let next = events.last().filter(|_| more).map_or(end, |e| e.id);
        Page { events, next, end, missed: after < oldest.saturating_sub(1) }
    }
}

/// Where claims and events are kept. Every write to a repository happens as one, one after the other, so its
/// events' ids have no gap and become visible in order: a reader that asks from [`Page::next`] misses none, and is
/// told when it was so far behind that the log no longer holds the next ([`Page::missed`]).
/// Nothing here looks at a clock or runs on a timer: a claim lapses by being read later.
pub trait Store: Send + Sync {
    /// Takes the claim and records [`Kind::ClaimTaken`], unless someone, the same agent included, holds the
    /// subject at the claim's time ([`StoreError::Held`]). Drops the repository's lapsed claims.
    fn take<'a>(&'a self, claim: &'a NewClaim) -> BoxFut<'a, Result<Claim, StoreError>>;

    /// Makes claim `id` on `subject`, which `by` holds at `now_ms`, last until `until_ms`. Records no event.
    fn renew<'a>(
        &'a self,
        scope: &'a Scope,
        subject: &'a Subject,
        id: u64,
        by: &'a By,
        now_ms: u64,
        until_ms: u64,
    ) -> BoxFut<'a, Result<Claim, StoreError>>;

    /// Releases claim `id` on `subject` and records [`Kind::ClaimReleased`]. The holder may, and so may the
    /// person the holder acts for; anyone else only with `any`.
    fn release<'a>(
        &'a self,
        scope: &'a Scope,
        subject: &'a Subject,
        id: u64,
        by: &'a By,
        any: bool,
        now_ms: u64,
    ) -> BoxFut<'a, Result<Claim, StoreError>>;

    /// The repository's claims held at `now_ms`, oldest first.
    fn claims<'a>(&'a self, scope: &'a Scope, now_ms: u64) -> BoxFut<'a, Result<Vec<Claim>, StoreError>>;

    /// Records an event.
    fn record<'a>(&'a self, event: &'a NewEvent) -> BoxFut<'a, Result<Event, StoreError>>;

    /// A page of the repository's log.
    fn events<'a>(&'a self, scope: &'a Scope, ask: &'a Ask) -> BoxFut<'a, Result<Page, StoreError>>;
}

/// Whether `by` may release `claim`.
pub(crate) fn may_release(claim: &Claim, by: &By, any: bool) -> bool {
    any || claim.by.same(by) || (by.agent.is_none() && claim.by.user == by.user)
}
