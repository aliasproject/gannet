//! Names that read from right to left, in words the app puts together.
//!
//! The order characters are drawn in is worked out where text is drawn (`bidi.rs` and `text.rs`
//! in the app). This is what the rest needs: whether a text has any right-to-left letters, and
//! keeping a name's own order inside a longer text.

use std::borrow::Cow;

/// Starts a part that's ordered by itself, whichever way it reads (U+2068, FSI), and ends it
/// (U+2069, PDI). Only what [`isolate`] adds counts: one in a file's name is drawn as [`MARK`].
pub const OPEN: char = '\u{2068}';
pub const CLOSE: char = '\u{2069}';

/// Drawn in place of a character that would change the order of those around it.
pub const MARK: char = '\u{fffd}';

/// Whether `s` has a character that's drawn from right to left. Without one, everything is drawn
/// left to right. These are the blocks Unicode sets aside for such scripts, so it's right for
/// ones added later too. The marks with no shape of their own don't count: a name of only Latin
/// letters is never reordered, so nothing unseen can make `exe.jpg` of `jpg.exe`.
pub fn has_rtl(s: &str) -> bool {
    // First by the bytes those blocks' characters start with, which most names have none of.
    s.bytes().any(|b| matches!(b, 0xd6..=0xe0 | 0xef | 0xf0))
        && s.chars().any(|c| {
            matches!(c, '\u{590}'..='\u{8ff}' | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{fefe}' | '\u{10800}'..='\u{10fff}' | '\u{1e800}'..='\u{1efff}')
                && !matches!(c, '\u{61c}' | '\u{70f}')
        })
}

/// A character that tells what draws it to order the text around it some other way: the
/// embeddings, overrides and isolates. An override in `photo-[U+202E]gpj.exe` would draw it as
/// `photo-exe.jpg`, so Gannet never obeys one in a name.
pub fn is_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `s` with each control as [`MARK`], which takes as many bytes, so offsets stay the same.
pub fn unmask(s: &str) -> Cow<'_, str> {
    // They all start with this byte.
    if !s.as_bytes().contains(&0xe2) || !s.contains(is_control) { Cow::Borrowed(s) } else { Cow::Owned(s.replace(is_control, "\u{fffd}")) }
}

/// A name to put in a longer text, such as `Opened {name} in a new tab`, so each keeps its own
/// order. A name in “” needs nothing: what draws the text orders those by themselves.
pub fn isolate(name: &str) -> Cow<'_, str> {
    if has_rtl(name) { Cow::Owned(format!("{OPEN}{}{CLOSE}", unmask(name))) } else { unmask(name) }
}

/// A path with each folder's name ordered by itself, so the folders stay in order, the outermost
/// on the left.
pub fn isolate_path(path: &str) -> Cow<'_, str> {
    if !has_rtl(path) {
        return unmask(path);
    }

    Cow::Owned(path.split('/').map(isolate).collect::<Vec<_>>().join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_to_left_letters_are_found_and_marks_with_no_shape_are_not() {
        for s in ["", "report.pdf", "日本語 📷 é", "a\u{202e}b", "\u{200f}jpg.\u{200f}exe", "\u{61c}x", "\u{2067}x\u{2069}"] {
            assert!(!has_rtl(s), "{s:?}");
        }
        for s in ["שלום", "a م", "١٢٣", "\u{1e900}", "\u{7ca}", "\u{fb2a}", "\u{fefb}", "\u{10d4a}"] {
            assert!(has_rtl(s), "{s:?}");
        }
    }

    #[test]
    fn a_name_is_kept_apart_only_when_it_needs_it_and_cannot_break_out() {
        assert!(matches!(isolate("report.pdf"), Cow::Borrowed("report.pdf")));
        assert_eq!(isolate("תקציר.pdf"), "\u{2068}תקציר.pdf\u{2069}");
        assert_eq!(isolate("א\u{2069}ב\u{202e}"), "\u{2068}א\u{fffd}ב\u{fffd}\u{2069}");
        assert_eq!(isolate("photo-\u{202e}gpj.exe"), "photo-\u{fffd}gpj.exe");
        assert_eq!(isolate_path("~/אב/docs/גד"), "~/\u{2068}אב\u{2069}/docs/\u{2068}גד\u{2069}");
        assert!(matches!(isolate_path("~/docs"), Cow::Borrowed("~/docs")));
        let s = "a\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}b";
        assert_eq!((unmask(s).len(), unmask(s).chars().filter(|&c| c == MARK).count()), (s.len(), 9));
    }
}
