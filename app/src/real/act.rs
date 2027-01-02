//! Acting on GitHub as the person looking (docs/access.md, "Acting as yourself"): the sign-in to GitHub and, on a
//! pull request, a comment, a review, a reply, a comment on a line, a merge, the landing of its stack, closing and
//! reopening (`mek_ux::wire`).
//!
//! The rules, which `src/tests.rs` holds to:
//! - A write is sent once, never again by the app. One is out at a time, and no button sends another meanwhile.
//! - A review, a comment on a line and a merge name the head on screen when the button is pressed, never one read
//!   for them, and a merge the base too. A landing names each layer's head and the branch. Closing and reopening name neither.
//! - A merge, a landing and a close are asked a second time, naming the pull request, the base branch and the method.
//! - When mek or GitHub didn't say whether it happened, the pull request takes no write until the screen that would
//!   show it has been read again ([`Settles`]). What was typed is kept unless GitHub took it.
//! - No button that sends ever has the focus unless a person put it there: one that goes away or stops taking
//!   presses would leave it on whatever is next to it, where a Space sends.
//! - While signing in is off (a 404), there is nothing here at all.

use std::collections::HashMap;

use mek_ux::wire;
use rune::{El, TextEdit, Tx, auto_grow, col, row, text_input};

use super::diff::What;
use super::{Data, Load, Page, Real, Reply, Talk, short, stack};
use crate::State;
use crate::ui::{self, Btn, Pal};

/// Whether the person is signed in to GitHub.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Session {
    /// Not read yet, or the read didn't say: nothing is offered.
    #[default]
    Unread,
    /// Signing in is off.
    Off,
    Out,
    In(String),
}

/// What a box of typed text is for. Each keeps its own, so none is sent to another place.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Draft {
    /// The pull request's comment and review.
    Pull { repo: String, number: u64 },
    /// A reply in the thread whose first comment this is.
    Reply { repo: String, number: u64, comment: u64 },
    /// A comment on this line of this file; `before` the change or after it.
    Line { repo: String, number: u64, path: String, line: u64, before: bool },
}

/// What the box under a diff is writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Writing {
    Reply {
        comment: u64,
    },
    /// A line of the diff at `head`, the one that was on screen when it was picked.
    Line {
        path: String,
        line: u64,
        side: wire::Side,
        head: String,
    },
}

/// What waits for the second yes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    Close,
    /// Merges this head that way.
    Merge(String, wire::MergeMethod),
    /// Lands these layers of the stack, bottom first.
    Land(Vec<wire::SeenLayer>),
}

/// A merge, a landing or a close that has been asked for once and waits for the second yes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirm {
    pub repo: String,
    pub number: u64,
    pub base: String,
    pub what: Asked,
}

/// What a write does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Comment,
    Review(wire::ReviewEvent),
    Reply,
    Line,
    Merge,
    Land,
    SetOpen(bool),
}

/// The screen whose read shows whether a write happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settles {
    /// Merged, closed or reopened: the pull request's own.
    Pull,
    /// Landed: the stack's.
    Stack,
    /// A comment or a review.
    Conversation,
    /// A reply or a line comment: that file's diff, with its threads.
    Diff(String),
}

/// The write that is out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Out {
    /// The request's number.
    pub asked: u64,
    pub repo: String,
    pub number: u64,
    pub kind: Kind,
    pub settles: Settles,
    /// The text sent and its box, which is emptied only if GitHub takes it.
    pub sent: Option<(Draft, String)>,
}

/// What came of a pull request's last write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Done(String),
    /// Nothing was done; why.
    Refused(String),
    /// It may or may not have happened. `after` is the last request sent by then: only a later read can show.
    Unknown {
        after: u64,
        settles: Settles,
    },
}

/// What a `POST` came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Came {
    Done(String),
    /// GitHub's sign-in is over: nothing was done.
    SignedOutOfGithub,
    Refused(String),
    Unknown,
}

#[derive(Default)]
pub struct Act {
    pub session: Session,
    /// The request's number while the session is being read.
    pub asked_session: Option<u64>,
    /// The request's number while signing out.
    pub signing_out: Option<u64>,
    /// A line about the sign-in: how signing out went.
    pub session_note: Option<String>,
    pub drafts: HashMap<Draft, TextEdit>,
    pub writing: Option<Writing>,
    pub method: wire::MergeMethod,
    pub confirm: Option<Confirm>,
    pub out: Option<Out>,
    /// The key of the element the last press moves the focus to.
    pub focus: Option<&'static str>,
    pub notices: HashMap<(String, u64), Notice>,
    /// Every `POST`, its path and body.
    #[cfg(test)]
    pub posts: Vec<(String, String)>,
    /// How often the browser was sent to sign in.
    #[cfg(test)]
    pub sign_ins: u32,
}

/// Reads an answer to a `POST` by its status, its body and its `Retry-After`.
///
/// Only an answer that says nothing was done may be taken for that: a server error without one of mek's codes for
/// "not done", or a timeout's bare 408, is [`Came::Unknown`].
pub fn came(status: u16, body: &str, wait: Option<u64>) -> Came {
    if status == 200 {
        return Came::Done(body.to_owned());
    }
    let error: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let said = |field: &str| error.get("error").and_then(|e| e.get(field)).and_then(serde_json::Value::as_str);
    let message = said("message").unwrap_or_default();
    match said("code") {
        Some(wire::GITHUB_SIGNED_OUT) => Came::SignedOutOfGithub,
        Some(wire::OUTCOME_UNKNOWN) => Came::Unknown,
        Some(wire::GITHUB_REFUSED) => Came::Refused(format!("GitHub refused: {message}")),
        Some(wire::GITHUB_RATE_LIMITED) => {
            let when = wait.map_or_else(|| "later".to_owned(), |s| format!("in {s} seconds"));
            Came::Refused(format!("GitHub asks you to wait: nothing was done. Try again {when}."))
        }
        Some(code) if status < 500 || ["unavailable", "timeout", wire::GITHUB_BUDGET_LOW].contains(&code) => {
            Came::Refused(format!("Nothing was done: {message}."))
        }
        None if status != 408 && status < 500 => Came::Refused(format!("Nothing was done: mek refused it (status {status}).")),
        _ => Came::Unknown,
    }
}

/// The pull request the screen is of.
pub(super) fn pull_of(page: &Page) -> Option<(&str, u64)> {
    match page {
        Page::Pull { repo, number }
        | Page::Stack { repo, number }
        | Page::Diff { repo, number, .. }
        | Page::Conversation { repo, number } => Some((repo, *number)),
        _ => None,
    }
}

impl Real {
    /// Whether write controls are offered.
    pub(super) fn can_write(&self) -> bool {
        matches!(self.act.session, Session::In(_))
    }

    /// Starts a screen's part of acting: nothing picked or half confirmed, its box there, the sign-in read once.
    pub(super) fn act_read(&mut self) {
        self.act.confirm = None;
        self.act.writing = None;
        let Some((repo, number)) = pull_of(&self.page) else { return };
        let draft = Draft::Pull { repo: repo.to_owned(), number };
        self.act.drafts.entry(draft).or_default();
        if self.act.session == Session::Unread && self.act.asked_session.is_none() {
            self.act.asked_session = Some(self.request(wire::GITHUB_SESSION.to_owned()));
        }
    }

    /// Takes a reply about the sign-in or a write; whether it was one.
    pub(super) fn take_act(&mut self, number: u64, reply: &Reply) -> bool {
        if self.act.asked_session == Some(number) {
            self.act.asked_session = None;
            self.act.session = match reply {
                Reply::Body(body) => serde_json::from_str::<wire::GithubSession>(body)
                    .map_or(Session::Unread, |s| if s.signed_in { Session::In(s.login.unwrap_or_default()) } else { Session::Out }),
                // Signing in is off: the route isn't there.
                Reply::Failed(why) if why.ends_with("(status 404).") => Session::Off,
                _ => Session::Unread,
            };
        } else if self.act.signing_out == Some(number) {
            self.act.signing_out = None;
            self.signed_out_of(reply);
        } else if self.act.out.as_ref().is_some_and(|out| out.asked == number) {
            if let Some(out) = self.act.out.take() {
                self.came_of(out, reply);
            }
        } else {
            return false;
        }
        true
    }

    fn signed_out_of(&mut self, reply: &Reply) {
        let came = match reply {
            Reply::Posted { status, body, wait } => came(*status, body, *wait),
            Reply::SignedOut => Came::Refused("You're signed out of mek: reload the page.".to_owned()),
            _ => Came::Unknown,
        };
        self.act.session_note = match came {
            Came::Done(body) => {
                self.act.session = Session::Out;
                let ended = serde_json::from_str::<wire::SignedOut>(&body).is_ok_and(|s| s.ended_at_github);
                (!ended).then(|| "Signed out here. GitHub didn't confirm ending the token: it works until it expires.".to_owned())
            }
            Came::SignedOutOfGithub => {
                self.act.session = Session::Out;
                None
            }
            Came::Refused(why) => Some(why),
            Came::Unknown => {
                self.act.session = Session::Unread;
                Some("mek didn't answer the sign-out. Refresh to see whether you're still signed in.".to_owned())
            }
        };
    }

    fn came_of(&mut self, out: Out, reply: &Reply) {
        let came = match reply {
            Reply::Posted { status, body, wait } => came(*status, body, *wait),
            // Access asks for a sign-in before mek sees the request.
            Reply::SignedOut => {
                Came::Refused("You're signed out of mek: nothing was sent. Copy what you wrote, then reload the page.".to_owned())
            }
            _ => Came::Unknown,
        };
        let notice = match came {
            Came::Done(body) => {
                if let Some((draft, sent)) = &out.sent
                    && let Some(edit) = self.act.drafts.get_mut(draft)
                    && edit.text == *sent
                {
                    *edit = TextEdit::default();
                    // The box under the diff closes, unless it is writing something else by now.
                    if self.act.writing.as_ref().is_some_and(|w| draft_of(w, &out.repo, out.number) == *draft) {
                        self.act.writing = None;
                    }
                }
                Notice::Done(done(out.kind, &body))
            }
            Came::SignedOutOfGithub => {
                self.act.session = Session::Out;
                Notice::Refused("GitHub's sign-in is over: nothing was done. Sign in again.".to_owned())
            }
            Came::Refused(why) => Notice::Refused(why),
            Came::Unknown => Notice::Unknown { after: self.sent, settles: out.settles },
        };
        let changed = matches!(out.kind, Kind::Merge | Kind::Land | Kind::SetOpen(_)) && matches!(notice, Notice::Done(_));
        let shown = pull_of(&self.page) == Some((out.repo.as_str(), out.number));
        self.act.notices.insert((out.repo, out.number), notice);
        // What is on screen is no longer so: read it, which sends nothing again.
        if changed && shown {
            self.read();
        }
    }

    /// A screen of a pull request was read by request `number`: it settles an unknown outcome that it shows.
    pub(super) fn act_seen(&mut self, number: u64) {
        let Some((repo, pull)) = pull_of(&self.page) else { return };
        let shows = match &self.page {
            Page::Conversation { .. } => Settles::Conversation,
            Page::Diff { path, .. } => Settles::Diff(path.clone()),
            Page::Stack { .. } => Settles::Stack,
            _ => Settles::Pull,
        };
        let key = (repo.to_owned(), pull);
        if matches!(self.act.notices.get(&key), Some(Notice::Unknown { after, settles }) if number > *after && *settles == shows) {
            self.act.notices.remove(&key);
        }
    }

    /// Whether a write may be sent for this pull request now.
    fn free(&self, repo: &str, number: u64) -> bool {
        self.can_write()
            && self.act.out.is_none()
            && !matches!(self.act.notices.get(&(repo.to_owned(), number)), Some(Notice::Unknown { .. }))
    }

    /// Sends a write, once, if one may be sent.
    fn post(
        &mut self,
        repo: String,
        number: u64,
        kind: Kind,
        sent: Option<(Draft, String)>,
        path: String,
        body: serde_json::Result<String>,
    ) {
        if !self.free(&repo, number) {
            return;
        }
        let Ok(body) = body else { return };
        self.act.confirm = None;
        self.act.notices.remove(&(repo.clone(), number));
        let settles = match (kind, &self.page) {
            (Kind::Reply | Kind::Line, Page::Diff { path, .. }) => Settles::Diff(path.clone()),
            (Kind::Merge | Kind::SetOpen(_), _) => Settles::Pull,
            (Kind::Land, _) => Settles::Stack,
            _ => Settles::Conversation,
        };
        let asked = self.send_post(path, body);
        self.act.out = Some(Out { asked, repo, number, kind, settles, sent });
        // The button pressed stops taking presses.
        self.act.focus = Some(REFRESH);
    }

    fn send_post(&mut self, path: String, body: String) -> u64 {
        self.sent += 1;
        #[cfg(test)]
        self.act.posts.push((path.clone(), body.clone()));
        super::post(path, body, self.sent, self.inbox.clone(), self.waker.clone());
        self.sent
    }

    /// The text of a box, if it says something GitHub would take; else why not is written under it.
    fn words(&mut self, draft: &Draft, repo: &str, number: u64) -> Option<String> {
        let text = self.act.drafts.get(draft).map(|edit| edit.text.clone()).unwrap_or_default();
        let why = if text.trim().is_empty() {
            "Write something first."
        } else if text.chars().count() > wire::MAX_COMMENT {
            "This is longer than GitHub takes."
        } else {
            return Some(text);
        };
        if self.free(repo, number) {
            self.act.notices.insert((repo.to_owned(), number), Notice::Refused(why.to_owned()));
        }
        None
    }

    /// A comment or a review from the pull request's box. The review names the head on screen.
    pub fn say(&mut self, event: Option<wire::ReviewEvent>) {
        let Some((repo, number)) = pull_of(&self.page).map(|(r, n)| (r.to_owned(), n)) else { return };
        let draft = Draft::Pull { repo: repo.clone(), number };
        let text = if event == Some(wire::ReviewEvent::Approve) {
            self.act.drafts.get(&draft).map(|edit| edit.text.clone()).unwrap_or_default()
        } else {
            let Some(text) = self.words(&draft, &repo, number) else { return };
            text
        };
        let sent = Some((draft, text.clone()));
        match event {
            None => {
                let path = wire::pull_comments(&repo, number);
                self.post(repo, number, Kind::Comment, sent, path, serde_json::to_string(&wire::NewComment { body: text }));
            }
            Some(event) => {
                let Load::Ready(Data::Pull(detail)) = &self.load else { return };
                let body = wire::NewReview { head: detail.pull.head.commit.clone(), event, body: text };
                let path = wire::pull_reviews(&repo, number);
                self.post(repo, number, Kind::Review(event), sent, path, serde_json::to_string(&body));
            }
        }
    }

    /// Sends what the box under a diff says: a reply, or a comment on the line picked.
    pub fn send_writing(&mut self) {
        let Some((repo, number)) = pull_of(&self.page).map(|(r, n)| (r.to_owned(), n)) else { return };
        let Some(writing) = self.act.writing.clone() else { return };
        let draft = draft_of(&writing, &repo, number);
        let Some(text) = self.words(&draft, &repo, number) else { return };
        let sent = Some((draft, text.clone()));
        match writing {
            Writing::Reply { comment } => {
                let path = wire::thread_replies(&repo, number, comment);
                self.post(repo, number, Kind::Reply, sent, path, serde_json::to_string(&wire::NewReply { body: text }));
            }
            Writing::Line { path: file, line, side, head } => {
                let body = wire::NewLineComment { head, path: file, line, start_line: None, side, body: text };
                let path = wire::pull_line_comments(&repo, number);
                self.post(repo, number, Kind::Line, sent, path, serde_json::to_string(&body));
            }
        }
    }

    /// Opens the box under the diff for a reply.
    pub fn reply_to(&mut self, comment: u64) {
        let Some((repo, number)) = pull_of(&self.page).map(|(r, n)| (r.to_owned(), n)) else { return };
        let writing = Writing::Reply { comment };
        self.act.drafts.entry(draft_of(&writing, &repo, number)).or_default();
        self.act.writing = Some(writing);
    }

    /// Opens the box under the diff for a comment on a line of the diff on screen.
    pub fn comment_on(&mut self, line: u64, side: wire::Side) {
        let Some((repo, number)) = pull_of(&self.page).map(|(r, n)| (r.to_owned(), n)) else { return };
        let Load::Ready(Data::Patch(patch)) = &self.load else { return };
        let writing = Writing::Line { path: patch.file.path.clone(), line, side, head: patch.head.clone() };
        self.act.drafts.entry(draft_of(&writing, &repo, number)).or_default();
        self.act.writing = Some(writing);
    }

    /// The first yes to a merge (`merge`) or a close, of the pull request as it is on screen.
    pub fn ask(&mut self, merge: bool) {
        let Page::Pull { repo, number } = &self.page else { return };
        let Load::Ready(Data::Pull(detail)) = &self.load else { return };
        if !self.free(repo, *number) || detail.pull.state != "open" {
            return;
        }
        self.act.confirm = Some(Confirm {
            repo: repo.clone(),
            number: *number,
            base: detail.pull.base.branch.clone(),
            what: if merge { Asked::Merge(detail.pull.head.commit.clone(), self.act.method) } else { Asked::Close },
        });
        self.act.focus = Some("real-cancel");
    }

    /// The first yes to landing the stack on screen, up to the pull request the screen is of.
    pub fn ask_land(&mut self) {
        let Page::Stack { repo, number } = &self.page else { return };
        let Load::Ready(Data::Stack(shown)) = &self.load else { return };
        if !self.free(repo, *number) || !stack::may_land(shown, *number) {
            return;
        }
        let layers = stack::up_to(shown, *number).iter().map(|l| wire::SeenLayer { number: l.number, head: l.head.clone() });
        self.act.confirm =
            Some(Confirm { repo: repo.clone(), number: *number, base: shown.into.clone(), what: Asked::Land(layers.collect()) });
        self.act.focus = Some("real-cancel");
    }

    /// Takes the question back, and the focus to what asked it.
    fn cancel(&mut self) {
        if let Some(confirm) = self.act.confirm.take() {
            self.act.focus = Some(match confirm.what {
                Asked::Merge(..) => "real-merge",
                Asked::Land(_) => "real-land",
                Asked::Close => "real-close",
            });
        }
    }

    /// Closes the box under a diff.
    fn discard(&mut self) {
        self.act.writing = None;
        self.act.focus = Some(REFRESH);
    }

    /// The second yes.
    pub fn confirmed(&mut self) {
        let Some(confirm) = self.act.confirm.clone() else { return };
        let Confirm { repo, number, base, what } = confirm;
        match what {
            Asked::Merge(head, method) => {
                let path = wire::pull_merge(&repo, number);
                self.post(repo, number, Kind::Merge, None, path, serde_json::to_string(&wire::MergePull { head, base, method }));
            }
            Asked::Land(layers) => {
                let path = wire::pull_land(&repo, number);
                self.post(repo, number, Kind::Land, None, path, serde_json::to_string(&wire::LandStack { into: base, layers }));
            }
            Asked::Close => self.set_open(repo, number, false),
        }
    }

    pub fn reopen(&mut self) {
        let Page::Pull { repo, number } = &self.page else { return };
        self.set_open(repo.clone(), *number, true);
    }

    fn set_open(&mut self, repo: String, number: u64, open: bool) {
        let path = wire::pull_state(&repo, number);
        self.post(repo, number, Kind::SetOpen(open), None, path, serde_json::to_string(&wire::SetPullState { open }));
    }

    pub fn sign_out(&mut self) {
        if self.act.signing_out.is_some() || !self.can_write() {
            return;
        }
        self.act.session_note = None;
        self.act.signing_out = Some(self.send_post(wire::GITHUB_SIGN_OUT.to_owned(), "{}".to_owned()));
        self.act.focus = Some(REFRESH);
    }

    /// Off to GitHub, which comes back to the app. The page is left, so what was typed goes.
    pub fn sign_in_to_github(&mut self) {
        #[cfg(test)]
        {
            self.act.sign_ins += 1;
        }
        #[cfg(target_arch = "wasm32")]
        if let Some(window) = web_sys::window() {
            let _ = window.location().set_href(wire::GITHUB_SIGN_IN);
        }
    }

    /// Reads the screen again as a person asks after a write, dropping what was said of it.
    fn reload(&mut self) {
        if let Some((repo, number)) = pull_of(&self.page) {
            let key = (repo.to_owned(), number);
            // An unknown outcome stays said until the read comes back.
            if !matches!(self.act.notices.get(&key), Some(Notice::Unknown { .. })) {
                self.act.notices.remove(&key);
            }
        }
        self.refresh();
        self.act.focus = Some(REFRESH);
    }
}

fn draft_of(writing: &Writing, repo: &str, number: u64) -> Draft {
    let repo = repo.to_owned();
    match writing {
        Writing::Reply { comment } => Draft::Reply { repo, number, comment: *comment },
        Writing::Line { path, line, side, .. } => {
            Draft::Line { repo, number, path: path.clone(), line: *line, before: *side == wire::Side::Left }
        }
    }
}

fn done(kind: Kind, body: &str) -> String {
    match kind {
        Kind::Comment | Kind::Reply | Kind::Line => "Posted. Reload to see it.".to_owned(),
        Kind::Review(wire::ReviewEvent::Approve) => "Approved.".to_owned(),
        Kind::Review(wire::ReviewEvent::RequestChanges) => "Changes requested.".to_owned(),
        Kind::Review(wire::ReviewEvent::Comment) => "Reviewed.".to_owned(),
        Kind::Merge => match serde_json::from_str::<wire::Merged>(body) {
            Ok(merged) => format!("Merged as {}.", short(&merged.commit)),
            Err(_) => "Merged.".to_owned(),
        },
        Kind::Land => match serde_json::from_str::<wire::Landed>(body) {
            Ok(wire::Landed { going: true, .. }) => "mek is still landing the stack. Refresh to see how far it is.".to_owned(),
            Ok(landed) => {
                let all = stack::named(landed.layers.iter().map(|l| l.number));
                let all = if all.is_empty() { "Nothing landed.".to_owned() } else { format!("Landed {all}.") };
                landed.stopped.map_or(all.clone(), |why| format!("{all} {why}"))
            }
            Err(_) => "mek took the landing, and its answer couldn't be read.".to_owned(),
        },
        Kind::SetOpen(true) => "Reopened.".to_owned(),
        Kind::SetOpen(false) => "Closed.".to_owned(),
    }
}

/// The head's button that reads the screen again: always there, takes a press at any time and writes nothing.
pub(super) const REFRESH: &str = "real-refresh";

/// A press that does `f`, then moves the focus where `f` asked.
pub(super) fn on_real(f: fn(&mut Real)) -> impl Fn(&mut State, &mut Tx) + 'static {
    move |s: &mut State, tx: &mut Tx| {
        if let Some(real) = &mut s.real {
            f(real);
            if let Some(key) = real.act.focus.take() {
                tx.focus(key, true);
            }
        }
    }
}

/// A button that sends, or leads to sending. While `off` it takes no press and no focus.
fn button(key: &'static str, label: &str, kind: Btn, off: bool, p: &Pal, press: impl Fn(&mut State, &mut Tx) + 'static) -> El {
    let b = ui::btn(key.to_owned(), label, kind, p).label(label.to_owned());
    row().child(if off { b.disabled(true).opacity(0.45) } else { b.on_press(press) })
}

fn say(key: &'static str, line: impl Into<String>, p: &Pal) -> El {
    col().key(key).w_full().child(ui::para(line.into(), p.ink))
}

fn buttons(key: &'static str, children: Vec<El>) -> El {
    row().key(key).w_full().gap(ui::sp::X2).center_y().flex_wrap().children(children)
}

/// The box typed text goes in.
fn field(real: &Real, draft: Draft, key: &'static str, hint: &str, p: &Pal) -> Option<El> {
    let edit = real.act.drafts.get(&draft)?;
    let input = text_input(edit, ui::body())
        .color(p.ink)
        // One field's key for each place, so no caret or focus carries to another's.
        .key(format!("{key}-{draft:?}"))
        .test_id(key)
        .label(hint.to_owned())
        .w_full()
        .px(ui::sp::X3)
        .py(ui::sp::X2)
        .radius(ui::RADIUS)
        .border(1.0, p.line)
        .placeholder(hint.to_owned(), p.faint)
        .return_inserts_newline(true)
        .on_edit_opt(move |s: &mut State| s.real.as_mut()?.act.drafts.get_mut(&draft));
    Some(col().w_full().child(auto_grow(input, 3, 8)))
}

/// Who is signed in to GitHub, over a pull request's screens; nothing while signing in is off.
pub(super) fn session_line(real: &Real, p: &Pal) -> Option<El> {
    pull_of(&real.page)?;
    let (line, control) = match &real.act.session {
        Session::Unread | Session::Off => {
            return real.act.session_note.clone().map(|why| say("real-session-note", why, p));
        }
        Session::Out => (
            "Not signed in to GitHub.".to_owned(),
            button("real-github-sign-in", "Sign in to GitHub", Btn::Secondary, false, p, on_real(Real::sign_in_to_github)),
        ),
        Session::In(login) => (
            format!("Signed in to GitHub as {login}."),
            button("real-github-sign-out", "Sign out", Btn::Secondary, real.act.signing_out.is_some(), p, on_real(Real::sign_out)),
        ),
    };
    let mut c = col().key("real-github").w_full().gap(ui::sp::X1).child(
        row()
            .w_full()
            .gap(ui::sp::X2)
            .center_y()
            .flex_wrap()
            .child(col().grow(1.0).shrink().min_w(0.0).child(ui::para(line, p.muted)))
            .child(control),
    );
    if let Some(why) = &real.act.session_note {
        c = c.child(say("real-session-note", why.clone(), p));
    }
    Some(c)
}

/// What came of this pull request's last write, or that one is out.
fn outcome(real: &Real, repo: &str, number: u64, p: &Pal) -> Option<El> {
    if real.act.out.as_ref().is_some_and(|out| out.repo == repo && out.number == number) {
        return Some(col().key("real-sending").role("status").w_full().child(ui::para("Sending…", p.muted)));
    }
    let line = match real.act.notices.get(&(repo.to_owned(), number))? {
        Notice::Done(line) | Notice::Refused(line) => line.clone(),
        Notice::Unknown { settles, .. } => {
            let look = match settles {
                Settles::Pull => "Look at the pull request again".to_owned(),
                Settles::Stack => "Look at the stack again".to_owned(),
                Settles::Conversation => "Read the conversation".to_owned(),
                Settles::Diff(path) => format!("Read the diff of {path} again"),
            };
            format!("No answer came: it may or may not have happened. Nothing is sent again. {look} before trying again.")
        }
    };
    let reload = button("real-reload", "Reload", Btn::Secondary, false, p, on_real(Real::reload));
    Some(col().key("real-outcome").role("status").w_full().gap(ui::sp::X1).child(say("real-outcome-line", line, p)).child(reload))
}

/// Whether a write button takes no press.
fn off(real: &Real, repo: &str, number: u64) -> bool {
    !real.free(repo, number)
}

/// Under a pull request: a comment or a review, then merge and close, or reopen.
pub(super) fn pull(real: &Real, repo: &str, detail: &wire::PullDetail, p: &Pal) -> Option<El> {
    let pull = &detail.pull;
    let number = pull.number;
    // The screen's own number: an answer is only ever shown for the address asked.
    let Page::Pull { number: asked, .. } = real.page else { return None };
    if asked != number {
        return None;
    }
    let draft = Draft::Pull { repo: repo.to_owned(), number };
    let typed = real.act.drafts.get(&draft).is_some_and(|edit| !edit.text.is_empty());
    let signed_in = real.can_write();
    let outcome = outcome(real, repo, number, p);
    // Signed out, what was typed is still shown, so it can be copied.
    let keep = real.act.session == Session::Out && typed;
    if !signed_in && !keep && outcome.is_none() {
        return None;
    }
    let off = off(real, repo, number);
    let mut c = col().key("real-act").w_full().gap(ui::sp::X2).pt(ui::sp::X3).children(outcome);
    if signed_in || keep {
        c = c.children(field(real, draft, "real-draft", "Comment or review, as yourself", p));
    }
    if !signed_in {
        return Some(c);
    }
    let comment = button("real-comment", "Comment", Btn::Secondary, off, p, on_real(|r| r.say(None)));
    let mut says = vec![comment];
    if pull.state == "open" {
        says.push(button("real-approve", "Approve", Btn::Secondary, off, p, on_real(|r| r.say(Some(wire::ReviewEvent::Approve)))));
        let changes = on_real(|r| r.say(Some(wire::ReviewEvent::RequestChanges)));
        says.push(button("real-request-changes", "Request changes", Btn::Secondary, off, p, changes));
        let review = on_real(|r| r.say(Some(wire::ReviewEvent::Comment)));
        says.push(button("real-review", "Review comment", Btn::Secondary, off, p, review));
    }
    c = c.child(buttons("real-says", says));
    match pull.state.as_str() {
        "open" => c = c.child(settle(real, repo, detail, off, p)),
        "closed" => {
            c = c.child(buttons("real-settle", vec![button("real-reopen", "Reopen", Btn::Secondary, off, p, on_real(Real::reopen))]));
        }
        _ => {}
    }
    Some(c)
}

fn method_name(method: wire::MergeMethod) -> &'static str {
    match method {
        wire::MergeMethod::Squash => "squash and merge",
        wire::MergeMethod::Merge => "a merge commit",
        wire::MergeMethod::Rebase => "rebase and merge",
    }
}

/// Merge and close, or the second question about one of them.
fn settle(real: &Real, repo: &str, detail: &wire::PullDetail, off: bool, p: &Pal) -> El {
    let number = detail.pull.number;
    let confirm = real.act.confirm.as_ref().filter(|c| c.repo == repo && c.number == number);
    // While one is asked, what asked stays where it was and takes no press: the second yes is under it, so a
    // double press can't reach it.
    let held = off || confirm.is_some();
    let methods = [
        ("real-method-squash", "Squash", wire::MergeMethod::Squash),
        ("real-method-merge", "Merge commit", wire::MergeMethod::Merge),
        ("real-method-rebase", "Rebase", wire::MergeMethod::Rebase),
    ];
    let methods = methods
        .into_iter()
        .map(|(key, label, method)| {
            let on = real.act.method == method;
            let b = ui::btn(key.to_owned(), label, Btn::Secondary, p).role("radio").a11y_selected(on).label(label);
            let b = if on { b.fill(p.sel) } else { b };
            row().child(if confirm.is_some() {
                b.disabled(true).opacity(0.45)
            } else {
                b.on_press(move |s: &mut State| {
                    if let Some(real) = &mut s.real {
                        real.act.method = method;
                    }
                })
            })
        })
        .collect();
    let merge = button("real-merge", "Merge…", Btn::Secondary, held, p, on_real(|r| r.ask(true)));
    let close = button("real-close", "Close…", Btn::Danger, held, p, on_real(|r| r.ask(false)));
    let mut c = col()
        .w_full()
        .gap(ui::sp::X2)
        .pt(ui::sp::X3)
        .child(buttons("real-methods", methods))
        .child(buttons("real-settle", vec![merge, close]));
    if let Some(confirm) = confirm {
        c = c.child(question(confirm, off, p));
    }
    c
}

/// Under a stack: what came of landing it, and the button that lands it up to the pull request the screen is of.
pub(super) fn land(real: &Real, repo: &str, number: u64, shown: &wire::PullStack, p: &Pal) -> Option<El> {
    let outcome = outcome(real, repo, number, p);
    let button_shown = real.can_write() && stack::may_land(shown, number);
    if !button_shown && outcome.is_none() {
        return None;
    }
    let mut c = col().key("real-act").w_full().gap(ui::sp::X2).pt(ui::sp::X3).children(outcome);
    if button_shown {
        let off = off(real, repo, number);
        let confirm = real.act.confirm.as_ref().filter(|c| c.repo == repo && c.number == number);
        let land = button("real-land", "Land…", Btn::Secondary, off || confirm.is_some(), p, on_real(Real::ask_land));
        c = c.child(buttons("real-settle", vec![land]));
        if let Some(confirm) = confirm {
            c = c.child(question(confirm, off, p));
        }
    }
    Some(c)
}

/// The second question, and its two answers.
fn question(confirm: &Confirm, off: bool, p: &Pal) -> El {
    let Confirm { repo, number, base, what } = confirm;
    let main = if base == "main" { " The base is main." } else { "" };
    let (question, yes) = match what {
        Asked::Land(layers) => {
            let heads: Vec<String> = layers.iter().map(|l| format!("gh-{} at {}", l.number, short(&l.head))).collect();
            (
                format!(
                    "Land {} of {repo} on {base}, squashed, in that order? If one doesn't land, those before it stay landed.{main}",
                    heads.join(", ")
                ),
                format!("Yes, land {}{}", layers.len(), if base == "main" { " on main" } else { "" }),
            )
        }
        Asked::Merge(head, method) => (
            format!(
                "Merge pull request gh-{number} of {repo} into {base}, by {}? GitHub merges head {} or nothing.{main}",
                method_name(*method),
                short(head)
            ),
            // The question names the branch; a button can't wrap a long one, so it says only `main`.
            format!("Yes, merge gh-{number}{}", if base == "main" { " into main" } else { "" }),
        ),
        Asked::Close => (
            format!("Close pull request gh-{number} of {repo}, which is into {base}, without merging it?{main}"),
            format!("Yes, close gh-{number}"),
        ),
    };
    let cancel = button("real-cancel", "Cancel", Btn::Secondary, false, p, on_real(Real::cancel));
    let yes = button("real-confirm", &yes, Btn::Danger, off, p, on_real(Real::confirmed));
    col()
        .key("real-confirming")
        .role("group")
        .label(question.clone())
        .w_full()
        .gap(ui::sp::X2)
        .child(say("real-question", question, p))
        .child(buttons("real-answers", vec![yes, cancel]))
}

/// The start of the first line of `body` that says something, quoted.
fn quoted(body: &str) -> String {
    let line = body.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
    let mut start: String = line.chars().take(60).collect();
    if start.len() < line.len() {
        start.push('…');
    }
    format!("“{start}”")
}

/// What the box under a diff is for: the line and what it says, or whose thread and how it starts.
fn about(real: &Real, writing: &Writing) -> String {
    match writing {
        Writing::Reply { comment } => {
            let threads = match &real.talk {
                Talk::Read(talk) => talk.threads.as_slice(),
                _ => &[],
            };
            let found = threads.iter().filter_map(|t| t.comments.first().map(|c| (t, c))).find(|(_, c)| c.id == *comment);
            let Some((thread, first)) = found else { return "Reply in a thread".to_owned() };
            let at = match (thread.on_file, thread.line, thread.original_line) {
                (true, ..) => "on the whole file".to_owned(),
                (false, Some(line), _) => format!("on line {line}"),
                (false, None, Some(line)) => format!("on what was line {line}"),
                (false, None, None) => "on a line that is gone".to_owned(),
            };
            let login = if first.author.login.is_empty() { "a deleted account" } else { &first.author.login };
            format!("Reply to {login}'s thread {at}: {}", quoted(&first.body))
        }
        Writing::Line { line, side, head, .. } => {
            let left = *side == wire::Side::Left;
            let before = if left { " before the change" } else { "" };
            let code = real.rows.rows.iter().find_map(|row| match &row.what {
                What::Line { old, new, text, .. } if (if left { *old } else { *new }) == Some(*line) => Some(quoted(text)),
                _ => None,
            });
            let code = code.map_or_else(String::new, |code| format!(": {code}"));
            format!("Comment on line {line}{before}, at head {}{code}", short(head))
        }
    }
}

/// The box under a diff or a conversation, which stays put while what is over it scrolls.
pub(super) fn dock(real: &Real, p: &Pal) -> Option<El> {
    let (repo, number) = pull_of(&real.page)?;
    let outcome = outcome(real, repo, number, p);
    let signed_in = real.can_write();
    let off = off(real, repo, number);
    let (draft, about) = match (&real.page, &real.act.writing) {
        (Page::Conversation { .. }, _) => (Some(Draft::Pull { repo: repo.to_owned(), number }), None),
        (Page::Diff { .. }, Some(writing)) => (Some(draft_of(writing, repo, number)), Some(about(real, writing))),
        (Page::Diff { .. }, None) => (None, None),
        _ => return None,
    };
    let typed = draft.as_ref().and_then(|d| real.act.drafts.get(d)).is_some_and(|edit| !edit.text.is_empty());
    let shown = draft.filter(|_| signed_in || (real.act.session == Session::Out && typed));
    if shown.is_none() && outcome.is_none() {
        return None;
    }
    let pad = ui::pad();
    let mut c = col().key("real-dock").w_full().px(pad).py(ui::sp::X2).gap(ui::sp::X2).children(outcome);
    if let Some(draft) = shown {
        if let Some(about) = &about {
            c = c.child(say("real-about", about.clone(), p));
        }
        let reply = matches!(real.act.writing, Some(Writing::Reply { .. }));
        let hint = if reply { "Your reply" } else { "Your comment" };
        c = c.children(field(real, draft, "real-draft", hint, p));
        if signed_in {
            let mut row = Vec::new();
            if about.is_some() {
                row.push(button("real-send", "Send", Btn::Secondary, off, p, on_real(Real::send_writing)));
                row.push(button("real-discard", "Cancel", Btn::Secondary, false, p, on_real(Real::discard)));
            } else {
                row.push(button("real-comment", "Comment", Btn::Secondary, off, p, on_real(|r| r.say(None))));
            }
            c = c.child(buttons("real-says", row));
        }
    }
    Some(row().w_full().justify_center().child(col().w_full().max_w(720.0 + 2.0 * pad).child(c)))
}

/// A press on a line's numbers or on "Reply" in a diff.
pub(super) fn pick_line(line: u64, side: wire::Side) -> impl Fn(&mut State, &mut Tx) + 'static {
    move |s: &mut State, _: &mut Tx| {
        if let Some(real) = &mut s.real {
            real.comment_on(line, side);
        }
    }
}
