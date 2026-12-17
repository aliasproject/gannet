//! Showing a document (see `doc`) in the preview: the fonts it's set in, laying its words out in
//! lines to the window's width, and drawing the lines that are in view.
//!
//! A plain text file is set in a monospaced font and wrapped by counting columns, so even a long
//! one lays out without measuring a word. Markdown is measured word by word.

use std::borrow::Cow;
use std::cell::RefCell;
use std::path::{Path, PathBuf};

use gannet_core::tokens::{size, spacing, type_scale};

use crate::canvas::{Canvas, Rect};
use crate::doc::{self, Align, Block, Doc, Kind, Starts};
use crate::syntax::{self, Labels, Lang, Span, State, Tok};
use crate::text::{self, Text};

const BODY_PX: f32 = type_scale::doc::BODY;
const MONO_PX: f32 = type_scale::doc::MONO;
const HEADING_PX: [f32; 3] = [
    type_scale::doc::HEADING_1,
    type_scale::doc::HEADING_2,
    type_scale::doc::HEADING_3,
];
/// Spaces a tab stands for.
const TAB: usize = 4;

/// Which of the document's fonts something is set in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    Body,
    Bold,
    Italic,
    Mono,
    Heading(u8),
}

/// The fonts fontconfig is asked for, beyond the one the rest of the app uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Mono,
    Bold,
    Italic,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Mono, Role::Bold, Role::Italic];

    pub fn pattern(self) -> &'static str {
        match self {
            Role::Mono => "monospace",
            // Bold and italic are the interface's font, which body text is in, so a document reads
            // in one typeface.
            Role::Bold => "monospace:bold",
            Role::Italic => "monospace:italic",
        }
    }

    /// The cache file that remembers what fontconfig said, so the next document doesn't wait.
    pub(crate) fn cache_name(self) -> &'static str {
        match self {
            Role::Mono => "font-mono",
            // Named for the font asked for, so one remembered when another was asked for isn't used.
            Role::Bold => "font-bold-monospace",
            Role::Italic => "font-italic-monospace",
        }
    }
}

pub struct Fonts {
    body: Text,
    bold: Text,
    italic: Text,
    mono: Text,
    headings: [Text; 3],
    scale: f64,
}

impl Fonts {
    /// Starts from the app's own fonts, and what fontconfig chose last time for the rest.
    pub fn new(ui: &Text, scale: f64, light_on_dark: bool, cache_home: Option<&Path>) -> Self {
        let fonts = ui.fonts();
        let make = |px: f32, role: Option<Role>| {
            let mut t = Text::new(px * scale as f32, text::UI_HINTED && scale < 1.5);
            t.set_contrast(light_on_dark);
            for (path, index) in &fonts {
                t.add_font(path, *index);
            }
            if let Some((path, index)) = role
                .zip(cache_home)
                .and_then(|(role, home)| text::cached_font(home, role.cache_name()))
            {
                t.set_primary(&path, index);
            }
            t
        };
        Self {
            body: make(BODY_PX, None),
            bold: make(BODY_PX, Some(Role::Bold)),
            italic: make(BODY_PX, Some(Role::Italic)),
            mono: make(MONO_PX, Some(Role::Mono)),
            headings: HEADING_PX.map(|px| make(px, Some(Role::Bold))),
            scale,
        }
    }

    fn all(&mut self) -> impl Iterator<Item = &mut Text> {
        [
            &mut self.body,
            &mut self.bold,
            &mut self.italic,
            &mut self.mono,
        ]
        .into_iter()
        .chain(self.headings.iter_mut())
    }

    pub fn get(&mut self, face: Face) -> &mut Text {
        match face {
            Face::Body => &mut self.body,
            Face::Bold => &mut self.bold,
            Face::Italic => &mut self.italic,
            Face::Mono => &mut self.mono,
            Face::Heading(i) => &mut self.headings[(i as usize).min(2)],
        }
    }

    /// Changes over to what fontconfig says now, and remembers it for next time.
    pub fn set_role(&mut self, role: Role, path: &Path, index: u32) -> bool {
        let mut changed = false;
        let texts: Vec<&mut Text> = match role {
            Role::Mono => vec![&mut self.mono],
            Role::Italic => vec![&mut self.italic],
            Role::Bold => std::iter::once(&mut self.bold)
                .chain(self.headings.iter_mut())
                .collect(),
        };
        for t in texts {
            changed |= t.set_primary(path, index);
        }
        changed
    }

    /// A font for characters none of the others have.
    /// Returns whether any of them didn't have it already.
    pub fn add_fallback(&mut self, path: &Path, index: u32) -> bool {
        self.all()
            .fold(false, |added, t| t.add_font(path, index) | added)
    }

    pub fn take_missing(&mut self) -> Vec<char> {
        let mut missing: Vec<char> = self.all().flat_map(|t| t.take_missing()).collect();
        missing.sort_unstable();
        missing.dedup();
        missing
    }

    pub fn set_scale(&mut self, scale: f64) {
        self.scale = scale;
        let sizes = [BODY_PX, BODY_PX, BODY_PX, MONO_PX]
            .into_iter()
            .chain(HEADING_PX);
        let list: Vec<&mut Text> = self.all().collect();
        for (t, px) in list.into_iter().zip(sizes) {
            t.set_size(px * scale as f32, text::UI_HINTED && scale < 1.5);
        }
    }

    pub fn set_contrast(&mut self, light_on_dark: bool) {
        for t in self.all() {
            t.set_contrast(light_on_dark);
        }
    }

    /// Changes whenever anything already laid out might now measure differently.
    fn generation(&mut self) -> u64 {
        self.all().map(|t| t.generation).sum()
    }

    fn px(&self, v: impl Into<f64>) -> i32 {
        (v.into() * self.scale).round() as i32
    }
}

/// Looks up the fonts for `roles` with fontconfig, off the UI thread, keeping what it finds for
/// the next time. `send` gets each one that's changed.
pub fn find_fonts(
    cache_home: Option<PathBuf>,
    roles: &'static [Role],
    send: impl Fn(Role, PathBuf, u32) + Send + 'static,
) {
    let _ = std::thread::Builder::new()
        .name("gannet-fonts".into())
        .spawn(move || {
            for &role in roles {
                let Some(found) = text::fc_match(role.pattern()) else {
                    continue;
                };
                let cached = cache_home
                    .as_deref()
                    .and_then(|home| text::cached_font(home, role.cache_name()));
                if cached.as_ref() != Some(&found) {
                    if let Some(home) = &cache_home {
                        text::store_font(home, role.cache_name(), &found);
                    }
                    send(role, found.0, found.1);
                }
            }
        });
}

/// A run of words drawn in one go.
#[derive(Debug, PartialEq)]
pub struct Piece {
    pub x: f32,
    pub face: Face,
    pub style: u8,
    /// Plain text keeps its tabs, drawn to the next stop.
    pub text: String,
    /// Which column of a table it's in, so a row copies cell by cell, however its cells wrap.
    pub col: u16,
    /// A plain text file's or code block's own text, laid out by columns: its tabs reach to the
    /// next stop. Elsewhere a tab is just a character.
    pub tabbed: bool,
}

/// What copying puts after a line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum End {
    /// Nothing: the words just ran on to the next line.
    #[default]
    Wrap,
    /// The file's own line break, or a break inside a paragraph.
    Break,
    /// The end of a paragraph, heading, code block or table.
    Para,
}

impl End {
    pub fn text(self) -> &'static str {
        match self {
            End::Wrap => "",
            End::Break => "\n",
            End::Para => "\n\n",
        }
    }

    /// How many places it takes among the text's offsets: one for a break, so a selection can
    /// end just before it or just after it.
    pub fn units(self) -> usize {
        if self == End::Wrap { 0 } else { 1 }
    }
}

#[derive(Debug, Default, PartialEq)]
pub enum Mark {
    #[default]
    None,
    /// A thin line across: a Markdown rule.
    Rule,
    /// Part of a code block, whose background runs between these.
    Code(i32, i32),
    /// Part of a table row, which runs between `left` and `right`. The header row is washed, and
    /// rules go above the table and below each row.
    /// `cols` is how many columns the table has, so a row copies with its empty cells.
    Table {
        left: i32,
        right: i32,
        wash: bool,
        above: bool,
        below: bool,
        cols: u16,
    },
}

#[derive(Debug, PartialEq)]
pub struct Line {
    pub y: i32,
    pub h: i32,
    /// From `y`.
    pub baseline: i32,
    pub quote: u8,
    pub mark: Mark,
    /// A list item's bullet or number, and where it goes.
    pub marker: Option<(f32, String)>,
    pub pieces: Vec<Piece>,
    /// Where its text starts among the document's: its pieces' bytes, and a place for each break
    /// before it.
    pub at: usize,
    pub end: End,
}

impl Line {
    /// Its pieces' bytes.
    pub fn len(&self) -> usize {
        self.pieces.iter().map(|p| p.text.len()).sum()
    }
}

/// Where everything goes, for one width.
pub struct Layout {
    pub width: i32,
    generation: u64,
    pub height: i32,
    pub lines: Vec<Line>,
    /// Where the text ends, as an offset: what selecting all of it covers.
    pub total: usize,
    /// The runs of lines that are code in a language Gannet colours.
    code: Vec<CodeRun>,
    /// What's been worked out for colouring them, as lines are drawn.
    colours: RefCell<Colours>,
}

/// A plain text file or a code block in a language Gannet colours: its lines, from `first` up
/// to `end`, and the line each of its own lines (the file's, which may wrap) starts on.
struct CodeRun {
    lang: Lang,
    first: usize,
    end: usize,
    starts: Vec<u32>,
}

/// Source lines past the last one drawn whose start is worked out with it, so scrolling on a
/// little needs nothing new.
const STATES_AHEAD: usize = 64;

/// What colouring the code in view needs, kept between frames. Nothing here runs unless a line
/// is drawn, so there's no work while the window is idle.
#[derive(Default)]
struct Colours {
    /// For each run, the state each of its source lines starts in, as far down as a line has
    /// been drawn. A jump far down (Ctrl+End) goes on from the last one known.
    states: Vec<Vec<State>>,
    labels: Labels,
    /// The source line whose runs `spans` holds, as (run, line), so the lines it wraps onto
    /// don't tokenize it again.
    last: Option<(usize, usize)>,
    spans: Vec<Span>,
    /// A source line's text, put together from the lines it wraps onto.
    text: String,
}

impl Layout {
    /// The coloured runs of line `i`'s source line, and where line `i` starts in it, as bytes;
    /// `None` when the line isn't code Gannet colours.
    fn colours<'c>(&self, i: usize, c: &'c mut Colours) -> Option<(&'c [Span], usize)> {
        let r = self.code.partition_point(|r| r.first <= i).checked_sub(1)?;
        let run = &self.code[r];
        if i >= run.end {
            return None;
        }
        let s = run
            .starts
            .partition_point(|&x| x as usize <= i)
            .checked_sub(1)?;
        let source = |j: usize, into: &mut String| {
            let to = run.starts.get(j + 1).map_or(run.end, |&x| x as usize);
            into.clear();
            for l in &self.lines[run.starts[j] as usize..to] {
                l.pieces.iter().for_each(|p| into.push_str(&p.text));
            }
        };
        let Colours {
            states,
            labels,
            last,
            spans,
            text,
        } = c;
        if *last != Some((r, s)) {
            if states.len() < self.code.len() {
                states.resize_with(self.code.len(), Vec::new);
            }
            let known = &mut states[r];
            if known.is_empty() {
                known.push(State::default());
            }
            // The start of each line down to this one, and a little past it, from the last known.
            let want = (s + STATES_AHEAD).min(run.starts.len() - 1);
            while known.len() <= want {
                let j = known.len() - 1;
                source(j, text);
                spans.clear();
                let next = syntax::line(run.lang, known[j], text, labels, spans);
                known.push(next);
            }
            source(s, text);
            spans.clear();
            syntax::line(run.lang, known[s], text, labels, spans);
            *last = Some((r, s));
        }
        let along = self.lines[run.starts[s] as usize..i]
            .iter()
            .map(Line::len)
            .sum();
        Some((spans.as_slice(), along))
    }

    /// Whether it still fits a window this wide, set in these fonts.
    pub fn fits(&self, width: i32, fonts: &mut Fonts) -> bool {
        self.width == width && self.generation == fonts.generation()
    }

    /// The first line that reaches below `y`.
    pub fn line_at(&self, y: i32) -> usize {
        self.lines.partition_point(|l| l.y + l.h <= y)
    }

    /// How far a line of body text scrolls by.
    pub fn line_height(fonts: &mut Fonts) -> f64 {
        fonts.body.line_height() as f64
    }

    /// The line an offset is on: the first that reaches it, so the end of a wrapped line is
    /// still that line's.
    pub fn line_of(&self, at: usize) -> usize {
        self.lines
            .partition_point(|l| l.at + l.len() < at)
            .min(self.lines.len().saturating_sub(1))
    }

    /// The offset nearest a point, in the layout's own pixels: above the text is its start,
    /// below it its end, and beside a line that line's start or end.
    pub fn offset_at(&self, x: f32, y: i32, fonts: &mut Fonts) -> usize {
        self.hit(x, y, fonts, true)
    }

    /// The offset before the character under a point, for a word or line to be found from: the
    /// right half of a word's last letter is still in the word.
    pub fn char_at(&self, x: f32, y: i32, fonts: &mut Fonts) -> usize {
        self.hit(x, y, fonts, false)
    }

    fn hit(&self, x: f32, y: i32, fonts: &mut Fonts, nearest: bool) -> usize {
        let Some(first) = self.lines.first() else {
            return 0;
        };
        if y < first.y {
            return 0;
        }
        let Some(line) = self.lines.get(self.line_at(y)) else {
            return self.total;
        };
        Self::along(line, x, fonts, nearest)
    }

    /// The offset in a line nearest `x`, or before the character under it.
    fn along(line: &Line, x: f32, fonts: &mut Fonts, nearest: bool) -> usize {
        let mut at = line.at;
        for p in &line.pieces {
            if x < p.x {
                return at;
            }
            let stops = stops(p, fonts);
            if x <= p.x + stops.last().map_or(0.0, |s| s.1) {
                let edge = |w: &[(usize, f32)]| {
                    if nearest {
                        (w[0].1 + w[1].1) / 2.0
                    } else {
                        w[1].1
                    }
                };
                let k = stops
                    .windows(2)
                    .position(|w| x < p.x + edge(w))
                    .unwrap_or(stops.len() - 1);
                return at + stops[k].0;
            }
            at += p.text.len();
        }
        at
    }

    /// The word around an offset, or the one character there when it isn't in a word.
    pub fn word_at(&self, at: usize) -> (usize, usize) {
        // Where a line wraps, its end and the next line's start are the same offset, and a click
        // there was on the next line's first character.
        let mut i = self.line_of(at);
        if self.lines.get(i).is_some_and(|l| l.end == End::Wrap)
            && self.lines.get(i + 1).is_some_and(|n| n.at == at)
        {
            i += 1;
        }
        let Some(line) = self.lines.get(i) else {
            return (at, at);
        };
        let mut start = line.at;
        for p in &line.pieces {
            let end = start + p.text.len();
            if at < end || (at == end && std::ptr::eq(p, line.pieces.last().unwrap_or(p))) {
                let i = floor_char(&p.text, at - start);
                let word = is_word;
                let after = p.text[i..].chars().next();
                if !after.is_some_and(word) {
                    // Past a word's end, at a space or the line's end, it's that word.
                    let before = p.text[..i].chars().next_back();
                    return match (after, before) {
                        (None | Some(' ' | '\t'), Some(b)) if word(b) => {
                            (start + p.text[..i].trim_end_matches(word).len(), at)
                        }
                        (Some(c), _) => (at, at + c.len_utf8()),
                        _ => (at, at),
                    };
                }
                let from = p.text[..i].trim_end_matches(word).len();
                let to = i + (p.text[i..].len() - p.text[i..].trim_start_matches(word).len());
                return (start + from, start + to);
            }
            start = end;
        }
        (at, at)
    }

    /// The line around an offset, as the file has it: a long line that wraps is still one.
    pub fn line_range(&self, at: usize) -> (usize, usize) {
        if self.lines.is_empty() {
            return (0, 0);
        }
        let i = self.line_of(at);
        // A rule has no text and takes no break: it's a line of its own, not part of the next.
        let joined = |k: usize| {
            self.lines[k].end == End::Wrap
                && self.lines[k].mark != Mark::Rule
                && self.lines.get(k + 1).is_some_and(|n| n.mark != Mark::Rule)
        };
        let first = (0..i).rev().take_while(|&k| joined(k)).last().unwrap_or(i);
        let last = (i..self.lines.len())
            .find(|&k| !joined(k))
            .unwrap_or(self.lines.len() - 1);
        let l = &self.lines[last];
        (self.lines[first].at, l.at + l.len())
    }

    /// The character just after an offset and the offset after it. A line break is a `'\n'`, one
    /// place long; where a line wraps, its end is the next line's start, so it's that line's
    /// first character. Nothing at the end.
    pub fn char_after(&self, at: usize) -> Option<(char, usize)> {
        let mut i = self.line_of(at);
        while let Some(l) = self.lines.get(i) {
            let end = l.at + l.len();
            if at < end {
                let mut start = l.at;
                for p in &l.pieces {
                    if at < start + p.text.len() {
                        let k = floor_char(&p.text, at.max(start) - start);
                        let c = p.text[k..].chars().next()?;
                        return Some((c, start + k + c.len_utf8()));
                    }
                    start += p.text.len();
                }
                return None;
            }
            if l.end.units() > 0 {
                return (at == end).then_some(('\n', end + 1));
            }
            i += 1;
        }
        None
    }

    /// The character just before an offset and the offset before it, as `char_after` has them.
    pub fn char_before(&self, at: usize) -> Option<(char, usize)> {
        // The last line that starts before it: past a wrap, that's the line it ends.
        let i = self.lines.partition_point(|l| l.at < at).checked_sub(1)?;
        let l = &self.lines[i];
        let end = l.at + l.len();
        if at > end {
            return Some(('\n', end));
        }
        let mut start = l.at;
        for p in &l.pieces {
            if at <= start + p.text.len() && at > start {
                let k = floor_char(&p.text, at - start);
                let (b, c) = p.text[..k].char_indices().next_back()?;
                return Some((c, start + b));
            }
            start += p.text.len();
        }
        None
    }

    /// The line a caret at an offset is drawn on: `hint` while the offset is on it, so the end
    /// of a wrapped line stays at that end; otherwise the last line starting at or before it,
    /// which puts it at the start of the next line. Never a rule, which has no text.
    pub fn caret_line(&self, at: usize, hint: Option<usize>) -> usize {
        let on = |i: usize| {
            self.lines
                .get(i)
                .is_some_and(|l| l.mark != Mark::Rule && l.at <= at && at <= l.at + l.len())
        };
        if let Some(i) = hint.filter(|&i| on(i)) {
            return i;
        }
        let last = self.lines.partition_point(|l| l.at <= at).saturating_sub(1);
        (0..=last)
            .rev()
            .find(|&i| self.lines[i].mark != Mark::Rule)
            .unwrap_or(last)
    }

    /// Where a caret goes on its line, in the layout's pixels, and the face of what's there. At
    /// a place between two pieces, it's at the start of the second.
    pub fn caret_x(&self, c: Caret, fonts: &mut Fonts) -> (f32, Face) {
        let Some(line) = self.lines.get(c.line) else {
            return (fonts.px(spacing::DOC_MARGIN) as f32, Face::Body);
        };
        let mut start = line.at;
        let n = line.pieces.len();
        for (k, p) in line.pieces.iter().enumerate() {
            let end = start + p.text.len();
            if c.at < end || k + 1 == n {
                let byte = floor_char(&p.text, c.at.clamp(start, end) - start);
                let x = stops(p, fonts)
                    .iter()
                    .find(|s| s.0 == byte)
                    .map_or(0.0, |s| s.1);
                return (p.x + x, p.face);
            }
            start = end;
        }
        // A line with no text: an empty table row, an item with nothing in it, or an empty line of
        // a code block or quote. It's where its text would start.
        let x = match (&line.mark, &line.marker) {
            (Mark::Table { left, .. }, _) => (left + fonts.px(spacing::SPACE_10)) as f32,
            (_, Some((x, marker))) => {
                x + fonts.get(Face::Body).measure(marker) + fonts.px(spacing::SPACE_8) as f32
            }
            (Mark::Code(left, _), _) => (left + fonts.px(spacing::SPACE_10)) as f32,
            _ => {
                (fonts.px(spacing::DOC_MARGIN) + line.quote as i32 * fonts.px(spacing::DOC_QUOTE))
                    as f32
            }
        };
        (x, Face::Body)
    }

    /// The caret moved one character left or right, over a line break as one.
    pub fn caret_step(&self, c: Caret, right: bool) -> Caret {
        let next = if right {
            self.char_after(c.at)
        } else {
            self.char_before(c.at)
        };
        next.map_or(c, |(_, at)| Caret {
            at,
            line: self.caret_line(at, Some(c.line)),
        })
    }

    /// The caret moved by a word: right to the end of the next word, left to the start of the
    /// one before, as a text field moves. A word is letters, digits and `_`, as a double click
    /// finds one.
    pub fn caret_word(&self, c: Caret, right: bool) -> Caret {
        let step = |at: usize| {
            if right {
                self.char_after(at)
            } else {
                self.char_before(at)
            }
        };
        let mut at = c.at;
        while let Some((_, next)) = step(at).filter(|(ch, _)| !is_word(*ch)) {
            at = next;
        }
        while let Some((_, next)) = step(at).filter(|(ch, _)| is_word(*ch)) {
            at = next;
        }
        Caret {
            at,
            line: self.caret_line(at, Some(c.line)),
        }
    }

    /// The caret moved a line up or down, as near `x` as that line has a place, past rules.
    /// From the first line up, it goes to the start; from the last down, to the end.
    pub fn caret_vertical(&self, c: Caret, down: bool, x: f32, fonts: &mut Fonts) -> Caret {
        let mut i = c.line;
        loop {
            let next = if down {
                i.checked_add(1).filter(|&n| n < self.lines.len())
            } else {
                i.checked_sub(1)
            };
            let Some(n) = next else {
                return if down {
                    self.line_end(c.line)
                } else {
                    self.line_start(0)
                };
            };
            i = n;
            if self.lines[i].mark != Mark::Rule {
                break;
            }
        }
        Caret {
            at: Self::along(&self.lines[i], x, fonts, true),
            line: i,
        }
    }

    /// The caret at the start of a line as it's shown: Home.
    pub fn line_start(&self, line: usize) -> Caret {
        let line = self.caret_line(self.lines.get(line).map_or(0, |l| l.at), Some(line));
        Caret {
            at: self.lines.get(line).map_or(0, |l| l.at),
            line,
        }
    }

    /// The caret at the end of a line as it's shown, before its break: End.
    pub fn line_end(&self, line: usize) -> Caret {
        match self.lines.get(line) {
            Some(l) => Caret {
                at: l.at + l.len(),
                line,
            },
            None => Caret {
                at: self.total,
                line: self.caret_line(self.total, None),
            },
        }
    }

    /// A line's text for a screen reader, with a space between table cells that have none, and
    /// where a caret at `at` and the selection's other end (see `CaretMode::other_end`) fall in
    /// it, as bytes. An offset before the line is its start, and one after it its end.
    pub fn line_for_reading(
        &self,
        line: usize,
        at: usize,
        other: Option<usize>,
    ) -> (String, usize, usize) {
        let Some(l) = self.lines.get(line) else {
            return (String::new(), 0, 0);
        };
        let mut text = String::new();
        // Where each piece starts among the offsets and in the text, and how long it is.
        let mut places: Vec<(usize, usize, usize)> = Vec::new();
        let mut start = l.at;
        for (k, p) in l.pieces.iter().enumerate() {
            if k > 0
                && p.col != l.pieces[k - 1].col
                && !text.ends_with(char::is_whitespace)
                && !text.is_empty()
            {
                text.push(' ');
            }
            places.push((start, text.len(), p.text.len()));
            text.push_str(&p.text);
            start += p.text.len();
        }
        let end = start;
        let place = |off: usize| -> usize {
            if off <= l.at {
                return 0;
            }
            if off >= end {
                return text.len();
            }
            // Between two cells, it's at the end of the first.
            let &(from, to, _) = places
                .iter()
                .find(|(from, _, len)| off <= from + len)
                .unwrap_or(&(l.at, 0, 0));
            to + off.saturating_sub(from)
        };
        let caret = place(at);
        let caret = floor_char(&text, caret);
        let anchor = other.map_or(caret, |o| floor_char(&text, place(o)));
        (text, caret, anchor)
    }

    /// The text between two offsets, as copying gives it.
    pub fn text(&self, from: usize, to: usize) -> String {
        let (from, to) = (from.min(to), from.max(to));
        let mut out = String::new();
        if from == to {
            return out;
        }
        // The part of a piece that's selected. A selection kept from another width can land
        // inside a character in a table, whose cells wrap differently, so it's cut at whole ones.
        fn part(p: &Piece, at: usize, from: usize, to: usize) -> &str {
            let (a, b) = (from.max(at), to.min(at + p.text.len()));
            if a < b {
                &p.text[floor_char(&p.text, a - at)..floor_char(&p.text, b - at)]
            } else {
                ""
            }
        }
        let mut i = self.line_of(from);
        while let Some(line) = self.lines.get(i).filter(|l| l.at <= to) {
            // A table row is all its lines up to its break, each cell's lines in turn, with tabs
            // between the cells.
            let last = if matches!(line.mark, Mark::Table { .. }) {
                (i..self.lines.len())
                    .find(|&k| self.lines[k].end != End::Wrap)
                    .unwrap_or(self.lines.len() - 1)
            } else {
                i
            };
            let cols = match line.mark {
                Mark::Table { cols, .. } => cols as usize,
                _ => 1,
            };
            let mut cells = vec![String::new(); cols.max(1)];
            let mut at = line.at;
            for l in &self.lines[i..=last] {
                at = l.at;
                for p in &l.pieces {
                    if let Some(cell) = cells.get_mut(p.col as usize) {
                        cell.push_str(part(p, at, from, to));
                    }
                    at += p.text.len();
                }
            }
            // A whole row copies every cell, empty ones too; part of one, the cells it touched.
            // A row of empty cells right where the selection ends wasn't reached by it.
            let whole = from <= line.at && at <= to && line.at < to;
            let touched = cells
                .iter()
                .position(|c| !c.is_empty())
                .zip(cells.iter().rposition(|c| !c.is_empty()));
            match (whole, touched) {
                (true, _) => out.push_str(&cells.join("\t")),
                (false, Some((a, b))) => out.push_str(&cells[a..=b].join("\t")),
                (false, None) => {}
            }
            let end = self.lines[last].end;
            if end.units() > 0 && from <= at && at < to {
                out.push_str(end.text());
            }
            i = last + 1;
        }
        out
    }
}

/// Caret mode's caret: an offset among the text's (see `Layout::text`), and the line it's drawn
/// on, as the end of a wrapped line and the start of the next are the same offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caret {
    pub at: usize,
    pub line: usize,
}

/// What a word is made of, to the caret and a double click.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The last character boundary at or before `i`.
fn floor_char(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Where each character of a piece starts, from the piece's left, as (byte, x), ending with
/// where it ends. A file's own text goes by columns, as it's laid out, with a tab reaching to the
/// next stop; everything else by each character's width.
fn stops(p: &Piece, fonts: &mut Fonts) -> Vec<(usize, f32)> {
    let t = fonts.get(p.face);
    let advance = if p.tabbed {
        t.measure("0").max(1.0)
    } else {
        0.0
    };
    let (mut x, mut used) = (0.0, 0);
    let mut buf = [0u8; 4];
    let mut out = Vec::with_capacity(p.text.len() + 1);
    for (i, c) in p.text.char_indices() {
        out.push((i, x));
        if p.tabbed {
            let n = if c == '\t' {
                tab_columns(used)
            } else {
                columns(c)
            };
            x += n as f32 * advance;
            used += n;
        } else {
            x += t.measure(c.encode_utf8(&mut buf));
            used += columns(c);
        }
    }
    out.push((p.text.len(), x));
    out
}

/// How many columns a character takes in a monospaced font: two for the wide characters of East
/// Asian scripts and emoji, none for marks that sit on the one before.
fn columns(c: char) -> usize {
    let u = c as u32;
    if ('\u{300}'..='\u{36f}').contains(&c) || matches!(u, 0x200b..=0x200f | 0xfe00..=0xfe0f) {
        0
    } else if matches!(u, 0x1100..=0x115f | 0x2e80..=0x303e | 0x3041..=0x33ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xa000..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff | 0xfe30..=0xfe4f | 0xff00..=0xff60 | 0xffe0..=0xffe6 | 0x1f300..=0x1f64f | 0x1f900..=0x1f9ff | 0x20000..=0x3fffd)
    {
        2
    } else {
        1
    }
}

/// How many columns a tab takes, `used` columns into a piece.
fn tab_columns(used: usize) -> usize {
    TAB - used % TAB
}

/// Splits a line of text into pieces no wider than `fit` columns. A tab stays a tab, so it
/// copies as one, and reaches to the next stop; one that doesn't fit starts the next piece.
fn wrap_columns(line: &str, fit: usize) -> Vec<String> {
    let fit = fit.max(1);
    let mut out = vec![String::new()];
    let mut used = 0;
    for c in line.chars() {
        let w = if c == '\t' {
            tab_columns(used)
        } else {
            columns(c)
        };
        let (w, wrapped) = if used + w > fit && used > 0 {
            (if c == '\t' { TAB } else { w }, true)
        } else {
            (w, false)
        };
        if wrapped {
            out.push(String::new());
            used = 0;
        }
        if let Some(s) = out.last_mut() {
            s.push(c);
        }
        used += w;
    }
    out
}

/// Lays `doc` out for a window `width` pixels wide.
pub fn lay_out(doc: &Doc, width: i32, fonts: &mut Fonts) -> Layout {
    let pad = fonts.px(spacing::DOC_MARGIN);
    let indent_w = fonts.px(spacing::DOC_INDENT);
    let quote_w = fonts.px(spacing::DOC_QUOTE);
    let gap = fonts.body.line_height() as i32;
    let mut out = Layout {
        width,
        generation: fonts.generation(),
        height: 0,
        lines: Vec::new(),
        total: 0,
        code: Vec::new(),
        colours: RefCell::default(),
    };
    let mut y = fonts.px(spacing::SPACE_16);
    let mut i = 0;
    while let Some(block) = doc.blocks.get(i) {
        let left = pad + block.indent as i32 * indent_w + block.quote as i32 * quote_w;
        let right = (width - pad).max(left + 1);
        // Space above, by what the block is and what came before.
        let before = match (&block.kind, i) {
            (_, 0) => 0,
            (Kind::Heading(_), _) => gap,
            (Kind::Item(_), _) if matches!(doc.blocks[i - 1].kind, Kind::Item(_)) => gap / 5,
            _ => gap * 3 / 5,
        };
        y += before;
        i += 1;
        match &block.kind {
            Kind::Plain | Kind::Code(_) => {
                let code = matches!(block.kind, Kind::Code(_));
                let lang = match block.kind {
                    Kind::Code(lang) => lang,
                    _ => doc.lang,
                };
                let inset = if code { fonts.px(spacing::SPACE_10) } else { 0 };
                let mono = &mut fonts.mono;
                let advance = mono.measure("0").max(1.0);
                let fit = ((right - left - inset * 2) as f32 / advance)
                    .floor()
                    .max(1.0) as usize;
                let (h, ascent) = (mono.line_height().ceil() as i32, mono.ascent.round() as i32);
                let text: String = block.spans.iter().map(|s| s.text.as_str()).collect();
                if code {
                    y += inset / 2;
                }
                let first = out.lines.len();
                let ended = text.ends_with('\n');
                // Text that isn't really in its language, with more than one character in a
                // hundred not UTF-8 at all, stays plain.
                let lang = lang.filter(|_| text.matches('\u{fffd}').count() * 100 <= text.len());
                let mut starts = Vec::new();
                for source in text.strip_suffix('\n').unwrap_or(&text).split('\n') {
                    if lang.is_some() {
                        starts.push(out.lines.len() as u32);
                    }
                    let pieces = wrap_columns(source, fit);
                    let n = pieces.len();
                    for (k, piece) in pieces.into_iter().enumerate() {
                        let mark = if code {
                            Mark::Code(left, right)
                        } else {
                            Mark::None
                        };
                        let end = if k + 1 < n { End::Wrap } else { End::Break };
                        out.lines.push(Line {
                            y,
                            h,
                            baseline: ascent,
                            quote: block.quote,
                            mark,
                            marker: None,
                            pieces: vec![Piece {
                                x: (left + inset) as f32,
                                face: Face::Mono,
                                style: doc::CODE,
                                text: piece,
                                col: 0,
                                tabbed: true,
                            }],
                            at: 0,
                            end,
                        });
                        y += h;
                    }
                }
                if let Some(lang) = lang {
                    out.code.push(CodeRun {
                        lang,
                        first,
                        end: out.lines.len(),
                        starts,
                    });
                }
                // A file with no line break at its end copies without one, and a code block is
                // set apart from what follows.
                let made = out.lines.len() > first;
                if made && let Some(last) = out.lines.last_mut() {
                    last.end = if code {
                        End::Para
                    } else if ended {
                        End::Break
                    } else {
                        End::Wrap
                    };
                }
                // The box reaches a little above and below its text.
                if code && out.lines.len() > first {
                    out.lines[first].y -= inset / 2;
                    out.lines[first].h += inset / 2;
                    out.lines[first].baseline += inset / 2;
                    if let Some(last) = out.lines.last_mut() {
                        last.h += inset / 2;
                    }
                    y += inset / 2;
                }
            }
            Kind::Rule => {
                let h = gap;
                out.lines.push(Line {
                    y,
                    h,
                    baseline: 0,
                    quote: block.quote,
                    mark: Mark::Rule,
                    marker: None,
                    pieces: Vec::new(),
                    at: 0,
                    end: End::Wrap,
                });
                y += h;
            }
            Kind::Paragraph | Kind::Heading(_) | Kind::Item(_) => {
                y = flow(block, left, right, y, fonts, &mut out.lines);
            }
            Kind::Cell { .. } => {
                let cells = 1 + doc.blocks[i..]
                    .iter()
                    .take_while(
                        |b| matches!(b.kind, Kind::Cell { starts, .. } if starts != Starts::Table),
                    )
                    .count();
                y = table(
                    &doc.blocks[i - 1..i - 1 + cells],
                    left,
                    right,
                    y,
                    fonts,
                    &mut out.lines,
                );
                i += cells - 1;
            }
        }
    }
    out.height = y + fonts.px(spacing::SPACE_24);
    // Nothing comes after the last line to be set apart from.
    if let Some(last) = out.lines.last_mut().filter(|l| l.end == End::Para) {
        last.end = End::Break;
    }
    let mut at = 0;
    for line in &mut out.lines {
        line.at = at;
        at += line.len() + line.end.units();
    }
    out.total = at;
    out
}

/// The face for words in a style, in a block of this kind.
fn face_for(kind: &Kind, style: u8) -> Face {
    if style & doc::CODE != 0 {
        return Face::Mono;
    }
    match kind {
        Kind::Heading(level @ 1..=3) => Face::Heading(level - 1),
        Kind::Heading(_) => Face::Bold,
        _ if style & doc::BOLD != 0 => Face::Bold,
        _ if style & doc::ITALIC != 0 => Face::Italic,
        _ => Face::Body,
    }
}

/// Words, each with the space after it, or a line break on its own.
fn words(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        if let Some(after) = rest.strip_prefix('\n') {
            rest = after;
            return Some("\n");
        }
        let word_end = rest.find([' ', '\n']).unwrap_or(rest.len());
        let space_end = word_end + rest[word_end..].bytes().take_while(|&b| b == b' ').count();
        let (word, after) = rest.split_at(space_end);
        rest = after;
        Some(word)
    })
}

/// Lays out a block of running words from `y`, returning where the next block starts.
fn flow(
    block: &Block,
    left: i32,
    right: i32,
    mut y: i32,
    fonts: &mut Fonts,
    lines: &mut Vec<Line>,
) -> i32 {
    let first = lines.len();
    let mut line: Vec<Piece> = Vec::new();
    let mut x = left as f32;
    let marker = match &block.kind {
        Kind::Item(marker) => {
            let face = fonts.get(Face::Body);
            let w = face.measure(marker);
            Some((
                left as f32 - w - fonts.px(spacing::SPACE_8) as f32,
                marker.clone(),
            ))
        }
        _ => None,
    };
    let mut marker = marker;
    let finish = |line: &mut Vec<Piece>,
                  y: &mut i32,
                  fonts: &mut Fonts,
                  marker: &mut Option<(f32, String)>,
                  lines: &mut Vec<Line>,
                  end: End| {
        let faces: Vec<Face> = if line.is_empty() {
            vec![face_for(&block.kind, 0)]
        } else {
            line.iter().map(|p| p.face).collect()
        };
        let h = faces
            .iter()
            .map(|&f| fonts.get(f).line_height())
            .fold(0.0, f32::max)
            .ceil() as i32;
        let ascent = faces
            .iter()
            .map(|&f| fonts.get(f).ascent)
            .fold(0.0, f32::max)
            .round() as i32;
        lines.push(Line {
            y: *y,
            h,
            baseline: ascent,
            quote: block.quote,
            mark: Mark::None,
            marker: marker.take(),
            pieces: std::mem::take(line),
            at: 0,
            end,
        });
        *y += h;
    };
    for span in &block.spans {
        let face = face_for(&block.kind, span.style);
        for word in words(&span.text) {
            if word == "\n" {
                finish(&mut line, &mut y, fonts, &mut marker, lines, End::Break);
                x = left as f32;
                continue;
            }
            let t = fonts.get(face);
            let w = t.measure(word);
            let ink = t.measure(word.trim_end_matches(' '));
            if x + ink > right as f32 && x > left as f32 {
                finish(&mut line, &mut y, fonts, &mut marker, lines, End::Wrap);
                x = left as f32;
            }
            // A word longer than the whole line is broken wherever it has to be. Characters are
            // measured one at a time, as measuring each longer start of a long word would take
            // as long as the square of its length.
            if ink > (right - left) as f32 {
                let (mut part, mut part_w) = (String::new(), 0.0);
                let mut buf = [0u8; 4];
                for c in word.chars() {
                    let cw = fonts.get(face).measure(c.encode_utf8(&mut buf));
                    if x + part_w + cw > right as f32 && !part.is_empty() {
                        line.push(Piece {
                            x,
                            face,
                            style: span.style,
                            text: std::mem::take(&mut part),
                            col: 0,
                            tabbed: false,
                        });
                        finish(&mut line, &mut y, fonts, &mut marker, lines, End::Wrap);
                        x = left as f32;
                        part_w = 0.0;
                    }
                    part.push(c);
                    part_w += cw;
                }
                line.push(Piece {
                    x,
                    face,
                    style: span.style,
                    text: part,
                    col: 0,
                    tabbed: false,
                });
                x += part_w;
                continue;
            }
            // Joined to the piece before when it looks the same, so a line is drawn in a few goes.
            match line.last_mut() {
                Some(last) if last.face == face && last.style == span.style => {
                    last.text.push_str(word)
                }
                _ => line.push(Piece {
                    x,
                    face,
                    style: span.style,
                    text: word.to_string(),
                    col: 0,
                    tabbed: false,
                }),
            }
            x += w;
        }
    }
    // An item with nothing in it still shows its bullet.
    let end = if matches!(block.kind, Kind::Item(_)) {
        End::Break
    } else {
        End::Para
    };
    if !line.is_empty() || marker.is_some() {
        finish(&mut line, &mut y, fonts, &mut marker, lines, end);
    } else if lines.len() > first
        && let Some(last) = lines.last_mut()
    {
        // A paragraph that ends with a line break.
        last.end = end;
    }
    y
}

/// Lays out a table's cells from `y`, returning where the next block starts. Its columns are as
/// wide as their words when there's room, and share what room there is when there isn't.
fn table(
    cells: &[Block],
    left: i32,
    right: i32,
    mut y: i32,
    fonts: &mut Fonts,
    lines: &mut Vec<Line>,
) -> i32 {
    let (pad, vpad) = (fonts.px(spacing::SPACE_10), fonts.px(spacing::SPACE_6));
    let mut rows: Vec<Vec<Cow<Block>>> = Vec::new();
    for cell in cells {
        if rows.is_empty()
            || matches!(
                cell.kind,
                Kind::Cell {
                    starts: Starts::Row,
                    ..
                }
            )
        {
            rows.push(Vec::new());
        }
        // The header's words are bold.
        let cell = if rows.len() == 1 {
            let mut bold = cell.clone();
            bold.spans.iter_mut().for_each(|s| s.style |= doc::BOLD);
            Cow::Owned(bold)
        } else {
            Cow::Borrowed(cell)
        };
        if let Some(row) = rows.last_mut() {
            row.push(cell);
        }
    }
    let quote = cells.first().map_or(0, |c| c.quote);
    // How wide each column's words are all on one line, and its longest word.
    let count = rows.iter().map(Vec::len).max().unwrap_or(0);
    let (mut natural, mut longest) = (vec![0; count], vec![0; count]);
    for row in &rows {
        for (c, cell) in row.iter().enumerate() {
            let (w, word) = measure_cell(cell, fonts);
            natural[c] = natural[c].max(w + pad * 2);
            longest[c] = longest[c].max(word + pad * 2);
        }
    }
    let widths = share(&natural, &longest, right - left);
    let table_right = left + widths.iter().sum::<i32>();
    for (r, row) in rows.iter().enumerate() {
        // Each cell's lines, side by side: a row's nth line is every cell's nth line.
        let mut merged: Vec<Line> = Vec::new();
        let mut x = left;
        for (c, (cell, &w)) in row.iter().zip(&widths).enumerate() {
            // A column narrower than its padding gives up some of it, so its words stay inside.
            let inset = pad.min(w / 4);
            let (from, to) = (x + inset, (x + w - inset).max(x + inset + 1));
            x += w;
            let mut own = Vec::new();
            flow(cell, from, to, 0, fonts, &mut own);
            own.iter_mut()
                .flat_map(|l| l.pieces.iter_mut())
                .for_each(|p| p.col = c as u16);
            for (k, mut line) in own.into_iter().enumerate() {
                let shift = match cell.kind {
                    Kind::Cell {
                        align: Align::Left, ..
                    } => 0.0,
                    Kind::Cell { align, .. } => {
                        let ink = line
                            .pieces
                            .iter()
                            .map(|p| p.x + fonts.get(p.face).measure(p.text.trim_end_matches(' ')))
                            .fold(from as f32, f32::max);
                        let spare = (to as f32 - ink).max(0.0);
                        if align == Align::Center {
                            (spare / 2.0).floor()
                        } else {
                            spare
                        }
                    }
                    _ => 0.0,
                };
                line.pieces.iter_mut().for_each(|p| p.x += shift);
                match merged.get_mut(k) {
                    Some(m) => {
                        m.h = m.h.max(line.h);
                        m.baseline = m.baseline.max(line.baseline);
                        m.pieces.append(&mut line.pieces);
                    }
                    None => merged.push(line),
                }
            }
        }
        // A row of empty cells is still a row.
        if merged.is_empty() {
            let t = fonts.get(Face::Body);
            merged.push(Line {
                y: 0,
                h: t.line_height().ceil() as i32,
                baseline: t.ascent.round() as i32,
                quote,
                mark: Mark::None,
                marker: None,
                pieces: Vec::new(),
                at: 0,
                end: End::Wrap,
            });
        }
        let last = merged.len() - 1;
        for (k, mut line) in merged.into_iter().enumerate() {
            // The row's padding goes to its first and last lines, as a code block's does.
            if k == 0 {
                line.h += vpad;
                line.baseline += vpad;
            }
            if k == last {
                line.h += vpad;
            }
            line.y = y;
            line.quote = quote;
            line.mark = Mark::Table {
                left,
                right: table_right,
                wash: r == 0,
                above: r == 0 && k == 0,
                below: k == last,
                cols: count as u16,
            };
            // A row copies as one line, its cells apart by tabs, and the table as a paragraph.
            line.end = match (k == last, r + 1 == rows.len()) {
                (false, _) => End::Wrap,
                (true, false) => End::Break,
                (true, true) => End::Para,
            };
            y += line.h;
            lines.push(line);
        }
    }
    y
}

/// How wide a cell's words are on one line, and its widest word, in pixels.
fn measure_cell(cell: &Block, fonts: &mut Fonts) -> (i32, i32) {
    let (mut line, mut widest, mut word_most) = (0.0f32, 0.0f32, 0.0f32);
    for span in &cell.spans {
        let t = fonts.get(face_for(&cell.kind, span.style));
        for word in words(&span.text) {
            if word == "\n" {
                line = 0.0;
                continue;
            }
            let ink = t.measure(word.trim_end_matches(' '));
            widest = widest.max(line + ink);
            word_most = word_most.max(ink);
            line += t.measure(word);
        }
    }
    (widest.ceil() as i32, word_most.ceil() as i32)
}

/// Columns' widths in `room`: as wide as their words when they all fit. Otherwise each keeps its
/// longest word whole and the rest of the room goes to the columns that wanted more, by how much
/// more. If even the longest words don't fit, every column gives up room alike, and words break.
fn share(natural: &[i32], longest: &[i32], room: i32) -> Vec<i32> {
    let room = room.max(natural.len() as i32);
    let want: i64 = natural.iter().map(|&w| w as i64).sum();
    if want <= room as i64 {
        return natural.to_vec();
    }
    let least: Vec<i64> = natural
        .iter()
        .zip(longest)
        .map(|(&n, &l)| l.min(n).max(1) as i64)
        .collect();
    let floor: i64 = least.iter().sum();
    if floor >= room as i64 {
        return least
            .iter()
            .map(|&l| (l * room as i64 / floor).max(1) as i32)
            .collect();
    }
    let (spare, extra) = (room as i64 - floor, want - floor);
    natural
        .iter()
        .zip(&least)
        .map(|(&n, &l)| (l + (n as i64 - l) * spare / extra.max(1)) as i32)
        .collect()
}

/// What the document is drawn with.
#[derive(Clone, Copy)]
pub struct Ink {
    pub text: u32,
    pub muted: u32,
    pub link: u32,
    pub code: u32,
    pub rule: u32,
    pub selection: u32,
    pub on_selection: u32,
    /// Code's comments, strings, keywords and numbers.
    pub syntax: [u32; 4],
}

impl Ink {
    fn token(&self, tok: Tok) -> u32 {
        self.syntax[match tok {
            Tok::Comment => 0,
            Tok::String => 1,
            Tok::Keyword => 2,
            Tok::Number => 3,
        }]
    }
}

/// Draws the lines in view, `scroll` pixels down, inside `area`. `selected` is a range of
/// offsets, drawn in the selection's colours, and `caret` caret mode's caret.
#[allow(clippy::too_many_arguments)]
pub fn paint(
    c: &mut Canvas,
    area: Rect,
    scroll: i32,
    layout: &Layout,
    fonts: &mut Fonts,
    ink: Ink,
    selected: Option<(usize, usize)>,
    caret: Option<Caret>,
) {
    let selected = selected.filter(|(a, b)| a < b);
    let bar = fonts.px(size::QUOTE_BAR).max(1);
    let pad = fonts.px(spacing::DOC_MARGIN);
    let quote_w = fonts.px(spacing::DOC_QUOTE);
    let top = area.y - scroll;
    let first = layout.line_at(scroll);
    let mut colours = layout.colours.borrow_mut();
    for (li, line) in layout.lines.iter().enumerate().skip(first) {
        let y = top + line.y;
        if y >= area.bottom() {
            break;
        }
        match line.mark {
            Mark::Rule => c.fill(
                Rect::new(
                    area.x + pad,
                    y + line.h / 2,
                    area.w - pad * 2,
                    fonts.px(size::RULE).max(1),
                ),
                ink.rule,
            ),
            Mark::Code(l, r) => c.fill(Rect::new(area.x + l, y, r - l, line.h), ink.code),
            Mark::Table {
                left,
                right,
                wash,
                above,
                below,
                ..
            } => {
                let (x, w, thin) = (area.x + left, right - left, fonts.px(size::RULE).max(1));
                if wash {
                    c.fill(Rect::new(x, y, w, line.h), ink.code);
                }
                if above {
                    c.fill(Rect::new(x, y, w, thin), ink.rule);
                }
                if below {
                    c.fill(Rect::new(x, y + line.h - thin, w, thin), ink.rule);
                }
            }
            Mark::None => {}
        }
        for q in 0..line.quote as i32 {
            c.fill(
                Rect::new(area.x + pad + q * quote_w, y, bar, line.h),
                ink.rule,
            );
        }
        let baseline = y + line.baseline;
        if let Some((x, marker)) = &line.marker {
            fonts
                .get(Face::Body)
                .draw_str(c, marker, area.x as f32 + x, baseline, ink.muted);
        }
        let mut at = line.at;
        let mut ends_at = area.x as f32 + line.pieces.first().map_or(pad as f32, |p| p.x);
        // Code's coloured runs, and where this line starts in its source line.
        let toks = if layout.code.is_empty() {
            None
        } else {
            layout.colours(li, &mut colours)
        };
        for piece in &line.pieces {
            let color = if piece.style & doc::LINK != 0 {
                ink.link
            } else if line.quote > 0 {
                ink.muted
            } else {
                ink.text
            };
            let x = area.x as f32 + piece.x;
            // The part of it that's selected, by its bytes.
            let start = at;
            at += piece.text.len();
            let picked = selected
                .map(|(a, b)| (a.max(start).min(at) - start, b.min(at).max(start) - start))
                .filter(|(a, b)| a < b);
            // The coloured runs over this piece, and where it starts among their bytes.
            let from = toks.map_or(0, |(_, along)| along + start - line.at);
            let spans = toks.map_or(&[][..], |(spans, _)| {
                let (a, b) = (
                    spans.partition_point(|s| s.to as usize <= from),
                    spans.partition_point(|s| (s.from as usize) < from + piece.text.len()),
                );
                &spans[a..b.max(a)]
            });
            if picked.is_some() || (piece.tabbed && piece.text.contains('\t')) || !spans.is_empty()
            {
                // Before the code box below: the box goes under the selection.
                let t = fonts.get(piece.face);
                let among = !matches!(line.mark, Mark::Code(..))
                    && (matches!(line.mark, Mark::Table { .. }) || line.pieces.len() > 1);
                if piece.style & doc::CODE != 0 && among && piece.face == Face::Mono {
                    let w = t.measure(piece.text.trim_end_matches(' ')).ceil() as i32;
                    let h = t.line_height().ceil() as i32;
                    let fill = if matches!(line.mark, Mark::Table { wash: true, .. }) {
                        ink.rule
                    } else {
                        ink.code
                    };
                    c.rrect(
                        Rect::new(
                            x as i32 - 3,
                            baseline - t.ascent.round() as i32 - 1,
                            w + 6,
                            h + 2,
                        ),
                        4,
                        fill,
                    );
                }
                let stops = stops(piece, fonts);
                ends_at = x + stops.last().map_or(0.0, |s| s.1);
                let x_of = |byte: usize| stops.iter().find(|s| s.0 == byte).map_or(0.0, |s| s.1);
                if let Some((a, b)) = picked {
                    let (l, r) = (x + x_of(a), x + x_of(b));
                    c.fill(
                        Rect::new(l.floor() as i32, y, (r.ceil() - l.floor()) as i32, line.h),
                        ink.selection,
                    );
                }
                // Drawn in runs, each where it starts.
                let t = fonts.get(piece.face);
                piece_runs(piece, picked, spans, from, &ink, color, |a, b, colour| {
                    let ax = stops[stops.partition_point(|s| s.0 < a)].1;
                    t.draw_str(c, &piece.text[a..b], x + ax, baseline, colour);
                });
                if piece.style & (doc::STRUCK | doc::LINK) != 0 {
                    let w = t.measure(piece.text.trim_end_matches(' ')).ceil() as i32;
                    let at = if piece.style & doc::STRUCK != 0 {
                        baseline - (t.ascent * 0.3).round() as i32
                    } else {
                        baseline + 2
                    };
                    c.fill(Rect::new(x as i32, at, w, 1), color);
                }
                continue;
            }
            let t = fonts.get(piece.face);
            // Code among words gets a little box of its own, as does code in a table cell, whose
            // line holds the other cells' words too.
            let among = match line.mark {
                Mark::Code(..) => false,
                Mark::Table { .. } => true,
                _ => line.pieces.len() > 1,
            };
            if piece.style & doc::CODE != 0 && among && piece.face == Face::Mono {
                let w = t.measure(piece.text.trim_end_matches(' ')).ceil() as i32;
                let h = t.line_height().ceil() as i32;
                // On the header's wash, which is the code colour already, it takes the rules' colour.
                let fill = if matches!(line.mark, Mark::Table { wash: true, .. }) {
                    ink.rule
                } else {
                    ink.code
                };
                c.rrect(
                    Rect::new(
                        x as i32 - 3,
                        baseline - t.ascent.round() as i32 - 1,
                        w + 6,
                        h + 2,
                    ),
                    4,
                    fill,
                );
            }
            t.draw_str(c, &piece.text, x, baseline, color);
            if selected.is_some() {
                ends_at = x + t.measure(&piece.text);
            }
            if piece.style & (doc::STRUCK | doc::LINK) != 0 {
                let w = t.measure(piece.text.trim_end_matches(' ')).ceil() as i32;
                let at = if piece.style & doc::STRUCK != 0 {
                    baseline - (t.ascent * 0.3).round() as i32
                } else {
                    baseline + 2
                };
                c.fill(Rect::new(x as i32, at, w, 1), color);
            }
        }
        // A selected line break shows as a little of the selection past the line's end, so a
        // selected empty line shows too.
        if let Some((a, b)) = selected
            && line.end.units() > 0
            && a <= at
            && at < b
        {
            c.fill(
                Rect::new(
                    ends_at.floor() as i32,
                    y,
                    fonts.px(size::LINE_END_MARK).max(2),
                    line.h,
                ),
                ink.selection,
            );
        }
    }
    if let Some(at) = caret {
        paint_caret(c, area, scroll, layout, fonts, ink, selected, at);
    }
    // Where in the document this is, when there's more of it than fits.
    if layout.height > area.h && area.h > 0 {
        let track = area.h - fonts.px(spacing::SPACE_8);
        let thumb = ((area.h as f64 / layout.height as f64) * track as f64)
            .max(fonts.px(size::SCROLL_THUMB_MIN) as f64) as i32;
        let along = scroll as f64 / (layout.height - area.h).max(1) as f64;
        let y = area.y
            + fonts.px(spacing::SPACE_4)
            + ((track - thumb) as f64 * along.clamp(0.0, 1.0)) as i32;
        let w = fonts.px(size::DOC_SCROLLBAR).max(2);
        c.rrect(
            Rect::new(area.right() - w - fonts.px(spacing::SPACE_3), y, w, thumb),
            w / 2,
            ink.rule,
        );
    }
}

/// The runs a piece is drawn in, as (from, to, colour) by its bytes: split at its tabs (which
/// are left out, as they're only room), at the selection's ends (`picked`) and at the ends of
/// code's coloured runs (`spans`, by bytes from `from` before the piece). Selected text is in
/// the selection's text colour whatever it is; the rest in its token's colour, or `color`.
fn piece_runs(
    piece: &Piece,
    picked: Option<(usize, usize)>,
    spans: &[Span],
    from: usize,
    ink: &Ink,
    color: u32,
    mut draw: impl FnMut(usize, usize, u32),
) {
    let text = piece.text.as_str();
    let mut run = 0;
    let mut cuts = spans
        .iter()
        .flat_map(|s| [s.from as usize, s.to as usize])
        .map(|b| b.saturating_sub(from))
        .filter(|&b| b > 0)
        .peekable();
    let tok_at = |b: usize| {
        spans
            .iter()
            .find(|s| (s.from as usize) <= from + b && from + b < s.to as usize)
            .map(|s| s.tok)
    };
    let mut prev = 0;
    for byte in text
        .char_indices()
        .map(|(i, _)| i)
        .skip(1)
        .chain(std::iter::once(text.len()))
    {
        let tab = piece.tabbed && &text[prev..byte] == "\t";
        let mut edge = picked.is_some_and(|(a, b)| byte == a || byte == b);
        while cuts.peek().is_some_and(|&b| b <= byte) {
            edge |= cuts.next() == Some(byte);
        }
        if tab || edge || byte == text.len() {
            let to = if tab { prev } else { byte };
            if run < to {
                let inside = picked.is_some_and(|(a, b)| run >= a && to <= b);
                draw(
                    run,
                    to,
                    if inside {
                        ink.on_selection
                    } else {
                        tok_at(run).map_or(color, |tok| ink.token(tok))
                    },
                );
            }
            run = byte;
        }
        prev = byte;
    }
}

/// The caret: a bar as tall as the text where it is, in the text's colour on the background and
/// in the selection's text colour on the selection. At an edge of the selection it's half in
/// each, so each half stands out from what it's on (see the `doc-caret` token).
#[allow(clippy::too_many_arguments)]
fn paint_caret(
    c: &mut Canvas,
    area: Rect,
    scroll: i32,
    layout: &Layout,
    fonts: &mut Fonts,
    ink: Ink,
    selected: Option<(usize, usize)>,
    caret: Caret,
) {
    let Some(line) = layout.lines.get(caret.line) else {
        return;
    };
    let (x, face) = layout.caret_x(caret, fonts);
    let t = fonts.get(face);
    let y = area.y - scroll + line.y;
    let top = (y + line.baseline - t.ascent.round() as i32).max(y);
    let h = (t.line_height().ceil() as i32).min(y + line.h - top);
    let w = fonts.px(size::DOC_CARET).max(2);
    let x = (area.x as f32 + x).round() as i32;
    // Whether the selection is drawn just left of it on this line, and just right of it: a
    // character, or the mark past the line's end for its break.
    let end = line.at + line.len();
    let (at, sel) = (caret.at, selected.filter(|(a, b)| a < b));
    let on_left = sel.is_some_and(|(a, b)| a < at && at <= b && at > line.at);
    let on_right =
        sel.is_some_and(|(a, b)| a <= at && at < b && (at < end || line.end.units() > 0));
    let (left, right) = (
        Rect::new(x - w / 2, top, w / 2, h),
        Rect::new(x, top, w - w / 2, h),
    );
    let colour = |selected: bool| if selected { ink.on_selection } else { ink.text };
    c.fill(left, colour(on_left));
    c.fill(right, colour(on_right));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_wraps_by_columns_with_wide_characters_and_tabs() {
        assert_eq!(wrap_columns("abcdefg", 3), ["abc", "def", "g"]);
        assert_eq!(wrap_columns("", 3), [""], "an empty line is still a line");
        assert_eq!(
            wrap_columns("a\tb", 8),
            ["a\tb"],
            "a tab stays a tab, and takes it to the next stop"
        );
        assert_eq!(
            wrap_columns("abcdef\tg", 7),
            ["abcdef", "\tg"],
            "a tab that doesn't fit starts the next piece"
        );
        assert_eq!(
            wrap_columns("日本語", 4),
            ["日本", "語"],
            "two columns each"
        );
        assert_eq!(
            wrap_columns("e\u{301}x", 2),
            ["e\u{301}x"],
            "a mark takes no room of its own"
        );
        assert_eq!(
            wrap_columns("ab", 0),
            ["a", "b"],
            "a window too narrow still shows something"
        );
    }

    #[test]
    fn documents_are_in_the_interface_font_throughout() {
        // Body text is in the interface's font, so bold, italic and headings are too.
        assert!(
            Role::ALL
                .iter()
                .all(|r| r.pattern().starts_with(text::UI_FONT)),
            "{:?}",
            Role::ALL.map(Role::pattern)
        );
    }

    fn fonts() -> Option<Fonts> {
        let (path, index) = text::fc_match("sans")?;
        let mut ui = Text::new(14.0, true);
        ui.add_font(&path, index);
        Some(Fonts::new(&ui, 1.0, false, None))
    }

    #[test]
    fn a_word_longer_than_the_line_is_broken_to_fit() {
        let Some(mut fonts) = fonts() else { return };
        let doc = doc::markdown(&format!("{}\n", "a".repeat(5000)), false);
        let width = 400;
        let layout = lay_out(&doc, width, &mut fonts);
        assert!(layout.lines.len() > 5, "broken over lines");
        let text: String = layout
            .lines
            .iter()
            .flat_map(|l| l.pieces.iter().map(|p| p.text.as_str()))
            .collect();
        assert_eq!(text.len(), 5000, "nothing lost");
        for line in &layout.lines {
            for p in &line.pieces {
                assert!(
                    p.x + fonts.get(p.face).measure(&p.text)
                        <= (width - fonts.px(20.0)) as f32 + 1.0,
                    "inside the line"
                );
            }
        }
    }

    #[test]
    fn columns_share_the_room_when_there_isnt_enough() {
        assert_eq!(
            share(&[100, 50], &[40, 50], 400),
            [100, 50],
            "as wide as their words when there's room"
        );
        // Each keeps its longest word, and the rest goes by how much more each wanted.
        assert_eq!(share(&[300, 100], &[50, 50], 200), [133, 66]);
        let tight = share(&[300, 100], &[200, 100], 150);
        assert_eq!(
            tight,
            [100, 50],
            "even the longest words don't fit: both give up alike"
        );
        assert!(
            share(&[10; 50], &[10; 50], 0).iter().all(|&w| w >= 1),
            "no column vanishes"
        );
        assert_eq!(share(&[], &[], 100), Vec::<i32>::new());
    }

    /// Where the words in a laid-out line are: (x, text), left to right.
    fn pieces(line: &Line) -> Vec<(f32, &str)> {
        line.pieces.iter().map(|p| (p.x, p.text.as_str())).collect()
    }

    #[test]
    fn plain_text_copies_exactly_as_the_file_has_it_however_it_wraps() {
        let Some(mut fonts) = fonts() else { return };
        let text = format!(
            "KEY=value\n\n\tindented\twith tabs\n{}\nlast line, no break",
            "long ".repeat(60)
        );
        for width in [300, 2000] {
            let layout = lay_out(&doc::plain(text.clone(), false), width, &mut fonts);
            assert_eq!(layout.text(0, layout.total), text, "width {width}");
        }
        let layout = lay_out(&doc::plain("a\nb\n".into(), false), 400, &mut fonts);
        assert_eq!(
            layout.text(0, layout.total),
            "a\nb\n",
            "a file's last line break copies too"
        );
        // The long line wraps, but is one line to a triple click.
        let layout = lay_out(&doc::plain(text.clone(), false), 300, &mut fonts);
        let long = text.find("long").unwrap();
        let (a, b) = layout.line_range(layout.total / 2);
        assert!(layout.lines.len() > 6, "it wrapped");
        assert_eq!(
            layout.text(a, b),
            "long ".repeat(60),
            "the whole line, without its break"
        );
        assert_eq!(
            layout.text(a, b + 1),
            format!("{}\n", "long ".repeat(60)),
            "and with it, one place on"
        );
        assert_eq!(a, long, "offsets are the file's own bytes for plain text");
    }

    #[test]
    fn a_click_finds_its_character_and_a_double_click_its_word() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(
            &doc::plain("API_KEY=sk-123 two\n\tx\n".into(), false),
            800,
            &mut fonts,
        );
        let line = &layout.lines[0];
        let p = &line.pieces[0];
        let advance = fonts.get(Face::Mono).measure("0");
        let mid = |col: f32| p.x + advance * col;
        assert_eq!(
            layout.offset_at(mid(0.2), line.y + 2, &mut fonts),
            0,
            "the left of the first character"
        );
        assert_eq!(
            layout.offset_at(mid(3.8), line.y + 2, &mut fonts),
            4,
            "the right half of a character is after it"
        );
        assert_eq!(
            layout.offset_at(mid(0.0) - 50.0, line.y + 2, &mut fonts),
            0,
            "left of the line, its start"
        );
        assert_eq!(
            layout.offset_at(mid(400.0), line.y + 2, &mut fonts),
            18,
            "right of the line, its end"
        );
        assert_eq!(
            layout.offset_at(0.0, -10, &mut fonts),
            0,
            "above it all, the start"
        );
        assert_eq!(
            layout.offset_at(0.0, layout.height + 10, &mut fonts),
            layout.total,
            "below, the end"
        );
        assert_eq!(
            layout.text(0, layout.offset_at(mid(400.0), line.y + 2, &mut fonts)),
            "API_KEY=sk-123 two"
        );
        let word = |at| {
            let (a, b) = layout.word_at(at);
            layout.text(a, b)
        };
        assert_eq!(word(2), "API_KEY", "letters, digits and _");
        assert_eq!(word(7), "=", "a character that isn't in a word is itself");
        assert_eq!(word(12), "123");
        assert_eq!(word(18), "two", "at a line's end, the word before it");
        // Past a tab, the next stop.
        let tabbed = &layout.lines[1];
        let x_after_tab = tabbed.pieces[0].x + advance * 4.2;
        assert_eq!(
            layout.text(
                tabbed.at,
                layout.offset_at(x_after_tab, tabbed.y + 2, &mut fonts)
            ),
            "\t",
            "the tab is one character four columns wide"
        );
    }

    #[test]
    fn a_table_row_copies_cell_by_cell_however_its_cells_wrap() {
        let Some(mut fonts) = fonts() else { return };
        let long = "word ".repeat(30);
        let md = format!(
            "| Name | Note | Last |\n|---|---|---|\n| é | {} | z |\n| a | | c |\n",
            long.trim_end()
        );
        let wide = lay_out(&doc::markdown(&md, false), 3000, &mut fonts);
        let want = format!("Name\tNote\tLast\né\t{}\tz\na\t\tc\n", long.trim_end());
        assert_eq!(wide.text(0, wide.total), want, "on one line each");
        let narrow = lay_out(&doc::markdown(&md, false), 360, &mut fonts);
        assert!(narrow.lines.len() > wide.lines.len(), "the long cell wraps");
        assert_eq!(
            narrow.text(0, narrow.total),
            want,
            "wrapped, still cell by cell, with the empty cell kept"
        );
        // A selection made at one width and copied at another can't cut a character in two.
        for a in 0..narrow.total {
            let _ = narrow.text(a, narrow.total);
            let _ = narrow.text(0, a);
        }
    }

    #[test]
    fn a_double_click_at_the_start_of_a_wrapped_line_takes_its_first_word() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(
            &doc::markdown(&format!("{}\n", "alpha beta ".repeat(40)), false),
            300,
            &mut fonts,
        );
        let second = &layout.lines[1];
        assert_eq!(layout.lines[0].end, End::Wrap);
        let (a, b) = layout.word_at(second.at);
        let first_word = second.pieces[0].text.split(' ').next().unwrap();
        assert_eq!(layout.text(a, b), first_word);
    }

    #[test]
    fn part_of_a_table_row_copies_only_the_cells_it_touches() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(
            &doc::markdown(
                "| Name | Note | Last |\n|---|---|---|\n| a | b | |\n",
                false,
            ),
            1200,
            &mut fonts,
        );
        let all = layout.text(0, layout.total);
        assert_eq!(
            all, "Name\tNote\tLast\na\tb\t\n",
            "a whole row keeps its empty last cell"
        );
        let word = |needle: &str| {
            let at = layout
                .lines
                .iter()
                .flat_map(|l| {
                    let mut at = l.at;
                    l.pieces.iter().map(move |p| {
                        let start = at;
                        at += p.text.len();
                        (start, p.text.clone())
                    })
                })
                .find(|(_, t)| t.starts_with(needle))
                .unwrap()
                .0;
            let (a, b) = layout.word_at(at + 1);
            layout.text(a, b)
        };
        assert_eq!(word("Note"), "Note", "no tabs for the cells beside it");
        // Up to the start of a row of empty cells: that row isn't in it.
        let empty = lay_out(
            &doc::markdown("| A | B |\n|---|---|\n| a | b |\n| | |\n", false),
            1200,
            &mut fonts,
        );
        let last = empty.lines.last().unwrap();
        assert!(last.pieces.is_empty(), "the empty row");
        assert_eq!(empty.text(0, last.at), "A\tB\na\tb\n");
        assert_eq!(
            empty.text(0, empty.total),
            "A\tB\na\tb\n\t\n",
            "and all of it does have it"
        );
        assert_eq!(word("Last"), "Last");
    }

    #[test]
    fn a_double_click_on_the_right_half_of_a_words_last_letter_takes_the_word() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(
            &doc::plain("DB_PASS=hunter2\n".into(), false),
            800,
            &mut fonts,
        );
        let line = &layout.lines[0];
        let advance = fonts.get(Face::Mono).measure("0");
        let x = line.pieces[0].x + advance * 6.8;
        assert_eq!(
            layout.offset_at(x, line.y + 2, &mut fonts),
            7,
            "nearest, the place after the S"
        );
        let (a, b) = layout.word_at(layout.char_at(x, line.y + 2, &mut fonts));
        assert_eq!(layout.text(a, b), "DB_PASS", "under the pointer, the S");
    }

    #[test]
    fn a_rule_is_a_line_of_its_own_to_a_triple_click() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(
            &doc::markdown("Above.\n\n---\n\nBelow.\n", false),
            800,
            &mut fonts,
        );
        let rule = layout
            .lines
            .iter()
            .position(|l| l.mark == Mark::Rule)
            .unwrap();
        let below = &layout.lines[rule + 1];
        let (a, b) = layout.line_range(below.at + 1);
        assert_eq!(layout.text(a, b), "Below.");
        let (a, b) = layout.line_range(layout.lines[rule].at);
        assert_eq!(layout.text(a, b), "", "the rule has no text");
    }

    #[test]
    fn markdown_copies_as_it_reads() {
        let Some(mut fonts) = fonts() else { return };
        let md = "# Dinner\n\nSome *fine* food,\nand **drink**.\n\n- one\n- two\n\n| Course | Dish |\n|---|---|\n| Starter | Soup |\n\n```\nfn main() {}\n```\n\nThe end.\n";
        let layout = lay_out(&doc::markdown(md, false), 800, &mut fonts);
        assert_eq!(
            layout.text(0, layout.total),
            "Dinner\n\nSome fine food, and drink.\n\none\ntwo\nCourse\tDish\nStarter\tSoup\n\nfn main() {}\n\nThe end.\n"
        );
        // Part of it: from inside one word to inside another.
        let at = |needle: &str| layout.text(0, layout.total).find(needle).unwrap();
        let (from, to) = (at("fine") + 2, at("drink") + 3);
        // The offsets count each break as one place, where the copied text may have two.
        let breaks = layout.text(0, from).matches("\n\n").count();
        assert_eq!(layout.text(from - breaks, to - breaks), "ne food, and dri");
    }

    #[test]
    fn a_table_lays_out_as_a_grid_with_its_header_bold() {
        let Some(mut fonts) = fonts() else { return };
        let doc = doc::markdown(
            "# Dinner\n\n| Course | |\n|---|---|\n| Starter | Soup |\n| Main | Fish |\n\nAfter.\n",
            false,
        );
        let layout = lay_out(&doc, 800, &mut fonts);
        let rows: Vec<&Line> = layout
            .lines
            .iter()
            .filter(|l| matches!(l.mark, Mark::Table { .. }))
            .collect();
        assert_eq!(rows.len(), 3, "a line for each row");
        assert!(
            rows.windows(2).all(|w| w[0].y + w[0].h == w[1].y),
            "rows follow one another"
        );
        assert!(
            rows[0].pieces.iter().all(|p| p.face == Face::Bold),
            "the header is bold"
        );
        assert!(rows[1].pieces.iter().all(|p| p.face == Face::Body));
        assert_eq!(
            rows[1].pieces.len(),
            2,
            "both cells of a row are on its line"
        );
        // The second column starts in the same place on every row, past the first column's words.
        let (starter, soup) = (rows[1].pieces[0].x, rows[1].pieces[1].x);
        assert_eq!(rows[2].pieces[1].x, soup);
        assert!(soup > starter + fonts.get(Face::Body).measure("Starter"));
        let Mark::Table { left, right, .. } = rows[0].mark else {
            unreachable!()
        };
        assert!(right - left < 400, "as wide as its words, not the window");
        let marks: Vec<(bool, bool, bool)> = rows
            .iter()
            .map(|l| match l.mark {
                Mark::Table {
                    wash, above, below, ..
                } => (wash, above, below),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            marks,
            [
                (true, true, true),
                (false, false, true),
                (false, false, true)
            ],
            "the header's washed, with rules above and between"
        );
        assert_eq!(
            pieces(layout.lines.last().unwrap()),
            [(left as f32, "After.")],
            "what follows is back to a paragraph"
        );
    }

    #[test]
    fn a_narrow_table_wraps_within_its_columns_and_follows_alignment() {
        let Some(mut fonts) = fonts() else { return };
        let long = "a long description of the dish that goes on for some while ".repeat(4);
        let doc = doc::markdown(
            &format!("| Dish | Price |\n|---|--:|\n| {long} | 12 |\n| x | 1234 |\n"),
            false,
        );
        let width = 360;
        let layout = lay_out(&doc, width, &mut fonts);
        let right_edge = (width - fonts.px(20.0)) as f32 + 1.0;
        for line in &layout.lines {
            for p in &line.pieces {
                assert!(
                    p.x + fonts.get(p.face).measure(p.text.trim_end()) <= right_edge,
                    "{:?} is inside the window",
                    p.text
                );
            }
            let Mark::Table { right, .. } = line.mark else {
                panic!("not in the table")
            };
            assert!(right <= width - fonts.px(20.0), "the table fits");
        }
        assert!(layout.lines.len() > 4, "the long cell wraps over lines");
        // The price column is right-aligned: its numbers end in the same place.
        let ends: Vec<f32> = layout
            .lines
            .iter()
            .filter_map(|l| {
                l.pieces
                    .iter()
                    .find(|p| p.text.trim().chars().all(|c| c.is_ascii_digit()))
            })
            .map(|p| p.x + fonts.get(p.face).measure(&p.text))
            .collect();
        assert_eq!(ends.len(), 2);
        assert!((ends[0] - ends[1]).abs() < 1.0, "{ends:?}");
    }

    #[test]
    fn empty_and_ragged_tables_still_lay_out() {
        let Some(mut fonts) = fonts() else { return };
        // A header with nothing in it, and cells a hostile decoder might send in any order.
        let doc = doc::markdown("| | |\n|---|---|\n", false);
        let layout = lay_out(&doc, 600, &mut fonts);
        assert_eq!(layout.lines.len(), 1, "an empty row is still a row");
        assert!(layout.lines[0].h > 0);
        let cell = |starts| Block {
            kind: Kind::Cell {
                starts,
                align: doc::Align::Center,
            },
            quote: 0,
            indent: 0,
            spans: vec![doc::Span {
                style: 0,
                text: "x".into(),
            }],
        };
        let odd = Doc {
            blocks: vec![
                cell(Starts::Nothing),
                cell(Starts::Row),
                cell(Starts::Nothing),
                cell(Starts::Nothing),
                cell(Starts::Table),
            ],
            cut: false,
            lang: None,
        };
        let layout = lay_out(&odd, 10, &mut fonts);
        assert_eq!(layout.lines.len(), 3, "two tables, the first of two rows");
    }

    /// Where a caret ends up after each of `steps` from `c`, as offsets.
    fn walk(
        layout: &Layout,
        mut c: Caret,
        steps: usize,
        step: impl Fn(&Layout, Caret) -> Caret,
    ) -> Vec<usize> {
        (0..steps)
            .map(|_| {
                c = step(layout, c);
                c.at
            })
            .collect()
    }

    #[test]
    fn the_caret_steps_by_characters_over_line_breaks_and_wide_ones() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(&doc::plain("ab\né\n".into(), false), 800, &mut fonts);
        let start = layout.line_start(0);
        assert_eq!(
            walk(&layout, start, 6, |l, c| l.caret_step(c, true)),
            [1, 2, 3, 5, 6, 6],
            "é is two bytes, a break one place, and the end stays put"
        );
        let end = Caret {
            at: layout.total,
            line: layout.caret_line(layout.total, None),
        };
        assert_eq!(
            walk(&layout, end, 6, |l, c| l.caret_step(c, false)),
            [5, 3, 2, 1, 0, 0]
        );
        // Across the break, the caret goes to the next line's start.
        let c = layout.caret_step(Caret { at: 2, line: 0 }, true);
        assert_eq!(c, Caret { at: 3, line: 1 });
        assert_eq!(
            layout.text(0, 5),
            "ab\né",
            "what the steps cover copies as the file has it"
        );
    }

    #[test]
    fn the_caret_moves_by_words_to_their_ends_right_and_starts_left() {
        let Some(mut fonts) = fonts() else { return };
        let text = "one two_x, three\nfour";
        let layout = lay_out(&doc::plain(text.into(), false), 800, &mut fonts);
        let start = layout.line_start(0);
        assert_eq!(
            walk(&layout, start, 5, |l, c| l.caret_word(c, true)),
            [3, 9, 16, 21, 21],
            "_ is part of a word, and the break is passed over"
        );
        let end = Caret {
            at: layout.total,
            line: 1,
        };
        assert_eq!(
            walk(&layout, end, 5, |l, c| l.caret_word(c, false)),
            [17, 11, 4, 0, 0]
        );
        let c = layout.caret_word(start, true);
        assert_eq!(layout.text(0, c.at), "one");
    }

    #[test]
    fn up_and_down_keep_to_a_column_over_shorter_lines() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(
            &doc::plain("a long line here\nab\nanother line\n".into(), false),
            800,
            &mut fonts,
        );
        let c = Caret { at: 10, line: 0 };
        let (x, _) = layout.caret_x(c, &mut fonts);
        let down = layout.caret_vertical(c, true, x, &mut fonts);
        assert_eq!(down, layout.line_end(1), "a short line's end");
        let again = layout.caret_vertical(down, true, x, &mut fonts);
        assert_eq!(
            again,
            Caret {
                at: layout.lines[2].at + 10,
                line: 2
            },
            "back to the column it started in"
        );
        let up = layout.caret_vertical(
            layout.caret_vertical(again, false, x, &mut fonts),
            false,
            x,
            &mut fonts,
        );
        assert_eq!(up, c);
        // Past the first line it goes to the start, and past the last to the end.
        assert_eq!(
            layout.caret_vertical(c, false, x, &mut fonts),
            layout.line_start(0)
        );
        let last = layout.lines.len() - 1;
        assert_eq!(
            layout.caret_vertical(
                Caret {
                    at: layout.lines[last].at,
                    line: last
                },
                true,
                x,
                &mut fonts
            ),
            layout.line_end(last)
        );
    }

    #[test]
    fn home_and_end_go_to_the_ends_of_the_line_as_its_shown() {
        let Some(mut fonts) = fonts() else { return };
        let text = format!("{}\nnext\n", "word ".repeat(60));
        let layout = lay_out(&doc::plain(text, false), 300, &mut fonts);
        assert!(
            layout.lines.len() > 3 && layout.lines[0].end == End::Wrap,
            "it wrapped"
        );
        let end = layout.line_end(0);
        assert_eq!(
            end.at, layout.lines[1].at,
            "the end of a wrapped line is the next one's start"
        );
        assert_eq!(end.line, 0, "but it's drawn at the end of its own line");
        assert!(
            layout.caret_x(end, &mut fonts).0 > layout.caret_x(layout.line_start(1), &mut fonts).0
        );
        assert_eq!(
            layout.line_start(1),
            Caret {
                at: layout.lines[1].at,
                line: 1
            }
        );
        // Right from the end of a wrapped line goes past the next line's first character, and
        // left from there back to that line's start.
        let right = layout.caret_step(end, true);
        assert_eq!(
            right,
            Caret {
                at: layout.lines[1].at + 1,
                line: 1
            }
        );
        assert_eq!(layout.caret_step(right, false), layout.line_start(1));
        // Down from a line's start keeps to the left.
        assert_eq!(
            layout.caret_vertical(
                layout.line_start(0),
                true,
                layout.caret_x(layout.line_start(0), &mut fonts).0,
                &mut fonts
            ),
            layout.line_start(1)
        );
        // Home and End on the whole wrapped line, selected with Shift, copy it as one.
        let last = layout
            .lines
            .iter()
            .position(|l| l.end != End::Wrap)
            .unwrap();
        assert_eq!(
            layout.text(layout.line_start(0).at, layout.line_end(last).at),
            "word ".repeat(60)
        );
    }

    #[test]
    fn a_tab_is_one_step_and_its_columns_count_for_up_and_down() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(
            &doc::plain("\tx\nabcdefgh\n".into(), false),
            800,
            &mut fonts,
        );
        let advance = fonts.get(Face::Mono).measure("0");
        let after_tab = layout.caret_step(layout.line_start(0), true);
        assert_eq!(after_tab.at, 1, "the tab is one character");
        let (x, _) = layout.caret_x(after_tab, &mut fonts);
        assert!(
            (x - (layout.lines[0].pieces[0].x + advance * 4.0)).abs() < 0.5,
            "drawn at the tab's stop"
        );
        let down = layout.caret_vertical(after_tab, true, x, &mut fonts);
        assert_eq!(down.at - layout.lines[1].at, 4, "the fifth column below it");
        assert_eq!(layout.caret_vertical(down, false, x, &mut fonts), after_tab);
        assert_eq!(layout.text(0, 1), "\t", "it copies as a tab");
    }

    #[test]
    fn the_caret_walks_a_markdown_table_cell_by_cell_and_passes_rules() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(
            &doc::markdown(
                "Above.\n\n---\n\n| Key | Value |\n|---|---|\n| a | 1 |\n",
                false,
            ),
            800,
            &mut fonts,
        );
        let rule = layout
            .lines
            .iter()
            .position(|l| l.mark == Mark::Rule)
            .unwrap();
        let x = layout.caret_x(layout.line_start(0), &mut fonts).0;
        let below = layout.caret_vertical(layout.line_start(0), true, x, &mut fonts);
        assert_eq!(below.line, rule + 1, "the rule is passed over");
        assert_eq!(layout.caret_vertical(below, false, x, &mut fonts).line, 0);
        let row = layout.lines.len() - 1;
        let start = layout.line_start(row);
        // a, then 1: the step from a's end is past the next cell's first character.
        assert_eq!(
            walk(&layout, start, 3, |l, c| l.caret_step(c, true))
                .iter()
                .map(|&at| at - start.at)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        let end = layout.line_end(row);
        assert_eq!(
            layout.text(start.at, end.at),
            "a\t1",
            "a row selected from Home to End copies cell by cell"
        );
        assert!(
            layout.caret_x(end, &mut fonts).0
                > layout
                    .caret_x(
                        Caret {
                            at: start.at + 1,
                            line: row
                        },
                        &mut fonts
                    )
                    .0,
            "1 is to the right of a"
        );
        // Down from the header's start lands on the row's first cell.
        let header = row - 1;
        let x = layout.caret_x(layout.line_start(header), &mut fonts).0;
        assert_eq!(
            layout.caret_vertical(layout.line_start(header), true, x, &mut fonts),
            start
        );
        assert_eq!(
            layout.text(layout.line_start(header).at, end.at),
            "Key\tValue\na\t1"
        );
        // A screen reader reads the row with its cells apart.
        assert_eq!(
            layout.line_for_reading(row, start.at + 1, Some(start.at)),
            ("a 1".to_string(), 1, 0)
        );
        assert_eq!(
            layout.line_for_reading(row, end.at, None),
            ("a 1".to_string(), 3, 3)
        );
    }

    #[test]
    fn on_an_empty_item_or_quote_line_the_caret_is_where_its_text_would_be() {
        let Some(mut fonts) = fonts() else { return };
        let layout = lay_out(
            &doc::markdown("- one\n-\n\n> quoted\n", false),
            800,
            &mut fonts,
        );
        let item = layout
            .lines
            .iter()
            .position(|l| l.pieces.is_empty() && l.marker.is_some())
            .expect("the empty item");
        let one = layout.caret_x(layout.line_start(0), &mut fonts).0;
        assert!(
            (layout.caret_x(layout.line_start(item), &mut fonts).0 - one).abs() < 1.0,
            "under the first item's text"
        );
        // An empty line in a quote, made as a quote's line with its words taken out.
        let quoted = layout.lines.iter().position(|l| l.quote > 0).unwrap();
        let q = &layout.lines[quoted];
        let empty = Line {
            y: q.y,
            h: q.h,
            baseline: q.baseline,
            quote: q.quote,
            mark: Mark::None,
            marker: None,
            pieces: Vec::new(),
            at: 0,
            end: q.end,
        };
        let alone = Layout {
            width: 800,
            generation: 0,
            height: 100,
            lines: vec![empty],
            total: 0,
            code: Vec::new(),
            colours: RefCell::default(),
        };
        let inside = layout.caret_x(layout.line_start(quoted), &mut fonts).0;
        assert!(
            (alone.caret_x(Caret { at: 0, line: 0 }, &mut fonts).0 - inside).abs() < 1.0,
            "inside the quote"
        );
    }

    #[test]
    fn words_keep_their_spaces_and_breaks() {
        let got: Vec<&str> = words("one two  three\nfour").collect();
        assert_eq!(got, ["one ", "two  ", "three", "\n", "four"]);
        assert_eq!(words("").count(), 0);
    }

    #[test]
    fn faces_follow_the_kind_and_the_style() {
        assert_eq!(face_for(&Kind::Heading(1), 0), Face::Heading(0));
        assert_eq!(face_for(&Kind::Heading(5), doc::ITALIC), Face::Bold);
        assert_eq!(face_for(&Kind::Heading(2), doc::CODE), Face::Mono);
        assert_eq!(
            face_for(&Kind::Paragraph, doc::BOLD | doc::ITALIC),
            Face::Bold
        );
        assert_eq!(
            face_for(&Kind::Paragraph, doc::ITALIC | doc::LINK),
            Face::Italic
        );
        assert_eq!(face_for(&Kind::Item("•".into()), 0), Face::Body);
    }

    /// Each line's coloured runs as (text, kind), worked out in the order `order` draws them.
    fn coloured(
        layout: &Layout,
        order: impl Iterator<Item = usize>,
    ) -> Vec<(usize, Vec<(String, Tok)>)> {
        let mut c = layout.colours.borrow_mut();
        let mut out = Vec::new();
        for i in order {
            let line = &layout.lines[i];
            let text: String = line.pieces.iter().map(|p| p.text.as_str()).collect();
            let runs = layout.colours(i, &mut c).map(|(spans, along)| {
                spans
                    .iter()
                    .filter_map(|s| {
                        let (a, b) = (
                            (s.from as usize).max(along) - along,
                            (s.to as usize)
                                .min(along + text.len())
                                .saturating_sub(along),
                        );
                        (a < b).then(|| (text[a..b].to_string(), s.tok))
                    })
                    .collect()
            });
            out.push((i, runs.unwrap_or_default()));
        }
        out
    }

    #[test]
    fn code_is_coloured_from_the_line_start_state_however_far_down_it_starts() {
        let Some(mut fonts) = fonts() else { return };
        let mut text = String::from("/* a comment\n");
        text += &"   still the comment\n".repeat(300);
        text += "*/ fn main() { let s = \"one\n";
        text += &"string\n".repeat(100);
        text += "\"; }\n";
        let mut doc = doc::plain(text.clone(), false);
        doc.lang = Some(Lang::Rust);
        let layout = lay_out(&doc, 2000, &mut fonts);
        let n = layout.lines.len();
        // Jumping to the end first (Ctrl+End), then to the middle, then the top, as scrolling does.
        let got = coloured(&layout, [n - 1, 150, 301, 302, 0].into_iter());
        assert_eq!(
            got[0].1,
            [("\"".to_string(), Tok::String)],
            "the string's close, far below where it opened"
        );
        assert_eq!(
            got[1].1,
            [("   still the comment".to_string(), Tok::Comment)]
        );
        assert_eq!(
            got[2].1,
            [
                ("*/".to_string(), Tok::Comment),
                ("fn".to_string(), Tok::Keyword),
                ("let".to_string(), Tok::Keyword),
                ("\"one".to_string(), Tok::String)
            ]
        );
        assert_eq!(got[3].1, [("string".to_string(), Tok::String)]);
        assert_eq!(got[4].1, [("/* a comment".to_string(), Tok::Comment)]);
        let known: usize = layout.colours.borrow().states.iter().map(Vec::len).sum();
        assert!(
            known <= n + 1,
            "each line start is worked out once: {known}"
        );
        // Colour changes nothing a selection or a screen reader sees.
        let plain = lay_out(&doc::plain(text.clone(), false), 2000, &mut fonts);
        assert_eq!(layout.text(0, layout.total), text);
        assert_eq!(layout.lines, plain.lines);
        assert_eq!(
            layout.line_for_reading(301, 0, None),
            plain.line_for_reading(301, 0, None)
        );
    }

    #[test]
    fn only_lines_near_those_drawn_are_worked_out() {
        let Some(mut fonts) = fonts() else { return };
        let mut doc = doc::plain("let x = 1;\n".repeat(10_000), false);
        doc.lang = Some(Lang::Rust);
        let layout = lay_out(&doc, 2000, &mut fonts);
        coloured(&layout, 0..40);
        let known = layout.colours.borrow().states[0].len();
        assert!(
            known <= 40 + STATES_AHEAD + 1,
            "{known} line starts worked out for 40 lines drawn"
        );
    }

    #[test]
    fn a_wrapped_line_keeps_its_colours_on_the_lines_it_wraps_onto() {
        let Some(mut fonts) = fonts() else { return };
        let long = format!("let s = \"{}\"; // done", "x".repeat(300));
        let mut doc = doc::plain(long.clone(), false);
        doc.lang = Some(Lang::Rust);
        let layout = lay_out(&doc, 400, &mut fonts);
        assert!(layout.lines.len() > 2, "it wrapped");
        let got = coloured(&layout, 0..layout.lines.len());
        assert_eq!(got[1].1.len(), 1);
        assert!(
            got[1].1[0].1 == Tok::String && got[1].1[0].0.chars().all(|c| c == 'x'),
            "{:?}",
            got[1]
        );
        assert_eq!(
            got.last().unwrap().1.last().unwrap(),
            &("// done".to_string(), Tok::Comment)
        );
    }

    #[test]
    fn a_markdown_fence_naming_a_language_is_coloured_and_others_are_not() {
        let Some(mut fonts) = fonts() else { return };
        let doc = doc::markdown(
            "Some `fn` words.\n\n```rust\nfn main() {} // hi\n```\n\n```\nfn plain() {}\n```\n\n```php\n<b><?php echo 1; ?></b>\n```\n",
            false,
        );
        let layout = lay_out(&doc, 2000, &mut fonts);
        let got = coloured(&layout, 0..layout.lines.len());
        let runs: Vec<Vec<(String, Tok)>> = got
            .into_iter()
            .map(|(_, r)| r)
            .filter(|r| !r.is_empty())
            .collect();
        let s = |t: &str, k| (t.to_string(), k);
        assert_eq!(
            runs,
            [
                vec![s("fn", Tok::Keyword), s("// hi", Tok::Comment)],
                vec![
                    s("<b><?php", Tok::Keyword),
                    s("echo", Tok::Keyword),
                    s("1", Tok::Number),
                    s("?></b>", Tok::Keyword)
                ]
            ]
        );
    }

    /// What colouring and a selection make of a piece, with no fonts needed, so it runs anywhere.
    #[test]
    fn selected_code_is_drawn_in_the_selections_text_colour_and_the_rest_in_its_tokens() {
        let ink = Ink {
            text: 1,
            muted: 2,
            link: 3,
            code: 0,
            rule: 0,
            selection: 0,
            on_selection: 9,
            syntax: [10, 11, 12, 13],
        };
        let piece = Piece {
            x: 0.0,
            face: Face::Mono,
            style: doc::CODE,
            text: "fn x\t\"s\" 7".into(),
            col: 0,
            tabbed: true,
        };
        // As tokenized from the source line's start, with this piece 3 bytes into it.
        let spans = [
            Span {
                from: 3,
                to: 5,
                tok: Tok::Keyword,
            },
            Span {
                from: 8,
                to: 11,
                tok: Tok::String,
            },
            Span {
                from: 12,
                to: 13,
                tok: Tok::Number,
            },
        ];
        let runs = |picked| {
            let mut out = Vec::new();
            piece_runs(&piece, picked, &spans, 3, &ink, ink.text, |a, b, c| {
                out.push((&piece.text[a..b], c))
            });
            out
        };
        assert_eq!(
            runs(None),
            [("fn", 12), (" x", 1), ("\"s\"", 11), (" ", 1), ("7", 13)],
            "the tab is room, not drawn"
        );
        assert_eq!(
            runs(Some((1, 7))),
            [
                ("f", 12),
                ("n", 9),
                (" x", 9),
                ("\"s", 9),
                ("\"", 11),
                (" ", 1),
                ("7", 13)
            ],
            "selected, every kind is in the selection's text colour"
        );
        assert!(
            runs(Some((0, piece.text.len()))).iter().all(|r| r.1 == 9),
            "all of it selected"
        );
    }

    #[test]
    fn selected_code_keeps_the_selections_text_colour() {
        let Some(mut fonts) = fonts() else { return };
        let mut doc = doc::plain("fn fn fn fn\n".into(), false);
        doc.lang = Some(Lang::Rust);
        let layout = lay_out(&doc, 600, &mut fonts);
        let ink = Ink {
            text: 0x0000ff,
            muted: 0x0000ff,
            link: 0x0000ff,
            code: 0xffffff,
            rule: 0xffffff,
            selection: 0x000000,
            on_selection: 0x00ff00,
            syntax: [0xff00ff, 0xff00ff, 0xff0000, 0xff00ff],
        };
        let (w, h) = (600, 80);
        let draw = |selected: Option<(usize, usize)>, fonts: &mut Fonts| {
            let mut px = vec![0xffffffu32; (w * h) as usize];
            let mut c = Canvas::new(&mut px, w, h);
            paint(
                &mut c,
                Rect::new(0, 0, w, h),
                0,
                &layout,
                fonts,
                ink,
                selected,
                None,
            );
            px
        };
        let has = |px: &[u32], colour: u32| px.iter().any(|&p| p & 0xffffff == colour);
        let px = draw(None, &mut fonts);
        assert!(
            has(&px, 0xff0000) && !has(&px, 0x0000ff),
            "the keywords are in the keyword colour"
        );
        let px = draw(Some((0, layout.total)), &mut fonts);
        assert!(
            has(&px, 0x00ff00) && !has(&px, 0xff0000),
            "selected, they're in the selection's text colour"
        );
    }
}
