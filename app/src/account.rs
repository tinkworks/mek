//! The person's account on mek's server, for what follows them from one device to another: their word for a
//! proposed change ([`crate::welcome`]) and the windows they had open ([`crate::session`]).
//!
//! The account is read once, when the app opens, with the browser's own cookie (docs/accounts.md). Signed out, or
//! with accounts off, nothing else is asked and both stay this window's. Signed in:
//! - the word is the account's, and the welcome asks for one it doesn't have yet; a switch is sent at once;
//! - the window is kept when the page is hidden, if it isn't as it was opened or last kept: never on a timer;
//! - "Resume where you left off" and "Your sessions" read the kept windows, when a person asks.
//!
//! The desktop has no sign-in yet, so there it asks nothing ([`crate::real`]).

use mek_ux::session::Session;
use mek_ux::term::Term;
use mek_ux::wire;
use rune::{El, Tx, Waker, col, row};

use crate::real::{self, Inbox, Reply};
use crate::ui::{self, Pal, t};
use crate::{Sheet, State, session};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Signed {
    /// Not answered yet.
    #[default]
    Unread,
    /// Signed out, or accounts are off.
    No,
    In,
}

/// What the kept windows are read for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    Resume,
    List,
}

#[derive(Default)]
pub struct Account {
    pub signed: Signed,
    /// The id this window is kept under, the same after a reload.
    id: String,
    /// The window as it was opened or last kept: as such it isn't sent.
    kept: String,
    /// The welcome was opened because the account has no word, over whatever the address shows.
    pub asks: bool,
    /// The requests out, by number: the account, the word, the window and the kept windows.
    asked: Option<u64>,
    term: Option<(u64, Term)>,
    window: Option<(u64, String)>,
    reading: Option<(u64, Want)>,
    /// The kept windows as last read, each that this app can open.
    windows: Vec<(wire::KeptWindow, Session)>,
    now_ms: i64,
    sent: u64,
    pub inbox: Inbox,
    waker: Option<Waker>,
    /// Every request: its path, and what was posted.
    #[cfg(test)]
    pub requests: Vec<(String, Option<String>)>,
}

impl Account {
    fn get(&mut self, path: &str) -> u64 {
        self.sent += 1;
        #[cfg(test)]
        self.requests.push((path.to_owned(), None));
        real::send(path.to_owned(), self.sent, self.inbox.clone(), self.waker.clone());
        self.sent
    }

    fn post(&mut self, path: &str, body: &impl serde::Serialize) -> u64 {
        self.sent += 1;
        let body = serde_json::to_string(body).unwrap_or_default();
        #[cfg(test)]
        self.requests.push((path.to_owned(), Some(body.clone())));
        // The page may be closing: the browser finishes the request without it.
        real::post_kept_alive(path.to_owned(), body, self.sent, self.inbox.clone(), self.waker.clone());
        self.sent
    }
}

impl State {
    /// Asks who is signed in, as the app opens.
    pub fn open_account(&mut self, waker: Option<Waker>) {
        self.account.waker = waker;
        self.account.id = window_id();
        self.account.kept = session::session_of(self).encode();
        self.account.asked = Some(self.account.get(wire::ACCOUNT));
    }

    /// Sends the person's word, if they are signed in. One is out at a time, so the last one picked stays.
    pub fn keep_term(&mut self) {
        let Some(term) = self.term else { return };
        if self.account.signed == Signed::In && self.account.term.is_none() {
            let asked = self.account.post(wire::ACCOUNT_TERM, &wire::Pick { term: term.id().to_owned() });
            self.account.term = Some((asked, term));
        }
    }

    /// Keeps the window as it is now, if they are signed in and it changed.
    pub fn keep_window(&mut self) {
        let text = session::session_of(self).encode();
        let out = self.account.window.as_ref().map(|(_, text)| text);
        if self.account.signed != Signed::In || *out.unwrap_or(&self.account.kept) == text {
            return;
        }
        let path = wire::window(&self.account.id);
        let asked = self.account.post(&path, &wire::Window { client: "web".to_owned(), session: text.clone() });
        self.account.window = Some((asked, text));
    }

    /// Reads the kept windows, to open the last one or to choose. `false` if nobody is signed in.
    pub fn read_windows(&mut self, want: Want) -> bool {
        if self.account.signed != Signed::In {
            return false;
        }
        let asked = self.account.get(wire::ACCOUNT_WINDOWS);
        self.account.reading = Some((asked, want));
        true
    }

    /// Takes in what came back; whether the screen changed.
    pub fn take_account(&mut self, tx: &mut Tx) -> bool {
        let replies = std::mem::take(&mut *self.account.inbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let changed = !replies.is_empty();
        for (number, reply) in replies {
            if self.account.asked == Some(number) {
                self.account.asked = None;
                self.account_came(&reply);
            } else if let Some((_, term)) = self.account.term.take_if(|(asked, _)| *asked == number) {
                self.term_came(term, &reply);
            } else if let Some((_, text)) = self.account.window.take_if(|(asked, _)| *asked == number) {
                match reply {
                    Reply::Posted { status: 200, .. } => self.account.kept = text,
                    reply if signed_out(&reply) => self.account.signed = Signed::No,
                    // Sent again when the page is next hidden.
                    _ => {}
                }
            } else if let Some((_, want)) = self.account.reading.take_if(|(asked, _)| *asked == number) {
                self.windows_came(want, &reply, tx);
            }
        }
        changed
    }

    fn account_came(&mut self, reply: &Reply) {
        let Reply::Body(body) = reply else {
            self.account.signed = Signed::No;
            return;
        };
        let Ok(account) = serde_json::from_str::<wire::Account>(body) else {
            self.account.signed = Signed::No;
            return;
        };
        self.account.signed = Signed::In;
        let theirs = account.term.as_deref().and_then(Term::parse);
        match (self.term, theirs) {
            // Picked before the answer came: the newer one.
            (Some(here), theirs) if theirs != Some(here) => self.keep_term(),
            (Some(_), _) => {}
            (None, Some(theirs)) => self.term = Some(theirs),
            (None, None) if !self.welcome => {
                self.welcome = true;
                self.account.asks = true;
            }
            (None, None) => {}
        }
    }

    fn term_came(&mut self, sent: Term, reply: &Reply) {
        match reply {
            Reply::Posted { status: 204, .. } => {
                if self.term != Some(sent) {
                    self.keep_term();
                }
            }
            reply => {
                if signed_out(reply) {
                    self.account.signed = Signed::No;
                }
                self.toast = Some(format!("mek couldn't keep \"{}\" on your account: only this window says it", self.term().one()));
            }
        }
    }

    fn windows_came(&mut self, want: Want, reply: &Reply, tx: &mut Tx) {
        let read = match reply {
            Reply::Body(body) => serde_json::from_str::<wire::Windows>(body).ok(),
            Reply::SignedOut => {
                self.account.signed = Signed::No;
                self.toast = Some("You're signed out of mek: sign in, then open your sessions".to_owned());
                return;
            }
            _ => None,
        };
        let Some(read) = read else {
            self.toast = Some("mek couldn't read your sessions. Try again.".to_owned());
            return;
        };
        self.account.now_ms = real::now_ms();
        // One a later version kept isn't offered.
        self.account.windows =
            read.sessions.into_iter().filter_map(|kept| Session::decode(&kept.session).ok().map(|session| (kept, session))).collect();
        match want {
            Want::List => self.sheet = Some(Sheet::Sessions),
            Want::Resume => {
                let here = session::session_of(self);
                let last = self.account.windows.iter().find(|(_, session)| *session != here).map(|(_, session)| session.clone());
                match last {
                    Some(last) => self.restore(&last, tx),
                    None => self.toast = Some("No other session of yours is kept yet".to_owned()),
                }
            }
        }
    }
}

/// Whether a `POST` was refused for want of a sign-in, mek's or Cloudflare Access's.
fn signed_out(reply: &Reply) -> bool {
    matches!(reply, Reply::SignedOut | Reply::Posted { status: 401, .. })
}

/// "Your sessions": each kept window, where it was and when; a press opens it here.
pub fn sheet(s: &State, p: &Pal) -> El {
    let mut list = col().key("sessions").w_full().gap(ui::sp::X1);
    if s.account.windows.is_empty() {
        return list.child(ui::para("No session of yours is kept yet. mek keeps each window as you leave it.", p.muted));
    }
    for (i, (kept, session)) in s.account.windows.iter().enumerate() {
        let panes = session.panes();
        let at = panes.get(session.focus).map_or("/", |pane| pane.path.as_str()).to_owned();
        let split = if panes.len() > 1 { format!("{} panes · ", panes.len()) } else { String::new() };
        let client = if kept.client == "desktop" { "Desktop" } else { "Web" };
        let line = format!("{split}{client} · {}", mek_ux::when::ago(s.account.now_ms, kept.updated_at));
        list = list.child(
            row()
                .key(format!("session-{i}"))
                .role("button")
                .label(format!("Open {at}, {line}"))
                .focusable(true)
                .w_full()
                .min_h(48.0)
                .px(ui::sp::X3)
                .py(ui::sp::X1)
                .center_y()
                .radius(ui::RADIUS)
                .hover(p.ink.alpha(0.05))
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    let Some(session) = s.account.windows.get(i).map(|(_, session)| session.clone()) else { return };
                    s.sheet = None;
                    s.restore(&session, tx);
                })
                .child(col().grow(1.0).shrink().min_w(0.0).child(ui::words(at, ui::body()).color(p.ink).wrap().w_full()).child(t(
                    line,
                    ui::small(),
                    p.muted,
                ))),
        );
    }
    list
}

/// This tab's id, kept for as long as the tab is open, so a reload keeps the same window.
#[cfg(target_arch = "wasm32")]
fn window_id() -> String {
    const KEY: &str = "mek.window";
    let storage = web_sys::window().and_then(|w| w.session_storage().ok().flatten());
    let kept = storage.as_ref().and_then(|s| s.get_item(KEY).ok().flatten());
    if let Some(id) = kept.filter(|id| mek_ux::session::plain_id(id)) {
        return id;
    }
    let part = || (js_sys::Math::random() * f64::from(u32::MAX)) as u32;
    let id = format!("w-{:08x}{:08x}", part(), part());
    if let Some(storage) = storage {
        let _ = storage.set_item(KEY, &id);
    }
    id
}

#[cfg(not(target_arch = "wasm32"))]
fn window_id() -> String {
    "w-1".to_owned()
}
