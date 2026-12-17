//! Drawing the window. Each part checks the clip first, so a small change repaints little.

use gannet_core::listing::{SortKey, Stat};
use gannet_core::places::PlaceKind;
use gannet_core::time;
use gannet_core::tokens::{radius, scale, size, spacing};

use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use crate::app::{
    Action, ActiveDrag, App, Dialog, DragGhost, Edit, FieldIn, FileDrag, GoneButton, HAIRLINE, Hit,
    Pane, icon_for,
};
use crate::canvas::{Canvas, Rect, Region};
use crate::connect::{AskKind, ServerAsk, Stop as ServerStop, more_label};
use crate::field::Field;
use crate::format;
use crate::format_drive::{FormatAsk, Stop as FormatStop};
use crate::icons::Icon;
use crate::ime::Composing;
use crate::rename_many::{Focus, RenameMany};

/// Where the list's columns are.
#[derive(Clone, Copy)]
pub(crate) struct NameColumns {
    pub date_x: i32,
    pub name_x: i32,
    /// The location column's place and width, where it shows.
    pub origin: Option<(i32, i32)>,
    /// How wide a name can be beside a short size.
    pub name_max: f32,
}

/// What the list had on it when it was last drawn: how far right its names reached and how far
/// left its sizes did, the rows whose background isn't plain, and what the sizes and dates said.
#[derive(Debug, PartialEq)]
pub(crate) struct ListInk {
    area: Rect,
    row_h: i32,
    left: i32,
    right: i32,
    /// Each such row's top, and whether it's selected, pointed at and the cursor's.
    strips: Vec<(i32, [bool; 3])>,
    words: u64,
    status: String,
}

impl ListInk {
    /// What has to be drawn again to go from this to `next`.
    fn changes(&self, next: &ListInk, out: &mut Region, status: Rect) {
        let a = self.area;
        let (left, right) = (self.left.max(next.left), self.right.min(next.right));
        if left >= right {
            out.add(a);
        } else {
            out.add(Rect::new(a.x, a.y, left - a.x, a.h));
            out.add(Rect::new(right, a.y, a.right() - right, a.h));
            let only = |these: &ListInk, those: &ListInk| {
                these
                    .strips
                    .iter()
                    .filter(|s| those.row_h != these.row_h || !those.strips.contains(s))
                    .map(|&(y, _)| Rect::new(left, y, right - left, these.row_h).intersect(a))
                    .collect::<Vec<_>>()
            };
            only(self, next)
                .into_iter()
                .chain(only(next, self))
                .for_each(|r| out.add(r));
        }
        if self.status != next.status {
            out.add(status);
        }
    }
}

impl App {
    pub fn paint(&mut self, c: &mut Canvas) {
        self.typing_drawn = self.typing_place();
        self.typing_drawn_id = self.typing_drawn.map(|place| self.field_id(place));
        if self.viewer {
            self.paint_preview(c);
            return self.paint_tip(c);
        }
        let l = self.layout();
        let clip = c.clip();
        if clip.intersects(l.list) {
            self.paint_list(c);
        }
        if clip.intersects(l.pane) {
            self.paint_pane(c);
        }
        if clip.intersects(l.header) {
            self.paint_header(c);
        }
        if clip.intersects(l.sidebar) {
            self.paint_sidebar(c);
        }
        if clip.intersects(l.toolbar) {
            self.paint_toolbar(c);
        }
        if clip.intersects(l.tab_bar) {
            self.paint_tabs(c);
        }
        if clip.intersects(l.trash_bar) {
            self.paint_trash_bar(c);
        }
        if clip.intersects(l.notices) {
            self.paint_notices(c);
        }
        if clip.intersects(l.status) {
            self.paint_status(c);
        }
        if let Some(FileDrag::Band(b)) = &self.file_drag
            && !b.rect.is_empty()
        {
            let co = self.colors;
            c.tint(b.rect, co.accent, scale::BAND_TINT as u32);
            c.frame(b.rect, HAIRLINE, co.accent_mark);
        }
        if self.suggest.is_some() {
            self.paint_suggestions(c);
        }
        if self.menu.is_some() {
            self.paint_menu(c);
        }
        if self.dialog.is_some() {
            self.paint_dialog(c);
        }
        self.paint_drag_label(c);
        self.paint_tip(c);
    }

    /// The target a drag is over, if it's this row or place.
    pub(crate) fn is_drop_target(&self, hit: Hit) -> bool {
        matches!(&self.file_drag, Some(FileDrag::Active(ActiveDrag { target: Some(t), .. })) if t.hit == hit)
            || self
                .incoming
                .as_ref()
                .and_then(|i| i.target.as_ref())
                .is_some_and(|t| t.hit == hit)
    }

    /// What a drag carries: its row, as it looks in the list, with a stack and a count if
    /// it's several.
    pub(crate) fn paint_ghost(&mut self, c: &mut Canvas, g: &DragGhost, r: Rect) {
        let co = self.colors;
        let radius = self.px(radius::CONTROL);
        let stack = if g.count > 1 {
            self.px(spacing::SPACE_4)
        } else {
            0
        };
        let row = Rect::new(r.x, r.y, r.w - stack, r.h - stack);
        if stack > 0 {
            let behind = Rect::new(r.x + stack, r.y + stack, row.w, row.h);
            c.rrect(behind, radius, co.border);
        }
        c.rrect(row, radius, co.accent);
        let inset = self.px(size::BORDER_WIDTH);
        c.rrect(
            Rect::new(
                row.x + inset,
                row.y + inset,
                row.w - inset * 2,
                row.h - inset * 2,
            ),
            radius,
            co.selection,
        );
        let icon = self.px(size::ICON);
        let tint = if g.kind.is_dirlike() {
            co.on_selection
        } else {
            co.on_selection_muted
        };
        self.icons.draw(
            c,
            icon_for(g.kind, &g.name),
            row.x + self.px(spacing::SPACE_10),
            row.y + (row.h - icon) / 2,
            icon,
            tint,
        );
        let badge = g.count.to_string();
        let badge_w = if g.count > 1 {
            self.text.measure(&badge).ceil() as i32 + self.px(spacing::SPACE_12)
        } else {
            0
        };
        let tx = (row.x + self.px(size::GHOST_NAME_INSET)) as f32;
        let right = row.right()
            - self.px(spacing::SPACE_8)
            - if badge_w > 0 {
                badge_w + self.px(spacing::SPACE_6)
            } else {
                0
            };
        let by = self.baseline(row.y, row.h);
        let name = String::from_utf8_lossy(&g.name).into_owned();
        self.text
            .draw_fitted(c, &name, tx, by, right as f32 - tx, co.on_selection);
        if badge_w > 0 {
            let h = self.px(size::BADGE_HEIGHT);
            let pill = Rect::new(
                row.right() - self.px(spacing::SPACE_6) - badge_w,
                row.y + (row.h - h) / 2,
                badge_w,
                h,
            );
            c.rrect(pill, h / 2, co.accent);
            self.text.draw_str(
                c,
                &badge,
                (pill.x + self.px(spacing::SPACE_6)) as f32,
                self.baseline(pill.y, pill.h),
                co.on_accent,
            );
        }
    }

    fn paint_drag_label(&mut self, c: &mut Canvas) {
        if let Some(FileDrag::Active(d)) = &self.file_drag
            && !d.ghost_at.is_empty()
        {
            let (ghost, at) = (d.ghost.clone(), d.ghost_at);
            self.paint_ghost(c, &ghost, at);
        }
        let (label, r) = if let Some(FileDrag::Active(d)) = &self.file_drag {
            (self.drag_label(d), d.label)
        } else if let Some(i) = &self.incoming
            && let Some(t) = &i.target
        {
            (self.incoming_label(i, t), i.label)
        } else {
            return;
        };
        if r.is_empty() {
            return;
        }
        let co = self.colors;
        let radius = self.px(radius::CONTROL);
        c.rrect(r, radius, co.accent);
        let (x, by, max) = (
            (r.x + self.px(spacing::SPACE_8)) as f32,
            self.baseline(r.y, r.h),
            (r.w - self.px(spacing::SPACE_16)) as f32,
        );
        self.text.draw_fitted(c, &label, x, by, max, co.on_accent);
    }

    /// A dialog's title, in the title text (bold, and bigger than the message under it), centred
    /// in its row as any line is.
    fn draw_dialog_title(
        &mut self,
        c: &mut Canvas,
        lines: &[String],
        x: f32,
        top: i32,
        row: i32,
        max: f32,
    ) {
        let color = self.colors.foreground;
        let t = self.title_text();
        let by = top + ((row as f32 + t.ascent - t.descent) / 2.0).round() as i32;
        // The second of two lines can still be too long: it's cut in the middle, so the end of
        // a name and of the question show.
        for (i, line) in lines.iter().enumerate() {
            t.draw_fitted(c, line, x, by + row * i as i32, max, color);
        }
    }

    /// The baseline that centers a line of text in a row.
    pub(crate) fn baseline(&self, top: i32, h: i32) -> i32 {
        top + ((h as f32 + self.text.ascent - self.text.descent) / 2.0).round() as i32
    }

    pub(crate) fn with_clip(c: &mut Canvas, r: Rect, f: impl FnOnce(&mut Canvas)) {
        let old = c.clip();
        c.set_clip(old.intersect(r));
        if !c.clip().is_empty() {
            f(c);
        }
        c.set_clip(old);
    }

    /// The Trash's strip: how much is in it on the left, and Empty Trash on the right, drawn
    /// like a dialog's button. It asks before anything goes.
    fn paint_trash_bar(&mut self, c: &mut Canvas) {
        let l = self.layout();
        let Some(r) = self.empty_trash_rect() else {
            return;
        };
        let co = self.colors;
        let b = l.trash_bar;
        c.fill(b, co.surface);
        c.fill(
            Rect::new(b.x, b.bottom() - HAIRLINE, b.w, HAIRLINE),
            co.border,
        );
        let total = self.listing.as_ref().map_or(0, |l| l.len());
        let line = format!("{} in the Trash", format::count(total, "item", "items"));
        let by = self.baseline(b.y, b.h);
        self.text.draw_fitted(
            c,
            &line,
            (b.x + self.px(spacing::SPACE_14)) as f32,
            by,
            (r.x - b.x - self.px(spacing::SPACE_14 * 2.0)) as f32,
            co.muted,
        );
        let on = self.can_empty_trash();
        let bg = if on && self.hover == Hit::EmptyTrash {
            co.button_hover()
        } else {
            co.hover
        };
        // Drawn at a control's height in the middle of the strip-tall space that takes its
        // clicks, and with larger targets as tall as leaves the strip's edges showing around it.
        let h = self
            .target(size::CONTROL_HEIGHT)
            .min(r.h - self.px(spacing::SPACE_6));
        let pill = Rect::new(r.x, r.y + (r.h - h) / 2, r.w, h);
        c.rrect(pill, self.px(radius::CONTROL), bg);
        let w = self.text.measure("Empty Trash");
        self.text.draw_str(
            c,
            "Empty Trash",
            r.x as f32 + (r.w as f32 - w) / 2.0,
            self.baseline(pill.y, pill.h),
            if on { co.foreground } else { co.muted },
        );
    }

    /// Restore and Go to, under a gone folder's message. Restore, the way back, is filled with
    /// the accent as a dialog's default button is; Go to is drawn as Empty Trash is. The one
    /// with the keyboard has the focus outline around it, so it isn't told by colour alone.
    fn paint_gone_buttons(&mut self, c: &mut Canvas) {
        let co = self.colors;
        let focus = self
            .gone
            .as_ref()
            .and_then(|g| g.focus)
            .filter(|_| self.side_focus().is_none() && matches!(self.edit, Edit::None));
        for (b, label, r) in self.gone_buttons() {
            let hover = self.hover == Hit::Gone(b);
            let (bg, fg) = match b {
                GoneButton::Restore => (
                    if hover { co.accent_hover } else { co.accent },
                    co.on_accent,
                ),
                GoneButton::GoTo => (
                    if hover { co.button_hover() } else { co.hover },
                    co.foreground,
                ),
            };
            // Drawn at a control's height inside the 44 px it takes clicks across.
            let h = self.target(size::CONTROL_HEIGHT).min(r.h);
            let pill = Rect::new(r.x, r.y + (r.h - h) / 2, r.w, h);
            // The hover fill is too faint against the list to show the button's shape, so Go to
            // has a control's outline, drawn as the rounded shape under the fill. Restore's accent
            // fill is 3:1 on its own.
            let r_px = self.px(radius::CONTROL);
            if b == GoneButton::GoTo {
                c.rrect(pill, r_px, co.control_border);
                let inner = Rect::new(
                    pill.x + HAIRLINE,
                    pill.y + HAIRLINE,
                    pill.w - 2 * HAIRLINE,
                    pill.h - 2 * HAIRLINE,
                );
                c.rrect(inner, (r_px - HAIRLINE).max(0), bg);
            } else {
                c.rrect(pill, r_px, bg);
            }
            // A long name is cut short only when the window is too narrow for all of it.
            let room = (r.w - self.px(spacing::SPACE_14 * 2.0)) as f32 + 1.0;
            let w = self.text.measure(&label).min(room);
            self.text.draw_fitted(
                c,
                &label,
                r.x as f32 + (r.w as f32 - w) / 2.0,
                self.baseline(pill.y, pill.h),
                room,
                fg,
            );
            if focus == Some(b) {
                let gap = self.px(spacing::SPACE_2);
                let ring = Rect::new(
                    pill.x - 2 * gap,
                    pill.y - 2 * gap,
                    pill.w + 4 * gap,
                    pill.h + 4 * gap,
                );
                c.frame(ring, self.px(size::FOCUS_OUTLINE).max(1), co.accent_mark);
            }
        }
    }

    fn paint_toolbar(&mut self, c: &mut Canvas) {
        let l = self.layout();
        let co = self.colors;
        c.fill(l.toolbar, co.surface);
        c.fill(
            Rect::new(0, l.toolbar.bottom() - HAIRLINE, l.toolbar.w, HAIRLINE),
            co.border,
        );
        let icon = self.px(size::ICON);
        let buttons = [
            (Hit::Back, Icon::Back, self.history.can_go_back()),
            (Hit::Forward, Icon::Forward, self.history.can_go_forward()),
            (Hit::Up, Icon::Up, self.up_target().is_some()),
        ];
        for (i, (hit, ic, on)) in buttons.into_iter().enumerate() {
            // The highlight shows all the button takes clicks across.
            let b = self.nav_rect(i);
            if on && self.hover == hit {
                let inset = if self.large_targets {
                    self.px(spacing::SPACE_2)
                } else {
                    self.px(spacing::SPACE_6)
                };
                c.rrect(
                    Rect::new(b.x, b.y + inset, b.w, b.h - 2 * inset),
                    self.px(radius::CONTROL),
                    co.hover,
                );
            }
            self.icons.draw(
                c,
                ic,
                b.x + (b.w - icon) / 2,
                b.y + (b.h - icon) / 2,
                icon,
                if on { co.foreground } else { co.border },
            );
        }
        self.paint_pane_button(c);
        let y = self.baseline(0, l.toolbar.h);
        if let Edit::Path(f) = &self.edit {
            let f = f.clone();
            let r = self.path_box();
            self.paint_field(c, r, &f, true, FieldIn::Window);
        } else {
            let crumbs = self.crumbs();
            let last = crumbs.len().saturating_sub(1);
            let gap = self.px(spacing::SPACE_14);
            // With larger targets, the highlight shows all of the crumb's height that takes clicks.
            let inset = if self.large_targets {
                self.px(spacing::SPACE_2)
            } else {
                self.px(spacing::SPACE_8)
            };
            for (i, (x, w, path)) in crumbs.into_iter().enumerate() {
                if self.hover == Hit::Crumb(i) {
                    c.rrect(
                        Rect::new(x, inset, w, l.toolbar.h - 2 * inset),
                        self.px(radius::CONTROL),
                        co.hover,
                    );
                }
                let label = self.crumb_label(&path);
                // In the middle, for a crumb made wider than its name.
                let tx = x as f32 + (w as f32 - self.text.measure(&label)) / 2.0;
                self.text.draw_str(
                    c,
                    &label,
                    tx.max((x + self.px(spacing::SPACE_6)) as f32),
                    y,
                    if i == last { co.foreground } else { co.muted },
                );
                if i != last {
                    self.icons.draw(
                        c,
                        Icon::Crumb,
                        x + w + (gap - self.px(size::CRUMB_ARROW)) / 2,
                        (l.toolbar.h - self.px(size::CRUMB_ARROW)) / 2,
                        self.px(size::CRUMB_ARROW),
                        co.muted,
                    );
                }
            }
        }
        if let Some(r) = self.filter_rect() {
            let focused = matches!(self.edit, Edit::Filter(_));
            let f = match &self.edit {
                Edit::Filter(f) => f.clone(),
                _ => Field::new(&self.filter),
            };
            self.paint_field(c, r, &f, focused, FieldIn::Window);
            // An empty box says how far it reaches.
            if f.text.is_empty() && !(focused && self.composing_in(FieldIn::Window).is_some()) {
                let hint = if self.search_below {
                    "Search here and below"
                } else {
                    "Filter this folder"
                };
                let by = self.baseline(r.y, r.h);
                self.text.draw_fitted(
                    c,
                    hint,
                    (r.x + self.px(spacing::SPACE_10)) as f32,
                    by,
                    (r.w - self.px(spacing::SPACE_18)) as f32,
                    co.muted,
                );
            }
        }
    }

    /// What an input method is composing in the field at `place`, as it's drawn there.
    fn composing_in(&self, place: FieldIn) -> Option<Composing> {
        let (at, _, secret) = self.typing_drawn?;
        let (c, _) = self.composing.as_ref().filter(|_| at == place)?;
        Some(if secret { c.dotted() } else { c.clone() })
    }

    /// `place` is which of the window's fields this is, for what an input method is composing in
    /// the one with the keyboard.
    pub(crate) fn paint_field(
        &mut self,
        c: &mut Canvas,
        r: Rect,
        f: &Field,
        focused: bool,
        place: FieldIn,
    ) {
        let co = self.colors;
        let composing = if focused {
            self.composing_in(place)
        } else {
            None
        };
        let shown = composing.as_ref().map(|p| p.shown_in(f));
        let (f, under) = shown.as_ref().map_or((f, None), |(f, at)| (f, Some(*at)));
        c.rrect(r, self.px(radius::CONTROL), co.base);
        // Red while what's typed can't be used, as the error under it is.
        c.frame(
            r,
            HAIRLINE,
            if f.error.is_some() {
                co.danger
            } else if focused {
                co.accent_mark
            } else {
                co.control_border
            },
        );
        let inner = Rect::new(
            r.x + self.px(spacing::SPACE_8),
            r.y,
            r.w - self.px(spacing::SPACE_16),
            r.h,
        );
        let y = self.baseline(r.y, r.h);
        let caret_x = self.text.measure(&f.text[..f.caret]);
        let x0 = self.field_text_x(r, f);
        let (a, b) = f.selection();
        let (sa, sb) = (
            self.text.measure(&f.text[..a]),
            self.text.measure(&f.text[..b]),
        );
        let Rect {
            y: line_y, h: line, ..
        } = self.field_line(r);
        if focused && self.typing_drawn.is_some_and(|(at, ..)| at == place) {
            // Kept inside the box, as the caret is drawn.
            let caret = Rect::new(
                ((x0 + caret_x) as i32).clamp(inner.x, inner.right().max(inner.x)),
                line_y,
                1,
                line,
            );
            self.caret_drawn = self.typing_drawn_id.map(|id| (id, caret));
        }
        // The text being composed is underlined, whatever part of it is being chosen.
        let underline = under.map(|(a, b)| {
            (
                self.text.measure(&f.text[..a]),
                self.text.measure(&f.text[..b]),
            )
        });
        let thick = self.px(HAIRLINE).max(1);
        let text = &mut self.text;
        Self::with_clip(c, inner, |c| {
            if focused && a != b {
                c.fill(
                    Rect::new((x0 + sa) as i32, line_y, (sb - sa) as i32, line),
                    co.selection,
                );
            }
            text.draw_str(c, &f.text, x0, y, co.foreground);
            if let Some((ua, ub)) = underline {
                c.fill(
                    Rect::new(
                        (x0 + ua) as i32,
                        line_y + line - thick,
                        (ub - ua) as i32,
                        thick,
                    ),
                    co.foreground,
                );
            }
            if focused && composing.as_ref().is_none_or(|p| p.cursor.is_some()) {
                c.fill(
                    Rect::new((x0 + caret_x) as i32, line_y, 1, line),
                    co.foreground,
                );
            }
        });
    }

    /// Where a field's text starts: scrolled left to keep the caret in view when the text is
    /// longer than the box.
    pub(crate) fn field_text_x(&mut self, r: Rect, f: &Field) -> f32 {
        let inner_w = r.w - self.px(spacing::SPACE_16);
        let shift = (self.text.measure(&f.text[..f.caret]) - inner_w as f32 + 2.0).max(0.0);
        (r.x + self.px(spacing::SPACE_8)) as f32 - shift
    }

    /// The line a field's text is drawn on.
    pub(crate) fn field_line(&self, r: Rect) -> Rect {
        let line = self.text.line_height() as i32;
        Rect::new(r.x, r.y + (r.h - line) / 2, r.w, line)
    }

    /// Where the rename or new folder field is drawn, as `paint_list` draws it.
    pub(crate) fn name_field_rect(&self) -> Option<Rect> {
        let l = self.layout();
        let area = l.list;
        let name_x = area.x + self.px(size::NAME_INSET);
        let name_max = |app: &Self| {
            let date_x = area.right() - app.px(spacing::SPACE_14) - l.col_date;
            let size_x = date_x - l.col_size;
            let many = app
                .listing
                .as_ref()
                .is_some_and(|li| li.is_trash() || li.is_recent() || li.search().is_some());
            let origin = app.origin_column(area, size_x).filter(|_| many);
            origin.map_or(size_x, |(ox, _)| ox) - app.px(spacing::SPACE_10) - name_x
        };
        let box_h = (l.row_h - self.px(spacing::SPACE_2)).max(1);
        match &self.edit {
            Edit::NewFolder(_) if self.rows.is_empty() => Some(Rect::new(
                name_x - self.px(spacing::SPACE_4),
                area.y + 1,
                self.px(size::NEW_FOLDER_FIELD),
                l.row_h - self.px(spacing::SPACE_2),
            )),
            Edit::NewFolder(_) => Some(Rect::new(
                name_x - self.px(spacing::SPACE_4),
                self.new_folder_row_y() + 1,
                name_max(self) + self.px(spacing::SPACE_8),
                l.row_h - self.px(spacing::SPACE_2),
            )),
            Edit::Rename { name, path, .. } => {
                let li = self.listing.as_ref()?;
                let row = self.rows.iter().position(|&id| {
                    li.name(id) == name.as_slice()
                        && (li.search().is_none() || li.path(id) == *path)
                })?;
                let first = (self.scroll / l.row_h.max(1) as f64) as usize;
                let offset = (self.scroll - first as f64 * l.row_h as f64) as i32;
                let y = area.y + (row as i32 - first as i32) * l.row_h - offset;
                // The width the field was last drawn at, which a wide count beside it narrows.
                let w = self
                    .rename_room
                    .unwrap_or_else(|| name_max(self).max(self.px(size::TARGET)));
                Some(Rect::new(
                    name_x - self.px(spacing::SPACE_4),
                    y + 1,
                    w + self.px(spacing::SPACE_8),
                    box_h,
                ))
            }
            _ => None,
        }
    }

    /// The top of a new folder's row: the room above the first row, which scrolls with it.
    /// Worked out as the rows' places are, so it meets the first row at any scroll.
    fn new_folder_row_y(&self) -> i32 {
        let l = self.layout();
        let row_h = l.row_h.max(1);
        let first = (self.scroll / row_h as f64) as usize;
        let offset = (self.scroll - first as f64 * row_h as f64) as i32;
        l.list.y - first as i32 * row_h - offset - self.list_lead() as i32
    }

    /// Where the rename or new folder field's error is drawn, while it has one: the row under
    /// the field, or the one above it when the field is on the last row that shows. Its box
    /// covers that row's name, so the error can't be read as the row's name.
    pub(crate) fn name_error_rect(&self) -> Option<Rect> {
        self.name_field()?.error.as_ref()?;
        let l = self.layout();
        // Not for a field scrolled out of view, whose error would show only in part.
        let field = self.name_field_rect().filter(|f| f.intersects(l.list))?;
        // The field sits a pixel inside its row.
        let below = Rect::new(l.list.x, field.y - 1 + l.row_h, l.list.w, l.row_h);
        let above = Rect::new(l.list.x, field.y - 1 - l.row_h, l.list.w, l.row_h);
        Some(if below.bottom() > l.list.bottom() && above.y >= l.list.y {
            above
        } else {
            below
        })
    }

    /// The error's box, lined up with the field: as wide as the field, or wider where the
    /// field is narrow, as when the window is.
    pub(crate) fn name_error_box(&self) -> Option<Rect> {
        let (row, field) = (self.name_error_rect()?, self.name_field_rect()?);
        let w = field
            .w
            .max(self.px(size::NAME_FIELD_MIN))
            .min(row.right() - self.px(spacing::SPACE_8) - field.x)
            .max(field.w);
        Some(Rect::new(field.x, row.y + 1, w, field.h))
    }

    /// What the error covers of the row it's on, which takes its clicks: only the box, so the
    /// row's icon, size and date still show. A box wider than the name column, as in a narrow
    /// window, covers the rest of the row too, so no size or date is cut through.
    pub(crate) fn name_error_cover(&self) -> Option<Rect> {
        let (row, field, r) = (
            self.name_error_rect()?,
            self.name_field_rect()?,
            self.name_error_box()?,
        );
        let right = if r.right() > field.right() {
            row.right()
        } else {
            r.right() + 1
        };
        Some(Rect::new(r.x - 1, row.y, right - (r.x - 1), row.h).intersect(row))
    }

    /// The rename or new folder field's error: an alert icon and why the name can't be used, in
    /// the red text colour on the window's colour, in a box lined up with the field and outlined
    /// in red, as the field is.
    fn paint_name_error(&mut self, c: &mut Canvas) {
        let (Some(cover), Some(r), Some(why)) = (
            self.name_error_cover(),
            self.name_error_box(),
            self.name_field().and_then(|f| f.error.clone()),
        ) else {
            return;
        };
        let co = self.colors;
        c.fill(cover, co.base);
        c.rrect(r, self.px(radius::CONTROL), co.base);
        c.frame(r, HAIRLINE, co.danger);
        let icon = self.px(size::ICON);
        let x = r.x + self.px(spacing::SPACE_8);
        self.icons
            .draw(c, Icon::Alert, x, r.y + (r.h - icon) / 2, icon, co.danger);
        let tx = x + icon + self.px(spacing::SPACE_6);
        let by = self.baseline(r.y, r.h);
        self.text.draw_fitted(
            c,
            &why,
            tx as f32,
            by,
            (r.right() - self.px(spacing::SPACE_8) - tx) as f32,
            co.danger,
        );
    }

    /// A pane's scroll bar thumb, with its right edge at `right`.
    fn paint_scrollbar(&mut self, c: &mut Canvas, pane: Pane, right: i32) {
        let area = self.pane_rect(pane);
        let (ty, th) = self.scrollbar_thumb(pane);
        let w = self.px(size::SCROLLBAR);
        let co = self.colors;
        let color = if self.hover == Hit::Scrollbar(pane) {
            co.muted
        } else {
            co.control_border
        };
        c.rrect(
            Rect::new(right - w - self.px(spacing::SPACE_3), area.y + ty, w, th),
            w / 2,
            color,
        );
    }

    fn paint_sidebar(&mut self, c: &mut Canvas) {
        let l = self.layout();
        let co = self.colors;
        c.fill(l.sidebar, co.surface);
        c.fill(
            Rect::new(
                l.sidebar.right() - HAIRLINE,
                l.sidebar.y,
                HAIRLINE,
                l.sidebar.h,
            ),
            co.border,
        );
        // Places scrolled out of view mustn't spill over the toolbar or the status bar.
        Self::with_clip(c, l.sidebar, |c| self.paint_places(c));
        if self.scrollbar_visible(Pane::Sidebar) {
            self.paint_scrollbar(c, Pane::Sidebar, l.sidebar.right() - HAIRLINE);
        }
    }

    fn paint_places(&mut self, c: &mut Canvas) {
        let l = self.layout();
        let co = self.colors;
        // The scroll bar's room, when there is one, comes off the rows' right.
        let room = self.side_bar_room();
        let row = self.place_h();
        let icon = self.px(size::ICON);
        // Worked out while the places are still here: they're moved out while they're drawn.
        let ejects: Vec<Option<Rect>> =
            (0..self.places.len()).map(|i| self.eject_rect(i)).collect();
        let names: Vec<(i32, f32)> = (0..self.places.len())
            .map(|i| self.place_name_room(i))
            .collect();
        let tops: Vec<i32> = (0..self.places.len()).map(|i| self.place_top(i)).collect();
        let heading = self.px(crate::app::SIDEBAR_HEADING);
        for (h, label) in self.sidebar_headings() {
            let by = self.baseline(tops[h] - heading, heading);
            self.text.draw_fitted(
                c,
                label,
                (l.sidebar.x + self.px(spacing::SPACE_14)) as f32,
                by,
                (l.sidebar.w - self.px(spacing::SPACE_14 * 2.0) - room) as f32,
                co.muted,
            );
        }
        // A drag that can't go to the Trash shows it dimmed, like a button that can't be pressed.
        let trash_off = self.trash_unavailable();
        let carried = self.carried_pin().map(std::path::Path::to_path_buf);
        let keyboard = self.side_focus();
        let places = std::mem::take(&mut self.places);
        for (i, p) in places.iter().enumerate() {
            let y = tops[i];
            let r = Rect::new(
                l.sidebar.x + self.px(spacing::SPACE_6),
                y,
                l.sidebar.w - self.px(spacing::SPACE_6 + spacing::SPACE_7) - room,
                row,
            );
            let here = self.is_here(p);
            let target = self.is_drop_target(Hit::Place(i));
            let bg = if target {
                co.drop_target
            } else if here {
                co.selection
            } else if self.hover == Hit::Place(i) {
                co.hover
            } else {
                co.surface
            };
            // The place the keyboard is on has an outline, as the list's cursor does: the mark's
            // colour, with the place's own inside it.
            let radius = self.px(radius::CONTROL);
            if keyboard == Some(i) {
                let t = self.px(size::FOCUS_OUTLINE);
                c.rrect(
                    r,
                    radius,
                    if here && !target {
                        co.selection_mark
                    } else {
                        co.accent_mark
                    },
                );
                c.rrect(
                    Rect::new(r.x + t, r.y + t, r.w - t * 2, r.h - t * 2),
                    radius - t,
                    bg,
                );
            } else if bg != co.surface {
                c.rrect(r, radius, bg);
            }
            // The place being shown has a bar, as selected rows do.
            if here && !target {
                c.fill(
                    Rect::new(
                        r.x,
                        r.y + self.px(spacing::SPACE_5),
                        self.px(size::SELECTION_BAR),
                        r.h - self.px(spacing::SPACE_5 * 2.0),
                    ),
                    co.selection_mark,
                );
            }
            let ic = match p.kind {
                PlaceKind::Disk if p.volume.as_ref().is_some_and(|v| v.locked) => Icon::Lock,
                PlaceKind::Home => Icon::Home,
                PlaceKind::Recent => Icon::Recent,
                PlaceKind::Trash => Icon::Trash,
                PlaceKind::Disk => Icon::Disk,
                PlaceKind::Network => Icon::Server,
                PlaceKind::Connect => Icon::Connect,
                PlaceKind::Documents => Icon::Document,
                PlaceKind::Downloads => Icon::Download,
                PlaceKind::Music => Icon::Audio,
                PlaceKind::Pictures => Icon::Image,
                PlaceKind::Videos => Icon::Video,
                PlaceKind::Pinned => Icon::Folder,
            };
            // A pin being carried elsewhere is dimmed where it was, like the Trash a drag can't use.
            let off = (trash_off && p.kind == PlaceKind::Trash)
                || (p.kind == PlaceKind::Pinned && carried.as_ref() == Some(&p.path));
            self.icons.draw(
                c,
                ic,
                r.x + self.px(spacing::SPACE_8),
                y + (row - icon) / 2,
                icon,
                if here {
                    co.on_selection
                } else if off {
                    co.border
                } else {
                    co.muted
                },
            );
            let (tx, max) = names[i];
            // A drive that's busy, or not mounted yet, is quieter than the rest, as is a share
            // being disconnected.
            let waiting = p
                .volume
                .as_ref()
                .is_some_and(|v| v.mount.is_none() || self.drive_busy(v))
                || (p.kind == PlaceKind::Network && self.shares_busy.contains(&p.path));
            let color = if here {
                co.on_selection
            } else if off {
                co.border
            } else if waiting {
                co.muted
            } else {
                co.foreground
            };
            let eject = ejects[i];
            let by = self.baseline(y, row);
            self.text
                .draw_fitted(c, &p.label, tx as f32, by, max, color);
            if let Some(area) = eject {
                // The highlight covers all of the space that takes the button's clicks, so what
                // lights up is what a click there does. The icon stays where it was.
                if self.hover == Hit::Eject(i) {
                    c.rrect(
                        Rect::new(
                            area.x + self.px(spacing::SPACE_2),
                            area.y + self.px(spacing::SPACE_3),
                            area.w - self.px(spacing::SPACE_4),
                            area.h - self.px(spacing::SPACE_6),
                        ),
                        self.px(radius::HIGHLIGHT),
                        if here { co.accent } else { co.border },
                    );
                }
                let e = self.eject_face(area);
                let s = self.px(size::ICON);
                let ink = match (here, self.hover == Hit::Eject(i)) {
                    (true, true) => co.on_accent,
                    (true, false) => co.on_selection,
                    _ => co.muted,
                };
                self.icons.draw(
                    c,
                    Icon::Eject,
                    e.x + (e.w - s) / 2,
                    e.y + (e.h - s) / 2,
                    s,
                    ink,
                );
            }
        }
        self.places = places;
        // Where a pin or a dragged folder would land among the pins.
        if let Some(y) = self.pin_bar() {
            let h = self.px(size::DROP_LINE).max(2);
            c.rrect(
                Rect::new(
                    l.sidebar.x + self.px(spacing::SPACE_8),
                    y - h / 2,
                    l.sidebar.w - self.px(size::PIN_LINE_TRIM) - room,
                    h,
                ),
                h / 2,
                co.accent_mark,
            );
        }
    }

    fn paint_header(&mut self, c: &mut Canvas) {
        let l = self.layout();
        let co = self.colors;
        c.fill(l.header, co.base);
        c.fill(
            Rect::new(
                l.header.x,
                l.header.bottom() - HAIRLINE,
                l.header.w,
                HAIRLINE,
            ),
            co.border,
        );
        let date_x = l.header.right() - self.px(spacing::SPACE_14) - l.col_date;
        let size_x = date_x - l.col_size;
        let name_x = l.header.x + self.px(spacing::SPACE_14);
        let y = self.baseline(l.header.y, l.header.h);
        let arrow = self.px(size::SORT_ARROW);
        let trash = self.listing.as_ref().is_some_and(|l| l.is_trash());
        let recent = self.listing.as_ref().is_some_and(|l| l.is_recent());
        let search = self.listing.as_ref().is_some_and(|l| l.search().is_some());
        // Each heading stays in its column, so none runs into the next. One too long for it is cut
        // at its end, "Original lo…", as words read from their start; the values under it are
        // cut in the middle, which keeps a name's extension.
        let origin = self
            .origin_column(l.header, size_x)
            .filter(|_| trash || recent || search);
        if let Some((ox, ow)) = origin {
            self.text.draw_fitted_end(
                c,
                if trash {
                    "Original location"
                } else {
                    "Location"
                },
                ox as f32,
                y,
                ow as f32,
                co.muted,
            );
        }
        let name_end = origin.map_or(size_x, |(ox, _)| ox) - self.px(spacing::SPACE_10);
        let size_end = date_x - self.px(spacing::SPACE_16);
        let date_end = l.header.right() - self.px(spacing::SPACE_14);
        let sort = self.view_sort();
        let date = if trash {
            "Deleted"
        } else if recent {
            "Used"
        } else {
            "Modified"
        };
        let cols = [
            (SortKey::Name, "Name", name_x, name_end),
            (SortKey::Size, "Size", size_x, size_end),
            (SortKey::Modified, date, date_x, date_end),
        ];
        for (key, label, x, end) in cols {
            // Left out beside the preview pane.
            if (key == SortKey::Size && l.col_size == 0)
                || (key == SortKey::Modified && l.col_date == 0)
            {
                continue;
            }
            let on = sort.key == key;
            let color = if on || self.hover == Hit::Header(key) {
                co.foreground
            } else {
                co.muted
            };
            let room = if on {
                self.px(spacing::SPACE_3) + arrow
            } else {
                0
            };
            let max = (end - x - room) as f32;
            // Size figures sit to the right of their column, so its label, and its arrow, do too.
            let x = if key == SortKey::Size {
                size_end - self.text.fitted_end_width(label, max) as i32 - room
            } else {
                x
            };
            let w = self.text.draw_fitted_end(c, label, x as f32, y, max, color) as i32;
            // No arrow without a heading to sit after, nor one that would leave the column.
            if on && w > 0 && x + w + room <= end {
                let ic = if sort.descending {
                    Icon::ArrowDown
                } else {
                    Icon::ArrowUp
                };
                self.icons.draw(
                    c,
                    ic,
                    x + w + self.px(spacing::SPACE_3),
                    l.header.y + (l.header.h - arrow) / 2,
                    arrow,
                    co.muted,
                );
            }
        }
    }

    fn paint_list(&mut self, c: &mut Canvas) {
        let l = self.layout();
        let co = self.colors;
        let area = l.list;
        c.fill(area.intersect(c.clip()), co.base);
        if let (Edit::NewFolder(f), true) = (&self.edit, self.rows.is_empty()) {
            let f = f.clone();
            let name_x = area.x + self.px(size::NAME_INSET);
            let r = Rect::new(
                name_x - self.px(spacing::SPACE_4),
                area.y + 1,
                self.px(size::NEW_FOLDER_FIELD),
                l.row_h - self.px(spacing::SPACE_2),
            );
            self.paint_field(c, r, &f, true, FieldIn::Window);
            Self::with_clip(c, area, |c| self.paint_name_error(c));
            return;
        }
        if let Some((msg, error)) = self.list_message() {
            // A folder that's gone is news, not a quiet note like an empty folder's.
            let color = if error {
                co.danger
            } else if self.gone.is_some() {
                co.foreground
            } else {
                co.muted
            };
            self.paint_center(c, area, &msg, color);
            self.paint_gone_buttons(c);
        }
        let Some(listing) = self.listing.clone().filter(|_| !self.rows.is_empty()) else {
            return;
        };
        let row_h = l.row_h;
        let first = (self.scroll / row_h as f64) as usize;
        let offset = (self.scroll - first as f64 * row_h as f64) as i32;
        let clip = c.clip().intersect(area);
        let cols = self.name_columns(&listing);
        let NameColumns {
            date_x,
            name_x,
            origin,
            name_max,
        } = cols;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let icon = self.px(size::ICON);
        let now = time::now();
        let hover_row = if let Hit::Row(r) = self.hover {
            Some(r)
        } else {
            None
        };
        // While the sidebar has the keyboard, its place shows that instead of the list's cursor.
        let cursor_shown =
            self.cursor_shown && self.side_focus().is_none() && self.pane.focus.is_none();
        let thumb_room = if self.scrollbar_visible(Pane::List) {
            self.px(size::SCROLLBAR_ROOM)
        } else {
            0
        };
        Self::with_clip(c, area, |c| {
            let visible = (area.h + offset) / row_h.max(1) + 1;
            for vis in 0..visible as usize {
                let row = first + vis;
                let Some(&id) = self.rows.get(row) else { break };
                let y = area.y + vis as i32 * row_h - offset;
                let r = Rect::new(area.x, y, area.w, row_h);
                if !r.intersects(clip) {
                    continue;
                }
                // A drop target's tint replaces the selection, so its text takes the plain colours.
                let target = self.is_drop_target(Hit::Row(row));
                let selected = self.is_selected(id) && !target;
                let row_bg = if target {
                    co.drop_target
                } else if selected {
                    co.selection
                } else if hover_row == Some(row) {
                    co.hover
                } else {
                    co.base
                };
                if row_bg != co.base {
                    c.fill(r, row_bg);
                }
                // Selected is told by a bar down the row's edge as well as by its colour.
                if selected {
                    c.fill(
                        Rect::new(r.x, r.y, self.px(size::SELECTION_BAR), r.h),
                        co.selection_mark,
                    );
                }
                // The keyboard's place is an outline round the whole row.
                if cursor_shown && row == self.cursor {
                    c.frame(
                        r,
                        self.px(size::FOCUS_OUTLINE),
                        if selected {
                            co.selection_mark
                        } else {
                            co.accent_mark
                        },
                    );
                }
                let fg = if selected {
                    co.on_selection
                } else {
                    co.foreground
                };
                let dim = if selected {
                    co.on_selection_muted
                } else {
                    co.muted
                };
                let name = listing.name(id);
                let kind = listing.kind(id);
                let tint = if kind.is_dirlike() {
                    if selected {
                        co.on_selection
                    } else {
                        co.accent_mark
                    }
                } else {
                    dim
                };
                // A thumbnail in the icon's place, centred where the icon would be.
                if let Some(pic) = self.thumbnail(&listing, id) {
                    let (cx, cy) = (
                        area.x + self.px(spacing::SPACE_14) + icon / 2,
                        y + row_h / 2,
                    );
                    let (w, h) = (pic.w as i32, pic.h as i32);
                    c.image(&pic.rgba, w, h, Rect::new(cx - w / 2, cy - h / 2, w, h));
                } else {
                    self.icons.draw(
                        c,
                        icon_for(kind, name),
                        area.x + self.px(spacing::SPACE_14),
                        y + (row_h - icon) / 2,
                        icon,
                        tint,
                    );
                }
                let by = y
                    + ((row_h as f32 + self.text.ascent - self.text.descent) / 2.0).round() as i32;
                // A file's size, or how many items a folder holds. A long count, like "10,000+
                // items", reaches left of its column, and the name beside it stops short of it.
                let size_text = self.size_text(&listing, id);
                let size_w = if size_text.is_empty() {
                    0.0
                } else {
                    self.text.measure(&size_text)
                };
                let size_left = (date_x - self.px(spacing::SPACE_16)) as f32 - size_w;
                let row_name_max = self.name_room(&cols, size_w);
                // Recent's and the Trash's rows are each somewhere of their own.
                let is_cut = !self.cut_paths.is_empty() && {
                    let here = listing.path(id);
                    self.cut_paths.contains(&here)
                };
                // A cut file's name is quieter, and its icon has scissors on it, so it isn't told by
                // colour alone. They sit on a disc of the row's colour, at the icon's lower right.
                if is_cut {
                    let b = self.px(size::EMBLEM);
                    let (bx, by) = (
                        area.x + self.px(spacing::SPACE_14) + icon - b + self.px(spacing::SPACE_4),
                        y + (row_h - icon) / 2 + icon - b + self.px(spacing::SPACE_3),
                    );
                    let pad = self.px(size::BORDER_WIDTH);
                    c.rrect(
                        Rect::new(bx - pad, by - pad, b + pad * 2, b + pad * 2),
                        b / 2 + pad,
                        row_bg,
                    );
                    self.icons
                        .draw(c, crate::icons::Icon::Scissors, bx, by, b, fg);
                }
                // Whether the rename field covers this row's count, which then isn't drawn over it.
                let mut covered = false;
                // Search results can have several rows of one name.
                if let Edit::Rename {
                    name: editing,
                    field,
                    path,
                    ..
                } = &self.edit
                    && editing.as_slice() == name
                    && (listing.search().is_none() || *path == listing.path(id))
                {
                    let f = field.clone();
                    let box_h = (row_h - self.px(spacing::SPACE_2)).max(1);
                    // As narrow as the name beside a wide count is, so it doesn't cover it, but never
                    // narrower than a target or a few letters: with no room beside the count, it
                    // covers the count while it's open.
                    let least = (self.px(size::TARGET) as f32).max(self.text.measure("MMMM"));
                    let room = (row_name_max.max(least) as i32)
                        .min(name_max as i32)
                        .max(least as i32);
                    self.rename_room = Some(room);
                    covered = (name_x + room + self.px(spacing::SPACE_4)) as f32 > size_left;
                    self.paint_field(
                        c,
                        Rect::new(
                            name_x - self.px(spacing::SPACE_4),
                            y + 1,
                            room + self.px(spacing::SPACE_8),
                            box_h,
                        ),
                        &f,
                        true,
                        FieldIn::Window,
                    );
                } else if clip.x < name_x + row_name_max.ceil() as i32 {
                    self.text.draw_fitted(
                        c,
                        &String::from_utf8_lossy(name),
                        name_x as f32,
                        by,
                        row_name_max,
                        if is_cut { dim } else { fg },
                    );
                }
                if let Some((ox, ow)) = origin
                    && let Some(folder) = listing.location(id)
                {
                    let shown = if listing.search().is_some() {
                        self.search_location(folder)
                    } else {
                        crate::app::home_location(folder, home.as_deref())
                    };
                    self.text
                        .draw_fitted(c, &shown, ox as f32, by, ow as f32, dim);
                }
                // Only the names are being drawn.
                if clip.right() < size_left as i32 - self.px(spacing::SPACE_4) {
                    continue;
                }
                if !size_text.is_empty() && !covered {
                    self.text.draw_str(c, &size_text, size_left, by, dim);
                }
                match listing.stat(id) {
                    _ if l.col_date == 0 => {}
                    Stat::Known { mtime, .. } => {
                        let d = format::date(mtime, now);
                        self.text.draw_str(c, &d, date_x as f32, by, dim);
                    }
                    Stat::Failed => self.text.draw_str(c, "?", date_x as f32, by, dim),
                    Stat::Unknown => {}
                }
            }
            if let Edit::NewFolder(f) = &self.edit {
                let f = f.clone();
                let y = self.new_folder_row_y();
                let r = Rect::new(area.x, y, area.w, row_h);
                c.fill(r, co.hover);
                self.icons.draw(
                    c,
                    crate::icons::Icon::Folder,
                    area.x + self.px(spacing::SPACE_14),
                    y + (row_h - icon) / 2,
                    icon,
                    co.accent_mark,
                );
                self.paint_field(
                    c,
                    Rect::new(
                        name_x - self.px(spacing::SPACE_4),
                        y + 1,
                        name_max as i32 + self.px(spacing::SPACE_8),
                        row_h - self.px(spacing::SPACE_2),
                    ),
                    &f,
                    true,
                    FieldIn::Window,
                );
            }
            // Made, and on its way into the list: its name stays where it was typed.
            if let (Some((name, _)), false) = (
                self.landing.clone(),
                matches!(self.edit, Edit::NewFolder(_)),
            ) {
                let y = self.new_folder_row_y();
                c.fill(Rect::new(area.x, y, area.w, row_h), co.hover);
                self.icons.draw(
                    c,
                    crate::icons::Icon::Folder,
                    area.x + self.px(spacing::SPACE_14),
                    y + (row_h - icon) / 2,
                    icon,
                    co.accent_mark,
                );
                self.text.draw_fitted(
                    c,
                    &name,
                    name_x as f32,
                    self.baseline(y, row_h),
                    name_max,
                    co.foreground,
                );
            }
            self.paint_name_error(c);
            if thumb_room > 0 {
                self.paint_scrollbar(c, Pane::List, area.right());
            }
        });
    }

    /// What to draw again for the next frame, which is then taken as drawn.
    pub fn take_damage(&mut self, all: bool) -> Region {
        let (dirty, list) = (
            std::mem::take(&mut self.dirty),
            std::mem::take(&mut self.list_dirty),
        );
        let l = self.layout();
        // What's drawn elsewhere leaves the list as it was.
        let before = if all || list || dirty.intersects(l.list) || dirty.intersects(l.status) {
            let drawn = if self.viewer { None } else { self.list_ink() };
            std::mem::replace(&mut self.list_drawn, drawn)
        } else {
            None
        };
        if all {
            return Region::all();
        }
        let mut out = Region::default();
        out.add(dirty);
        if list {
            // A chooser's bar there also says what's picked, and whether it can be.
            if self.chooser.is_some() {
                out.add(l.status);
            }
            match (&before, &self.list_drawn) {
                (Some(a), Some(b)) if a.area == l.list && b.area == l.list => {
                    a.changes(b, &mut out, l.status)
                }
                _ => {
                    out.add(l.list);
                    out.add(l.status);
                }
            }
        }
        out
    }

    /// Where the list has anything drawn on it, or `None` if it isn't plain rows with a blank
    /// between their names and sizes.
    pub(crate) fn list_ink(&mut self) -> Option<ListInk> {
        let area = self.layout().list;
        let over = self.menu.is_some()
            || self.dialog.is_some()
            || self.suggest.is_some()
            || self.tip_shown()
            || self.file_drag.is_some()
            || self.incoming.is_some()
            || self.landing.is_some();
        if over
            || matches!(self.edit, Edit::Rename { .. } | Edit::NewFolder(_))
            || self.rows.is_empty()
            || self.list_message().is_some()
        {
            return None;
        }
        let listing = self.listing.clone()?;
        let cols = self.name_columns(&listing);
        if cols.origin.is_some() {
            return None;
        }
        let row_h = self.layout().row_h.max(1);
        let first = (self.scroll / row_h as f64) as usize;
        let offset = (self.scroll - first as f64 * row_h as f64) as i32;
        let cursor_shown =
            self.cursor_shown && self.side_focus().is_none() && self.pane.focus.is_none();
        let now = time::now();
        let mut words = std::hash::DefaultHasher::new();
        let (mut left, mut right) = (cols.name_x as f32, cols.date_x as f32);
        let mut strips = Vec::new();
        for vis in 0..((area.h + offset) / row_h + 1) as usize {
            let Some(&id) = self.rows.get(first + vis) else {
                break;
            };
            let size_text = self.size_text(&listing, id);
            let size_w = if size_text.is_empty() {
                0.0
            } else {
                self.text.measure(&size_text)
            };
            let name = String::from_utf8_lossy(listing.name(id));
            left = left.max(
                cols.name_x as f32 + self.text.measure(&name).min(self.name_room(&cols, size_w)),
            );
            right = right.min((cols.date_x - self.px(spacing::SPACE_16)) as f32 - size_w);
            let (selected, hover, cursor) = (
                self.is_selected(id),
                self.hover == Hit::Row(first + vis),
                cursor_shown && first + vis == self.cursor,
            );
            if selected || hover || cursor {
                strips.push((
                    area.y + vis as i32 * row_h - offset,
                    [selected, hover, cursor],
                ));
            }
            (id, &size_text).hash(&mut words);
            match listing.stat(id) {
                Stat::Known { mtime, .. } => format::date(mtime, now).hash(&mut words),
                Stat::Failed => 1.hash(&mut words),
                Stat::Unknown => 0.hash(&mut words),
            }
        }
        // A letter can lean a little past its width.
        let pad = self.px(spacing::SPACE_4);
        Some(ListInk {
            area,
            row_h,
            left: left.ceil() as i32 + pad,
            right: right as i32 - pad,
            strips,
            words: words.finish(),
            status: self.status_text(),
        })
    }

    /// Where the Trash view's "Original location" column goes, between the names and sizes.
    /// Where the list's columns are, for the folder it shows.
    pub(crate) fn name_columns(&self, listing: &gannet_core::listing::Listing) -> NameColumns {
        let l = self.layout();
        let date_x = l.list.right() - self.px(spacing::SPACE_14) - l.col_date;
        let size_x = date_x - l.col_size;
        let name_x = l.list.x + self.px(size::NAME_INSET);
        let origin = self
            .origin_column(l.list, size_x)
            .filter(|_| listing.is_trash() || listing.is_recent() || listing.search().is_some());
        let name_max =
            (origin.map_or(size_x, |(ox, _)| ox) - self.px(spacing::SPACE_10) - name_x) as f32;
        NameColumns {
            date_x,
            name_x,
            origin,
            name_max,
        }
    }

    /// How wide a row's name can be, beside a size or count `size_w` wide.
    pub(crate) fn name_room(&self, c: &NameColumns, size_w: f32) -> f32 {
        if c.origin.is_some() {
            return c.name_max;
        }
        let size_left = (c.date_x - self.px(spacing::SPACE_16)) as f32 - size_w;
        c.name_max
            .min(size_left - (self.px(spacing::SPACE_10) + c.name_x) as f32)
    }

    /// Where a place's name starts in the sidebar, and how wide it can be.
    pub(crate) fn place_name_room(&self, i: usize) -> (i32, f32) {
        let l = self.layout();
        let x = l.sidebar.x + self.px(spacing::SPACE_6);
        let w = l.sidebar.w - self.px(spacing::SPACE_6 + spacing::SPACE_7) - self.side_bar_room();
        let tx = x + self.px(size::PLACE_NAME_INSET);
        let right = self
            .eject_rect(i)
            .map_or(x + w - self.px(spacing::SPACE_6), |e| e.x);
        (tx, (right - tx) as f32)
    }

    pub(crate) fn origin_column(&self, area: Rect, size_x: i32) -> Option<(i32, i32)> {
        let name_x = area.x + self.px(size::NAME_INSET);
        let room = size_x - self.px(spacing::SPACE_10) - name_x;
        let w = (room * 2 / 5).min(self.px(size::ORIGIN_MAX));
        (w >= self.px(size::ORIGIN_MIN)).then(|| (size_x - self.px(spacing::SPACE_10) - w, w))
    }

    pub(crate) fn paint_center(&mut self, c: &mut Canvas, area: Rect, msg: &str, color: u32) {
        let w = self.text.measure(msg);
        let x = area.x as f32 + ((area.w as f32 - w) / 2.0).max(self.px(spacing::SPACE_12) as f32);
        let y = self.baseline(area.y + area.h / 3, self.px(size::MESSAGE_LINE));
        self.text.draw_fitted(
            c,
            msg,
            x,
            y,
            (area.w - self.px(spacing::SPACE_12 * 2.0)) as f32,
            color,
        );
    }

    fn paint_notices(&mut self, c: &mut Canvas) {
        let l = self.layout();
        let co = self.colors;
        let row = self.panel_row_h();
        let shown_jobs: Vec<_> = self
            .visible_jobs()
            .take(4)
            .map(|j| {
                (
                    j.job.label.clone(),
                    j.job.progress.clone(),
                    j.job.is_cancelled(),
                )
            })
            .collect();
        let job_rows = shown_jobs.len();
        for (i, (label, p, stopping)) in shown_jobs.into_iter().enumerate() {
            let y = l.notices.y + i as i32 * row;
            let r = Rect::new(l.notices.x, y, l.notices.w, row);
            c.fill(r, co.surface);
            c.fill(Rect::new(r.x, r.y, r.w, HAIRLINE), co.border);
            let (total, done) = (
                p.total_bytes.load(Ordering::Relaxed),
                p.done_bytes.load(Ordering::Relaxed),
            );
            let (items, done_items) = (
                p.total_items.load(Ordering::Relaxed),
                p.done_items.load(Ordering::Relaxed),
            );
            let scanning = p.scanning.load(Ordering::Relaxed);
            let fraction = if total > 0 {
                done as f32 / total as f32
            } else if items > 0 {
                done_items as f32 / items as f32
            } else {
                0.0
            };
            let bar = self.job_bar_rect(i);
            let text_max =
                (bar.x - self.px(spacing::SPACE_12) - r.x - self.px(spacing::SPACE_14)) as f32;
            let detail = if stopping {
                format!("{label}: stopping…")
            } else if scanning {
                format!("{label}: measuring…")
            } else if total > 0 {
                format!("{label}: {} of {}", format::size(done), format::size(total))
            } else {
                label
            };
            let by = self.baseline(y, row);
            self.text.draw_fitted(
                c,
                &detail,
                (r.x + self.px(spacing::SPACE_14)) as f32,
                by,
                text_max,
                co.foreground,
            );
            c.rrect(bar, bar.h / 2, co.hover);
            let fill = ((bar.w as f32 * fraction.clamp(0.0, 1.0)) as i32).max(if scanning {
                0
            } else {
                bar.h
            });
            c.rrect(
                Rect::new(bar.x, bar.y, fill, bar.h),
                bar.h / 2,
                co.accent_mark,
            );
            let s = self.px(size::ICON_SMALL);
            let color = if self.hover == Hit::JobCancel(i) {
                co.foreground
            } else {
                co.muted
            };
            let stop = self.panel_close_rect(i);
            self.icons.draw(
                c,
                Icon::Close,
                stop.right() - self.px(spacing::SPACE_22),
                stop.y + (stop.h - s) / 2,
                s,
                color,
            );
        }
        let count = self.notices.len().min(4);
        let shown: Vec<String> = self.notices.iter().take(count).cloned().collect();
        for (i, msg) in shown.iter().enumerate() {
            let y = l.notices.y + (job_rows + i) as i32 * row;
            let r = Rect::new(l.notices.x, y, l.notices.w, row);
            // Red is for what went wrong. A notice that only tells takes the accent, as a job does.
            let (tint, bar) = if self.info_notices.contains(msg) {
                (co.info_tint, co.accent)
            } else {
                (co.danger_tint, co.danger)
            };
            c.fill(r, tint);
            c.fill(Rect::new(r.x, r.y, self.px(size::NOTICE_BAR), r.h), bar);
            let by = self.baseline(y, row);
            let more = self.notices.len() - count;
            let line = if more > 0 && i + 1 == count {
                format!("{msg} (and {more} more)")
            } else {
                msg.clone()
            };
            // The text stops short of the close button, so none of it is under the button's clicks.
            let close = self.panel_close_rect(job_rows + i);
            self.text.draw_fitted(
                c,
                &line,
                (r.x + self.px(spacing::SPACE_14)) as f32,
                by,
                (close.x - r.x - self.px(spacing::SPACE_14)) as f32,
                co.foreground,
            );
            let s = self.px(size::ICON_SMALL);
            let color = if self.hover == Hit::NoticeClose(i) {
                co.foreground
            } else {
                co.muted
            };
            self.icons.draw(
                c,
                Icon::Close,
                close.right() - self.px(spacing::SPACE_22),
                close.y + (close.h - s) / 2,
                s,
                color,
            );
        }
    }

    fn paint_dialog(&mut self, c: &mut Canvas) {
        let Some(d) = self.dialog.take() else { return };
        let co = self.colors;
        let r = self.dialog_rect_for(&d);
        c.rrect(r, self.px(radius::DIALOG), co.surface);
        c.frame(r, HAIRLINE, co.border);
        if let Dialog::RenameMany(rm) = &d {
            self.paint_rename_many(c, rm);
            // Enter renames from the fields, so Rename shows as the default there, unless
            // something stops it.
            let at = if let Focus::Button(i) = rm.focus {
                i
            } else {
                0
            };
            self.paint_dialog_buttons(c, &d, at, rm.focus != Focus::Button(1) && !rm.can_rename());
            self.dialog = Some(d);
            return;
        }
        if let Dialog::Server(a) = &d {
            self.paint_server_dialog(c, a);
            self.paint_dialog_buttons(c, &d, a.default_button(), false);
            self.dialog = Some(d);
            return;
        }
        if let Dialog::Format(a) = &d {
            self.paint_format_dialog(c, a);
            // Only a button with the keyboard shows as focused: Enter presses none otherwise.
            let at = if let FormatStop::Button(i) = a.focus {
                i
            } else {
                usize::MAX
            };
            self.paint_dialog_buttons(c, &d, at, a.ready().is_none());
            self.dialog = Some(d);
            return;
        }
        let (title, _) = self.dialog_text(&d);
        let message = self.dialog_message(&d);
        let at = App::dialog_default(&d);
        let x = (r.x + self.px(spacing::SPACE_16)) as f32;
        let max = (r.w - self.px(spacing::SPACE_16 * 2.0)) as f32;
        let row = self.px(size::DIALOG_LINE);
        let top = r.y + self.px(spacing::SPACE_12);
        let title = self.title_lines(&title, max);
        self.draw_dialog_title(c, &title, x, top, row, max);
        let under = top + row * title.len() as i32;
        let line2_color = if matches!(
            &d,
            Dialog::Unlock {
                error: Some(_),
                waiting: false,
                ..
            }
        ) {
            co.danger
        } else {
            co.muted
        };
        for (i, line) in message.iter().enumerate() {
            self.text.draw_fitted(
                c,
                line,
                x,
                self.baseline(under + row * i as i32, row),
                max,
                line2_color,
            );
        }
        if let Dialog::Unlock { field, .. } = &d {
            // The passphrase shows as a dot for each character, never as itself.
            let fr = self.dialog_check_rect_in(r);
            c.rrect(fr, self.px(radius::CONTROL), co.base);
            c.frame(fr, HAIRLINE, co.accent_mark);
            let composing = self.composing_in(FieldIn::Unlock);
            let shown = composing.as_ref().map(|p| p.shown_in(field));
            let field = shown.as_ref().map_or(field, |(f, _)| f);
            let n = field.text.chars().count();
            let before = field.text[..field.caret].chars().count();
            let dot = self.text.measure("•");
            let fx = (fr.x + self.px(spacing::SPACE_8)) as f32;
            let by = self.baseline(fr.y, fr.h);
            self.text.draw_fitted(
                c,
                &"•".repeat(n),
                fx,
                by,
                (fr.w - self.px(spacing::SPACE_16)) as f32,
                co.foreground,
            );
            let caret_x = (fx + dot * before as f32)
                .min((fr.right() - self.px(spacing::SPACE_8)) as f32)
                as i32;
            // A line of text tall, in the middle, however tall larger targets make the field.
            let caret_h = (fr.h - self.px(spacing::SPACE_10)).min(self.text.line_height() as i32);
            let caret = Rect::new(
                caret_x,
                fr.y + (fr.h - caret_h) / 2,
                self.px(size::CARET).max(1),
                caret_h,
            );
            self.caret_drawn = self.typing_drawn_id.map(|id| (id, caret));
            if let Some((_, (a, b))) = shown {
                let at = |i: usize| {
                    ((fx + dot * field.text[..i].chars().count() as f32) as i32)
                        .min(fr.right() - self.px(spacing::SPACE_8))
                };
                let thick = self.px(HAIRLINE).max(1);
                c.fill(
                    Rect::new(at(a), caret.bottom() - thick, at(b) - at(a), thick),
                    co.foreground,
                );
            }
            if composing.is_none_or(|p| p.cursor.is_some()) {
                c.fill(caret, co.foreground);
            }
        }
        if let Dialog::Conflict { apply_to_all, .. } = &d {
            let cr = self.dialog_check_rect_in(r);
            let s = self.px(size::CHECKBOX);
            let bx = Rect::new(cr.x, cr.y + (cr.h - s) / 2, s, s);
            if *apply_to_all {
                c.rrect(bx, self.px(radius::CHECK), co.accent_mark);
            }
            c.frame(
                bx,
                HAIRLINE,
                if *apply_to_all {
                    co.accent_mark
                } else {
                    co.muted
                },
            );
            let by = self.baseline(cr.y, cr.h);
            self.text.draw_str(
                c,
                "Do the same for the rest (A)",
                (cr.x + s + self.px(spacing::SPACE_8)) as f32,
                by,
                co.foreground,
            );
        }
        self.paint_dialog_buttons(c, &d, at, false);
        self.dialog = Some(d);
    }

    /// A server's login or question dialog: its title, GVfs's words wrapped under it, then any
    /// fields, each with its label, and the "Remember password" box. Passwords show as a dot for
    /// each character.
    fn paint_server_dialog(&mut self, c: &mut Canvas, a: &ServerAsk) {
        let co = self.colors;
        let l = self.server_layout(a);
        let r = l.rect;
        let x = (r.x + self.px(spacing::SPACE_16)) as f32;
        let max = (r.w - self.px(spacing::SPACE_16 * 2.0)) as f32;
        let row = self.px(size::DIALOG_LINE);
        let top = l.top;
        self.draw_dialog_title(c, &l.title, x, top, row, max);
        let under = top + row * l.title.len() as i32;
        let color = if matches!(a.kind, AskKind::Login { again: true, .. }) {
            co.danger
        } else {
            co.muted
        };
        for (i, line) in l.lines.iter().enumerate() {
            self.text.draw_fitted(
                c,
                line,
                x,
                self.baseline(under + row * i as i32, row),
                max,
                color,
            );
        }
        for (stop, label, fr) in &l.fields {
            self.text.draw_fitted(
                c,
                label,
                x,
                self.baseline(fr.y, fr.h),
                (fr.x - r.x) as f32 - self.px(spacing::SPACE_24) as f32,
                co.muted,
            );
            let Some(f) = a.field(*stop) else { continue };
            let shown = if *stop == ServerStop::Password {
                dotted(f)
            } else {
                f.clone()
            };
            self.paint_field(c, *fr, &shown, a.focus == *stop, FieldIn::Server);
        }
        if let Some(cr) = l.check {
            let s = self.px(size::CHECKBOX);
            let bx = Rect::new(cr.x, cr.y + (cr.h - s) / 2, s, s);
            let on = a.saving();
            // Filled when it's ticked, as the conflict dialog's box is.
            if on {
                c.rrect(bx, self.px(radius::CHECK), co.accent_mark);
            }
            c.frame(
                bx,
                HAIRLINE,
                if on {
                    co.accent_mark
                } else {
                    co.control_border
                },
            );
            let label = "Remember password";
            self.text.draw_str(
                c,
                label,
                (cr.x + s + self.px(spacing::SPACE_8)) as f32,
                self.baseline(cr.y, cr.h),
                co.foreground,
            );
            // Around the whole row, which is what takes the click.
            if a.focus == ServerStop::Remember {
                let ring = Rect::new(
                    cr.x - self.px(spacing::SPACE_4),
                    cr.y,
                    cr.w + self.px(spacing::SPACE_8),
                    cr.h,
                );
                c.frame(ring, self.px(size::FOCUS_OUTLINE).max(1), co.accent_mark);
            }
        }
    }

    /// The format dialog: its title, the warning under it, the name with its label and the line
    /// under it (red with a red outline when the name can't be used), and the formats as round
    /// buttons, each with what it's for, or what it needs, under its name.
    fn paint_format_dialog(&mut self, c: &mut Canvas, a: &FormatAsk) {
        let co = self.colors;
        let l = self.format_layout(a);
        let r = l.rect;
        let x = (r.x + self.px(spacing::SPACE_16)) as f32;
        let max = (r.w - self.px(spacing::SPACE_16 * 2.0)) as f32;
        let row = self.px(size::DIALOG_LINE);
        let top = l.top;
        self.draw_dialog_title(c, &l.title, x, top, row, max);
        let under = top + row * l.title.len() as i32;
        for (i, line) in l.lines.iter().enumerate() {
            self.text.draw_fitted(
                c,
                line,
                x,
                self.baseline(under + row * i as i32, row),
                max,
                co.muted,
            );
        }
        let label_max = (l.name.x - r.x) as f32 - self.px(spacing::SPACE_24) as f32;
        self.text.draw_fitted(
            c,
            "Name",
            x,
            self.baseline(l.name.y, l.name.h),
            label_max,
            co.muted,
        );
        self.paint_field(
            c,
            l.name,
            &a.name,
            a.focus == FormatStop::Name,
            FieldIn::Format,
        );
        let line_color = if a.name.error.is_some() {
            co.danger
        } else {
            co.muted
        };
        for (i, line) in l.name_lines.iter().enumerate() {
            self.text.draw_fitted(
                c,
                line,
                l.name_line.x as f32,
                self.baseline(l.name_line.y + row * i as i32, row),
                l.name_line.w as f32,
                line_color,
            );
        }
        let half = |r: Rect| r.h / 2;
        self.text.draw_fitted(
            c,
            "Format",
            x,
            self.baseline(l.kinds_label.y, half(l.kinds_label)),
            label_max,
            co.muted,
        );
        let ring = self.px(size::RADIO);
        let dot = self.px(size::RADIO_DOT);
        let edge = self.px(size::BORDER_WIDTH).max(1);
        // Only the formats in view are drawn; one cut by the view's edge is clipped there.
        let sc = l.kinds_view;
        let old = c.clip();
        c.set_clip(old.intersect(sc.view));
        for (kind, kr) in gannet_core::disks::FsKind::ALL.into_iter().zip(&l.kinds) {
            if !kr.intersects(sc.view) {
                continue;
            }
            let can = a.missing(kind).is_none();
            let picked = a.kind == kind;
            let h = half(*kr);
            // The round button: an outline, filled with a dot when it's the one picked.
            let b = Rect::new(
                kr.x + self.px(spacing::SPACE_4),
                kr.y + (h - ring) / 2,
                ring,
                ring,
            );
            c.rrect(
                b,
                ring / 2,
                if !can {
                    co.muted
                } else if picked {
                    co.accent_mark
                } else {
                    co.control_border
                },
            );
            c.rrect(
                Rect::new(b.x + edge, b.y + edge, b.w - 2 * edge, b.h - 2 * edge),
                (ring - 2 * edge) / 2,
                co.surface,
            );
            if picked && can {
                c.rrect(
                    Rect::new(b.x + (ring - dot) / 2, b.y + (ring - dot) / 2, dot, dot),
                    dot / 2,
                    co.accent_mark,
                );
            }
            let tx = (b.right() + self.px(spacing::SPACE_8)) as f32;
            let tmax = (kr.right() - self.px(spacing::SPACE_4)) as f32 - tx;
            self.text.draw_fitted(
                c,
                kind.name(),
                tx,
                self.baseline(kr.y, h),
                tmax,
                if can { co.foreground } else { co.muted },
            );
            self.text.draw_fitted(
                c,
                &a.note(kind),
                tx,
                self.baseline(kr.y + h, h),
                tmax,
                co.muted,
            );
            // The keyboard's outline goes round the one picked while the formats have it.
            if picked && a.focus == FormatStop::Kind {
                c.frame(*kr, self.px(size::FOCUS_OUTLINE).max(1), co.accent_mark);
            }
        }
        c.set_clip(old);
        // Where the formats don't all show, a thin scroll bar in the padding beside them says
        // where those showing are among them all, as the rename dialog's list has.
        if sc.most() > 0 {
            let bar = self.px(size::THIN_SCROLLBAR);
            let v = sc.view;
            let track = Rect::new(v.right() + (r.right() - v.right() - bar) / 2, v.y, bar, v.h);
            let thumb_h = ((track.h as i64 * track.h as i64 / sc.total().max(1) as i64) as i32)
                .max(self.px(size::THIN_SCROLL_THUMB_MIN))
                .min(track.h);
            let thumb_y =
                track.y + ((track.h - thumb_h) as i64 * sc.scroll as i64 / sc.most() as i64) as i32;
            c.rrect(
                Rect::new(track.x, thumb_y, track.w, thumb_h),
                self.px(radius::SCROLL_THUMB),
                co.muted,
            );
        }
    }

    /// The recent servers or folders offered under the path bar, with the one picked by Up, Down
    /// or Tab, or under the pointer, highlighted, and how many more there are under them.
    fn paint_suggestions(&mut self, c: &mut Canvas) {
        let Some((r, _)) = self.suggestions_rect() else {
            return;
        };
        let Some(sc) = self.suggest_scroller() else {
            return;
        };
        let Some(s) = self.suggest.take() else { return };
        let co = self.colors;
        c.rrect(r, self.px(radius::MENU), co.surface);
        c.frame(r, HAIRLINE, co.border);
        let icon = self.px(size::ICON);
        let tx = (r.x + self.px(spacing::SPACE_12) + icon + self.px(spacing::SPACE_8)) as f32;
        let room = (r.right() - self.px(spacing::SPACE_12)) as f32 - tx;
        let old = c.clip();
        c.set_clip(old.intersect(sc.view));
        for i in 0..sc.n {
            let row = sc.item(i);
            // Only the rows in view are drawn; one cut by the edge is clipped there.
            if !row.intersects(sc.view) {
                continue;
            }
            let (y, h) = (row.y, row.h);
            // The last row, after the items, says how many more there are.
            if i >= s.items.len() {
                self.text.draw_fitted(
                    c,
                    &more_label(s.more),
                    tx,
                    self.baseline(y, h),
                    room,
                    co.muted,
                );
                continue;
            }
            let picked = s.at == Some(i);
            if picked || self.hover == Hit::Suggestion(i) {
                let hl = Rect::new(
                    r.x + self.px(spacing::SPACE_4),
                    y,
                    r.w - self.px(spacing::SPACE_8),
                    h,
                );
                c.rrect(
                    hl,
                    self.px(radius::HIGHLIGHT),
                    if picked { co.selection } else { co.hover },
                );
                // The bar a menu's highlight has, so the one picked isn't told by colour alone.
                if picked {
                    c.fill(
                        Rect::new(
                            hl.x,
                            hl.y + self.px(spacing::SPACE_5),
                            self.px(size::SELECTION_BAR),
                            hl.h - self.px(spacing::SPACE_5 * 2.0),
                        ),
                        co.selection_mark,
                    );
                }
            }
            let fg = if picked {
                co.on_selection
            } else {
                co.foreground
            };
            // Folders' icons are coloured as they are in the list.
            let (shape, tint) = if s.folders {
                (Icon::Folder, if picked { fg } else { co.accent_mark })
            } else {
                (Icon::Server, fg)
            };
            self.icons.draw(
                c,
                shape,
                r.x + self.px(spacing::SPACE_12),
                y + (h - icon) / 2,
                icon,
                tint,
            );
            self.text
                .draw_fitted(c, s.label(i), tx, self.baseline(y, h), room, fg);
        }
        self.paint_scroll_cues(c, &sc);
        c.set_clip(old);
        self.suggest = Some(s);
    }

    /// A scrolled menu's or the suggestions' cues: an arrow at each edge there's more past, on
    /// the box's own surface over the row it covers, with a line between it and the rows so the
    /// row cut short reads as going on, and isn't told by a cut edge alone.
    fn paint_scroll_cues(&mut self, c: &mut Canvas, sc: &crate::app::Scroller) {
        let co = self.colors;
        let (above, below) = sc.cues();
        let arrow = self.px(size::ICON);
        for (cue, icon, up) in [
            (above, Icon::ArrowUp, true),
            (below, Icon::ArrowDown, false),
        ] {
            if let Some(q) = cue {
                c.fill(q, co.surface);
                c.fill(
                    Rect::new(
                        q.x,
                        if up { q.bottom() - HAIRLINE } else { q.y },
                        q.w,
                        HAIRLINE,
                    ),
                    co.border,
                );
                self.icons.draw(
                    c,
                    icon,
                    q.x + (q.w - arrow) / 2,
                    q.y + (q.h - arrow) / 2,
                    arrow,
                    co.muted,
                );
            }
        }
    }

    /// The dialog's buttons, with the one at `at` focused. `first_off` shows the first one can't
    /// be pressed now.
    fn paint_dialog_buttons(&mut self, c: &mut Canvas, d: &Dialog, at: usize, first_off: bool) {
        let co = self.colors;
        let buttons = App::dialog_buttons(d);
        let rects = self.dialog_button_rects(d);
        for (i, (b, br)) in buttons.iter().zip(&rects).enumerate() {
            let off = first_off && i == 0;
            let focused = i == at && !off;
            let bg = if focused {
                if b.danger { co.danger } else { co.accent }
            } else {
                co.hover
            };
            c.rrect(*br, self.px(radius::CONTROL), bg);
            let fg = if off {
                co.muted
            } else if focused {
                if b.danger { co.on_danger } else { co.on_accent }
            } else if b.danger {
                co.danger
            } else {
                co.foreground
            };
            let w = self.text.measure(&b.label);
            let by = self.baseline(br.y, br.h);
            self.text
                .draw_str(c, &b.label, br.x as f32 + (br.w as f32 - w) / 2.0, by, fg);
            // One that can't be pressed still shows it has the keyboard, with the outline alone.
            if off && i == at {
                c.frame(*br, self.px(size::FOCUS_OUTLINE).max(1), co.accent_mark);
            }
        }
    }

    /// The rename dialog: its title, Find and Replace, each old name beside its new one, and the
    /// line saying what will happen or what's stopping it.
    fn paint_rename_many(&mut self, c: &mut Canvas, d: &RenameMany) {
        let co = self.colors;
        let r = self.rename_rect(d.names.len());
        let l = self.rename_layout(d.names.len());
        let x = (r.x + self.px(spacing::SPACE_16)) as f32;
        let max = (r.w - self.px(spacing::SPACE_16 * 2.0)) as f32;
        // "Rename 12 items" is never long, so it keeps one line.
        self.draw_dialog_title(
            c,
            &[d.title()],
            x,
            r.y + self.px(spacing::SPACE_12),
            self.px(size::DIALOG_LINE),
            max,
        );
        for (label, field, focus) in [
            ("Find", &l.find, Focus::Find),
            ("Replace with", &l.replace, Focus::Replace),
        ] {
            self.text.draw_fitted(
                c,
                label,
                x,
                self.baseline(field.y, field.h),
                (field.x - r.x) as f32 - self.px(spacing::SPACE_24) as f32,
                co.muted,
            );
            let f = if focus == Focus::Find {
                &d.find
            } else {
                &d.replace
            };
            self.paint_field(c, *field, f, d.focus == focus, FieldIn::RenameMany);
        }
        // The names in two columns, old on the left, new on the right after an arrow.
        let half = l.headings.w / 2;
        let new_x = l.headings.x + half + self.px(spacing::SPACE_12);
        let col_w = (half - self.px(spacing::SPACE_20)) as f32;
        let hy = self.baseline(l.headings.y, l.headings.h);
        self.text
            .draw_fitted(c, "Old name", l.headings.x as f32, hy, col_w, co.muted);
        self.text
            .draw_fitted(c, "New name", new_x as f32, hy, col_w, co.muted);
        c.fill(
            Rect::new(
                l.headings.x,
                l.headings.bottom() - HAIRLINE,
                l.headings.w,
                HAIRLINE,
            ),
            co.border,
        );
        let shown = (l.list.h / l.row_h).max(1) as usize;
        let arrow_x = (l.headings.x + half - self.px(spacing::SPACE_4)) as f32;
        for (k, i) in (d.scroll..d.names.len().min(d.scroll + shown)).enumerate() {
            let top = l.list.y + k as i32 * l.row_h;
            let by = self.baseline(top, l.row_h);
            let (problem, same) = (d.problems[i].is_some(), d.names[i] == d.new[i]);
            if problem {
                c.fill(Rect::new(l.list.x, top, l.list.w, l.row_h), co.danger_tint);
            }
            self.text.draw_fitted(
                c,
                &String::from_utf8_lossy(&d.names[i]),
                l.list.x as f32,
                by,
                col_w,
                if same { co.muted } else { co.foreground },
            );
            self.text.draw_str(c, "→", arrow_x, by, co.muted);
            let color = if problem {
                co.danger
            } else if same {
                co.muted
            } else {
                co.foreground
            };
            self.text.draw_fitted(
                c,
                &String::from_utf8_lossy(&d.new[i]),
                new_x as f32,
                by,
                col_w,
                color,
            );
        }
        if d.names.len() > shown {
            // Where the rows shown are in the whole list.
            let track = Rect::new(
                l.list.right() - self.px(size::THIN_SCROLLBAR),
                l.list.y,
                self.px(size::THIN_SCROLLBAR),
                l.list.h,
            );
            let thumb_h = ((track.h as usize * shown / d.names.len()) as i32)
                .max(self.px(size::THIN_SCROLL_THUMB_MIN))
                .min(track.h);
            let thumb_y = track.y
                + ((track.h - thumb_h).max(0) as usize * d.scroll / (d.names.len() - shown).max(1))
                    as i32;
            c.rrect(
                Rect::new(track.x, thumb_y, track.w, thumb_h),
                self.px(radius::SCROLL_THUMB),
                co.muted,
            );
        }
        let (line, problem) = d.summary();
        self.text.draw_fitted(
            c,
            &line,
            l.summary.x as f32,
            self.baseline(l.summary.y, l.summary.h),
            l.summary.w as f32,
            if problem { co.danger } else { co.muted },
        );
    }

    fn paint_status(&mut self, c: &mut Canvas) {
        if self.chooser.is_some() {
            return self.paint_chooser_bar(c);
        }
        let l = self.layout();
        let co = self.colors;
        c.fill(l.status, co.surface);
        c.fill(Rect::new(0, l.status.y, l.status.w, HAIRLINE), co.border);
        let msg = self.status_text();
        let y = self.baseline(l.status.y, l.status.h);
        self.text.draw_fitted(
            c,
            &msg,
            self.px(spacing::SPACE_12) as f32,
            y,
            (l.status.w - self.px(spacing::SPACE_12 * 2.0)) as f32,
            co.muted,
        );
    }

    pub(crate) fn status_text(&self) -> String {
        let total = self.rows.len();
        let found = self
            .listing
            .as_ref()
            .and_then(|l| l.search())
            .filter(|_| self.search_query().is_some());
        let mut s = match found {
            Some(f) if f.truncated => format!(
                "The first {} found. Type more to narrow it",
                format::count(total, "item", "items")
                    .replace(" items", "")
                    .replace(" item", "")
            ),
            Some(_) if self.loading => format!(
                "{} found so far, searching…",
                format::count(total, "item", "items")
            ),
            Some(_) => format!(
                "{} found in {} and the folders in it",
                format::count(total, "item", "items"),
                self.crumb_label(&self.dir)
            ),
            None if self.search_query().is_some() => "Searching…".to_string(),
            None => format::count(total, "item", "items"),
        };
        if found.is_none() && self.loading && self.listing.as_ref().is_some_and(|l| !l.complete) {
            s.push_str(" so far, still reading…");
        }
        if found.is_none() && !self.filter.is_empty() && self.search_query().is_none() {
            s.push_str(" matching the filter");
        }
        if let Some(n) = found.map(|f| f.unreadable).filter(|&n| n > 0) {
            s.push_str(&format!(
                " · {} couldn't be read",
                format::count(n, "folder", "folders")
            ));
        }
        if self.sel_count > 0 {
            s.push_str(&format!(
                " · {} selected",
                format::count(self.sel_count, "item", "items")
                    .replace(" items", "")
                    .replace(" item", "")
            ));
            if let Some(l) = &self.listing
                && self.sel_count <= 2000
            {
                let (mut bytes, mut known) = (0u64, true);
                for id in self.selected_ids() {
                    if l.kind(id).is_dirlike() {
                        continue;
                    }
                    match l.stat(id) {
                        Stat::Known { size, .. } => bytes += size,
                        _ => known = false,
                    }
                }
                if known && bytes > 0 {
                    s.push_str(&format!(", {}", format::size(bytes)));
                }
            }
        }
        if let Some(e) = self.listing.as_ref().and(self.load_error.as_ref()) {
            s.push_str(&format!(" · couldn't read it all: {e}"));
        }
        s
    }

    fn paint_menu(&mut self, c: &mut Canvas) {
        let Some(mut m) = self.menu.take() else {
            return;
        };
        let sub = m.sub.take();
        self.paint_one_menu(c, &m, false);
        // The submenu goes over the menu's edge, where they meet.
        if let Some(s) = &sub {
            self.paint_one_menu(c, s, true);
        }
        m.sub = sub;
        self.menu = Some(m);
    }

    /// A menu or a submenu: its items, with a hairline between groups. "Sort by" has a chevron
    /// where shortcuts go, saying it opens more, and is highlighted while its submenu is open.
    /// The sort in use has a check mark before it. Delete for good is in the danger colour with
    /// an alert icon after its name, so it isn't told by colour alone.
    fn paint_one_menu(&mut self, c: &mut Canvas, m: &crate::app::Menu, sub: bool) {
        let co = self.colors;
        let r = self.menu_rect(m);
        c.rrect(r, self.px(radius::MENU), co.surface);
        c.frame(r, HAIRLINE, co.border);
        let sc = self.menu_scroller(m);
        let view = sc.view;
        let old = c.clip();
        c.set_clip(old.intersect(view));
        let (inset, pad, icon) = (
            self.px(spacing::SPACE_12),
            self.px(spacing::SPACE_4),
            self.px(size::ICON),
        );
        let current = Action::SortBy(self.view_sort().key);
        // A submenu's names are after the check mark's room, so they line up.
        let text_x = r.x
            + inset
            + if sub {
                icon + self.px(spacing::SPACE_8)
            } else {
                0
            };
        for (i, item) in m.items.iter().enumerate() {
            let row = sc.item(i);
            // Only the items in view are drawn; one cut by the edge is clipped there.
            if !row.intersects(view) {
                continue;
            }
            if item.is_separator() {
                c.fill(
                    Rect::new(
                        r.x + inset,
                        row.y + (row.h - HAIRLINE) / 2,
                        r.w - 2 * inset,
                        HAIRLINE,
                    ),
                    co.border,
                );
                continue;
            }
            let y = row.y;
            let on = i == m.at && item.enabled;
            if on {
                let hl = Rect::new(r.x + pad, y, r.w - 2 * pad, row.h);
                c.rrect(hl, self.px(radius::HIGHLIGHT), co.selection);
                // The bar a selected row has, so the highlight isn't told by colour alone.
                c.fill(
                    Rect::new(
                        hl.x,
                        hl.y + self.px(spacing::SPACE_5),
                        self.px(size::SELECTION_BAR),
                        hl.h - self.px(spacing::SPACE_5 * 2.0),
                    ),
                    co.selection_mark,
                );
            }
            let danger = item.action == Action::DeleteForGood;
            let fg = if !item.enabled {
                co.border
            } else if on {
                co.on_selection
            } else if danger {
                co.danger
            } else {
                co.foreground
            };
            let by = self.baseline(y, row.h);
            let icon_y = y + (row.h - icon) / 2;
            if sub && item.action == current {
                self.icons
                    .draw(c, Icon::Check, r.x + inset, icon_y, icon, fg);
            }
            self.text.draw_str(c, item.label, text_x as f32, by, fg);
            if danger {
                let after = text_x
                    + self.text.measure(item.label).ceil() as i32
                    + self.px(spacing::SPACE_8);
                self.icons.draw(c, Icon::Alert, after, icon_y, icon, fg);
            }
            let keys = if !item.enabled {
                co.border
            } else if on {
                co.on_selection_muted
            } else {
                co.muted
            };
            if item.action == Action::SortMenu {
                self.icons
                    .draw(c, Icon::Crumb, r.right() - inset - icon, icon_y, icon, keys);
            } else {
                let w = self.text.measure(item.keys);
                self.text
                    .draw_str(c, item.keys, (r.right() - inset) as f32 - w, by, keys);
            }
        }
        // A menu taller than the window says there's more above or below.
        self.paint_scroll_cues(c, &sc);
        c.set_clip(old);
    }
}

/// A password as it's drawn: a dot for each character, with the caret and selection where they
/// are among them.
pub(crate) fn dotted(f: &Field) -> Field {
    let dot = |b: usize| f.text[..b].chars().count() * '•'.len_utf8();
    let mut d = Field::new(&"•".repeat(f.text.chars().count()));
    (d.caret, d.anchor) = (dot(f.caret), dot(f.anchor));
    d
}
