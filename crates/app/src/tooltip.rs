//! Tooltips: what a button that's only an icon does, and the whole of a name that's cut off.
//!
//! One shows once the pointer has rested on something, or the keyboard has stopped on a name
//! that's cut. While it's up, the next thing pointed at shows its own at once. Escape hides it and
//! does nothing else, and it stays while the pointer is on it (WCAG 1.4.13).
//!
//! Moving the pointer only notes what it's on. Whether a name is cut, which means measuring it, is
//! worked out when the wait is over.

use std::path::PathBuf;
use std::time::Instant;

use gannet_core::tokens::{motion, radius, size, spacing};

use crate::app::{App, Edit, FileDrag, HAIRLINE, Hit};
use crate::canvas::{Canvas, Rect};

/// What a tooltip can be about.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Spot {
    At(Hit),
    /// The preview's buttons, which its window takes clicks on as one.
    Play,
    Mute,
}

/// Where a tooltip goes. Each touches what it's about, so the pointer can move onto it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Side {
    /// On top of a cut name, its text starting where the name does: it covers no other row's
    /// name unless it needs more lines.
    Over,
    Below,
    Above,
    Left,
    Right,
}

#[derive(Debug, PartialEq)]
struct About {
    text: String,
    anchor: Rect,
    side: Side,
}

#[derive(Debug)]
pub struct Tip {
    spot: Spot,
    /// Put up by the keyboard, so the pointer leaving the window doesn't hide it.
    keyboard: bool,
    about: About,
    lines: Vec<String>,
    pub rect: Rect,
}

impl Tip {
    #[cfg(any(test, feature = "bench"))]
    pub fn text(&self) -> &str {
        &self.about.text
    }
}

#[derive(Debug, Default)]
pub struct Tips {
    pub shown: Option<Tip>,
    /// When one is due, what about, and whether the keyboard asked.
    due: Option<(Instant, Spot, bool)>,
    /// The pointer itself moved while the keyboard's was due, so it has its turn after that. What's
    /// under a still pointer changes too, when a key scrolls the list, and that doesn't count.
    pointer_waits: bool,
    /// What the pointer was on when a key or a click hid its tooltip, and the file, for a row. It
    /// has no other until the pointer has been somewhere else, or the row is another file's.
    quiet: Option<(Spot, Option<PathBuf>)>,
    /// Escape hid one and is still held, so its repeats do nothing either.
    escape_held: bool,
}

impl App {
    pub(crate) fn tip_due(&self) -> Option<Instant> {
        self.tips.due.map(|(t, ..)| t)
    }

    pub(crate) fn tip_on_timer(&mut self, now: Instant) {
        if let Some((_, spot, keyboard)) = self.tips.due.take_if(|(t, ..)| *t <= now) {
            let pointer_waits = std::mem::take(&mut self.tips.pointer_waits);
            self.show_tip(spot, keyboard);
            if pointer_waits {
                self.tip_pointer_moved();
            }
        }
    }

    /// The file a row shows.
    fn spot_file(&self, spot: Spot) -> Option<PathBuf> {
        let Spot::At(Hit::Row(row)) = spot else {
            return None;
        };
        Some(self.listing.as_ref()?.path(*self.rows.get(row)?))
    }

    /// What the pointer is on that can have a tooltip.
    fn pointer_spot(&self) -> Option<Spot> {
        match self.hover {
            Hit::PreviewBody => {
                let (x, y) = self.pointer;
                [Spot::Play, Spot::Mute]
                    .into_iter()
                    .find(|&s| self.tip_button(s).is_some_and(|b| b.rect.contains(x, y)))
            }
            h => Self::tip_spot(h),
        }
    }

    fn tip_spot(h: Hit) -> Option<Spot> {
        matches!(
            h,
            Hit::Back
                | Hit::Forward
                | Hit::Up
                | Hit::PaneButton
                | Hit::Tab(_)
                | Hit::CloseTab(_)
                | Hit::NewTab
                | Hit::EarlierTabs
                | Hit::LaterTabs
                | Hit::Crumb(_)
                | Hit::Place(_)
                | Hit::Eject(_)
                | Hit::Row(_)
                | Hit::JobCancel(_)
                | Hit::NoticeClose(_)
        )
        .then_some(Spot::At(h))
    }

    /// Whether `x`, `y`, which would be `hit`, is on the tooltip and not on what it's about: what's
    /// under it there can't be seen, so it takes no hover or clicks.
    pub(crate) fn on_tip(&self, x: i32, y: i32, hit: Hit) -> bool {
        self.tips
            .shown
            .as_ref()
            .is_some_and(|t| t.rect.contains(x, y) && Self::tip_spot(hit) != Some(t.spot))
    }

    /// The pointer moved, and `hover` says what it's on.
    pub(crate) fn tip_pointer_moved(&mut self) {
        let spot = self.pointer_spot();
        if let Some((q, file)) = &self.tips.quiet
            && Some(*q) == spot
            && *file == self.spot_file(*q)
        {
            return;
        }
        self.tips.quiet = None;
        if self.tips.due.is_some_and(|(.., keyboard)| keyboard) {
            self.tips.pointer_waits = true;
            return;
        }
        if self.tips.shown.as_ref().is_some_and(|t| t.keyboard) {
            // The keyboard's stays up until there's another to show, or the keyboard moves on.
            let on = self.tips.shown.as_ref().map(|t| t.spot) == spot;
            self.tips.due = spot
                .filter(|_| !on)
                .map(|s| (Instant::now() + motion::TOOLTIP_AFTER, s, false));
            return;
        }
        if let Some(t) = &self.tips.shown {
            let (x, y) = self.pointer;
            if Some(t.spot) == spot || t.rect.contains(x, y) {
                return;
            }
            self.hide_tip();
            if let Some(s) = spot {
                self.show_tip(s, false);
            }
            return;
        }
        self.tips.due = spot.map(|s| (Instant::now() + motion::TOOLTIP_AFTER, s, false));
    }

    pub(crate) fn tip_pointer_left(&mut self) {
        // One the keyboard put up, or is waiting for, has nothing to do with the pointer.
        if self.tips.shown.as_ref().is_some_and(|t| t.keyboard) {
            self.tips.due = None;
        } else if !self.tips.due.is_some_and(|(.., keyboard)| keyboard) {
            self.hide_tip();
        }
        self.tips.quiet = None;
    }

    /// A button was pressed. Whether the press was on a tooltip, and so for nothing under it.
    pub(crate) fn tip_pressed(&mut self) -> bool {
        let (x, y) = self.pointer;
        let hit = self.hit(x, y);
        let on = self.on_tip(x, y, hit);
        self.hide_tip();
        self.tips.quiet = self.pointer_spot().map(|s| (s, self.spot_file(s)));
        if on {
            self.set_hover(hit);
        }
        on
    }

    /// What's under the pointer scrolled.
    pub(crate) fn tip_scrolled(&mut self) {
        self.hide_tip();
        self.tip_pointer_moved();
    }

    /// Before a key does anything else. Whether it was Escape, and only hid a tooltip.
    pub(crate) fn tip_key(&mut self, escape: bool, repeat: bool) -> bool {
        if escape && repeat && self.tips.escape_held {
            return true;
        }
        let up = self.tips.shown.is_some();
        self.hide_tip();
        self.tips.quiet = self.pointer_spot().map(|s| (s, self.spot_file(s)));
        self.tips.escape_held = escape && up;
        self.tips.escape_held
    }

    /// After a key: the name the keyboard is on now gets a tooltip if it's cut.
    pub(crate) fn tip_after_key(&mut self) {
        if self.viewing() || self.pane.focus.is_some() || !matches!(self.edit, Edit::None) {
            return;
        }
        let at = self.side_focus().map(Hit::Place).or_else(|| {
            (self.cursor_shown && self.cursor < self.rows.len()).then_some(Hit::Row(self.cursor))
        });
        self.tips.due = at.map(|h| (Instant::now() + motion::TOOLTIP_AFTER, Spot::At(h), true));
    }

    /// Hides the tooltip if what it's about has changed, moved or been covered.
    pub(crate) fn tip_follow(&mut self) {
        let Some(spot) = self.tips.shown.as_ref().map(|t| t.spot) else {
            return;
        };
        let now = self.tip_about(spot);
        if self.tips.shown.as_ref().map(|t| &t.about) != now.as_ref() {
            self.hide_tip();
        }
    }

    pub(crate) fn hide_tip(&mut self) {
        self.tips.due = None;
        self.tips.pointer_waits = false;
        if let Some(t) = self.tips.shown.take() {
            self.invalidate(t.rect);
        }
    }

    pub(crate) fn tip_shown(&self) -> bool {
        self.tips.shown.is_some()
    }

    fn show_tip(&mut self, spot: Spot, keyboard: bool) {
        let Some(about) = self.tip_about(spot) else {
            return;
        };
        // The keyboard's can still be up when the pointer's is due.
        self.hide_tip();
        let (pad_x, pad_y, margin) = (
            self.px(spacing::SPACE_8),
            self.px(spacing::SPACE_5),
            self.px(spacing::SPACE_4),
        );
        let line = self.px(size::TOOLTIP_LINE);
        let a = about.anchor;
        let widest = match about.side {
            Side::Over => self.w - margin - pad_x - a.x,
            _ => self
                .px(size::TOOLTIP_MAX)
                .min(self.w - 2 * (margin + pad_x)),
        };
        let max = widest.max(self.px(size::TARGET)) as f32;
        let mut lines = Vec::new();
        let mut rest = about.text.clone();
        loop {
            // A line, and all that's left after it.
            let mut two =
                crate::text::title_lines(&rest, max, |s| self.text.measure(s)).into_iter();
            lines.extend(two.next());
            match two.next() {
                Some(r) => rest = r,
                None => break,
            }
        }
        let w = lines
            .iter()
            .map(|l| self.text.measure(l).ceil() as i32)
            .max()
            .unwrap_or(0)
            + 2 * pad_x;
        let more = (lines.len() as i32 - 1) * line;
        let h = if about.side == Side::Over {
            a.h
        } else {
            line + 2 * pad_y
        } + more;
        let (mid_x, mid_y) = (a.x + (a.w - w) / 2, a.y + (a.h - h) / 2);
        let (x, y) = match about.side {
            Side::Over => (a.x - pad_x, a.y),
            Side::Below if a.bottom() + h > self.h => (mid_x, a.y - h),
            Side::Below => (mid_x, a.bottom()),
            Side::Above => (mid_x, a.y - h),
            Side::Left => (a.x - w, mid_y),
            Side::Right => (a.right(), mid_y),
        };
        let rect = Rect::new(
            x.min(self.w - margin - w).max(0),
            y.min(self.h - h).max(0),
            w,
            h,
        );
        self.invalidate(rect);
        self.tips.shown = Some(Tip {
            spot,
            keyboard,
            about,
            lines,
            rect,
        });
    }

    /// What a tooltip about `spot` says, if it has one now.
    fn tip_about(&mut self, spot: Spot) -> Option<About> {
        let dragging = match &self.file_drag {
            Some(FileDrag::Active(_)) => true,
            Some(FileDrag::Band(b)) => b.active,
            _ => false,
        };
        if dragging
            || self.incoming.is_some()
            || self.menu.is_some()
            || self.dialog.is_some()
            || self.suggest.is_some()
            || self.carried_pin().is_some()
        {
            return None;
        }
        let l = self.layout();
        let hit = match spot {
            Spot::Play | Spot::Mute => {
                let b = self.tip_button(spot)?;
                let text = if b.key.is_empty() {
                    b.name.to_string()
                } else {
                    format!("{} ({})", b.name, b.key.to_uppercase())
                };
                return Some(About {
                    text,
                    anchor: b.rect,
                    side: Side::Above,
                });
            }
            Spot::At(hit) => hit,
        };
        let about = |text: String, anchor, side| Some(About { text, anchor, side });
        match hit {
            Hit::Back => about("Back (Alt+Left)".into(), self.nav_rect(0), Side::Below),
            Hit::Forward => about("Forward (Alt+Right)".into(), self.nav_rect(1), Side::Below),
            Hit::Up => about("Up (Alt+Up)".into(), self.nav_rect(2), Side::Below),
            Hit::PaneButton => {
                let text = match (self.pane_has_room(), self.pane.state.shown) {
                    (false, _) => "Make the window wider to see the preview pane",
                    (_, true) => "Hide preview pane (Alt+P)",
                    _ => "Show preview pane (Alt+P)",
                };
                about(text.into(), self.pane_button()?, Side::Below)
            }
            Hit::NewTab => about(
                "New tab (Ctrl+T)".into(),
                self.tab_strip()?.new,
                Side::Below,
            ),
            Hit::EarlierTabs => about(
                "Earlier tabs".into(),
                self.tab_strip()?.arrows?.0,
                Side::Below,
            ),
            Hit::LaterTabs => about(
                "Later tabs".into(),
                self.tab_strip()?.arrows?.1,
                Side::Below,
            ),
            Hit::CloseTab(i) if i < self.tabs.len() => {
                let text = if i == self.tabs.at() {
                    "Close tab (Ctrl+W)"
                } else {
                    "Close tab"
                };
                about(text.into(), self.tab_strip()?.close(i), Side::Below)
            }
            Hit::Tab(i) => {
                let (s, label) = (self.tab_strip()?, self.tab_labels().into_iter().nth(i)?);
                let room = s.close(i).x - s.tab(i).x - self.px(spacing::SPACE_12);
                (self.text.measure(&label) > room as f32).then(|| About {
                    text: label,
                    anchor: s.tab(i).intersect(s.view),
                    side: Side::Below,
                })
            }
            Hit::Eject(i) => about(self.eject_label(i)?, self.eject_rect(i)?, Side::Right),
            Hit::JobCancel(i) if i < self.visible_jobs().count().min(4) => {
                about("Stop".into(), self.panel_close_rect(i), Side::Left)
            }
            Hit::NoticeClose(i) if i < self.notices.len().min(4) => about(
                "Dismiss".into(),
                self.panel_close_rect(self.visible_jobs().count().min(4) + i),
                Side::Left,
            ),
            Hit::Crumb(i) if !matches!(self.edit, Edit::Path(_)) => {
                // Only the last can be cut, by the window's edge or the filter box: those before
                // it give way whole.
                let (x, w, path) = self.crumbs().into_iter().nth(i)?;
                let end = self.filter_rect().map_or(self.w, |r| r.x);
                (x + w > end).then(|| About {
                    text: self.crumb_label(&path),
                    anchor: Rect::new(x, l.toolbar.y, end - x, l.toolbar.h),
                    side: Side::Below,
                })
            }
            Hit::Place(i) => {
                let label = self.places.get(i)?.label.clone();
                let (x, max) = self.place_name_room(i);
                if self.text.measure(&label) <= max {
                    return None;
                }
                let row = Rect::new(x, self.place_top(i), max as i32, self.place_h());
                // The keyboard can be on one that's scrolled away.
                if !row.intersects(l.sidebar) {
                    return None;
                }
                // Over the name, it would cover an eject button beside it.
                about(
                    label,
                    row,
                    if self.eject_rect(i).is_some() {
                        Side::Below
                    } else {
                        Side::Over
                    },
                )
            }
            Hit::Row(row) if !matches!(self.edit, Edit::Rename { .. }) => {
                let listing = self.listing.clone()?;
                let &id = self.rows.get(row)?;
                let cols = self.name_columns(&listing);
                let size = self.size_text(&listing, id);
                let size_w = if size.is_empty() {
                    0.0
                } else {
                    self.text.measure(&size)
                };
                let name = String::from_utf8_lossy(listing.name(id)).into_owned();
                if self.text.measure(&name) <= self.name_room(&cols, size_w) {
                    return None;
                }
                let y = l.list.y + (row as f64 * l.row_h as f64 - self.scroll) as i32;
                let row = Rect::new(cols.name_x, y, cols.name_max as i32, l.row_h);
                // The cursor can be on one that's scrolled away.
                if !row.intersects(l.list) {
                    return None;
                }
                about(name, row, Side::Over)
            }
            _ => None,
        }
    }

    /// Over everything else in the window.
    pub(crate) fn paint_tip(&mut self, c: &mut Canvas) {
        let Some(t) = self.tips.shown.take() else {
            return;
        };
        if c.clip().intersects(t.rect) {
            let co = self.colors;
            let (r, rad) = (t.rect, self.px(radius::CONTROL));
            c.rrect(r, rad, co.control_border);
            c.rrect(
                Rect::new(
                    r.x + HAIRLINE,
                    r.y + HAIRLINE,
                    r.w - 2 * HAIRLINE,
                    r.h - 2 * HAIRLINE,
                ),
                rad - HAIRLINE,
                co.surface,
            );
            let line = self.px(size::TOOLTIP_LINE);
            let first = r.h - (t.lines.len() as i32 - 1) * line;
            let by = self.baseline(r.y, first);
            for (i, s) in t.lines.iter().enumerate() {
                self.text.draw_str(
                    c,
                    s,
                    (r.x + self.px(spacing::SPACE_8)) as f32,
                    by + i as i32 * line,
                    co.foreground,
                );
            }
        }
        self.tips.shown = Some(t);
    }
}
