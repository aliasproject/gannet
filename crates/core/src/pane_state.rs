//! Whether the preview pane shows and how wide it is, kept between runs in
//! `$XDG_STATE_HOME/gannet/pane`:
//!
//! ```text
//! shown = yes
//! width = 380
//! ```
//!
//! Each window reads it as it opens, and the last one changed is what the next window gets. A
//! missing file, or a line that makes no sense, means the default.

use std::io::{Read, Write};
use std::path::Path;

/// The file, under `$XDG_STATE_HOME`.
pub const FILE: &str = "gannet/pane";
/// More than the file ever needs.
const MAX_BYTES: u64 = 4096;
/// Wider than any screen, so a width past it is a mistake.
const MAX_WIDTH: f64 = 10_000.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PaneState {
    pub shown: bool,
    /// In logical pixels. `None` until it's dragged, and after it's put back.
    pub width: Option<f64>,
}

pub fn parse(text: &str) -> PaneState {
    let mut s = PaneState::default();
    for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
        match (key.trim(), value.trim()) {
            ("shown", v) => s.shown = v == "yes",
            ("width", v) => s.width = v.parse().ok().filter(|w| (1.0..=MAX_WIDTH).contains(w)),
            _ => {}
        }
    }
    s
}

pub fn read(file: &Path) -> PaneState {
    let mut text = String::new();
    match std::fs::File::open(file).and_then(|f| f.take(MAX_BYTES).read_to_string(&mut text)) {
        Ok(_) => parse(&text),
        Err(_) => PaneState::default(),
    }
}

/// Written whole and renamed into place, so another window opening never reads half of it.
pub fn write(file: &Path, s: PaneState) -> std::io::Result<()> {
    let folder = file.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(folder)?;
    let temp = folder.join(format!(".pane.{}", std::process::id()));
    let width = s
        .width
        .map_or_else(String::new, |w| format!("width = {}\n", w.round()));
    let written = std::fs::File::create(&temp)
        .and_then(|mut f| write!(f, "shown = {}\n{width}", if s.shown { "yes" } else { "no" }));
    let done = written.and_then(|()| std::fs::rename(&temp, file));
    if done.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    #[test]
    fn what_is_written_is_read_back() {
        let s = Scratch::new();
        let file = s.path().join(FILE);
        assert_eq!(read(&file), PaneState::default(), "no file yet");
        for state in [
            PaneState {
                shown: true,
                width: Some(380.0),
            },
            PaneState {
                shown: false,
                width: Some(220.0),
            },
            PaneState {
                shown: true,
                width: None,
            },
        ] {
            write(&file, state).unwrap();
            assert_eq!(read(&file), state);
        }
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1,
            "nothing left beside it"
        );
    }

    #[test]
    fn nonsense_is_the_default() {
        for text in [
            "",
            "shown",
            "shown = maybe",
            "width = wide",
            "width = -5",
            "width = NaN",
            "width = inf",
            "width = 99999999",
            "\u{0}=\u{1}",
        ] {
            assert_eq!(parse(text), PaneState::default(), "{text:?}");
        }
        assert_eq!(
            parse("width = 300\nother = 1\n shown=yes "),
            PaneState {
                shown: true,
                width: Some(300.0)
            }
        );
    }
}
