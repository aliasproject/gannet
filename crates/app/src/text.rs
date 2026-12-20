//! Text: shaping and rasterizing with swash, caching both, with font fallback.
//!
//! The primary font's mapped file is the only thing loaded before the first frame.
//! A character no loaded font has gets looked up on a helper thread, shows blank for
//! a moment, and appears on the next paint once the font is in.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use swash::scale::image::Content;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::shape::{Direction, ShapeContext};
use swash::text::{ClusterBreak, Codepoint, Script};
use swash::zeno::{Format, Vector};
use swash::{CacheKey, FontRef};

use crate::canvas::Canvas;

struct Face {
    data: &'static [u8],
    offset: u32,
    key: CacheKey,
    path: PathBuf,
    index: u32,
}

impl Face {
    fn font(&self) -> FontRef<'static> {
        FontRef { data: self.data, offset: self.offset, key: self.key }
    }
}

#[derive(Clone, Copy, Debug)]
struct Glyph {
    face: u8,
    id: u16,
    x: f32,
    y: f32,
}

/// A shaped line of text.
pub struct Run {
    glyphs: Vec<Glyph>,
    pub width: f32,
    /// How it's ordered, for one with right-to-left text. Without it, each character is to the
    /// right of the one before.
    order: Option<Box<Order>>,
}

impl Run {
    fn ltr(glyphs: Vec<Glyph>, width: f32) -> Self {
        Run { glyphs, width, order: None }
    }
}

/// A line with right-to-left text in it: its pieces, as they're read.
struct Order {
    /// The level of the whole line: from the right if it's odd.
    base: u8,
    pieces: Vec<Piece>,
    /// The pieces' text in the order they're drawn, left to right, for tests to check.
    #[cfg(any(test, feature = "bench"))]
    drawn: String,
}

/// What's shaped as one: a letter and its accents, or letters joined into one shape.
#[derive(Clone, Debug)]
struct Piece {
    /// Its text's place in the line, in bytes.
    text: Range<usize>,
    level: u8,
    /// Its left edge, once it has been put in its place.
    x: f32,
    advance: f32,
    /// Its glyphs, from its left edge.
    glyphs: Vec<Glyph>,
}

/// Text to draw on one line. A plain `&str` is words the app put together; [`name`] makes one
/// of a file's name. They only differ where there's right-to-left text: see [`crate::bidi::line`].
#[derive(Clone, Copy)]
pub struct Line<'a> {
    text: &'a str,
    name: bool,
}

/// A name by itself, such as a file's, to draw in its own order.
pub fn name(text: &str) -> Line<'_> {
    Line { text, name: true }
}

impl<'a, T: AsRef<str> + ?Sized> From<&'a T> for Line<'a> {
    fn from(text: &'a T) -> Self {
        Line { text: text.as_ref(), name: false }
    }
}

#[derive(PartialEq, Eq, Hash, Clone, Copy)]
struct GlyphKey {
    face: u8,
    id: u16,
    sub_x: u8,
}

#[derive(Clone, Copy)]
struct Cached {
    left: i32,
    top: i32,
    w: i32,
    h: i32,
    off: u32,
    color: bool,
}

const SHAPE_CACHE_MAX: usize = 4096;
const GLYPH_ARENA_MAX: usize = 8 * 1024 * 1024;

pub struct Text {
    faces: Vec<Face>,
    px: f32,
    /// Whole-pixel glyph placement with hinting, for the low-density case. High-density
    /// screens get unhinted glyphs at quarter-pixel positions.
    hinted: bool,
    pub ascent: f32,
    pub descent: f32,
    shape_ctx: ShapeContext,
    scale_ctx: ScaleContext,
    shaped: HashMap<String, Arc<Run>>,
    /// Names with right-to-left text, which can be ordered another way than the same words.
    shaped_names: HashMap<String, Arc<Run>>,
    /// Whether right-to-left text is put in order. Not in a document, which is laid out a word
    /// at a time from the left.
    pub orders: bool,
    /// What's been drawn that had right-to-left text in it, as it looks from left to right.
    #[cfg(any(test, feature = "bench"))]
    pub drawn: std::collections::BTreeSet<String>,
    glyphs: HashMap<GlyphKey, Cached>,
    arena: Vec<u8>,
    /// Characters needing a fallback font, for the app to look up.
    missing: Vec<char>,
    tried: HashSet<char>,
    /// Text gamma, per mask coverage: light text on dark gets thinned a little.
    gamma: [u8; 256],
    /// Set when a fallback font arrived, so everything shaped so far is stale.
    pub generation: u64,
}

impl Text {
    pub fn new(px: f32, hinted: bool) -> Self {
        let mut t = Self {
            faces: Vec::new(),
            px,
            hinted,
            ascent: px * 0.8,
            descent: px * 0.2,
            shape_ctx: ShapeContext::new(),
            scale_ctx: ScaleContext::new(),
            shaped: HashMap::new(),
            shaped_names: HashMap::new(),
            orders: true,
            #[cfg(any(test, feature = "bench"))]
            drawn: Default::default(),
            glyphs: HashMap::new(),
            arena: Vec::new(),
            missing: Vec::new(),
            tried: HashSet::new(),
            gamma: [0; 256],
            generation: 0,
        };
        t.set_contrast(true);
        t
    }

    /// Adjusts coverage for how light-on-dark and dark-on-light text read differently.
    pub fn set_contrast(&mut self, light_on_dark: bool) {
        let exp = if light_on_dark { 1.15 } else { 0.85 };
        for (i, v) in self.gamma.iter_mut().enumerate() {
            *v = ((i as f32 / 255.0).powf(exp) * 255.0).round() as u8;
        }
        self.glyphs.clear();
        self.arena.clear();
    }

    /// Maps a font file. `false` if it can't be read or isn't a font.
    pub fn add_font(&mut self, path: &Path, index: u32) -> bool {
        if self.faces.len() >= u8::MAX as usize || self.faces.iter().any(|f| f.path == path && f.index == index) {
            return false;
        }
        let Some(data) = map_file(path) else { return false };
        let Some(font) = FontRef::from_index(data, index as usize) else { return false };
        let first = self.faces.is_empty();
        self.faces.push(Face { data, offset: font.offset, key: font.key, path: path.to_path_buf(), index });
        if first {
            self.update_metrics();
        }
        self.shaped.clear();
        self.shaped_names.clear();
        self.generation += 1;
        true
    }

    /// The fonts this has, the primary one first, for text in another size or style to start from.
    pub fn fonts(&self) -> Vec<(PathBuf, u32)> {
        self.faces.iter().map(|f| (f.path.clone(), f.index)).collect()
    }

    /// Replaces the primary font, as when the system's choice changed.
    pub fn set_primary(&mut self, path: &Path, index: u32) -> bool {
        let Some(data) = map_file(path) else { return false };
        let Some(font) = FontRef::from_index(data, index as usize) else { return false };
        let face = Face { data, offset: font.offset, key: font.key, path: path.to_path_buf(), index };
        if self.faces.is_empty() {
            self.faces.push(face);
        } else {
            self.faces[0] = face;
        }
        self.update_metrics();
        self.reset_caches();
        true
    }

    fn update_metrics(&mut self) {
        let m = self.faces[0].font().metrics(&[]).scale(self.px);
        self.ascent = m.ascent;
        self.descent = m.descent;
    }

    fn reset_caches(&mut self) {
        self.shaped.clear();
        self.shaped_names.clear();
        self.glyphs.clear();
        self.arena.clear();
        self.generation += 1;
    }

    /// Changes the pixel size, as when the window's scale changes.
    pub fn set_size(&mut self, px: f32, hinted: bool) {
        if (px - self.px).abs() < f32::EPSILON && hinted == self.hinted {
            return;
        }
        self.px = px;
        self.hinted = hinted;
        if !self.faces.is_empty() {
            self.update_metrics();
        }
        self.reset_caches();
    }

    /// The pixel size, for text in another size to follow this one's.
    pub fn px(&self) -> f32 {
        self.px
    }

    pub fn hinted(&self) -> bool {
        self.hinted
    }

    pub fn line_height(&self) -> f32 {
        self.ascent + self.descent
    }

    pub fn take_missing(&mut self) -> Vec<char> {
        std::mem::take(&mut self.missing)
    }

    /// Picks the first loaded face that has the character. Inlined, as it's asked of each one.
    #[inline(always)]
    fn face_for(&mut self, ch: char) -> u8 {
        for (i, f) in self.faces.iter().enumerate() {
            if f.font().charmap().map(ch) != 0 {
                return i as u8;
            }
        }
        // Plain spaces and controls aren't worth a font search.
        if !ch.is_control() && ch != ' ' && self.tried.insert(ch) {
            self.missing.push(ch);
        }
        0
    }

    /// Shapes a line, reusing the last result for the same text.
    pub fn shape<'a>(&mut self, line: impl Into<Line<'a>>) -> Arc<Run> {
        let Line { text: s, name } = line.into();
        // Only right-to-left text can be shaped two ways, so there's nothing more to ask for the rest.
        match self.shaped.get(s) {
            Some(r) if !name || r.order.is_none() => return r.clone(),
            _ if name && let Some(r) = self.shaped_names.get(s) => return r.clone(),
            _ => {}
        }
        let run = Arc::new(self.shape_uncached(s, name));
        let cache = if name && run.order.is_some() { &mut self.shaped_names } else { &mut self.shaped };
        if cache.len() >= SHAPE_CACHE_MAX {
            cache.clear();
        }
        cache.insert(s.to_string(), run.clone());
        run
    }

    fn shape_uncached(&mut self, s: &str, name: bool) -> Run {
        if self.faces.is_empty() {
            return Run::ltr(Vec::new(), 0.0);
        }
        if !self.orders {
            return self.shape_ltr(s);
        }
        if !gannet_core::bidi::has_rtl(s) {
            return self.shape_ltr(&gannet_core::bidi::unmask(s));
        }
        self.shape_ordered(&crate::bidi::line(s, name))
    }

    fn shape_ltr(&mut self, s: &str) -> Run {
        let mut glyphs = Vec::with_capacity(s.len());
        let mut x = 0.0f32;
        for (part, face, script, _) in self.segments(s, |_| 0) {
            let font = self.faces[face as usize].font();
            let mut shaper = self.shape_ctx.builder(font).script(script).direction(Direction::LeftToRight).size(self.px).build();
            shaper.add_str(&s[part]);
            let hinted = self.hinted;
            shaper.shape_with(|c| {
                for g in c.glyphs {
                    glyphs.push(Glyph { face, id: g.id, x: x + g.x, y: g.y });
                    x += if hinted { g.advance.round() } else { g.advance };
                }
            });
        }
        Run::ltr(glyphs, x)
    }

    /// Shapes a line with right-to-left text, each part in its own direction, and puts the
    /// pieces in order.
    #[cold]
    fn shape_ordered(&mut self, line: &crate::bidi::Line) -> Run {
        let s = &line.text;
        let mut pieces = Vec::new();
        for (part, face, script, level) in self.segments(s, |n| line.levels[n]) {
            let rtl = level % 2 == 1;
            let font = self.faces[face as usize].font();
            let direction = if rtl { Direction::RightToLeft } else { Direction::LeftToRight };
            let mut shaper = self.shape_ctx.builder(font).script(script).direction(direction).size(self.px).build();
            if rtl {
                shaper.add_str(&mirrored(&s[part.clone()]));
            } else {
                shaper.add_str(&s[part.clone()]);
            }
            let hinted = self.hinted;
            shaper.shape_with(|c| {
                let mut advance = 0.0;
                let mut glyphs = Vec::with_capacity(c.glyphs.len());
                for g in c.glyphs {
                    glyphs.push(Glyph { face, id: g.id, x: advance + g.x, y: g.y });
                    advance += if hinted { g.advance.round() } else { g.advance };
                }
                let text = part.start + c.source.start as usize..part.start + c.source.end as usize;
                pieces.push(Piece { text, level, x: 0.0, advance, glyphs });
            });
        }
        place(pieces, line.base, s)
    }

    /// Splits text where the font, the script or the level changes, leaving out what isn't
    /// drawn. Marks and joiners stay with what's before them, so accents and emoji sequences
    /// stay in one piece. Inlined, so text with no levels has nothing to ask.
    #[inline(always)]
    fn segments(&mut self, s: &str, levels: impl Fn(usize) -> u8) -> Vec<(Range<usize>, u8, Script, u8)> {
        let mut segments = Vec::new();
        let mut seg: Option<(usize, u8, Script, u8)> = None;
        for (n, (i, ch)) in s.char_indices().enumerate() {
            let level = levels(n);
            if level == crate::bidi::REMOVED {
                if let Some((start, f, sc, l)) = seg.take() {
                    segments.push((start..i, f, sc, l));
                }
                continue;
            }
            let joins = ch.is_ascii_control() || joins_previous(ch);
            let script = ch.script();
            let generic = matches!(script, Script::Common | Script::Inherited | Script::Unknown);
            let face = match (&seg, joins) {
                (Some((_, f, _, _)), true) => *f,
                _ => self.face_for(ch),
            };
            match &mut seg {
                None => seg = Some((i, face, script, level)),
                Some((start, f, sc, l)) => {
                    let script_differs = !generic && *sc != script && !matches!(*sc, Script::Common | Script::Inherited | Script::Unknown);
                    if *f != face || script_differs || *l != level {
                        segments.push((*start..i, *f, *sc, *l));
                        seg = Some((i, face, script, level));
                    } else if !generic {
                        *sc = script;
                    }
                }
            }
        }
        if let Some((start, f, sc, l)) = seg {
            segments.push((start..s.len(), f, sc, l));
        }
        segments
    }

    pub fn measure<'a>(&mut self, line: impl Into<Line<'a>>) -> f32 {
        self.shape(line).width
    }

    fn glyph(&mut self, key: GlyphKey) -> Option<Cached> {
        if let Some(c) = self.glyphs.get(&key) {
            return Some(*c);
        }
        if self.arena.len() > GLYPH_ARENA_MAX {
            self.glyphs.clear();
            self.arena.clear();
        }
        let font = self.faces.get(key.face as usize)?.font();
        let mut scaler = self.scale_ctx.builder(font).size(self.px).hint(self.hinted).build();
        // No ColorOutline: it gives premultiplied pixels, and color bitmaps are what's
        // installed here. Such fonts fall back to their plain outlines.
        let image = Render::new(&[Source::ColorBitmap(StrikeWith::BestFit), Source::Outline])
            .format(Format::Alpha)
            .offset(Vector::new(key.sub_x as f32 / 4.0, 0.0))
            .render(&mut scaler, key.id)?;
        let off = self.arena.len() as u32;
        let color = matches!(image.content, Content::Color);
        if color {
            self.arena.extend_from_slice(&image.data);
        } else {
            let gamma = &self.gamma;
            self.arena.extend(image.data.iter().map(|&a| gamma[a as usize]));
        }
        let c = Cached { left: image.placement.left, top: image.placement.top, w: image.placement.width as i32, h: image.placement.height as i32, off, color };
        self.glyphs.insert(key, c);
        Some(c)
    }

    /// Draws a run with its origin at `x`, baseline at `y`, cut at `max_x`.
    pub fn draw(&mut self, canvas: &mut Canvas, run: &Run, x: f32, y: i32, color: u32) {
        let clip = canvas.clip();
        #[cfg(any(test, feature = "bench"))]
        if let Some(o) = &run.order {
            self.drawn.insert(o.drawn.clone());
        }
        for g in &run.glyphs {
            let gx = x + g.x;
            if gx > clip.right() as f32 {
                break;
            }
            let (ix, sub_x) = if self.hinted {
                (gx.round() as i32, 0)
            } else {
                let fl = gx.floor();
                (fl as i32, (((gx - fl) * 4.0) as u8).min(3))
            };
            let Some(c) = self.glyph(GlyphKey { face: g.face, id: g.id, sub_x }) else { continue };
            if c.w == 0 || c.h == 0 {
                continue;
            }
            let (dx, dy) = (ix + c.left, y - c.top - g.y.round() as i32);
            if c.color {
                let end = c.off as usize + (c.w * c.h * 4) as usize;
                canvas.rgba(&self.arena[c.off as usize..end], c.w, c.h, dx, dy);
            } else {
                let end = c.off as usize + (c.w * c.h) as usize;
                canvas.mask(&self.arena[c.off as usize..end], c.w, c.h, dx, dy, color);
            }
        }
    }

    pub fn draw_str<'a>(&mut self, canvas: &mut Canvas, line: impl Into<Line<'a>>, x: f32, y: i32, color: u32) {
        let run = self.shape(line);
        self.draw(canvas, &run, x, y, color);
    }

    /// Draws text that must fit in `max_w`, cutting from the middle so the end of a
    /// file name (usually the extension or a number) stays visible. Says how wide it's drawn.
    pub fn draw_fitted<'a>(&mut self, canvas: &mut Canvas, line: impl Into<Line<'a>>, x: f32, y: i32, max_w: f32, color: u32) -> f32 {
        let run = self.fitted(line.into(), max_w, Cut::Middle);
        self.draw(canvas, &run, x, y, color);
        run.width
    }

    /// Draws text that must fit in `max_w`, cutting from the end, for words such as a column's
    /// heading, which read from their start. Says how wide it's drawn.
    pub fn draw_fitted_end<'a>(&mut self, canvas: &mut Canvas, line: impl Into<Line<'a>>, x: f32, y: i32, max_w: f32, color: u32) -> f32 {
        let run = self.fitted(line.into(), max_w, Cut::End);
        self.draw(canvas, &run, x, y, color);
        run.width
    }

    /// How wide `draw_fitted_end` draws `s` in `max_w`, to place it before drawing it.
    pub fn fitted_end_width(&mut self, s: &str, max_w: f32) -> f32 {
        self.fitted(s.into(), max_w, Cut::End).width
    }

    /// `s` shaped, and cut to fit `max_w` if it's wider.
    fn fitted(&mut self, line: Line, max_w: f32, cut: Cut) -> Arc<Run> {
        let run = self.shape(line);
        if run.width <= max_w {
            return run;
        }
        Arc::new(match &run.order {
            Some(order) => self.fit_ordered(order, line.text, max_w, cut),
            None => self.fit(&run, max_w, cut),
        })
    }

    /// A copy of `run` with the middle, or the end, replaced by an ellipsis, at most `max_w` wide.
    fn fit(&mut self, run: &Run, max_w: f32, cut: Cut) -> Run {
        let ell = self.shape("…");
        // Too narrow even for the ellipsis: drawing nothing beats running into the next column.
        if max_w < ell.width {
            return Run::ltr(Vec::new(), 0.0);
        }
        let keep = (max_w - ell.width).max(0.0);
        let tail_w = match cut {
            Cut::Middle => keep * 0.33,
            Cut::End => 0.0,
        };
        let head_w = keep - tail_w;
        let mut glyphs = Vec::new();
        for g in &run.glyphs {
            if g.x >= head_w {
                break;
            }
            // The next glyph's start stands in for this one's right edge.
            glyphs.push(*g);
        }
        // Drop the last head glyph if it could spill past the limit.
        if let Some(last) = glyphs.len().checked_sub(1)
            && self.next_x(run, last) > head_w
        {
            glyphs.pop();
        }
        let head_end = glyphs.len().checked_sub(1).map_or(0.0, |i| self.next_x(run, i));
        for g in &ell.glyphs {
            glyphs.push(Glyph { x: g.x + head_end, ..*g });
        }
        let after_ell = head_end + ell.width;
        let tail_from = run.width - tail_w;
        let mut shift = None;
        for g in &run.glyphs {
            if g.x >= tail_from {
                let s = *shift.get_or_insert(after_ell - g.x);
                glyphs.push(Glyph { x: g.x + s, ..*g });
            }
        }
        // As wide as what's drawn, which can be a little short of `max_w`: whatever comes
        // after a cut text, like a sort arrow, then sits right after it.
        let width = shift.map_or(after_ell, |s| run.width + s);
        Run::ltr(glyphs, width.min(max_w))
    }

    /// [`Text::fit`] for a line with right-to-left text. What's cut is in the middle, or at the
    /// end, as it's read, not as it's drawn, so one stretch of the text goes and what's left is in
    /// the order it was. The ellipsis goes where that stretch was.
    fn fit_ordered(&mut self, order: &Order, text: &str, max_w: f32, cut: Cut) -> Run {
        let ell = self.shape("…");
        if max_w < ell.width {
            return Run::ltr(Vec::new(), 0.0);
        }
        let keep = max_w - ell.width;
        let tail_w = match cut {
            Cut::Middle => keep * 0.33,
            Cut::End => 0.0,
        };
        let fits = |pieces: &mut dyn Iterator<Item = &Piece>, room: f32| {
            let mut w = 0.0;
            pieces
                .take_while(|p| {
                    w += p.advance;
                    w <= room
                })
                .count()
        };
        let all = &order.pieces;
        let head = fits(&mut all.iter(), keep - tail_w);
        let tail = all.len() - fits(&mut all[head..].iter().rev(), tail_w);
        let cut_out = &all[head..tail];
        // As deep as the shallowest of what it stands for and what's either side of it. With
        // nothing after it, it's at the line's own end.
        let beside = all[head.saturating_sub(1)..(tail + 1).min(all.len())].iter().map(|p| p.level);
        let level = beside.chain((tail == all.len()).then_some(order.base)).min().unwrap_or(order.base);
        let at = cut_out.first().map_or(text.len(), |p| p.text.start);
        let ellipsis = Piece { text: at..at, level, x: 0.0, advance: ell.width, glyphs: ell.glyphs.clone() };
        let pieces = all[..head].iter().cloned().chain([ellipsis]).chain(all[tail..].iter().cloned()).collect();
        place(pieces, order.base, text)
    }

    fn next_x(&self, run: &Run, i: usize) -> f32 {
        run.glyphs.get(i + 1).map_or(run.width, |g| g.x)
    }

    /// Where the caret goes in a field's text for a place in it, from the text's left edge: on the
    /// side of the next character that's read first, or past the last one.
    pub fn caret_x(&mut self, s: &str, at: usize) -> f32 {
        let run = self.shape(name(s));
        let Some(order) = &run.order else { return self.measure(name(&s[..at])) };
        match order.pieces.iter().find(|p| p.text.contains(&at)) {
            Some(p) => p.edge(s, at),
            None => order.pieces.last().map_or(0.0, |p| p.edge(s, p.text.end)),
        }
    }

    /// Where each character of a field's text starts and ends, as it's read, so the first is on the
    /// right of the second in right-to-left text. `None` if none of it is.
    pub fn char_sides(&mut self, s: &str) -> Option<Vec<(f32, f32)>> {
        let run = self.shape(name(s));
        let order = run.order.as_ref()?;
        let mut pieces = order.pieces.iter().peekable();
        let mut last = 0.0;
        let sides = s.char_indices().map(|(i, c)| {
            while pieces.next_if(|p| p.text.end <= i).is_some() {}
            // One that isn't drawn has no width, after the one before it.
            let Some(p) = pieces.peek().filter(|p| p.text.contains(&i)) else { return (last, last) };
            last = p.edge(s, i + c.len_utf8());
            (p.edge(s, i), last)
        });
        Some(sides.collect())
    }

    /// Where a field's text from `a` to `b` is, as stretches from left to right. Right-to-left
    /// text can split it into several.
    pub fn spans(&mut self, s: &str, a: usize, b: usize) -> Vec<(f32, f32)> {
        if a >= b {
            return Vec::new();
        }
        let run = self.shape(name(s));
        let Some(order) = &run.order else { return vec![(self.measure(name(&s[..a])), self.measure(name(&s[..b])))] };
        let mut out: Vec<(f32, f32)> = order
            .pieces
            .iter()
            .filter(|p| p.text.start < b && p.text.end > a)
            .map(|p| (p.edge(s, a.max(p.text.start)), p.edge(s, b.min(p.text.end))))
            .map(|(x, y)| (x.min(y), x.max(y)))
            .collect();
        out.sort_by(|x, y| x.0.total_cmp(&y.0));
        out.dedup_by(|next, last| {
            let touch = next.0 - last.1 < 0.01;
            if touch {
                last.1 = last.1.max(next.1);
            }
            touch
        });
        out
    }

    /// Byte offset in `s` nearest to `x` from the start of the text, for clicks in a field.
    pub fn offset_at(&mut self, s: &str, x: f32) -> usize {
        let mut best = (0usize, f32::MAX);
        // Not before a mark or joiner: that would split a character from its accent.
        let mut ends: Vec<usize> = s.char_indices().filter(|&(_, c)| !joins_previous(c)).map(|(i, _)| i).collect();
        ends.push(s.len());
        for i in ends {
            let w = self.caret_x(s, i);
            let d = (w - x).abs();
            if d <= best.1 {
                best = (i, d);
            }
        }
        best.0
    }
}

impl Piece {
    /// Where a place in this piece's text is: part of the way along it for one inside letters
    /// joined into one shape.
    fn edge(&self, s: &str, at: usize) -> f32 {
        let chars = s[self.text.clone()].chars().count().max(1) as f32;
        let before = s[self.text.start..at].chars().count() as f32 / chars;
        self.x + self.advance * if self.level % 2 == 1 { 1.0 - before } else { before }
    }
}

/// Puts pieces, given as they're read, side by side in the order they're drawn.
fn place(mut pieces: Vec<Piece>, base: u8, _text: &str) -> Run {
    let levels: Vec<u8> = pieces.iter().map(|p| p.level).collect();
    let mut glyphs = Vec::with_capacity(pieces.len());
    let mut x = 0.0;
    #[cfg(any(test, feature = "bench"))]
    let mut drawn = String::new();
    for i in crate::bidi::order(&levels) {
        let p = &mut pieces[i];
        p.x = x;
        glyphs.extend(p.glyphs.iter().map(|g| Glyph { x: x + g.x, ..*g }));
        x += p.advance;
        #[cfg(any(test, feature = "bench"))]
        match &_text[p.text.clone()] {
            "" => drawn.push('…'),
            t if p.level % 2 == 1 => drawn.push_str(&mirrored(t)),
            t => drawn.push_str(t),
        }
    }
    let order = Order {
        base,
        pieces,
        #[cfg(any(test, feature = "bench"))]
        drawn,
    };
    Run { glyphs, width: x, order: Some(Box::new(order)) }
}

/// Text read from right to left has its brackets the other way round (L4).
fn mirrored(s: &str) -> Cow<'_, str> {
    // All of them take as many bytes as what they stand for, but places in the text count on it.
    let other = |c: char| crate::bidi::mirror(c).filter(|m| m.len_utf8() == c.len_utf8());
    if s.chars().any(|c| other(c).is_some()) { Cow::Owned(s.chars().map(|c| other(c).unwrap_or(c)).collect()) } else { Cow::Borrowed(s) }
}

/// A dialog's title as lines no wider than `max`: one where it fits, otherwise two. It breaks
/// between words, unless the word that doesn't fit, such as a long file name, is too long for a
/// line of its own: then it breaks inside that word, where the first line is full, but never
/// between a character and its accent or inside an emoji sequence. The second line can still be
/// too wide; it's drawn cut in the middle, so the end of the name and the question still show.
pub fn title_lines(s: &str, max: f32, mut measure: impl FnMut(&str) -> f32) -> Vec<String> {
    if measure(s) <= max {
        return vec![s.to_string()];
    }
    // The end of the longest run of whole words that fits.
    let mut end = 0;
    for (i, _) in s.match_indices(' ') {
        if measure(&s[..i]) > max {
            break;
        }
        end = i;
    }
    let rest = s[end..].trim_start();
    let next = rest.split(' ').next().unwrap_or(rest);
    if end == 0 || (measure(rest) > max && measure(next) > max) {
        end = longest_start(s, max, measure);
    }
    let (first, second) = (s[..end].trim_end(), s[end..].trim_start());
    if second.is_empty() { vec![first.to_string()] } else { vec![first.to_string(), second.to_string()] }
}

/// Where the longest start of `s` no wider than `max` ends, between two characters as a person
/// counts them. Not even one fitting, it's the first, as one would be drawn alone anyway.
pub fn longest_start(s: &str, max: f32, mut measure: impl FnMut(&str) -> f32) -> usize {
    // Found by halving: a name can be 255 bytes long.
    let ends = character_starts(s);
    let (mut lo, mut hi) = (0, ends.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if measure(&s[..ends[mid - 1]]) <= max {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 { ends.first().copied().unwrap_or(s.len()) } else { ends[lo - 1] }
}

/// Where each character after the first starts, as a person counts them: a letter with its
/// accents, a flag, or an emoji with its skin tone or the rest of its family is one.
fn character_starts(s: &str) -> Vec<usize> {
    use ClusterBreak as B;
    let mut out = Vec::new();
    let mut prev: Option<char> = None;
    // How many flag letters in a row come before this one: each two make a flag.
    let mut flags = 0;
    for (i, c) in s.char_indices() {
        let b = c.cluster_break();
        if let Some(p) = prev {
            let joined = match (p.cluster_break(), b) {
                (_, B::EX | B::ZWJ | B::SM) | (B::PP, _) => true,
                (B::ZWJ, _) => c.is_extended_pictographic(),
                (B::RI, B::RI) => flags % 2 == 1,
                // Korean letters that make one syllable.
                (B::L, B::L | B::V | B::LV | B::LVT) | (B::LV | B::V, B::V | B::T) | (B::LVT | B::T, B::T) => true,
                _ => false,
            };
            if !joined {
                out.push(i);
            }
        }
        flags = if b == B::RI { flags + 1 } else { 0 };
        prev = Some(c);
    }
    out
}

/// Characters that stay attached to the one before them.
fn joins_previous(c: char) -> bool {
    matches!(c, '\u{200d}' | '\u{fe0f}') || ('\u{300}'..='\u{36f}').contains(&c)
}

/// Maps a file for the life of the process. Fonts stay loaded until exit, and there are few.
fn map_file(path: &Path) -> Option<&'static [u8]> {
    use rustix::mm::{MapFlags, ProtFlags, mmap};
    let file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len() as usize;
    if len == 0 {
        return None;
    }
    // SAFETY: a fresh private read-only mapping, never unmapped, so the slice is valid
    // for 'static. Fonts being replaced in place is the one risk, the same as for every
    // program that maps fonts.
    unsafe {
        let p = mmap(std::ptr::null_mut(), len, ProtFlags::READ, MapFlags::PRIVATE, &file, 0).ok()?;
        Some(std::slice::from_raw_parts(p as *const u8, len))
    }
}

/// Which part of a text too long for its room gives way to an ellipsis.
#[derive(Clone, Copy)]
enum Cut {
    Middle,
    End,
}

/// Asks fontconfig for a font, through `fc-match` so startup doesn't pay to load it
/// as a library. `pattern` is like `sans` or `sans:charset=4e00`.
pub fn fc_match(pattern: &str) -> Option<(PathBuf, u32)> {
    let out = std::process::Command::new("fc-match").args(["-f", "%{file}\t%{index}", pattern]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_fc_match(&String::from_utf8_lossy(&out.stdout))
}

fn parse_fc_match(text: &str) -> Option<(PathBuf, u32)> {
    let (file, index) = text.split_once('\t')?;
    if file.is_empty() {
        return None;
    }
    Some((PathBuf::from(file), index.trim().parse().unwrap_or(0)))
}

/// Whether the font in `bytes` has a glyph for `ch`.
pub fn font_has(bytes: &[u8], index: u32, ch: char) -> bool {
    FontRef::from_index(bytes, index as usize).is_some_and(|f| f.charmap().map(ch) != 0)
}

/// Text for a dialog's title, at `px`: `bold` in front, and the body's fonts behind it, its
/// regular first, for anything the bold hasn't. With no bold, the body's fonts alone.
pub fn title_text(px: f32, hinted: bool, light_on_dark: bool, bold: Option<(PathBuf, u32)>, body: &Text) -> Text {
    let mut t = Text::new(px, hinted);
    t.set_contrast(light_on_dark);
    if let Some((path, index)) = bold {
        t.add_font(&path, index);
    }
    for (path, index) in body.fonts() {
        t.add_font(&path, index);
    }
    t
}

/// The interface's font: the desktop's monospace font, which aliasOS's font menu
/// (`aliasos-font-set`) sets, so Gannet matches the terminal, the bar and the launcher.
pub const UI_FONT: &str = gannet_core::tokens::FONT_UI;
/// Its size, in pixels at scale 1.
pub const UI_PX: f32 = gannet_core::tokens::type_scale::ui::BODY;
/// Whether its letters are hinted onto whole pixels. Not, as fontconfig's usual slight hinting
/// and Qt don't: letters keep their true shapes and spacing, which reads smoother.
pub const UI_HINTED: bool = false;

/// The font to use, from a small cache file so the first frame needn't start a process.
pub fn primary_font(cache_home: &Path) -> Option<(PathBuf, u32)> {
    if let Some(found) = cached_font(cache_home, UI_CACHE) {
        return Some(found);
    }
    let found = fc_match(UI_FONT)?;
    store_primary_font(cache_home, &found);
    Some(found)
}

pub fn store_primary_font(cache_home: &Path, found: &(PathBuf, u32)) {
    store_font(cache_home, UI_CACHE, found);
}

/// Where the interface's font is remembered. Named for the font asked for, so one remembered
/// for an older Gannet that asked for another isn't shown even for a frame.
const UI_CACHE: &str = "ui-font-monospace";

/// A font fontconfig chose last time, kept in the cache folder under `name`.
pub fn cached_font(cache_home: &Path, name: &str) -> Option<(PathBuf, u32)> {
    let text = std::fs::read_to_string(cache_home.join("gannet").join(name)).ok()?;
    parse_fc_match(&text).filter(|(path, _)| path.is_file())
}

pub fn store_font(cache_home: &Path, name: &str, found: &(PathBuf, u32)) {
    let dir = cache_home.join("gannet");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(name), format!("{}\t{}", found.0.display(), found.1));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text() -> Option<Text> {
        let (path, index) = fc_match("sans")?;
        let mut t = Text::new(14.0, true);
        assert!(t.add_font(&path, index));
        Some(t)
    }

    #[test]
    fn with_no_fonts_nothing_panics() {
        let mut t = Text::new(14.0, true);
        assert_eq!(t.measure("hello"), 0.0);
        let mut px = vec![0u32; 100];
        let mut c = Canvas::new(&mut px, 10, 10);
        t.draw_str(&mut c, "hello", 0.0, 5, 1);
        t.draw_fitted(&mut c, "hello", 0.0, 5, 3.0, 1);
    }

    #[test]
    fn bad_font_files_are_refused() {
        let mut t = Text::new(14.0, true);
        assert!(!t.add_font(Path::new("/nonexistent/gannet.ttf"), 0));
        assert!(!t.add_font(Path::new("/proc/self/cmdline"), 0));
    }

    #[test]
    fn longer_text_is_wider_and_drawing_marks_pixels() {
        let Some(mut t) = text() else { return };
        assert!(t.measure("hello world") > t.measure("hello"));
        let mut px = vec![0u32; 100 * 30];
        let mut c = Canvas::new(&mut px, 100, 30);
        t.draw_str(&mut c, "hello", 2.0, 20, 0xffffff);
        assert!(px.iter().any(|&p| p != 0));
    }

    #[test]
    fn fitted_text_stays_in_bounds_and_keeps_the_end() {
        let Some(mut t) = text() else { return };
        let long = format!("{}-ending.pdf", "a".repeat(200));
        let run = t.shape(&long);
        let fitted = t.fit(&run, 120.0, Cut::Middle);
        assert!(fitted.width <= 120.0);
        let last = fitted.glyphs.last().unwrap();
        assert!(last.x < 120.0, "last glyph at {}", last.x);
        // Tail glyphs came through: the final glyph is the final glyph of the original.
        assert_eq!(last.id, run.glyphs.last().unwrap().id);
        // Its width is where that glyph ends, not the room it was given.
        let end = last.x + run.width - run.glyphs.last().unwrap().x;
        assert!((fitted.width - end).abs() < 0.01, "{} wide, drawn to {end}", fitted.width);
    }

    #[test]
    fn an_end_cut_keeps_the_start_and_ends_in_an_ellipsis() {
        let Some(mut t) = text() else { return };
        let run = t.shape("Original location");
        let start = t.shape("Original");
        let ell = t.shape("…");
        let fitted = t.fit(&run, start.width + ell.width, Cut::End);
        assert!(fitted.width <= start.width + ell.width);
        let ids: Vec<_> = fitted.glyphs.iter().map(|g| g.id).collect();
        let want: Vec<_> = start.glyphs.iter().chain(&ell.glyphs).map(|g| g.id).collect();
        assert_eq!(ids, want, "\"Original…\"");
        // Given a little more room than that, it's still only as wide as "Original…".
        let roomy = t.fit(&run, start.width + ell.width + 1.0, Cut::End);
        assert_eq!(roomy.glyphs.len(), fitted.glyphs.len());
        assert!((roomy.width - (start.width + ell.width)).abs() < 0.5, "{} wide", roomy.width);
        // The middle cut, by contrast, keeps the end.
        let middle = t.fit(&run, start.width + ell.width, Cut::Middle);
        assert_eq!(middle.glyphs.last().unwrap().id, run.glyphs.last().unwrap().id);
    }

    #[test]
    fn fit_copes_with_widths_too_small_for_anything() {
        let Some(mut t) = text() else { return };
        let run = t.shape("something long enough");
        for w in [0.0, 1.0] {
            let f = t.fit(&run, w, Cut::Middle);
            assert!(f.glyphs.is_empty(), "nothing fits in {w}");
        }
        let _ = t.fit(&run, 8.0, Cut::Middle);
    }

    #[test]
    fn empty_and_odd_strings_shape() {
        let Some(mut t) = text() else { return };
        assert_eq!(t.measure(""), 0.0);
        for s in ["\u{200d}", "e\u{301}", "\u{1F600}", "a\u{0}b", "\u{FFFD}\u{FFFD}", "日本語 mixed"] {
            t.measure(s);
        }
    }

    #[test]
    fn characters_with_no_font_are_requested_once() {
        let Some(mut t) = text() else { return };
        // A private-use character no system font maps to.
        t.measure("\u{10FFFD}");
        t.measure("\u{10FFFD}x");
        assert_eq!(t.take_missing(), vec!['\u{10FFFD}']);
    }

    #[test]
    fn offset_at_finds_the_nearest_boundary() {
        let Some(mut t) = text() else { return };
        assert_eq!(t.offset_at("héllo", -5.0), 0);
        assert_eq!(t.offset_at("héllo", 10_000.0), "héllo".len());
        let x = t.measure("hé");
        assert_eq!(t.offset_at("héllo", x), "hé".len());
    }

    #[test]
    fn a_click_past_an_accent_lands_after_it() {
        let Some(mut t) = text() else { return };
        let s = "cafe\u{301}";
        assert_eq!(t.offset_at(s, 10_000.0), s.len());
        let x = t.measure("cafe");
        assert_ne!(t.offset_at(s, x), "cafe".len(), "never between a letter and its accent");
    }

    #[test]
    fn a_second_face_of_a_collection_is_accepted() {
        let path = Path::new("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc");
        if !path.exists() {
            return;
        }
        let mut t = Text::new(14.0, true);
        assert!(t.add_font(path, 0));
        assert!(!t.add_font(path, 0), "the same face twice is pointless");
        assert!(t.add_font(path, 1));
    }

    #[test]
    fn fc_match_output_parses() {
        assert_eq!(parse_fc_match("/a b.ttf\t2"), Some(("/a b.ttf".into(), 2)));
        assert_eq!(parse_fc_match("\t0"), None);
        assert_eq!(parse_fc_match("nonsense"), None);
    }

    #[test]
    fn a_long_title_takes_two_lines_breaking_between_words_or_in_a_name_too_long_for_a_line() {
        // Each character 10 wide, so a line holds 20.
        let lines = |s: &str| title_lines(s, 200.0, |t| t.chars().count() as f32 * 10.0);
        assert_eq!(lines("Delete “a.txt”?"), ["Delete “a.txt”?"], "it fits");
        assert_eq!(lines("Operations are still running"), ["Operations are still", "running"], "between words");
        // A name that fits on a line of its own goes there whole.
        assert_eq!(lines("Delete “holiday-pics.zip”?"), ["Delete", "“holiday-pics.zip”?"]);
        // One that doesn't starts on the first line, which ends where it's full; the rest
        // goes on the second, which is cut in the middle where drawn if still too long.
        assert_eq!(lines("Delete “a-very-long-name-indeed.txt” for good?"), ["Delete “a-very-long-", "name-indeed.txt” for good?"]);
        assert_eq!(lines("“abcdefghijklmnopqrstuvwxyz” is already here"), ["“abcdefghijklmnopqrs", "tuvwxyz” is already here"]);
        // Never between a letter and its accent, or inside an emoji sequence.
        let accent = format!("{}e\u{301}xyz", "a".repeat(19));
        assert_eq!(lines(&accent), ["a".repeat(19), "e\u{301}xyz".to_string()]);
        let family = format!("{}👨\u{200d}👩\u{200d}👧 x", "a".repeat(19));
        assert_eq!(lines(&family), ["a".repeat(19), "👨\u{200d}👩\u{200d}👧 x".to_string()]);
        // Wherever the edge falls, with joiners, accents and skin tones taking no room, as drawn.
        let drawn = |t: &str| t.chars().filter(|c| !matches!(c, '\u{200d}' | '\u{fe0f}' | '\u{300}'..='\u{36f}' | '\u{1f3fb}'..='\u{1f3ff}')).count() as f32 * 10.0;
        for one in ["👨\u{200d}👩\u{200d}👧", "👍\u{1f3fd}", "🇨🇦", "❤\u{fe0f}", "e\u{301}", "한", "\u{1112}\u{1161}\u{11ab}"] {
            let s = one.repeat(8);
            for max in 1..=30 {
                let lines = title_lines(&s, max as f32 * 10.0, drawn);
                assert!(lines.concat() == s && lines.iter().all(|l| l.len() % one.len() == 0), "{one} in {max}: {lines:?}");
            }
        }
        // An odd flag letter out is a character of its own, after the whole flags.
        assert_eq!(character_starts("🇨🇦🇨"), ["🇨🇦".len()]);
        // Too narrow for even a character: one still goes first, rather than an empty line.
        assert_eq!(title_lines("ab", 5.0, |t| t.chars().count() as f32 * 10.0), ["a", "b"]);
    }

    /// Fonts that have Hebrew and Arabic, when the machine does.
    fn rtl_text() -> Option<Text> {
        let mut t = text()?;
        for ch in ['א', 'ب'] {
            if t.faces.iter().any(|f| f.font().charmap().map(ch) != 0) {
                continue;
            }
            let (path, index) = fc_match(&format!("sans:charset={:x}", ch as u32))?;
            t.add_font(&path, index);
            if t.faces.iter().all(|f| f.font().charmap().map(ch) == 0) {
                eprintln!("no font here has {ch}, so this wasn't checked");
                return None;
            }
        }
        Some(t)
    }

    fn drawn(run: &Run) -> &str {
        &run.order.as_ref().expect("right-to-left text").drawn
    }

    #[test]
    fn right_to_left_names_are_drawn_in_order_and_others_take_the_old_way() {
        // With or without a font for it, the order is the same.
        let Some(mut t) = text() else { return };
        for s in ["report.pdf", "日本語 é", "photo-\u{202e}gpj.exe"] {
            assert!(t.shape(name(s)).order.is_none(), "{s:?}");
            assert!(t.shaped_names.is_empty());
        }
        // Only the letters order it, and the control shows.
        assert_eq!(t.measure(name("a\u{202e}b")), t.measure("a\u{fffd}b"));
        assert_eq!(drawn(&t.shape(name("تقرير 2026.pdf"))), "pdf.2026 ريرقت");
        assert_eq!(drawn(&t.shape(name("א (1).txt"))), "txt.(1) א");
        // Brackets around right-to-left text are turned to face it.
        assert_eq!(drawn(&t.shape(name("א (ב)"))), "(ב) א");
        // The same text as words and as a name, in either order.
        for _ in 0..2 {
            assert_eq!(drawn(&t.shape("“אב”.txt")), "“בא”.txt");
            assert_eq!(drawn(&t.shape(name("“אב”.txt"))), "txt.”בא“");
        }
        // Documents are laid out a word at a time, so they're left as they were.
        t.orders = false;
        t.reset_caches();
        assert!(t.shape("שלום").order.is_none());
    }

    #[test]
    fn right_to_left_glyphs_are_placed_left_to_right_and_as_wide_as_said() {
        let Some(mut t) = rtl_text() else { return };
        for s in ["שלום עולם.txt", "تقرير 2026.pdf", "a שלום b", "שָׁלוֹם"] {
            let run = t.shape(name(s));
            let order = run.order.as_ref().unwrap();
            let mut at = 0.0;
            let levels: Vec<u8> = order.pieces.iter().map(|p| p.level).collect();
            for i in crate::bidi::order(&levels) {
                let p = &order.pieces[i];
                assert!((p.x - at).abs() < 0.01, "{s}: no gap and nothing over anything else");
                at += p.advance;
            }
            assert!((at - run.width).abs() < 0.01);
            // Every byte is in one piece.
            let mut text: Vec<_> = order.pieces.iter().map(|p| p.text.clone()).collect();
            text.sort_by_key(|r| r.start);
            assert!(text.iter().zip(text.iter().skip(1)).all(|(a, b)| a.end == b.start) && text.last().unwrap().end == s.len(), "{s}: {text:?}");
        }
        // Arabic letters still join: four of one letter are narrower than four alone.
        assert!(t.measure(name("بببب")) < 4.0 * t.measure(name("ب")));
    }

    #[test]
    fn a_cut_right_to_left_name_keeps_its_start_and_end_in_order() {
        let Some(mut t) = text() else { return };
        // Cuts each as narrow as it goes, and says what's drawn at a few widths.
        for (s, rtl) in [("אבגדהוזחטיכלמנסעפצקרשת אבגדהוזחטיכלמנסעפצקרשת 2026.pdf", true), ("Budget אבגדהוזחטיכלמנסעפצקרשת final version.xlsx", false), ("ابتثجحخدذرزسشصضطظعغفقكلمنهوي (3).docx", true)] {
            let whole = t.shape(name(s));
            let full = whole.width;
            for cut in [Cut::Middle, Cut::End] {
                for w in 0..full as i32 {
                    let run = t.fitted(name(s), w as f32, cut);
                    assert!(run.width <= w as f32 && run.glyphs.iter().all(|g| g.x <= w as f32), "{s} in {w}");
                    let Some(o) = &run.order else {
                        assert!(run.glyphs.is_empty(), "too narrow for the ellipsis");
                        continue;
                    };
                    // One stretch of the text is gone, from where the ellipsis is.
                    let e = o.pieces.iter().position(|p| p.text.is_empty()).unwrap();
                    let (head, tail) = (o.pieces[..e].last().map_or(0, |p| p.text.end), o.pieces.get(e + 1).map_or(s.len(), |p| p.text.start));
                    assert!(o.pieces[..e].windows(2).chain(o.pieces[e + 1..].windows(2)).all(|p| p[0].text.end == p[1].text.start), "{s} in {w}");
                    assert!(head < tail && (e == 0 || o.pieces[0].text.start == 0) && (e + 1 == o.pieces.len() || o.pieces.last().unwrap().text.end == s.len()));
                    // What's kept reads as it did, with the ellipsis between.
                    let was = |p: &Piece| whole.order.as_ref().unwrap().pieces.iter().find(|q| q.text == p.text).unwrap().level;
                    assert!(o.pieces.iter().filter(|p| !p.text.is_empty()).all(|p| p.level == was(p)), "{s} in {w}");
                    if matches!(cut, Cut::End) {
                        assert!(if rtl { o.drawn.starts_with('…') } else { o.drawn.ends_with('…') }, "{}", o.drawn);
                    }
                }
            }
        }
        let width = |t: &mut Text, s: &str| t.measure(name(s)) + 0.5;
        // From the right: the start is on the right, and the extension still shows, on the left.
        let s = "אאאאאאאאאאאאאאאאאאאאאאאאאאאאאא.pdf";
        let w = width(&mut t, s) * 0.5;
        let cut = drawn(&t.fitted(name(s), w, Cut::Middle)).to_string();
        assert!(cut.starts_with("pdf.") && cut.ends_with("אא") && cut.contains("…"), "{cut}");
        // Where the cut takes the end of the Hebrew and the start of the Latin, what's left of the
        // Hebrew is its start, not its end.
        let s = "a אבגדהוזחט bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.txt";
        let w = width(&mut t, "a אבגד…bbbbb.txt") * 1.1;
        let cut = drawn(&t.fitted(name(s), w, Cut::Middle)).to_string();
        assert!(cut.starts_with("a ") && cut.contains("גבא") && cut.ends_with(".txt") && !cut.contains('ט'), "{cut}");
    }

    #[test]
    fn a_fields_caret_selection_and_clicks_are_where_its_text_is() {
        let Some(mut t) = rtl_text() else { return };
        // Drawn as "txt.cba" would be, if those were the Hebrew.
        let s = "אבג.txt";
        let (w, ext, stem) = (t.measure(name(s)), t.measure(name("txt")), "אבג".len());
        let near = |a: f32, b: f32| (a - b).abs() < 2.0;
        assert!(near(t.caret_x(s, 0), w), "it starts on the right");
        assert!(near(t.caret_x(s, s.len()), ext), "and ends after the extension, which reads left to right");
        assert!(t.caret_x(s, 2) < t.caret_x(s, 0) && t.caret_x(s, 4) < t.caret_x(s, 2));
        let sel = t.spans(s, 0, stem);
        assert!(sel.len() == 1 && sel[0].0 > ext && near(sel[0].1, w), "{sel:?}");
        // A stretch across both directions is two.
        assert_eq!(t.spans("ab אבג", 1, "ab א".len()).len(), 2);
        assert_eq!(t.spans(s, 3, 3), []);
        assert_eq!(t.offset_at(s, w + 50.0), 0);
        let mid = (t.caret_x(s, 2) + t.caret_x(s, 4)) / 2.0;
        assert_eq!(t.offset_at(s, mid + 0.6), 2);
        assert_eq!(t.offset_at(s, mid - 0.6), 4);
        // Left to right, it's what it always was.
        assert_eq!((t.caret_x("abc", 2), t.spans("abc", 1, 3)), (t.measure("ab"), vec![(t.measure("a"), t.measure("abc"))]));
    }

    #[test]
    fn a_fields_characters_start_where_the_caret_is() {
        let Some(mut t) = text() else { return };
        for s in ["אב cd.txt", "ab שלום \u{202e}x", "/home/אב/גד", "א\u{200d}ב", "شَاب"] {
            let sides = t.char_sides(s).unwrap();
            assert_eq!(sides.len(), s.chars().count(), "{s:?}");
            for ((i, c), (from, to)) in s.char_indices().zip(sides) {
                assert!((from - t.caret_x(s, i)).abs() < 0.01, "{s:?} at {i}: {from}");
                let drawn = t.spans(s, i, i + c.len_utf8());
                assert!((drawn.iter().map(|d| d.1 - d.0).sum::<f32>() - (to - from).abs()).abs() < 0.01, "{s:?} at {i}: {from} to {to}, {drawn:?}");
            }
        }
        assert!(t.char_sides("plain.txt").is_none());
    }

    /// What text that only reads left to right costs. In a release build, beside main's:
    /// `cargo test --release -p gannet --bin gannet shaping_time -- --ignored --nocapture`, with
    /// `KIND=wide` for names that aren't ASCII.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn shaping_time() {
        let Some(mut t) = text() else { return };
        let wide = std::env::var("KIND").is_ok_and(|k| k == "wide");
        let names: Vec<String> = (0..100_000).map(|i| if wide { format!("résumé-写真-{i:06}.txt") } else { format!("file-{i:06}.txt") }).collect();
        let mut each = |names: &[String], times: usize| {
            let start = std::time::Instant::now();
            let width: f32 = (0..times).flat_map(|_| names).map(|n| t.shape(n).width).sum();
            assert!(width > 0.0);
            start.elapsed().as_nanos() as f64 / (names.len() * times) as f64
        };
        println!("a new name {:.0} ns, one drawn before {:.1} ns", each(&names, 1), each(&names[99_000..], 50));
    }
}
