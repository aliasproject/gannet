//! Text: shaping and rasterizing with swash, caching both, with font fallback.
//!
//! The primary font's mapped file is the only thing loaded before the first frame.
//! A character no loaded font has gets looked up on a helper thread, shows blank for
//! a moment, and appears on the next paint once the font is in.

use std::collections::{HashMap, HashSet};
use std::fs::File;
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
        FontRef {
            data: self.data,
            offset: self.offset,
            key: self.key,
        }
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
        if self.faces.len() >= u8::MAX as usize
            || self
                .faces
                .iter()
                .any(|f| f.path == path && f.index == index)
        {
            return false;
        }
        let Some(data) = map_file(path) else {
            return false;
        };
        let Some(font) = FontRef::from_index(data, index as usize) else {
            return false;
        };
        let first = self.faces.is_empty();
        self.faces.push(Face {
            data,
            offset: font.offset,
            key: font.key,
            path: path.to_path_buf(),
            index,
        });
        if first {
            self.update_metrics();
        }
        self.shaped.clear();
        self.generation += 1;
        true
    }

    /// The fonts this has, the primary one first, for text in another size or style to start from.
    pub fn fonts(&self) -> Vec<(PathBuf, u32)> {
        self.faces
            .iter()
            .map(|f| (f.path.clone(), f.index))
            .collect()
    }

    /// Replaces the primary font, as when the system's choice changed.
    pub fn set_primary(&mut self, path: &Path, index: u32) -> bool {
        let Some(data) = map_file(path) else {
            return false;
        };
        let Some(font) = FontRef::from_index(data, index as usize) else {
            return false;
        };
        let face = Face {
            data,
            offset: font.offset,
            key: font.key,
            path: path.to_path_buf(),
            index,
        };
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

    /// Picks the first loaded face that has the character.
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
    pub fn shape(&mut self, s: &str) -> Arc<Run> {
        if let Some(r) = self.shaped.get(s) {
            return r.clone();
        }
        let run = Arc::new(self.shape_uncached(s));
        if self.shaped.len() >= SHAPE_CACHE_MAX {
            self.shaped.clear();
        }
        self.shaped.insert(s.to_string(), run.clone());
        run
    }

    fn shape_uncached(&mut self, s: &str) -> Run {
        let mut glyphs = Vec::with_capacity(s.len());
        let mut x = 0.0f32;
        if self.faces.is_empty() {
            return Run { glyphs, width: 0.0 };
        }
        // Split where the font or script changes. Marks and joiners stay with what's
        // before them, so accents and emoji sequences stay in one piece.
        let mut start = 0;
        let mut seg: Option<(u8, Script)> = None;
        let mut segments = Vec::new();
        for (i, ch) in s.char_indices() {
            let joins = ch.is_ascii_control() || joins_previous(ch);
            let script = ch.script();
            let generic = matches!(script, Script::Common | Script::Inherited | Script::Unknown);
            let face = match (&seg, joins) {
                (Some((f, _)), true) => *f,
                _ => self.face_for(ch),
            };
            match &mut seg {
                None => seg = Some((face, script)),
                Some((f, sc)) => {
                    let script_differs = !generic
                        && *sc != script
                        && !matches!(*sc, Script::Common | Script::Inherited | Script::Unknown);
                    if *f != face || script_differs {
                        segments.push((start, i, *f, *sc));
                        start = i;
                        seg = Some((face, script));
                    } else if !generic {
                        *sc = script;
                    }
                }
            }
        }
        if let Some((f, sc)) = seg {
            segments.push((start, s.len(), f, sc));
        }
        for (a, b, face, script) in segments {
            let font = self.faces[face as usize].font();
            let mut shaper = self
                .shape_ctx
                .builder(font)
                .script(script)
                .direction(Direction::LeftToRight)
                .size(self.px)
                .build();
            shaper.add_str(&s[a..b]);
            let hinted = self.hinted;
            shaper.shape_with(|c| {
                for g in c.glyphs {
                    glyphs.push(Glyph {
                        face,
                        id: g.id,
                        x: x + g.x,
                        y: g.y,
                    });
                    x += if hinted { g.advance.round() } else { g.advance };
                }
            });
        }
        Run { glyphs, width: x }
    }

    pub fn measure(&mut self, s: &str) -> f32 {
        self.shape(s).width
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
        let mut scaler = self
            .scale_ctx
            .builder(font)
            .size(self.px)
            .hint(self.hinted)
            .build();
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
            self.arena
                .extend(image.data.iter().map(|&a| gamma[a as usize]));
        }
        let c = Cached {
            left: image.placement.left,
            top: image.placement.top,
            w: image.placement.width as i32,
            h: image.placement.height as i32,
            off,
            color,
        };
        self.glyphs.insert(key, c);
        Some(c)
    }

    /// Draws a run with its origin at `x`, baseline at `y`, cut at `max_x`.
    pub fn draw(&mut self, canvas: &mut Canvas, run: &Run, x: f32, y: i32, color: u32) {
        let clip = canvas.clip();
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
            let Some(c) = self.glyph(GlyphKey {
                face: g.face,
                id: g.id,
                sub_x,
            }) else {
                continue;
            };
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

    pub fn draw_str(&mut self, canvas: &mut Canvas, s: &str, x: f32, y: i32, color: u32) {
        let run = self.shape(s);
        self.draw(canvas, &run, x, y, color);
    }

    /// Draws text that must fit in `max_w`, cutting from the middle so the end of a
    /// file name (usually the extension or a number) stays visible. Says how wide it's drawn.
    pub fn draw_fitted(
        &mut self,
        canvas: &mut Canvas,
        s: &str,
        x: f32,
        y: i32,
        max_w: f32,
        color: u32,
    ) -> f32 {
        let run = self.fitted(s, max_w, Cut::Middle);
        self.draw(canvas, &run, x, y, color);
        run.width
    }

    /// Draws text that must fit in `max_w`, cutting from the end, for words such as a column's
    /// heading, which read from their start. Says how wide it's drawn.
    pub fn draw_fitted_end(
        &mut self,
        canvas: &mut Canvas,
        s: &str,
        x: f32,
        y: i32,
        max_w: f32,
        color: u32,
    ) -> f32 {
        let run = self.fitted(s, max_w, Cut::End);
        self.draw(canvas, &run, x, y, color);
        run.width
    }

    /// How wide `draw_fitted_end` draws `s` in `max_w`, to place it before drawing it.
    pub fn fitted_end_width(&mut self, s: &str, max_w: f32) -> f32 {
        self.fitted(s, max_w, Cut::End).width
    }

    /// `s` shaped, and cut to fit `max_w` if it's wider.
    fn fitted(&mut self, s: &str, max_w: f32, cut: Cut) -> Arc<Run> {
        let run = self.shape(s);
        if run.width <= max_w {
            run
        } else {
            Arc::new(self.fit(&run, max_w, cut))
        }
    }

    /// A copy of `run` with the middle, or the end, replaced by an ellipsis, at most `max_w` wide.
    fn fit(&mut self, run: &Run, max_w: f32, cut: Cut) -> Run {
        let ell = self.shape("…");
        // Too narrow even for the ellipsis: drawing nothing beats running into the next column.
        if max_w < ell.width {
            return Run {
                glyphs: Vec::new(),
                width: 0.0,
            };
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
        let head_end = glyphs
            .len()
            .checked_sub(1)
            .map_or(0.0, |i| self.next_x(run, i));
        for g in &ell.glyphs {
            glyphs.push(Glyph {
                x: g.x + head_end,
                ..*g
            });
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
        Run {
            glyphs,
            width: width.min(max_w),
        }
    }

    fn next_x(&self, run: &Run, i: usize) -> f32 {
        run.glyphs.get(i + 1).map_or(run.width, |g| g.x)
    }

    /// Byte offset in `s` nearest to `x` from the start of the text, for clicks in a field.
    pub fn offset_at(&mut self, s: &str, x: f32) -> usize {
        let mut best = (0usize, f32::MAX);
        // Not before a mark or joiner: that would split a character from its accent.
        let mut ends: Vec<usize> = s
            .char_indices()
            .filter(|&(_, c)| !joins_previous(c))
            .map(|(i, _)| i)
            .collect();
        ends.push(s.len());
        for i in ends {
            let w = self.measure(&s[..i]);
            let d = (w - x).abs();
            if d <= best.1 {
                best = (i, d);
            }
        }
        best.0
    }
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
    if second.is_empty() {
        vec![first.to_string()]
    } else {
        vec![first.to_string(), second.to_string()]
    }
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
    if lo == 0 {
        ends.first().copied().unwrap_or(s.len())
    } else {
        ends[lo - 1]
    }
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
                (B::L, B::L | B::V | B::LV | B::LVT)
                | (B::LV | B::V, B::V | B::T)
                | (B::LVT | B::T, B::T) => true,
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
        let p = mmap(
            std::ptr::null_mut(),
            len,
            ProtFlags::READ,
            MapFlags::PRIVATE,
            &file,
            0,
        )
        .ok()?;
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
    let out = std::process::Command::new("fc-match")
        .args(["-f", "%{file}\t%{index}", pattern])
        .output()
        .ok()?;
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
pub fn title_text(
    px: f32,
    hinted: bool,
    light_on_dark: bool,
    bold: Option<(PathBuf, u32)>,
    body: &Text,
) -> Text {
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
    let _ = std::fs::write(
        dir.join(name),
        format!("{}\t{}", found.0.display(), found.1),
    );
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
        assert!(
            (fitted.width - end).abs() < 0.01,
            "{} wide, drawn to {end}",
            fitted.width
        );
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
        let want: Vec<_> = start
            .glyphs
            .iter()
            .chain(&ell.glyphs)
            .map(|g| g.id)
            .collect();
        assert_eq!(ids, want, "\"Original…\"");
        // Given a little more room than that, it's still only as wide as "Original…".
        let roomy = t.fit(&run, start.width + ell.width + 1.0, Cut::End);
        assert_eq!(roomy.glyphs.len(), fitted.glyphs.len());
        assert!(
            (roomy.width - (start.width + ell.width)).abs() < 0.5,
            "{} wide",
            roomy.width
        );
        // The middle cut, by contrast, keeps the end.
        let middle = t.fit(&run, start.width + ell.width, Cut::Middle);
        assert_eq!(
            middle.glyphs.last().unwrap().id,
            run.glyphs.last().unwrap().id
        );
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
        for s in [
            "\u{200d}",
            "e\u{301}",
            "\u{1F600}",
            "a\u{0}b",
            "\u{FFFD}\u{FFFD}",
            "日本語 mixed",
        ] {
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
        assert_ne!(
            t.offset_at(s, x),
            "cafe".len(),
            "never between a letter and its accent"
        );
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
        assert_eq!(
            lines("Operations are still running"),
            ["Operations are still", "running"],
            "between words"
        );
        // A name that fits on a line of its own goes there whole.
        assert_eq!(
            lines("Delete “holiday-pics.zip”?"),
            ["Delete", "“holiday-pics.zip”?"]
        );
        // One that doesn't starts on the first line, which ends where it's full; the rest
        // goes on the second, which is cut in the middle where drawn if still too long.
        assert_eq!(
            lines("Delete “a-very-long-name-indeed.txt” for good?"),
            ["Delete “a-very-long-", "name-indeed.txt” for good?"]
        );
        assert_eq!(
            lines("“abcdefghijklmnopqrstuvwxyz” is already here"),
            ["“abcdefghijklmnopqrs", "tuvwxyz” is already here"]
        );
        // Never between a letter and its accent, or inside an emoji sequence.
        let accent = format!("{}e\u{301}xyz", "a".repeat(19));
        assert_eq!(lines(&accent), ["a".repeat(19), "e\u{301}xyz".to_string()]);
        let family = format!("{}👨\u{200d}👩\u{200d}👧 x", "a".repeat(19));
        assert_eq!(
            lines(&family),
            ["a".repeat(19), "👨\u{200d}👩\u{200d}👧 x".to_string()]
        );
        // Wherever the edge falls, with joiners, accents and skin tones taking no room, as drawn.
        let drawn = |t: &str| {
            t.chars().filter(|c| !matches!(c, '\u{200d}' | '\u{fe0f}' | '\u{300}'..='\u{36f}' | '\u{1f3fb}'..='\u{1f3ff}')).count() as f32 * 10.0
        };
        for one in [
            "👨\u{200d}👩\u{200d}👧",
            "👍\u{1f3fd}",
            "🇨🇦",
            "❤\u{fe0f}",
            "e\u{301}",
            "한",
            "\u{1112}\u{1161}\u{11ab}",
        ] {
            let s = one.repeat(8);
            for max in 1..=30 {
                let lines = title_lines(&s, max as f32 * 10.0, drawn);
                assert!(
                    lines.concat() == s && lines.iter().all(|l| l.len() % one.len() == 0),
                    "{one} in {max}: {lines:?}"
                );
            }
        }
        // An odd flag letter out is a character of its own, after the whole flags.
        assert_eq!(character_starts("🇨🇦🇨"), ["🇨🇦".len()]);
        // Too narrow for even a character: one still goes first, rather than an empty line.
        assert_eq!(
            title_lines("ab", 5.0, |t| t.chars().count() as f32 * 10.0),
            ["a", "b"]
        );
    }
}
