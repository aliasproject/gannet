//! Typing that takes more than one key to make a character: input methods, such as for Japanese
//! or Chinese, and dead keys and Compose. `wl` talks to the compositor, and a window keeps the
//! text being composed beside its field, so the field holds only what's been settled on.

use std::ffi::OsString;

use xkbcommon::xkb::{self, Keysym, compose};

use crate::canvas::Rect;
use crate::field::Field;

/// Text an input method is still working on. It's drawn in the field at the caret, and isn't
/// part of the field's own text until it's committed.
#[derive(Clone, Debug, PartialEq)]
pub struct Composing {
    pub text: String,
    /// The caret in it, or the part being chosen, as bytes of `text`. `None` hides the caret.
    pub cursor: Option<(usize, usize)>,
}

impl Composing {
    /// From what the protocol sends: byte offsets, both -1 for no caret. `None` for no text.
    pub fn new(text: String, begin: i32, end: i32) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        let at = |i: i32| {
            usize::try_from(i)
                .ok()
                .filter(|&i| text.is_char_boundary(i))
                .unwrap_or(text.len())
        };
        let cursor =
            (begin >= 0 || end >= 0).then(|| (at(begin).min(at(end)), at(begin).max(at(end))));
        Some(Self { text, cursor })
    }

    /// As it shows in a password's field: a dot for each character.
    pub fn dotted(&self) -> Self {
        let dot = |b: usize| self.text[..b].chars().count() * '•'.len_utf8();
        Self {
            text: "•".repeat(self.text.chars().count()),
            cursor: self.cursor.map(|(a, b)| (dot(a), dot(b))),
        }
    }

    /// The field as it's drawn with this in it, in place of what's selected, and where this is
    /// in the text. The part being chosen is the selection, so it's drawn as one.
    pub fn shown_in(&self, f: &Field) -> (Field, (usize, usize)) {
        let (a, b) = f.selection();
        let text = format!("{}{}{}", &f.text[..a], self.text, &f.text[b..]);
        let end = a + self.text.len();
        let (from, to) = self.cursor.map_or((end, end), |(x, y)| (a + x, a + y));
        (
            Field {
                text,
                caret: to,
                anchor: from,
                error: f.error.clone(),
            },
            (a, end),
        )
    }
}

/// One step from the input method, applied together.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Step {
    /// What's being composed now, in place of what was.
    pub composing: Option<Composing>,
    pub commit: String,
    /// How many bytes to take out before and after the caret, or the selection.
    pub delete: (usize, usize),
}

impl Step {
    /// Makes the step's change to the field's own text. Returns whether there was one.
    pub fn apply(&self, f: &mut Field) -> bool {
        let before = f.text.len();
        f.delete_around(self.delete.0, self.delete.1);
        let deleted = f.text.len() != before;
        if !self.commit.is_empty() {
            f.insert(&self.commit);
        }
        deleted || !self.commit.is_empty()
    }
}

/// Which field has the keyboard. Another value is another field, or the same one started afresh.
pub type FieldId = (u8, u8, u64);

/// The field with the keyboard, as an input method is told about it.
#[derive(Clone, Copy, Debug)]
pub struct Typing<'a> {
    pub id: FieldId,
    pub field: &'a Field,
    /// A password: what it says is never sent.
    pub secret: bool,
    /// The caret as it was last drawn, in logical pixels of the window, so the input method's
    /// own window can open beside it.
    pub caret: Option<Rect>,
}

/// The most text the protocol takes in one message.
const MOST_AROUND: usize = 4000;

/// The text around the caret for an input method, with the caret and the selection's other end
/// as bytes of it: all of it, or with a very long text, what's nearest the caret.
pub fn around(f: &Field) -> (&str, i32, i32) {
    if f.text.len() <= MOST_AROUND {
        return (&f.text, f.caret as i32, f.anchor as i32);
    }
    let mut from = f.caret.saturating_sub(MOST_AROUND / 2);
    while !f.text.is_char_boundary(from) {
        from += 1;
    }
    let mut to = (from + MOST_AROUND).min(f.text.len());
    while !f.text.is_char_boundary(to) {
        to -= 1;
    }
    (
        &f.text[from..to],
        (f.caret - from) as i32,
        (f.anchor.clamp(from, to) - from) as i32,
    )
}

/// What a key press comes to.
#[derive(Clone, Debug, PartialEq)]
pub enum Fed {
    /// Nothing to do with Compose: the key is itself.
    Key,
    /// Part of a sequence, so it does nothing by itself.
    Held,
    /// The end of a sequence, and what it makes.
    Made(u32, String),
}

/// Dead keys and the Compose key, from the system's tables or the person's own `~/.XCompose`.
#[derive(Default)]
pub struct Compose {
    state: Option<compose::State>,
    /// Whether the table has been looked for. Reading it took 1 to 1.5 ms and 0.4 MiB when
    /// measured, so it waits for the first key that needs it, which many people never press.
    /// The one thing that costs: a sequence in `~/.XCompose` that starts with an ordinary key
    /// works only after that.
    looked: bool,
}

impl Compose {
    pub fn feed(&mut self, ctx: &xkb::Context, sym: u32) -> Fed {
        if !self.looked {
            if !starts(sym) {
                return Fed::Key;
            }
            self.looked = true;
            let table = locales().iter().find_map(|l| {
                compose::Table::new_from_locale(ctx, l, compose::COMPILE_NO_FLAGS).ok()
            });
            self.state = table.map(|t| compose::State::new(&t, compose::STATE_NO_FLAGS));
        }
        let Some(s) = &mut self.state else {
            return Fed::Key;
        };
        // Shift and the like, pressed on the way to a key, don't end a sequence.
        if s.feed(Keysym::new(sym)) == compose::FeedResult::Ignored {
            return Fed::Key;
        }
        match s.status() {
            compose::Status::Nothing => Fed::Key,
            compose::Status::Composing => Fed::Held,
            compose::Status::Composed => {
                let made = Fed::Made(
                    s.keysym().map_or(0, |k| k.raw()),
                    s.utf8().unwrap_or_default(),
                );
                s.reset();
                made
            }
            // A key that's in no sequence ends this one, and is itself, so nothing typed is lost.
            // Escape only ends it: whoever meant to drop an accent didn't mean to close the field.
            compose::Status::Cancelled => {
                s.reset();
                if sym == xkb::keysyms::KEY_Escape {
                    Fed::Held
                } else {
                    Fed::Key
                }
            }
        }
    }

    /// Forgets a sequence left unfinished.
    pub fn reset(&mut self) {
        if let Some(s) = &mut self.state {
            s.reset();
        }
    }
}

/// Whether a key can start a sequence: Compose itself, or a dead key.
fn starts(sym: u32) -> bool {
    use xkb::keysyms as k;
    sym == k::KEY_Multi_key || (k::KEY_dead_grave..=k::KEY_dead_longsolidusoverlay).contains(&sym)
}

/// The locales to try for a table: the person's, then one that has them all, as the plain C
/// locale has none worth having.
fn locales() -> Vec<OsString> {
    let set = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|v| std::env::var_os(v).filter(|v| !v.is_empty()));
    let usual = OsString::from("en_US.UTF-8");
    set.filter(|l| l != "C" && l != "POSIX" && *l != usual)
        .into_iter()
        .chain([usual])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use xkb::keysyms as k;

    fn field(text: &str, anchor: usize, caret: usize) -> Field {
        Field {
            text: text.into(),
            caret,
            anchor,
            error: None,
        }
    }

    #[test]
    fn what_is_being_composed_shows_in_place_of_the_selection_without_changing_the_field() {
        let f = field("report.txt", 0, 6);
        let c = Composing::new("にほん".into(), 3, 6).unwrap();
        let (shown, at) = c.shown_in(&f);
        assert_eq!((shown.text.as_str(), at), ("にほん.txt", (0, 9)));
        assert_eq!(shown.selection(), (3, 6), "the part being chosen");
        assert_eq!(f.text, "report.txt");
        let (shown, at) = Composing::new("é".into(), 2, 2)
            .unwrap()
            .shown_in(&field("ab", 1, 1));
        assert_eq!(
            (shown.text.as_str(), at, shown.caret, shown.has_selection()),
            ("aéb", (1, 3), 3, false)
        );
    }

    #[test]
    fn offsets_that_make_no_sense_are_the_end_and_none_hides_the_caret() {
        assert_eq!(Composing::new(String::new(), 0, 0), None);
        let cursor = |a, b| Composing::new("日本".into(), a, b).unwrap().cursor;
        assert_eq!(cursor(-1, -1), None);
        assert_eq!(cursor(1, 99), Some((6, 6)));
        assert_eq!(cursor(6, 3), Some((3, 6)));
        let d = Composing::new("日a".into(), 3, 4).unwrap().dotted();
        assert_eq!((d.text.as_str(), d.cursor), ("••", Some((3, 6))));
    }

    #[test]
    fn a_step_deletes_then_commits() {
        let mut f = field("aé日b", 6, 6);
        let step = |commit: &str, delete| Step {
            composing: None,
            commit: commit.into(),
            delete,
        };
        assert!(step("x", (3, 1)).apply(&mut f));
        assert_eq!((f.text.as_str(), f.caret), ("aéx", 4));
        assert!(
            !step("", (0, 0)).apply(&mut f),
            "only composing changes no text"
        );
        // A count that ends inside a character leaves it, and one past the end stops there.
        let mut f = field("aé日b", 6, 6);
        assert!(step("", (1, 50)).apply(&mut f));
        assert_eq!((f.text.as_str(), f.caret), ("aé日", 6));
        // What's selected stays until something is committed over it.
        let mut f = field("abcdef", 2, 4);
        assert!(step("", (1, 1)).apply(&mut f));
        assert_eq!((f.text.as_str(), f.selection()), ("acdf", (1, 3)));
        assert!(step("日", (0, 0)).apply(&mut f));
        assert_eq!((f.text.as_str(), f.caret), ("a日f", 4));
    }

    #[test]
    fn a_long_text_is_cut_to_what_is_around_the_caret() {
        let f = field("short", 0, 5);
        assert_eq!(around(&f), ("short", 5, 0));
        let f = field(&"日".repeat(3000), 0, 4500);
        let (text, caret, anchor) = around(&f);
        assert!(
            text.len() <= MOST_AROUND && text.chars().all(|c| c == '日'),
            "{}",
            text.len()
        );
        assert_eq!((f.caret - caret as usize) % 3, 0);
        assert_eq!(anchor, 0);
        let end = field(&"日".repeat(3000), 9000, 9000);
        let (text, caret, anchor) = around(&end);
        assert_eq!((caret as usize, anchor), (text.len(), caret));
    }

    fn with_table() -> (xkb::Context, Compose) {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let t = compose::Table::new_from_buffer(
            &ctx,
            "<dead_acute> <e> : \"é\" eacute\n<Multi_key> <minus> <greater> : \"→\"\n",
            "C",
            compose::FORMAT_TEXT_V1,
            compose::COMPILE_NO_FLAGS,
        )
        .unwrap();
        (
            ctx,
            Compose {
                state: Some(compose::State::new(&t, compose::STATE_NO_FLAGS)),
                looked: true,
            },
        )
    }

    #[test]
    fn dead_keys_and_compose_make_one_character() {
        let (ctx, mut c) = with_table();
        assert_eq!(c.feed(&ctx, k::KEY_a), Fed::Key);
        assert_eq!(c.feed(&ctx, k::KEY_dead_acute), Fed::Held);
        assert_eq!(
            c.feed(&ctx, k::KEY_Shift_L),
            Fed::Key,
            "Shift on the way doesn't end it"
        );
        assert_eq!(c.feed(&ctx, k::KEY_e), Fed::Made(k::KEY_eacute, "é".into()));
        assert_eq!(c.feed(&ctx, k::KEY_e), Fed::Key);
        let arrow: Vec<Fed> = [k::KEY_Multi_key, k::KEY_minus, k::KEY_greater]
            .into_iter()
            .map(|s| c.feed(&ctx, s))
            .collect();
        assert_eq!(arrow[..2], [Fed::Held, Fed::Held]);
        assert!(
            matches!(&arrow[2], Fed::Made(_, t) if t == "→"),
            "{arrow:?}"
        );
    }

    #[test]
    fn a_sequence_that_makes_nothing_loses_no_key_but_escape() {
        let (ctx, mut c) = with_table();
        assert_eq!(
            (c.feed(&ctx, k::KEY_dead_acute), c.feed(&ctx, k::KEY_t)),
            (Fed::Held, Fed::Key)
        );
        assert_eq!(
            (c.feed(&ctx, k::KEY_dead_acute), c.feed(&ctx, k::KEY_Return)),
            (Fed::Held, Fed::Key)
        );
        assert_eq!(
            (c.feed(&ctx, k::KEY_dead_acute), c.feed(&ctx, k::KEY_Escape)),
            (Fed::Held, Fed::Held)
        );
        assert_eq!(c.feed(&ctx, k::KEY_e), Fed::Key);
        assert_eq!(c.feed(&ctx, k::KEY_dead_acute), Fed::Held);
        c.reset();
        assert_eq!(c.feed(&ctx, k::KEY_e), Fed::Key);
    }

    #[test]
    fn the_table_waits_for_a_key_that_needs_it() {
        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let mut c = Compose::default();
        for s in [k::KEY_a, k::KEY_Return, k::KEY_eacute, k::KEY_Shift_L] {
            assert_eq!(c.feed(&ctx, s), Fed::Key);
        }
        assert!(!c.looked);
        c.feed(&ctx, k::KEY_dead_acute);
        assert!(c.looked);
        assert!(
            [
                k::KEY_Multi_key,
                k::KEY_dead_grave,
                k::KEY_dead_greek,
                k::KEY_dead_lowline,
                k::KEY_dead_longsolidusoverlay
            ]
            .into_iter()
            .all(starts)
        );
    }
}
