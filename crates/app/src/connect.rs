//! Connecting to a server: the questions GVfs asks while it connects, shown as a dialog, and the
//! recent servers offered under the path bar.

use std::borrow::Cow;

use crate::field::Field;
use crate::network::{
    ANONYMOUS_SUPPORTED, Ask, NEED_DOMAIN, NEED_PASSWORD, NEED_USERNAME, Replier, Reply,
    SAVING_SUPPORTED,
};

/// A part of the login dialog that takes the keyboard, in Tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    User,
    Domain,
    Password,
    /// "Remember password".
    Remember,
    Button(usize),
}

pub enum AskKind {
    /// A user name, domain and password, as many of them as GVfs needs. `again` is set when
    /// the last ones weren't accepted.
    Login {
        body: String,
        user: Option<Field>,
        domain: Option<Field>,
        password: Option<Field>,
        can_save: bool,
        save: bool,
        guest: bool,
        again: bool,
    },
    /// A question with GVfs's own answers, like whether to trust a server's key.
    Question {
        title: String,
        body: String,
        choices: Vec<String>,
    },
}

/// One of GVfs's questions, open as a dialog.
pub struct ServerAsk {
    /// Which connection asked.
    pub connect: u64,
    /// The server, as it was typed.
    pub host: String,
    pub kind: AskKind,
    pub focus: Stop,
    reply: Option<Replier>,
}

/// A message's first line, and the rest, as GIO's questions put a title first.
fn title_and_body(message: &str) -> (String, String) {
    match message.split_once('\n') {
        Some((t, rest)) => (t.trim().to_string(), rest.trim().to_string()),
        None => (String::new(), message.trim().to_string()),
    }
}

impl ServerAsk {
    pub fn new(connect: u64, host: String, ask: Ask, reply: Replier, again: bool) -> Self {
        let (kind, focus) = match ask {
            Ask::Password {
                message,
                user,
                domain,
                flags,
            } => {
                let (_, body) = title_and_body(&message);
                // "Enter password for “mike” on “nas”:" reads as a line, without the colon.
                let body = body.trim_end_matches(':').to_string();
                let field = |need: u32, text: &str| (flags & need != 0).then(|| Field::new(text));
                let (user, domain) = (field(NEED_USERNAME, &user), field(NEED_DOMAIN, &domain));
                let password = field(NEED_PASSWORD, "");
                // The keyboard starts at the first field that's empty.
                let focus = [
                    (Stop::User, &user),
                    (Stop::Domain, &domain),
                    (Stop::Password, &password),
                ]
                .into_iter()
                .find(|(_, f)| f.as_ref().is_some_and(|f| f.text.is_empty()))
                .or_else(|| {
                    [
                        (Stop::User, &user),
                        (Stop::Domain, &domain),
                        (Stop::Password, &password),
                    ]
                    .into_iter()
                    .find(|(_, f)| f.is_some())
                })
                .map_or(Stop::Button(0), |(s, _)| s);
                let kind = AskKind::Login {
                    body,
                    user,
                    domain,
                    password,
                    can_save: flags & SAVING_SUPPORTED != 0,
                    save: false,
                    guest: flags & ANONYMOUS_SUPPORTED != 0,
                    again,
                };
                (kind, focus)
            }
            Ask::Question {
                message,
                mut choices,
            } => {
                let (title, body) = title_and_body(&message);
                if choices.is_empty() {
                    choices.push("OK".into());
                }
                // Enter takes the last answer, which is how GVfs words not going on.
                let focus = Stop::Button(choices.len() - 1);
                (
                    AskKind::Question {
                        title,
                        body,
                        choices,
                    },
                    focus,
                )
            }
        };
        Self {
            connect,
            host,
            kind,
            focus,
            reply: Some(reply),
        }
    }

    pub fn is_login(&self) -> bool {
        matches!(self.kind, AskKind::Login { .. })
    }

    pub fn buttons(&self) -> Vec<Cow<'static, str>> {
        match &self.kind {
            AskKind::Login { guest, .. } => {
                let mut v = vec![Cow::Borrowed("Connect")];
                if *guest {
                    v.push(Cow::Borrowed("Connect as guest"));
                }
                v.push(Cow::Borrowed("Cancel"));
                v
            }
            AskKind::Question { choices, .. } => {
                choices.iter().map(|c| Cow::Owned(c.clone())).collect()
            }
        }
    }

    pub fn title(&self) -> String {
        match &self.kind {
            AskKind::Login { .. } => format!("Connect to “{}”", self.host),
            AskKind::Question { title, .. } if !title.is_empty() => title.clone(),
            AskKind::Question { .. } => format!("A question from “{}”", self.host),
        }
    }

    /// What's said under the title. For a login that wasn't accepted, that comes first.
    pub fn body(&self) -> String {
        match &self.kind {
            AskKind::Login { again: true, .. } => "That wasn't accepted. Try again.".to_string(),
            AskKind::Login { body, .. } | AskKind::Question { body, .. } => body.clone(),
        }
    }

    /// The parts that take the keyboard, in Tab order.
    pub fn stops(&self) -> Vec<Stop> {
        let mut v = Vec::new();
        if let AskKind::Login {
            user,
            domain,
            password,
            can_save,
            ..
        } = &self.kind
        {
            for (s, f) in [
                (Stop::User, user),
                (Stop::Domain, domain),
                (Stop::Password, password),
            ] {
                if f.is_some() {
                    v.push(s);
                }
            }
            if *can_save {
                v.push(Stop::Remember);
            }
        }
        v.extend((0..self.buttons().len()).map(Stop::Button));
        v
    }

    pub fn tab(&mut self, back: bool) {
        let stops = self.stops();
        let n = stops.len();
        let i = stops.iter().position(|s| *s == self.focus).unwrap_or(0);
        self.focus = stops[if back { (i + n - 1) % n } else { (i + 1) % n }];
    }

    pub fn field(&self, s: Stop) -> Option<&Field> {
        match (&self.kind, s) {
            (AskKind::Login { user, .. }, Stop::User) => user.as_ref(),
            (AskKind::Login { domain, .. }, Stop::Domain) => domain.as_ref(),
            (AskKind::Login { password, .. }, Stop::Password) => password.as_ref(),
            _ => None,
        }
    }

    pub fn field_mut(&mut self, s: Stop) -> Option<&mut Field> {
        match (&mut self.kind, s) {
            (AskKind::Login { user, .. }, Stop::User) => user.as_mut(),
            (AskKind::Login { domain, .. }, Stop::Domain) => domain.as_mut(),
            (AskKind::Login { password, .. }, Stop::Password) => password.as_mut(),
            _ => None,
        }
    }

    /// The field with the keyboard, if one has it.
    pub fn focused_field(&mut self) -> Option<&mut Field> {
        self.field_mut(self.focus)
    }

    /// The fields shown, top to bottom, each with its label.
    pub fn fields(&self) -> Vec<(Stop, &'static str)> {
        [
            (Stop::User, "User name"),
            (Stop::Domain, "Domain"),
            (Stop::Password, "Password"),
        ]
        .into_iter()
        .filter(|(s, _)| self.field(*s).is_some())
        .collect()
    }

    pub fn can_save(&self) -> bool {
        matches!(self.kind, AskKind::Login { can_save: true, .. })
    }

    pub fn saving(&self) -> bool {
        matches!(self.kind, AskKind::Login { save: true, .. })
    }

    pub fn toggle_save(&mut self) {
        if let AskKind::Login {
            save,
            can_save: true,
            ..
        } = &mut self.kind
        {
            *save = !*save;
        }
    }

    /// The button Enter presses: the one with the keyboard, or Connect from a field.
    pub fn default_button(&self) -> usize {
        match self.focus {
            Stop::Button(i) => i,
            _ => 0,
        }
    }

    /// What pressing button `i` answers.
    pub fn answer_for(&self, i: usize) -> Reply {
        match &self.kind {
            AskKind::Login {
                user,
                domain,
                password,
                save,
                guest,
                ..
            } => {
                let text =
                    |f: &Option<Field>| f.as_ref().map_or_else(String::new, |f| f.text.clone());
                match (i, *guest) {
                    (0, _) => Reply::Login {
                        user: text(user),
                        domain: text(domain),
                        password: text(password),
                        save: *save,
                    },
                    (1, true) => Reply::Guest,
                    _ => Reply::Abort,
                }
            }
            AskKind::Question { choices, .. } if i < choices.len() => Reply::Choice(i as u32),
            AskKind::Question { .. } => Reply::Abort,
        }
    }

    /// Whether pressing button `i` means not going on: Cancel, or a question's last answer, which
    /// is how GVfs words it ("Cancel Login"). Not going on isn't worth a notice.
    pub fn declines(&self, i: usize) -> bool {
        match &self.kind {
            AskKind::Question { choices, .. } => choices.len() > 1 && i + 1 == choices.len(),
            AskKind::Login { .. } => self.answer_for(i) == Reply::Abort,
        }
    }

    /// Answers GVfs. Pressing Cancel, or Escape, aborts.
    pub fn answer(mut self, r: Reply) -> bool {
        let cancelled = r == Reply::Abort;
        if let Some(reply) = self.reply.take() {
            reply.send(r);
        }
        cancelled
    }
}

/// Splits `text` into lines no wider than `max`, at spaces, keeping its own line breaks and the
/// spaces inside a line, as a file's name can have two in a row. A word too long for a line, such
/// as a name without spaces, starts on one of its own and breaks between characters.
pub fn wrap(text: &str, max: f32, mut measure: impl FnMut(&str) -> f32) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.trim_end_matches(' ').split(' ') {
            if line.is_empty() {
                line = word.to_string();
            } else {
                let tried = format!("{line} {word}");
                if measure(&tried) <= max {
                    line = tried;
                    continue;
                }
                out.push(line.trim_end().to_string());
                line = word.to_string();
            }
            while measure(&line) > max {
                let end = crate::text::longest_start(&line, max, &mut measure);
                if end >= line.len() {
                    break;
                }
                let rest = line.split_off(end);
                out.push(std::mem::replace(&mut line, rest));
            }
        }
        out.push(line.trim_end().to_string());
    }
    out
}

/// Keeps the first `room` of `lines`, at least one, the last kept one ending in "…" if any
/// went, and shortened so it's still no wider than `max` with it.
pub fn cut(lines: &mut Vec<String>, room: usize, max: f32, mut measure: impl FnMut(&str) -> f32) {
    if lines.len() <= room.max(1) {
        return;
    }
    lines.truncate(room.max(1));
    if let Some(last) = lines.last_mut() {
        while !last.is_empty() && measure(&format!("{last}…")) > max {
            last.pop();
        }
        last.push('…');
    }
}

/// What's offered under the path bar: the recent servers while an address is typed, or the
/// folders while a path is.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggest {
    /// What each one puts in the field: a server's address, or a folder's path as typed, with a
    /// `/` after it.
    pub items: Vec<String>,
    /// The one picked with Up, Down or Tab, whose text is in the field.
    pub at: Option<usize>,
    /// What was typed before one was picked, to go back to past the first.
    pub typed: String,
    pub folders: bool,
    /// How many more fit what's typed than are offered.
    pub more: usize,
}

/// What's said under the folders offered, when more fit than are.
pub fn more_label(n: usize) -> String {
    crate::format::count(n, "more folder", "more folders")
}

impl Suggest {
    /// What's shown for one: a server's address, or a folder's name.
    pub fn label(&self, i: usize) -> &str {
        let item = self.items[i].as_str();
        if self.folders {
            item.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(item)
        } else {
            item
        }
    }

    /// Steps the pick by `by`, past either end back to what was typed. Returns the text the
    /// field should show.
    pub fn step(&mut self, by: isize) -> String {
        let n = self.items.len() as isize;
        // None is one more place in the loop, after the last.
        let now = self.at.map_or(n, |i| i as isize);
        let next = (now + by).rem_euclid(n + 1);
        self.at = (next < n).then_some(next as usize);
        self.at
            .map_or_else(|| self.typed.clone(), |i| self.items[i].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(flags: u32, user: &str) -> ServerAsk {
        let (r, _) = Replier::for_test();
        ServerAsk::new(
            1,
            "nas".into(),
            Ask::Password {
                message: "Authentication Required\nEnter password for “nas”:".into(),
                user: user.into(),
                domain: String::new(),
                flags,
            },
            r,
            false,
        )
    }

    #[test]
    fn a_login_shows_what_gvfs_needs() {
        let a = ask(NEED_PASSWORD | SAVING_SUPPORTED, "mike");
        assert_eq!(
            (a.title(), a.body()),
            (
                "Connect to “nas”".to_string(),
                "Enter password for “nas”".to_string()
            ),
            "our title, GVfs's line without its colon"
        );
        assert_eq!(a.fields(), [(Stop::Password, "Password")]);
        assert_eq!(
            a.stops(),
            [
                Stop::Password,
                Stop::Remember,
                Stop::Button(0),
                Stop::Button(1)
            ]
        );
        assert_eq!(a.buttons(), ["Connect", "Cancel"]);
        assert_eq!(a.focus, Stop::Password);
        let a = ask(
            NEED_PASSWORD | NEED_USERNAME | NEED_DOMAIN | ANONYMOUS_SUPPORTED,
            "mike",
        );
        assert_eq!(
            a.fields().iter().map(|f| f.1).collect::<Vec<_>>(),
            ["User name", "Domain", "Password"]
        );
        assert_eq!(
            a.field(Stop::User).unwrap().text,
            "mike",
            "filled in with GVfs's guess"
        );
        assert_eq!(
            a.focus,
            Stop::Domain,
            "the first empty field has the keyboard"
        );
        assert_eq!(a.buttons(), ["Connect", "Connect as guest", "Cancel"]);
        assert!(!a.can_save());
    }

    #[test]
    fn tab_goes_round_and_enter_connects_from_a_field() {
        let mut a = ask(NEED_PASSWORD | NEED_USERNAME | SAVING_SUPPORTED, "");
        assert_eq!(a.focus, Stop::User);
        let mut seen = vec![a.focus];
        for _ in 0..5 {
            a.tab(false);
            seen.push(a.focus);
        }
        assert_eq!(
            seen,
            [
                Stop::User,
                Stop::Password,
                Stop::Remember,
                Stop::Button(0),
                Stop::Button(1),
                Stop::User
            ]
        );
        a.tab(true);
        assert_eq!(a.focus, Stop::Button(1));
        a.focus = Stop::Password;
        assert_eq!(a.default_button(), 0);
    }

    #[test]
    fn the_answer_carries_what_was_typed() {
        let mut a = ask(NEED_PASSWORD | NEED_USERNAME | SAVING_SUPPORTED, "");
        a.field_mut(Stop::User).unwrap().insert("bob");
        a.field_mut(Stop::Password).unwrap().insert("s3cret");
        a.toggle_save();
        let r = a.answer_for(0);
        assert_eq!(
            r,
            Reply::Login {
                user: "bob".into(),
                domain: String::new(),
                password: "s3cret".into(),
                save: true
            }
        );
        assert!(!format!("{r:?}").contains("s3cret"), "never in a log");
        assert_eq!(a.answer_for(1), Reply::Abort, "Cancel");
        let (reply, slot) = Replier::for_test();
        let a = ServerAsk::new(
            1,
            "nas".into(),
            Ask::Password {
                message: "x".into(),
                user: String::new(),
                domain: String::new(),
                flags: NEED_PASSWORD | ANONYMOUS_SUPPORTED,
            },
            reply,
            false,
        );
        assert_eq!(a.answer_for(1), Reply::Guest);
        assert!(!a.answer(Reply::Guest));
        assert_eq!(slot.take_for_test(), Some(Some(Reply::Guest)));
    }

    #[test]
    fn a_question_offers_gvfs_answers_and_enter_takes_the_last() {
        let (reply, slot) = Replier::for_test();
        let message = "Identity Verification Failed\nVerifying the identity of “nas” failed.\n\nThe identity sent is “???”.";
        let a = ServerAsk::new(
            3,
            "nas".into(),
            Ask::Question {
                message: message.into(),
                choices: vec!["Log In Anyway".into(), "Cancel Login".into()],
            },
            reply,
            false,
        );
        assert_eq!(a.title(), "Identity Verification Failed");
        assert_eq!(
            a.body(),
            "Verifying the identity of “nas” failed.\n\nThe identity sent is “???”."
        );
        assert_eq!(a.buttons(), ["Log In Anyway", "Cancel Login"]);
        assert_eq!(
            (a.focus, a.default_button()),
            (Stop::Button(1), 1),
            "not going on, unless chosen"
        );
        assert!(a.declines(1) && !a.declines(0));
        assert_eq!(a.answer_for(0), Reply::Choice(0));
        assert!(a.answer(Reply::Abort), "Escape cancels");
        assert_eq!(slot.take_for_test(), Some(Some(Reply::Abort)));
    }

    #[test]
    fn a_question_closed_unanswered_is_cancelled() {
        let (reply, slot) = Replier::for_test();
        drop(ServerAsk::new(
            3,
            "nas".into(),
            Ask::Question {
                message: "q".into(),
                choices: vec![],
            },
            reply,
            false,
        ));
        assert_eq!(
            slot.take_for_test(),
            Some(None),
            "GVfs hears it was aborted"
        );
    }

    #[test]
    fn long_lines_wrap_at_spaces() {
        let w = |s: &str| s.len() as f32;
        assert_eq!(
            wrap("one two three four", 9.0, w),
            ["one two", "three", "four"]
        );
        assert_eq!(
            wrap("a\n\nb", 9.0, w),
            ["a", "", "b"],
            "its own breaks kept"
        );
        assert_eq!(
            wrap("SHA256:abcdefghijklmnop x", 9.0, w),
            ["SHA256:ab", "cdefghijk", "lmnop x"],
            "a long word breaks inside"
        );
        assert_eq!(
            wrap("in abcdefghijkl", 9.0, w),
            ["in", "abcdefghi", "jkl"],
            "from a line of its own"
        );
        assert_eq!(
            wrap("a  b.txt", 9.0, w),
            ["a  b.txt"],
            "two spaces stay two"
        );
        assert_eq!(
            wrap("one two   three", 9.0, w),
            ["one two", "three"],
            "none are left at a line's ends"
        );
        assert_eq!(
            wrap("e\u{301}e\u{301}", 3.0, w),
            ["e\u{301}", "e\u{301}"],
            "never between a letter and its accent"
        );
        assert_eq!(
            wrap("abcd ", 2.0, w),
            ["ab", "cd"],
            "no empty line for a space at the end"
        );
        assert_eq!(wrap("ab", 0.0, w), ["a", "b"], "a character always fits");
    }

    #[test]
    fn lines_that_dont_fit_go_and_the_last_kept_says_so() {
        let w = |s: &str| s.chars().count() as f32;
        let mut lines = wrap("one two three four", 7.0, w);
        cut(&mut lines, 1, 7.0, w);
        assert_eq!(lines, ["one tw…"], "shortened to fit the \"…\"");
        let mut lines = wrap("one two three", 9.0, w);
        cut(&mut lines, 5, 9.0, w);
        assert_eq!(lines, ["one two", "three"], "all fit: none go");
        let mut lines = vec!["a".to_string(), "b".to_string()];
        cut(&mut lines, 0, 9.0, w);
        assert_eq!(lines, ["a…"], "one is always kept");
    }

    #[test]
    fn up_and_down_go_through_the_suggestions_and_back_to_what_was_typed() {
        let mut s = Suggest {
            items: vec!["sftp://a".into(), "smb://b/c".into()],
            at: None,
            typed: "s".into(),
            folders: false,
            more: 0,
        };
        assert_eq!(s.step(1), "sftp://a");
        assert_eq!(s.step(1), "smb://b/c");
        assert_eq!(s.step(1), "s", "past the last, what was typed");
        assert_eq!(s.at, None);
        assert_eq!(s.step(-1), "smb://b/c", "up from the field, the last");
        assert_eq!(s.label(1), "smb://b/c", "a server shows its address");
        let s = Suggest {
            items: vec!["~/Projects/".into()],
            at: None,
            typed: "~/P".into(),
            folders: true,
            more: 0,
        };
        assert_eq!(s.label(0), "Projects", "a folder its name");
    }
}
