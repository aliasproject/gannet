//! Gannet's own settings, in `$XDG_CONFIG_HOME/gannet/config.toml`. There's one so far:
//!
//! ```toml
//! targets = "large"
//! ```
//!
//! makes every row, button and menu item at least 44 pixels each way. The file is TOML, but
//! only that one top-level key is read, so this reads it by hand rather than with a TOML
//! library: a missing file, another value or a line it can't make sense of means the default.

use std::io::Read;
use std::path::Path;

/// The folder the file is in, under `$XDG_CONFIG_HOME`, which a
/// [`ConfigWatch`](crate::watch::ConfigWatch) watches.
pub const FOLDER: &str = "gannet";
/// Where the file is, under `$XDG_CONFIG_HOME`.
pub const FILE: &str = "gannet/config.toml";
/// More than any settings file needs. A bigger one is read only this far.
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// Rows, buttons and menu items are at least 44 pixels each way, for a pointer that's hard
    /// to aim or a touch screen. Off, the list stays dense.
    pub large_targets: bool,
}

/// The settings in the file's text. Only keys before the first `[table]` are top-level, and
/// later lines win, as they would if TOML allowed a key twice.
pub fn parse(text: &[u8]) -> Settings {
    let mut s = Settings::default();
    let text = String::from_utf8_lossy(text);
    for line in text.lines() {
        let line = line.trim_start_matches('\u{feff}').trim();
        // A table, or an array of tables: everything after it is its own.
        if line.starts_with('[') {
            break;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if unquote_key(key.trim()) == Some("targets") {
            s.large_targets = string(value).is_some_and(|v| v.eq_ignore_ascii_case("large"));
        }
    }
    s
}

/// A bare key, or one in quotes, as TOML allows. A dotted key is some table's, not this one.
fn unquote_key(key: &str) -> Option<&str> {
    for q in ['"', '\''] {
        if let Some(inner) = key.strip_prefix(q) {
            return inner.strip_suffix(q).filter(|k| !k.contains(q));
        }
    }
    (!key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(key)
}

/// A one-line string value, in double or single quotes, with only a comment after it.
fn string(value: &str) -> Option<&str> {
    let value = value.trim();
    let q = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let rest = &value[1..];
    let end = rest.find(q)?;
    let after = rest[end + 1..].trim_start();
    (after.is_empty() || after.starts_with('#')).then_some(&rest[..end])
}

/// The settings in the file at `file`. With no file, or one that can't be read, the defaults.
pub fn read(file: &Path) -> Settings {
    let mut text = Vec::new();
    match std::fs::File::open(file).and_then(|f| f.take(MAX_BYTES).read_to_end(&mut text)) {
        Ok(_) => parse(&text),
        Err(_) => Settings::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;
    use crate::watch::ConfigWatch;

    fn large(text: &str) -> bool {
        parse(text.as_bytes()).large_targets
    }

    #[test]
    fn targets_large_in_either_quotes_with_spaces_and_comments() {
        for text in [
            "targets = \"large\"",
            "targets=\"large\"\n",
            "targets = 'large'",
            "  targets\t=  \"large\"   # bigger rows and buttons\n",
            "# settings\n\ntargets = \"large\"\r\n",
            "\u{feff}targets = \"large\"",
            "\"targets\" = \"large\"",
            "'targets' = 'large'",
            "targets = \"Large\"",
            "theme = \"dark\"\ntargets = \"large\"\nother = 3",
        ] {
            assert!(large(text), "{text:?}");
        }
    }

    #[test]
    fn anything_else_is_the_default() {
        for text in [
            "",
            "targets = \"normal\"",
            "targets = large",
            "targets = \"large",
            "targets = \"large\" extra",
            "targets = \"\"",
            "targets = \"\"\"large\"\"\"",
            "# targets = \"large\"",
            "target = \"large\"",
            "targets.size = \"large\"",
            "my_targets = \"large\"",
            "targets",
            "= \"large\"",
            "\u{0}\u{1}garbage\u{ff}",
        ] {
            assert!(!large(text), "{text:?}");
        }
        assert!(
            !parse(&[0xff, 0xfe, b'=', 0x80]).large_targets,
            "bytes that aren't UTF-8"
        );
    }

    #[test]
    fn only_a_top_level_key_counts() {
        assert!(!large("[look]\ntargets = \"large\""), "a table's key");
        assert!(
            !large("[[windows]]\ntargets = \"large\""),
            "an array of tables' key"
        );
        assert!(
            large("targets = \"large\"\n[look]\ntargets = \"normal\""),
            "before the table"
        );
    }

    #[test]
    fn the_last_line_wins() {
        assert!(!large("targets = \"large\"\ntargets = \"normal\""));
        assert!(large("targets = \"normal\"\ntargets = \"large\""));
    }

    #[test]
    fn a_missing_or_unreadable_file_is_the_default() {
        let s = Scratch::new();
        assert_eq!(read(&s.path().join(FILE)), Settings::default());
        assert_eq!(
            read(&s.dir("elsewhere/config.toml")),
            Settings::default(),
            "a folder where the file would be"
        );
        let file = s.file(FILE, b"targets = \"large\"\n");
        assert!(read(&file).large_targets);
    }

    #[test]
    fn the_watch_sees_the_folder_appear_and_the_file_replaced() {
        let s = Scratch::new();
        let config = s.dir("config");
        let mut w = ConfigWatch::new(config.clone(), FOLDER).unwrap();
        assert!(!w.changed());
        std::fs::create_dir(config.join(FOLDER)).unwrap();
        assert!(w.changed(), "the folder appearing");
        let file = config.join(FILE);
        std::fs::write(&file, b"targets = \"large\"\n").unwrap();
        assert!(w.changed() && read(&file).large_targets, "the file written");
        // As an editor saves: a new file renamed over the old.
        let temp = config.join("gannet/.config.toml.swp");
        std::fs::write(&temp, b"targets = \"normal\"\n").unwrap();
        std::fs::rename(&temp, &file).unwrap();
        assert!(
            w.changed() && !read(&file).large_targets,
            "the file replaced"
        );
        std::fs::remove_file(&file).unwrap();
        assert!(w.changed() && !read(&file).large_targets, "the file gone");
        // Something else in the config folder doesn't count once Gannet's folder is there.
        std::fs::write(config.join("other.conf"), b"x").unwrap();
        assert!(!w.changed());
    }
}
