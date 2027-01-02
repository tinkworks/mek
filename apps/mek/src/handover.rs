//! [`Gate`]: closed while another mek still holds (`mek_runs::handover`). `mek serve` listens and queues
//! deliveries meanwhile; what acts on shared state waits here.

use mek_runs::handover::{Holder, Took, acquire};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// How long a release may take when mek stops: fly.toml's `kill_timeout` is what everything shares.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(3);

/// `None` while it waits, then whether this mek may act: false when it was told to stop first.
#[derive(Clone)]
pub(crate) struct Gate(watch::Receiver<Option<bool>>);

impl Gate {
    pub(crate) fn closed() -> (watch::Sender<Option<bool>>, Gate) {
        let (tx, rx) = watch::channel(None);
        (tx, Gate(rx))
    }

    pub(crate) fn is_open(&self) -> bool {
        *self.0.borrow() == Some(true)
    }

    /// Waits for the gate to say: true when open, false when this mek stops instead.
    pub(crate) async fn opened(mut self) -> bool {
        self.0.wait_for(Option::is_some).await.is_ok_and(|may| *may == Some(true))
    }
}

/// This mek's place in the handover.
pub(crate) struct Place {
    holder: Option<Arc<dyn Holder>>,
    me: String,
}

impl Place {
    /// `machine` is `FLY_MACHINE_ID`: a restart of the same machine then takes its own row at once.
    pub(crate) fn new(holder: Option<Arc<dyn Holder>>, machine: Option<String>) -> Place {
        let me = machine.filter(|id| !id.is_empty()).unwrap_or_else(|| {
            use mek_core::idgen::IdGen as _;
            mek_core::idgen::Random::default().next_id()
        });
        Place { holder, me }
    }

    /// Whether another mek still acts, asked once at boot. False when the database doesn't say: `/healthz` passes then.
    pub(crate) async fn another_holds(&self) -> bool {
        let Some(holder) = &self.holder else { return false };
        holder.another(&self.me).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "handover: the database doesn't say who holds");
            false
        })
    }

    /// Waits to hold, runs `before`, and only then opens the gate. Whether it took, and so has to release.
    pub(crate) async fn take(&self, open: watch::Sender<Option<bool>>, stop: impl Future<Output = ()>, before: impl Future) -> bool {
        let Some(holder) = &self.holder else {
            before.await;
            let _ = open.send(Some(true));
            return false;
        };
        let took = acquire(holder.as_ref(), &self.me, &mek_core::clock::System, &mek_client::TokioSleeper, stop).await;
        match took {
            Some(Took::Free) => tracing::info!(me = self.me, "handover: this mek holds, and starts to act"),
            Some(Took::Deadline) => tracing::warn!(
                me = self.me,
                "handover: the mek that held never released, so it crashed or was cut off: this mek takes over"
            ),
            None => tracing::info!(me = self.me, "handover: stopping before it was this mek's turn"),
        }
        if took.is_some() {
            before.await;
        }
        let _ = open.send(Some(took.is_some()));
        took.is_some()
    }

    /// Releases, once nothing of this mek acts any more.
    pub(crate) async fn release(&self) {
        let Some(holder) = &self.holder else { return };
        match tokio::time::timeout(RELEASE_TIMEOUT, holder.release(&self.me)).await {
            Ok(Ok(released)) => tracing::info!(me = self.me, released, "handover: released"),
            Ok(Err(error)) => tracing::warn!(%error, "handover: couldn't release; a mek on another machine waits 3 minutes"),
            Err(_) => tracing::warn!("handover: the release got no answer; a mek on another machine waits 3 minutes"),
        }
    }
}
