//! The next visit's first frame: when the page is hidden or left, the view as it stands is kept in
//! the browser's storage as static HTML (Rune's `snapshot_static_html`), and `web/index.html` draws
//! it before any wasm arrives, when the next visit opens the same address. Rune swaps it for the
//! live app at its first frame. A first visit draws the built-in first frame instead
//! (`web/finish.py`). Nothing kept leaves the browser, and fields marked secure never enter it.

use crate::State;
use rune::Tx;
use rune::lazy::LazyState;

/// The storage key, which `web/finish.py` hands to the page.
pub const KEY: &str = "mek.first-frame";

/// At most this much HTML is kept: a frame is about 100 KiB, and storage holds about 5 MiB for
/// the whole origin.
pub const MAX_BYTES: usize = 384 * 1024;

/// What is kept, as the page reads it: the address, the surface's chunk (which the page preloads)
/// and the frame, one per line.
pub fn entry(path: &str, chunk: &str, frame: &str) -> String {
    format!("{path}\n{chunk}\n{frame}")
}

/// Whether the view is one the next visit opens to: a single pane, its surface drawn, nothing over
/// it. A split, a sheet or the palette isn't kept, since the next visit opens without them.
pub fn worth_keeping(s: &State) -> bool {
    s.panes.leaves().len() == 1 && s.palette.is_none() && s.sheet.is_none() && matches!(s.slots[s.surface].state(), LazyState::Ready(_))
}

/// Keeps the view for the next visit's first frame, or forgets the last one when this view isn't
/// one to open to: a frame of another view would show the wrong page first.
pub fn keep(s: &mut State, tx: &mut Tx) {
    // Nothing read from the server is kept in the browser ([`crate::real`]).
    if s.real.is_some() || !worth_keeping(s) {
        forget();
        return;
    }
    let (path, chunk) = (s.path(s.surface), s.chunk());
    let opts = rune::StaticHtmlOptions::new().max_bytes(MAX_BYTES).include_scroll_metadata(false);
    tx.snapshot_static_html(opts, move |_: &mut State, frame, tx: &mut Tx| {
        match frame {
            Ok(frame) => store(&entry(&path, chunk, &frame.to_fragment())),
            Err(_) => forget(),
        }
        tx.live_only();
    });
}

/// Off the web, the storage is an in-memory stand-in (Rune's), which the tests read.
fn store(value: &str) {
    if rune::web::storage::set(KEY, value).is_err() {
        forget();
    }
}

fn forget() {
    let _ = rune::web::storage::remove(KEY);
}
