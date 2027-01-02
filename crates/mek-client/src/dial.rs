//! One dial at a time to each origin that may speak HTTP/2.
//!
//! hyper's pool dials for every request that finds no connection. Over TLS it learns only from ALPN that
//! one would have done for all, so a burst of N requests costs N TCP and TLS handshakes; with prior
//! knowledge its check has a gap in which a second dial starts. Here the first request to an origin leads:
//! the others wait until its connection is in the pool, or get the error of its dial. That dial runs in a
//! task of its own, so it goes on while the caller of the first request doesn't poll it.

use crate::Error;
use http::uri::{Authority, Scheme};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::watch;

pub(crate) type Origin = (Scheme, Authority);
/// `None` until the dial ends.
type Outcome = Option<Result<(), Arc<Error>>>;

#[derive(Default)]
struct State {
    dialing: Option<watch::Receiver<Outcome>>,
    /// The newest HTTP/2 connection, while it is open and the pool still gives it out.
    live: Option<u64>,
    /// It answered with HTTP/1.1, where each request at once needs its own connection.
    http1: bool,
}

#[derive(Default)]
struct Inner {
    origins: HashMap<Origin, State>,
    connections: u64,
}

#[derive(Clone, Default)]
pub(crate) struct Dials(Arc<Mutex<Inner>>);

impl Dials {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for a dial to `origin` that is under way. `Some`: there is none and no connection, so the
    /// caller's request dials, and the others wait for what it says with [`Lead::end`].
    pub(crate) async fn turn(&self, origin: &Origin) -> Result<Option<Lead>, Error> {
        loop {
            let mut dialing = {
                let mut inner = self.lock();
                let state = inner.origins.entry(origin.clone()).or_default();
                match &state.dialing {
                    Some(dialing) => dialing.clone(),
                    None if state.http1 || state.live.is_some() => return Ok(None),
                    None => {
                        let (outcome, dialing) = watch::channel(None);
                        state.dialing = Some(dialing);
                        return Ok(Some(Lead { dials: self.clone(), origin: origin.clone(), outcome }));
                    }
                }
            };
            // An error: the leader was dropped before its dial ended, so one of those waiting leads next.
            if let Ok(outcome) = dialing.wait_for(Option::is_some).await {
                return match &*outcome {
                    Some(Err(error)) => Err(Error::Dial(error.clone())),
                    _ => Ok(None),
                };
            }
        }
    }

    /// The pool dials, so it has no connection that it can give out, even if an old one is still open (an
    /// HTTP/2 server that says GOAWAY first answers what it has).
    pub(crate) fn dialing(&self, origin: &Origin) {
        if let Some(state) = self.lock().origins.get_mut(origin) {
            state.live = None;
        }
    }

    /// A dial to `origin` ended in a connection, which keeps the answer as long as it is open.
    pub(crate) fn connected(&self, origin: Origin, http2: bool) -> Open {
        let mut inner = self.lock();
        inner.connections = inner.connections.wrapping_add(1);
        let id = inner.connections;
        let state = inner.origins.entry(origin.clone()).or_default();
        state.http1 = !http2;
        state.live = http2.then_some(id);
        Open { dials: self.clone(), origin, id }
    }
}

/// The request that dials for all.
pub(crate) struct Lead {
    dials: Dials,
    origin: Origin,
    outcome: watch::Sender<Outcome>,
}

impl Lead {
    pub(crate) fn end(self, outcome: Result<(), Arc<Error>>) {
        self.outcome.send_replace(Some(outcome));
    }
}

impl Drop for Lead {
    fn drop(&mut self) {
        // Before `outcome` closes: those waiting then find no dial under way.
        if let Some(state) = self.dials.lock().origins.get_mut(&self.origin) {
            state.dialing = None;
        }
    }
}

/// An open connection.
pub(crate) struct Open {
    dials: Dials,
    origin: Origin,
    id: u64,
}

impl Drop for Open {
    fn drop(&mut self) {
        if let Some(state) = self.dials.lock().origins.get_mut(&self.origin)
            && state.live == Some(self.id)
        {
            state.live = None;
        }
    }
}
