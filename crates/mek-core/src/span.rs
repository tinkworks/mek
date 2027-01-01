//! Timed spans of what a future does, without a parameter for them in every function between.
//!
//! Whoever wants to know gives a [`Sink`] to [`Context::scope`]; a call far below it says what it does with [`open`] or
//! [`traced`], and is under the span that was open around it. Without a sink a span costs next to nothing.
//!
//! The context belongs to the future, not to the thread: it is set only while the future is polled. A task that is
//! spawned has none of its own: give it [`Context::current`].
//!
//! **A name or a note never has a secret, nor what a stranger wrote**: traces are kept, and counted in metrics.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as Poller, Poll};

/// A span in its sink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Id {
    /// Which of the sink's traces, when it makes one after the other.
    pub trace: u64,
    pub span: usize,
}

/// Where spans go. It has the clock.
pub trait Sink: Send + Sync {
    /// A span starts now under `parent`, or under what the sink itself has open. `None`: the sink doesn't want it.
    fn open(&self, parent: Option<Id>, name: &str) -> Option<Id>;

    fn note(&self, span: Id, name: &'static str, value: String);

    /// It ends now.
    fn close(&self, span: Id);
}

/// A sink, and the span in it that what follows is a part of.
#[derive(Clone)]
pub struct Context {
    sink: Arc<dyn Sink>,
    parent: Option<Id>,
}

thread_local! {
    static CURRENT: RefCell<Option<Context>> = const { RefCell::new(None) };
    static UNHEARD: Cell<u64> = const { Cell::new(0) };
}

/// Puts the thread's context back, also after a panic.
struct Before(Option<Context>);

impl Drop for Before {
    fn drop(&mut self) {
        CURRENT.with(|current| current.replace(self.0.take()));
    }
}

/// A future that is polled with its context.
struct Scoped<F> {
    context: Option<Context>,
    future: Pin<Box<F>>,
}

impl<F: Future> Future for Scoped<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Poller<'_>) -> Poll<F::Output> {
        let _before = Before(CURRENT.with(|current| current.replace(self.context.clone())));
        self.future.as_mut().poll(cx)
    }
}

impl Context {
    pub fn new(sink: Arc<dyn Sink>) -> Context {
        Context { sink, parent: None }
    }

    /// The context of the future that is being polled.
    pub fn current() -> Option<Context> {
        CURRENT.with(|current| current.borrow().clone())
    }

    /// `future`, whose spans go to this context.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        Scoped { context: Some(self), future: Box::pin(future) }
    }
}

/// An open span. It ends when this is dropped, so one whose future is dropped half way ends there.
pub struct Span {
    /// The span as the parent of what is in it, if a sink took it.
    context: Option<Context>,
}

impl Span {
    /// Says more of the span.
    pub fn note(&self, name: &'static str, value: impl fmt::Display) {
        if let Some(Context { sink, parent: Some(id) }) = &self.context {
            sink.note(*id, name, value.to_string());
        }
    }

    /// `future`, whose spans are parts of this one.
    pub fn around<F: Future>(&self, future: F) -> impl Future<Output = F::Output> + use<F> {
        // One that no sink took leaves the context as it is.
        Scoped { context: self.context.clone().or_else(Context::current), future: Box::pin(future) }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(Context { sink, parent: Some(id) }) = &self.context {
            sink.close(*id);
        }
    }
}

/// Opens a span in the current context.
pub fn open(name: &str) -> Span {
    let Some(Context { sink, parent }) = Context::current() else {
        UNHEARD.with(|unheard| unheard.set(unheard.get().wrapping_add(1)));
        return Span { context: None };
    };
    let id = sink.open(parent, name);
    Span { context: id.map(|id| Context { sink, parent: Some(id) }) }
}

/// `future` as a span.
pub async fn traced<F: Future>(name: &str, future: F) -> F::Output {
    let span = open(name);
    span.around(future).await
}

/// How many spans this thread opened with nobody to hear of them: a test of what must be traced sees it stay the same.
pub fn unheard() -> u64 {
    UNHEARD.with(Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::lock;
    use crate::testutil::block_on;
    use std::sync::Mutex;

    /// Writes down what it is told. It doesn't want a span named `no`.
    #[derive(Default)]
    struct Lines(Mutex<Vec<String>>);

    impl Sink for Lines {
        fn open(&self, parent: Option<Id>, name: &str) -> Option<Id> {
            if name == "no" {
                return None;
            }
            let mut lines = lock(&self.0);
            let id = Id { trace: 0, span: lines.len() };
            lines.push(format!("{} {name} in {:?}", id.span, parent.map(|p| p.span)));
            Some(id)
        }

        fn note(&self, span: Id, name: &'static str, value: String) {
            lock(&self.0).push(format!("{} {name}={value}", span.span));
        }

        fn close(&self, span: Id) {
            lock(&self.0).push(format!("{} ends", span.span));
        }
    }

    impl Lines {
        fn all(&self) -> Vec<String> {
            lock(&self.0).clone()
        }
    }

    /// Pending once, so that what is beside it is polled in between.
    async fn turn() {
        let mut polled = false;
        std::future::poll_fn(|_| if std::mem::replace(&mut polled, true) { Poll::Ready(()) } else { Poll::Pending }).await;
    }

    #[test]
    fn a_call_is_in_the_span_around_it() {
        let lines = Arc::new(Lines::default());
        block_on(Context::new(lines.clone()).scope(async {
            let out = open("out");
            out.around(async {
                turn().await;
                traced("in", turn()).await;
            })
            .await;
            out.note("rows", 3);
            drop(out);
            traced("no", traced("next", async {})).await;
        }));
        assert_eq!(lines.all(), ["0 out in None", "1 in in Some(0)", "1 ends", "0 rows=3", "0 ends", "5 next in None", "5 ends"]);
    }

    #[test]
    fn futures_side_by_side_dont_share_a_context() {
        let (one, two) = (Arc::new(Lines::default()), Arc::new(Lines::default()));
        let work = |name: &'static str| async move {
            for _ in 0..3 {
                traced(name, turn()).await;
            }
        };
        let mut a = std::pin::pin!(Context::new(one.clone()).scope(work("a")));
        let mut b = std::pin::pin!(Context::new(two.clone()).scope(work("b")));
        let mut cx = Poller::from_waker(std::task::Waker::noop());
        while a.as_mut().poll(&mut cx).is_pending() {
            let _ = b.as_mut().poll(&mut cx);
        }
        assert!(one.all().iter().all(|line| !line.contains('b')) && one.all().len() == 6, "{:?}", one.all());
        assert!(two.all().iter().all(|line| !line.contains('a')) && !two.all().is_empty(), "{:?}", two.all());
        assert!(Context::current().is_none());
    }

    #[test]
    fn a_dropped_future_ends_its_span_and_one_without_a_sink_is_counted() {
        let lines = Arc::new(Lines::default());
        {
            let mut stuck = std::pin::pin!(Context::new(lines.clone()).scope(traced("stuck", std::future::pending::<()>())));
            let mut cx = Poller::from_waker(std::task::Waker::noop());
            assert!(stuck.as_mut().poll(&mut cx).is_pending());
            assert_eq!(lines.all(), ["0 stuck in None"]);
        }
        assert_eq!(lines.all(), ["0 stuck in None", "0 ends"]);
        let before = unheard();
        block_on(traced("alone", async {}));
        assert_eq!(unheard(), before + 1);
    }

    #[test]
    fn a_panic_leaves_no_context_behind() {
        let lines = Arc::new(Lines::default());
        let panics = std::panic::AssertUnwindSafe(|| block_on(Context::new(lines).scope(async { panic!("on purpose") })));
        assert!(std::panic::catch_unwind(panics).is_err());
        assert!(Context::current().is_none());
    }
}
