//! What a person calls a proposed change (owner, 2026-12-19): the question right after sign-up,
//! at `/app/welcome`, and the switch in their settings, the "You" menu and the palette. The app then
//! says their word wherever a label names one ([`crate::ui::say`]).
//!
//! The signed-in account keeps the answer ([`crate::account`], docs/accounts.md), and one without an answer
//! opens the question. Signed out, the word is this window's, and the welcome opens by its address.

use mek_ux::Scope;
use mek_ux::term::Term;
use rune::{El, Tx, col, row};

use crate::State;
use crate::ui::{self, Pal, t};

/// The welcome's address under [`crate::BASE`].
pub const PATH: &str = "/welcome";

/// The app's own action that switches the word. It changes what this person reads, and is kept on
/// their account, not a `mek` command: commands keep their names (`mek pr ...`).
pub const TERM_SWITCH: &str = "app.term.switch";

/// Whether `url`, absolute or a path, is the welcome's.
pub fn is_welcome(url: &str) -> bool {
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => url,
    };
    let path = path.split(['?', '#']).next().unwrap_or("/");
    path.strip_prefix(crate::BASE).is_some_and(|rest| rest.trim_end_matches('/') == PATH)
}

/// What the setting's button says: the word now, which a press switches.
pub fn setting_label(term: Term) -> String {
    format!("Call them: {}", term.many())
}

/// What the palette row says: the word a press switches to.
pub fn switch_label(term: Term) -> String {
    format!("Call them {}", term.other().many())
}

/// One answer to the question: the word, and how the app will read with it.
fn option(term: Term, p: &Pal) -> El {
    let example = format!("{} · {}", term.say("New change"), term.short());
    row()
        .key(format!("welcome-{}", term.id()))
        .role("button")
        .label(term.title())
        .help(format!("Say \"{}\" everywhere in mek", term.one()))
        .focusable(true)
        .w_full()
        .padding(ui::sp::X4)
        .gap(ui::sp::X3)
        .center_y()
        .radius(ui::RADIUS)
        .border(1.0, p.line)
        .hover(p.ink.alpha(0.05))
        .on_press(move |s: &mut State, tx: &mut Tx| s.answer_welcome(term, tx))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(ui::sp::X1)
                .child(t(term.title(), ui::strong(), p.ink))
                .child(ui::words(example, ui::small()).color(p.muted).wrap().w_full()),
        )
}

/// The question after sign-up: one choice, then the inbox.
pub fn view(p: &Pal) -> El {
    let card = col()
        .key("welcome")
        .role("dialog")
        .label("What do you call a proposed change?")
        .w_full()
        .max_w(520.0)
        .gap(ui::sp::X4)
        .padding(ui::sp::X4)
        .child(t("Welcome to mek", ui::headline(), p.ink))
        .child(t("What do you call a proposed change?", ui::title(), p.ink))
        .child(
            ui::words("mek says your word wherever it names one. You can change it later in the You menu.".to_string(), ui::body())
                .color(p.muted)
                .wrap()
                .w_full(),
        )
        .children(Term::ALL.into_iter().map(|term| option(term, p)));
    col().key("welcome-screen").role("main").w_full().h_full().items_center().justify_center().padding(ui::sp::X4).fill(p.bg).child(card)
}

/// The setting in the "You" menu: the word now; a press switches it.
pub fn setting_button(s: &State, p: &Pal) -> El {
    let label = setting_label(s.term());
    row()
        .key("term")
        .role("button")
        .label(label.clone())
        .help(switch_label(s.term()))
        .focusable(true)
        .h(ui::hit(32.0))
        .px(ui::sp::X3)
        .center_y()
        .radius(ui::RADIUS)
        .hover(p.ink.alpha(0.05))
        .on_press(|s: &mut State| s.switch_term())
        .child(t(label, ui::body(), p.ink))
}

impl State {
    /// The word this person reads: theirs, or mek's own until they pick.
    pub fn term(&self) -> Term {
        self.term.unwrap_or_default()
    }

    /// Switches to the other word, from the settings.
    pub fn switch_term(&mut self) {
        self.term = Some(self.term().other());
        self.toast = Some(format!("mek says \"{}\" now", self.term().one()));
        self.keep_term();
    }

    /// Answers the welcome's question, then opens the inbox, or what the address shows if the account asked.
    pub fn answer_welcome(&mut self, term: Term, tx: &mut Tx) {
        self.term = Some(term);
        self.welcome = false;
        self.keep_term();
        if !std::mem::take(&mut self.account.asks) {
            self.go_at(Scope::You, "inbox", tx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_welcome_has_its_own_address() {
        assert!(is_welcome("/app/welcome"));
        assert!(is_welcome("https://mek.example/app/welcome/?from=signup"));
        assert!(!is_welcome("/app/welcomes"));
        assert!(!is_welcome("/welcome"));
    }

    #[test]
    fn the_setting_says_the_word_and_what_a_press_does() {
        assert_eq!(setting_label(Term::ChangeRequest), "Call them: change requests");
        assert_eq!(switch_label(Term::ChangeRequest), "Call them pull requests");
        assert_eq!(switch_label(Term::PullRequest), "Call them change requests");
    }
}
