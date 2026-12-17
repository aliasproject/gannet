//! The preview pane: what's selected, shown beside the list in its own window. It's the preview
//! window's component drawn smaller, with the file's details under its picture, and it follows
//! the selection rather than walking the folder itself. Off, nothing of it runs.
//!
//! The files it shows are decoded where the preview window's are, in a sandboxed process of their
//! own, so a bad one can't take the list down.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gannet_core::listing::{Kind, Listing};
use gannet_core::pane_state::{self, PaneState};
use gannet_core::tokens::{motion, size, spacing};
use xkbcommon::xkb::keysyms as k;

use super::{
    CLICK_TIME, Content, Found, Frame, Helper, ImageBuf, Job, MOVE_SETTLE, Preview, Video, Waited,
    answer, clock, display_name, fallback_description, folder_contents, image_scale, place,
    worth_reading_ahead,
};
use crate::app::{App, HAIRLINE, Hit, TARGET};
use crate::canvas::{Canvas, Rect};
use crate::decode;
use crate::format;
use crate::icons::{self, Icon};
use crate::wl::Mods;

/// How long a folder that's only been selected is counted for. Past it the pane says "at least".
pub(super) const COUNT_LIMIT: Duration = Duration::from_secs(2);
/// How long the last picture stays up while the next one's read.
pub(super) const HOLD: Duration = motion::PANE_HOLD;
/// How far an arrow key moves the line, in logical pixels.
const KEY_STEP: f64 = 16.0;
/// Lines of details: no file has more.
const DETAILS: i32 = 4;
/// Pictures in the stack of those selected.
const STACK: usize = 3;
/// With more selected than this, what types they are isn't worked out.
const TYPES_MAX: usize = 2000;

/// What the pane is about.
#[derive(Clone, Debug, PartialEq)]
enum Subject {
    File(PathBuf),
    /// Several files: which selection of which reading of the folder.
    Several(u64, usize, usize),
    /// Nothing selected: the folder itself.
    Here(PathBuf),
}

/// The pane's part with the keyboard.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stop {
    /// The line between it and the list, which the arrows move.
    Line,
    /// What it shows, when that can be played or scrolled.
    Body,
}

#[derive(Default)]
pub struct PaneView {
    pub state: PaneState,
    /// Where `state` is kept. `None` to keep it only while running.
    pub file: Option<PathBuf>,
    pub focus: Option<Stop>,
    subject: Option<Subject>,
    /// The row of the one file selected.
    pub(super) row: Option<usize>,
    /// While the line is dragged, how far right of it the pointer is.
    drag: Option<i32>,
    /// The last press on the line, for a double click.
    pressed: Option<Instant>,
    /// Reading the types' database has been started.
    kinds_asked: bool,
}

impl Preview {
    /// This, to stay on screen until the next file is ready: with nothing running, and not a
    /// video, which has stopped.
    pub(super) fn stand_in(mut self) -> Option<Box<Preview>> {
        match &mut self.content {
            Content::Waiting => return self.before.take(),
            Content::Video(_) => return None,
            Content::Pdf(pdf) => pdf.drawing = None,
            _ => {}
        }
        (
            self.job,
            self.before,
            self.start_at,
            self.refit_at,
            self.loading_at,
            self.frame_at,
        ) = (None, None, None, None, None, None);
        (self.text_sel, self.caret, self.soft) = (None, None, None);
        Some(Box::new(self))
    }
}

/// `parts` as lines no wider than `max`.
fn wrapped(text: &str, max: f32, mut measure: impl FnMut(&str) -> f32) -> Vec<String> {
    let (mut lines, mut rest) = (Vec::new(), text.to_string());
    loop {
        let mut two = crate::text::title_lines(&rest, max, &mut measure).into_iter();
        lines.extend(two.next());
        match two.next() {
            Some(r) if r.len() < rest.len() => rest = r,
            _ => return lines,
        }
    }
}

impl App {
    // ---- Where it goes ----

    /// Not in the preview window, nor an Open or Save dialog.
    pub fn can_have_pane(&self) -> bool {
        !self.viewer && self.chooser.is_none()
    }

    /// How wide the pane can be in `beside`, the width it shares with the list: nothing when
    /// there isn't room for both.
    fn pane_fits(&self, beside: i32) -> i32 {
        let (least, most) = (
            self.px(size::PANE_MIN_WIDTH),
            beside - self.px(size::PANE_LIST_MIN),
        );
        if !self.can_have_pane() || most < least {
            0
        } else {
            self.px(self.pane.state.width.unwrap_or(size::PANE_WIDTH.into()))
                .clamp(least, most)
        }
    }

    /// How much of `beside` the pane takes: nothing while it's off.
    pub(crate) fn pane_width(&self, beside: i32) -> i32 {
        if self.pane.state.shown {
            self.pane_fits(beside)
        } else {
            0
        }
    }

    /// Whether the window has room for it.
    pub fn pane_has_room(&self) -> bool {
        self.pane_fits(self.w - self.layout().sidebar.w) > 0
    }

    pub fn pane_shows(&self) -> bool {
        !self.layout().pane.is_empty()
    }

    /// The toolbar's button for it, at the right.
    pub fn pane_button(&self) -> Option<Rect> {
        let b = self.px(TARGET);
        self.can_have_pane()
            .then(|| Rect::new(self.w - b - self.px(spacing::SPACE_8), 0, b, b))
    }

    /// Where the toolbar's path and filter box stop.
    pub(crate) fn toolbar_end(&self) -> i32 {
        self.pane_button().map_or(self.w, |b| b.x) - self.px(spacing::SPACE_8)
    }

    /// Where the line can be pressed: mostly the pane's own margin, and a little of the list.
    pub(crate) fn pane_grip(&self) -> Option<Rect> {
        let r = self.layout().pane;
        // The list's scroll bar is right beside it.
        let left = if self.scrollbar_visible(crate::app::Pane::List) {
            0
        } else {
            self.px(size::PANE_GRIP_LEFT)
        };
        let w = self.px(size::PANE_GRIP) - self.px(size::PANE_GRIP_LEFT);
        (!r.is_empty()).then(|| Rect::new(r.x - left, r.y, w + left, r.h))
    }

    fn pane_details_h(&self) -> i32 {
        let h = self.px(spacing::SPACE_10) * 2
            + self.px(size::DIALOG_LINE).max(self.px(size::PANE_ROW))
            + self.px(size::PANE_ROW) * DETAILS;
        // A very short pane is better spent on the picture.
        if self.layout().pane.h < h * 2 { 0 } else { h }
    }

    /// Where the picture goes for `content`, or for a file not read yet. That's the same for every
    /// picture, so those read ahead fit.
    pub(super) fn pane_area(&self, content: Option<&Content>) -> Rect {
        let r = self.layout().pane;
        let all = Rect::new(
            r.x + HAIRLINE,
            r.y,
            (r.w - HAIRLINE).max(0),
            (r.h - self.pane_details_h()).max(0),
        );
        let pad = self.px(spacing::SPACE_16);
        let foot = if matches!(content, Some(Content::Still { .. } | Content::Video(_))) {
            self.foot_h()
        } else {
            pad
        };
        match content {
            // These have margins of their own.
            Some(Content::Doc { .. } | Content::Pdf(_)) => all,
            _ => Rect::new(
                all.x + pad,
                all.y + pad,
                (all.w - pad * 2).max(0),
                (all.h - pad - foot).max(0),
            ),
        }
    }

    pub(super) fn pane_frame(&self, content: Option<&Content>) -> Frame {
        let (r, edge) = (self.layout().pane, self.px(spacing::SPACE_6));
        Frame {
            rect: Rect::new(r.x + edge, r.y, (r.w - edge * 2).max(0), r.h),
            area: self.pane_area(content),
        }
    }

    // ---- Showing and following ----

    /// Alt+P, or the toolbar's button.
    pub fn toggle_pane(&mut self) {
        if !self.can_have_pane() {
            return;
        }
        if !self.pane.state.shown && !self.pane_has_room() {
            return self.note("Make the window wider to see the preview pane".into());
        }
        self.pane.state.shown = !self.pane.state.shown;
        self.pane_moved();
        self.save_pane();
    }

    fn save_pane(&self) {
        if let Some(Err(e)) = self
            .pane
            .file
            .as_ref()
            .map(|f| pane_state::write(f, self.pane.state))
        {
            eprintln!("gannet: couldn't remember the preview pane: {e}");
        }
    }

    /// The pane has come, gone or changed width, and the list with it.
    fn pane_moved(&mut self) {
        self.hide_tip();
        self.preview_rescale();
        self.invalidate_all();
    }

    /// The row of the one file selected: nearly always the cursor's.
    fn only_selected(&self) -> Option<usize> {
        let on = |row: usize| self.rows.get(row).is_some_and(|&id| self.is_selected(id));
        if self.sel_count != 1 {
            return None;
        }
        [Some(self.cursor), self.pane.row]
            .into_iter()
            .flatten()
            .find(|&row| on(row))
            .or_else(|| (0..self.rows.len()).find(|&row| on(row)))
    }

    /// Shows what's selected now, if that's changed. Called after everything that happens.
    pub(crate) fn pane_follow(&mut self) {
        if self.viewer {
            return;
        }
        if !self.pane_shows() {
            return self.pane_let_go();
        }
        // A folder being read keeps what was showing up until it's here. A search's results come a
        // few at a time, and can be picked from meanwhile.
        if self.listing.is_none() || (self.loading && self.search_query().is_none()) {
            return;
        }
        let row = self.only_selected();
        if let (Some(new), Some(old)) = (row, self.pane.row)
            && new != old
        {
            self.ahead.back = new < old;
        }
        self.pane.row = row;
        let listing = self.listing.as_ref().map_or(0, |l| Arc::as_ptr(l) as usize);
        let subject = match row.and_then(|_| self.shown_path()) {
            Some(path) => Subject::File(path),
            None if self.sel_count > 0 => {
                Subject::Several(self.selection_epoch, self.sel_count, listing)
            }
            None => Subject::Here(self.dir.clone()),
        };
        if self.pane.subject.as_ref() == Some(&subject) {
            return self.pane_same();
        }
        // A box being dragged over files picks one after another, like a key held down.
        if self.file_drag.is_some() {
            self.ahead.stepped_at = Some(Instant::now());
        }
        self.pane_learn_kinds();
        match &subject {
            Subject::File(path) => self.preview_begin(path.clone(), true),
            Subject::Several(..) => self.pane_several(),
            Subject::Here(dir) => {
                let dir = dir.clone();
                self.pane_show(dir, Content::Here);
            }
        }
        self.pane.subject = Some(subject);
        if self.pane.focus == Some(Stop::Body) {
            self.pane.focus = None;
            self.invalidate_all();
        }
        self.invalidate(self.layout().pane);
    }

    /// The same file as before, which may have been written to since.
    fn pane_same(&mut self) {
        let stat = self.shown_stat();
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        if matches!(p.content, Content::Here | Content::Several(_)) {
            return;
        }
        let changed = stat.is_some() && p.seen.is_some() && stat != p.seen;
        if p.seen.is_none() && stat.is_some() {
            p.seen = stat;
            let pane = self.layout().pane;
            self.invalidate(pane);
        }
        let p = self.preview.as_ref().expect("looked at above");
        if changed && !matches!(p.content, Content::Video(_)) {
            let path = p.path.clone();
            return self.preview_begin(path, false);
        }
        if self.ahead.waiting {
            self.read_ahead();
        }
    }

    /// Drops everything the pane holds: it's gone, or its file's drive is going.
    pub(crate) fn pane_let_go(&mut self) {
        if self.viewer
            || (self.preview.is_none() && self.pane.subject.is_none() && self.pane.focus.is_none())
        {
            return;
        }
        self.preview = None;
        self.ahead = Default::default();
        (self.pane.subject, self.pane.row, self.pane.drag) = (None, None, None);
        self.leave_pane();
    }

    /// Stops what's playing, and goes back to its still.
    pub(crate) fn pane_stop_playing(&mut self) {
        if !self.viewer && self.preview.as_ref().is_some_and(|p| p.plays) {
            self.preview = None;
            self.pane.subject = None;
        }
    }

    /// Reads what types there are, for the details, away from the window's thread.
    fn pane_learn_kinds(&mut self) {
        if std::mem::replace(&mut self.pane.kinds_asked, true) {
            return;
        }
        let (kinds, hub) = (self.kinds.clone(), self.hub.clone());
        let _ = std::thread::Builder::new()
            .name("gannet-kinds".into())
            .spawn(move || {
                kinds.db();
                hub.send(crate::app::Msg::KindsRead);
            });
    }

    /// The types are known, so they can be said.
    pub(crate) fn pane_kinds_read(&mut self) {
        self.invalidate(self.layout().pane);
    }

    /// Shows something that isn't a file being read.
    fn pane_show(&mut self, path: PathBuf, content: Content) {
        self.keep_shown();
        self.preview_gen += 1;
        let mut p = Preview::waiting(self.preview_gen, path, None, Instant::now());
        p.content = content;
        p.loading_at = None;
        self.preview = Some(p);
    }

    /// Several files: a stack of the first few pictures among them.
    fn pane_several(&mut self) {
        self.pane_show(self.dir.clone(), Content::Several(Vec::new()));
        let Some(l) = self.listing.clone() else {
            return;
        };
        let wanted = |id: &u32| l.kind(*id) == Kind::File && worth_reading_ahead(l.name(*id));
        let files: Vec<PathBuf> = self
            .selected_ids()
            .into_iter()
            .take(TYPES_MAX)
            .filter(wanted)
            .take(STACK)
            .map(|id| l.path(id))
            .filter(|p| !self.over_network(p))
            .collect();
        if files.is_empty() {
            return;
        }
        let (w, h) = self.stack_size();
        // As a box grows over them, each selection lasts a moment, and isn't worth any reading.
        let job = Job::run(self.hub.clone(), self.preview_gen, move |cancel, send| {
            if super::cancelled_within(cancel, MOVE_SETTLE) {
                return None;
            }
            for path in &files {
                let Some(file) = super::reopen(path) else {
                    continue;
                };
                let Ok(mut helper) =
                    Helper::spawn(file, Some(&format!("{}{w},{h}", decode::AHEAD_ARG)))
                else {
                    continue;
                };
                match helper.wait(cancel, super::DECODE_LIMIT) {
                    Waited::Cancelled => return None,
                    Waited::Exited(status) => {
                        if let Some(Found::Full { image, .. }) = answer(status, &helper.output, 0) {
                            send(Found::Stacked(image));
                        }
                    }
                    Waited::TimedOut => {}
                }
            }
            None
        });
        if let Some(p) = self.preview.as_mut() {
            p.job = job;
        }
    }

    fn stack_size(&self) -> (i32, i32) {
        // Square, so tall pictures are as big as wide ones, and with room for the steps between them.
        let area = self.pane_area(None);
        let side = (area.w.min(area.h) * 3 / 4).max(1);
        (side, side)
    }

    // ---- Its size ----

    /// Moves the line so the pane is `w` logical pixels wide, as near as there's room for.
    pub(crate) fn set_pane_width(&mut self, w: Option<f64>) {
        let beside = self.w - self.layout().sidebar.w;
        let most = ((beside - self.px(size::PANE_LIST_MIN)) as f64 / self.scale)
            .max(size::PANE_MIN_WIDTH.into());
        let w = w.map(|w| w.clamp(size::PANE_MIN_WIDTH.into(), most));
        if w != self.pane.state.width {
            self.pane.state.width = w;
            self.pane_moved();
        }
    }

    /// How wide it is now, and the least and most it can be, in logical pixels.
    pub(crate) fn pane_range(&self) -> (f64, f64, f64) {
        let l = self.layout();
        let logical = |px: i32| (px as f64 / self.scale).round();
        (
            logical(l.pane.w),
            size::PANE_MIN_WIDTH.into(),
            logical(self.w - l.sidebar.w - self.px(size::PANE_LIST_MIN)),
        )
    }

    pub(crate) fn pane_set_by_reader(&mut self, w: f64) {
        if self.pane_shows() && w.is_finite() {
            self.set_pane_width(Some(w));
            self.save_pane();
        }
    }

    pub(crate) fn pane_line_pressed(&mut self, x: i32) {
        let now = Instant::now();
        if self
            .pane
            .pressed
            .take()
            .is_some_and(|t| now.duration_since(t) < CLICK_TIME)
        {
            self.set_pane_width(None);
            return self.save_pane();
        }
        self.pane.pressed = Some(now);
        self.pane.drag = Some(x - self.layout().pane.x);
        self.invalidate(self.layout().pane);
    }

    /// Whether the pointer is busy moving the line.
    pub(crate) fn pane_dragged(&mut self, x: i32) -> bool {
        let Some(grab) = self.pane.drag else {
            return false;
        };
        let w = self.w - (x - grab);
        if w != self.layout().pane.w {
            // Not the first half of a double click any more.
            self.pane.pressed = None;
            self.set_pane_width(Some(w as f64 / self.scale));
        }
        true
    }

    pub(crate) fn pane_released(&mut self) {
        if self.pane.drag.take().is_some() {
            self.invalidate(self.layout().pane);
            self.save_pane();
            // A video's still was made for the size the pane was.
            let area = self.fit_area();
            if let Some(p) = self
                .preview
                .as_ref()
                .filter(|p| !p.plays && p.job.is_none())
                && let Content::Still {
                    image: Some(image), ..
                } = &p.content
                && (image.w as i32) < area.0
                && (image.h as i32) < area.1
            {
                let path = p.path.clone();
                self.preview_begin(path, false);
            }
        }
    }

    // ---- Keys and clicks ----

    /// Whether what's showing can be played or scrolled, and so take the keyboard.
    fn pane_body_takes_keys(&self) -> bool {
        self.preview.as_ref().is_some_and(|p| {
            matches!(
                p.content,
                Content::Still { .. } | Content::Video(_) | Content::Doc { .. } | Content::Pdf(_)
            )
        })
    }

    pub(crate) fn focus_pane(&mut self, to: Stop) {
        if !self.pane_shows() || (to == Stop::Body && !self.pane_body_takes_keys()) {
            return;
        }
        self.leave_sidebar();
        if self.pane.focus.replace(to) != Some(to) {
            self.invalidate_all();
        }
    }

    /// Gives the keyboard back to the list.
    pub(crate) fn leave_pane(&mut self) {
        if self.pane.focus.take().is_some() {
            self.invalidate_all();
        }
    }

    /// A key while the pane has the keyboard. Escape goes back to the list, and F6 on from the
    /// line to what's showing and then there. Ctrl, Alt and F5 do what they do in the list, but
    /// a key on its own that means nothing here does nothing, as in the sidebar.
    pub(crate) fn pane_key(&mut self, sym: u32, utf8: &str, m: Mods) {
        let Some(stop) = self.pane.focus else { return };
        let repeat = self.key_is_repeat;
        if stop == Stop::Body
            && !m.alt
            && !m.logo
            && (self.preview_caret_key(sym, m)
                || (m.ctrl && !m.shift && self.preview_text_key(sym)))
        {
            return;
        }
        if m.ctrl || m.alt || m.logo || matches!(sym, k::KEY_F5 | k::KEY_Tab | k::KEY_ISO_Left_Tab)
        {
            self.leave_pane();
            return self.list_or_chooser_key(sym, utf8, m);
        }
        match (stop, sym) {
            (_, k::KEY_Escape | k::KEY_F6) if repeat => {}
            (Stop::Line, k::KEY_F6) if self.pane_body_takes_keys() => self.focus_pane(Stop::Body),
            (_, k::KEY_Escape | k::KEY_F6) => self.leave_pane(),
            (Stop::Line, k::KEY_Left | k::KEY_Right | k::KEY_Home) => {
                let (now, ..) = self.pane_range();
                self.set_pane_width(match sym {
                    k::KEY_Left => Some(now + KEY_STEP),
                    k::KEY_Right => Some(now - KEY_STEP),
                    _ => None,
                });
                self.save_pane();
            }
            (Stop::Line, _) => {}
            (Stop::Body, k::KEY_space | k::KEY_Return | k::KEY_KP_Enter | k::KEY_p | k::KEY_P)
                if self.tip_button(crate::tooltip::Spot::Play).is_some() =>
            {
                if !repeat {
                    self.toggle_pause();
                }
            }
            // Nothing else here wants the plain arrows, which scroll.
            (Stop::Body, k::KEY_Up | k::KEY_Down) => {
                self.preview_doc_key(sym, Mods { shift: true, ..m });
            }
            (Stop::Body, _) => {
                let _ = self.preview_video_key(sym, m) || self.preview_doc_key(sym, m);
            }
        }
    }

    /// Plays the video or sound showing a still. The still stays until its first frame.
    pub(super) fn pane_play(&mut self) {
        self.preview_gen += 1;
        let generation = self.preview_gen;
        let Some(p) = self
            .preview
            .as_mut()
            .filter(|p| matches!(p.content, Content::Still { .. }) && !p.plays)
        else {
            return;
        };
        p.generation = generation;
        p.plays = true;
        self.preview_start_job();
        self.invalidate(self.layout().pane);
    }

    /// A press in the pane, off the line.
    pub(crate) fn pane_pressed(&mut self, x: i32, y: i32) {
        self.focus_pane(Stop::Body);
        match self.preview.as_ref().map(|p| &p.content) {
            Some(Content::Video(_)) => self.video_click(x, y),
            Some(Content::Still { .. }) => {
                let on_play = self
                    .tip_button(crate::tooltip::Spot::Play)
                    .is_some_and(|b| b.rect.contains(x, y));
                if on_play || self.preview_geometry().area.contains(x, y) {
                    self.pane_play();
                }
            }
            _ => {
                self.doc_press(x, y);
            }
        }
    }

    // ---- What it says ----

    /// What a file is, as the types' database calls it, once that's been read.
    fn kind_of(&self, p: &Preview) -> String {
        match &p.content {
            Content::Info(i)
            | Content::Still { info: i, .. }
            | Content::Doc { info: i, .. }
            | Content::Video(Video { sound: Some(i), .. }) => return i.description.clone(),
            Content::Pdf(pdf) => return pdf.info.description.clone(),
            _ => {}
        }
        let row = self.shown_row().and_then(|r| self.rows.get(r));
        match (self.listing.as_ref(), row) {
            (Some(l), Some(&id)) => self.row_kind(l, id).unwrap_or_default(),
            _ => String::new(),
        }
    }

    fn row_kind(&self, l: &Listing, id: u32) -> Option<String> {
        if l.kind(id).is_dirlike() {
            return Some("Folder".into());
        }
        let db = self.kinds.ready()?;
        let mime = db.guess(l.name(id), None);
        Some(
            db.describe(mime, self.kinds.lang.as_deref())
                .unwrap_or_else(|| fallback_description(mime)),
        )
    }

    /// The name under the picture, and the lines of details.
    pub(crate) fn pane_text(&self) -> (String, Vec<(&'static str, String)>) {
        let Some(p) = &self.preview else {
            return Default::default();
        };
        let (name, mut rows) = match &p.content {
            Content::Several(_) => (
                format!(
                    "{} selected",
                    format::count(self.sel_count, "item", "items")
                ),
                self.several_details(),
            ),
            Content::Here => {
                let count = format::count(self.rows.len(), "item", "items");
                // A search, Recent and the Trash aren't folders.
                let place = self.search_query().is_some()
                    || self.is_recent_view()
                    || self.listing.as_ref().is_some_and(|l| l.is_trash());
                (
                    self.crumb_label(&self.dir),
                    if place {
                        vec![("Shows", count)]
                    } else {
                        vec![("Type", "Folder".into()), ("Holds", count)]
                    },
                )
            }
            content => {
                let mut rows = vec![("Type", self.kind_of(p))];
                let stat = p.seen;
                let folder = matches!(content, Content::Info(i) if i.mime == gannet_core::mime::FOLDER)
                    || rows[0].1 == "Folder";
                match content {
                    Content::Info(i) if folder && i.folder.is_some() => {
                        rows.push(("Holds", folder_contents(i.folder).replace("  ·  ", ", ")))
                    }
                    _ if folder => {}
                    _ => rows.extend(
                        p.size
                            .or(stat.map(|s| s.0))
                            .map(|b| ("Size", format::size(b))),
                    ),
                }
                match content {
                    Content::Image {
                        image,
                        thumbnail: false,
                    } => rows.push(("Dimensions", format!("{} × {}", image.full.0, image.full.1))),
                    Content::Pdf(pdf) => rows.push(("Pages", pdf.pages.len().to_string())),
                    Content::Video(v) if v.state.duration > 0.0 => {
                        rows.push(("Length", clock(v.state.duration)))
                    }
                    _ => {}
                }
                rows.extend(
                    stat.map(|s| ("Modified", format::date(s.1, gannet_core::time::now()))),
                );
                (display_name(&p.path), rows)
            }
        };
        rows.retain(|(_, v)| !v.is_empty());
        (name, rows)
    }

    /// The size and types of the files selected, as far as they're known.
    fn several_details(&self) -> Vec<(&'static str, String)> {
        let Some(l) = self
            .listing
            .as_ref()
            .filter(|_| self.sel_count <= TYPES_MAX)
        else {
            return Vec::new();
        };
        let (mut bytes, mut known) = (0u64, true);
        let mut kinds: Vec<(String, usize)> = Vec::new();
        for id in self.selected_ids() {
            if !l.kind(id).is_dirlike() {
                match l.stat(id) {
                    gannet_core::listing::Stat::Known { size, .. } => bytes += size,
                    _ => known = false,
                }
            }
            let Some(kind) = self.row_kind(l, id) else {
                continue;
            };
            match kinds.iter_mut().find(|(k, _)| *k == kind) {
                Some((_, n)) => *n += 1,
                None => kinds.push((kind, 1)),
            }
        }
        kinds.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        let mut rows = Vec::new();
        if known && bytes > 0 {
            rows.push(("Size", format::size(bytes)));
        }
        // The commonest types, one to a line, and how many more there are.
        let one = kinds.len() == 1;
        let shown = if kinds.len() > 3 { 2 } else { 3 };
        let rest = kinds.len().saturating_sub(shown);
        for (i, (kind, n)) in kinds.into_iter().take(shown).enumerate() {
            rows.push((
                if i > 0 {
                    ""
                } else if one {
                    "Type"
                } else {
                    "Types"
                },
                if one { kind } else { format!("{n} × {kind}") },
            ));
        }
        if rest > 0 {
            rows.push((
                "",
                format!("and {}", format::count(rest, "other", "others")),
            ));
        }
        rows
    }

    // ---- Drawing ----

    /// The toolbar's button: filled while the pane shows, and dim while there's no room for it.
    pub(crate) fn paint_pane_button(&mut self, c: &mut Canvas) {
        let Some(b) = self.pane_button() else { return };
        let co = self.colors;
        let room = self.pane_has_room();
        let shows = self.pane.state.shown && room;
        if shows || (room && self.hover == Hit::PaneButton) {
            let inset = self.px(if self.large_targets {
                spacing::SPACE_2
            } else {
                spacing::SPACE_6
            });
            c.rrect(
                Rect::new(b.x, b.y + inset, b.w, b.h - 2 * inset),
                self.px(gannet_core::tokens::radius::CONTROL),
                if shows && self.hover == Hit::PaneButton {
                    co.button_hover()
                } else {
                    co.hover
                },
            );
        }
        let icon = self.px(size::ICON);
        self.icons.draw(
            c,
            if shows { Icon::PaneShown } else { Icon::Pane },
            b.x + (b.w - icon) / 2,
            b.y + (b.h - icon) / 2,
            icon,
            if room { co.foreground } else { co.border },
        );
    }

    pub(crate) fn paint_pane(&mut self, c: &mut Canvas) {
        let r = self.layout().pane;
        let co = self.colors;
        c.fill(r.intersect(c.clip()), co.base);
        let Some(mut p) = self.preview.take() else {
            return self.paint_pane_line(c, r);
        };
        self.paint_shown(c, &mut p);
        self.preview = Some(p);
        let h = self.pane_details_h();
        if h > 0 {
            self.paint_pane_details(
                c,
                Rect::new(r.x + HAIRLINE, r.bottom() - h, r.w - HAIRLINE, h),
            );
        }
        if self.pane.focus == Some(Stop::Body) {
            let w = self.px(size::FOCUS_OUTLINE);
            c.frame(
                Rect::new(r.x + HAIRLINE, r.y, r.w - HAIRLINE, r.h - h),
                w,
                co.accent_mark,
            );
        }
        self.paint_pane_line(c, r);
    }

    /// The line down the pane's left edge, thicker while it's pointed at, dragged or has the
    /// keyboard.
    fn paint_pane_line(&mut self, c: &mut Canvas, r: Rect) {
        let on = self.pane.focus == Some(Stop::Line)
            || self.pane.drag.is_some()
            || self.hover == Hit::PaneLine;
        let (w, color) = if on {
            (self.px(size::SELECTION_BAR), self.colors.accent_mark)
        } else {
            (HAIRLINE, self.colors.border)
        };
        c.fill(Rect::new(r.x, r.y, w, r.h), color);
    }

    fn paint_pane_details(&mut self, c: &mut Canvas, r: Rect) {
        let co = self.colors;
        c.fill(Rect::new(r.x, r.y, r.w, HAIRLINE), co.border);
        let (name, rows) = self.pane_text();
        let (x, max) = (
            r.x + self.px(spacing::SPACE_16),
            r.w - self.px(spacing::SPACE_16) * 2,
        );
        let line = self.px(size::PANE_ROW);
        let name_h = self.px(size::DIALOG_LINE).max(line);
        let mut y = r.y + self.px(spacing::SPACE_10);
        let by = self.baseline(y, name_h);
        self.text
            .draw_fitted(c, &name, x as f32, by, max as f32, co.foreground);
        y += name_h;
        let label = self.px(size::PANE_LABEL);
        for (what, value) in &rows {
            let by = self.baseline(y, line);
            self.text.draw_str(c, what, x as f32, by, co.muted);
            self.text.draw_fitted(
                c,
                value,
                (x + label) as f32,
                by,
                (max - label).max(0) as f32,
                co.foreground,
            );
            y += line;
        }
    }

    /// What `p` shows, or while it's not ready what did before it.
    fn paint_shown(&mut self, c: &mut Canvas, p: &mut Preview) {
        if matches!(p.content, Content::Waiting)
            && let Some(mut before) = p.before.take()
        {
            self.paint_shown(c, &mut before);
            p.before = Some(before);
            return;
        }
        let area = self.pane_area(Some(&p.content));
        if area.is_empty() || !c.clip().intersects(self.layout().pane) {
            return;
        }
        let co = self.colors;
        match &p.content {
            Content::Message(text) => self.pane_icon(
                c,
                area,
                icons::icon_for_name(super::file_name(&p.path)),
                false,
                Some(text),
            ),
            Content::Info(info) => match info.thumbnail.clone() {
                // A small one isn't blown up into a blur.
                Some(image) => Self::pane_picture(c, area, &image, 2.0 * self.scale),
                None => self.pane_icon(
                    c,
                    area,
                    info.icon,
                    info.mime == gannet_core::mime::FOLDER,
                    None,
                ),
            },
            Content::Here => self.pane_icon(c, area, Icon::Folder, true, None),
            Content::Several(stack) if stack.is_empty() => {
                let all_folders = self.listing.as_ref().is_some_and(|l| {
                    self.selected_ids()
                        .iter()
                        .take(TYPES_MAX)
                        .all(|&id| l.kind(id).is_dirlike())
                });
                self.pane_icon(
                    c,
                    area,
                    if all_folders {
                        Icon::Folder
                    } else {
                        Icon::File
                    },
                    all_folders,
                    None,
                );
            }
            Content::Several(stack) => self.pane_stack(c, area, &stack.clone()),
            Content::Still { image, info } => {
                match image.clone() {
                    // As big as it plays, so pressing Play changes nothing but that.
                    Some(image) => Self::pane_picture(c, area, &image, f64::INFINITY),
                    None => self.pane_icon(c, area, info.icon, false, None),
                }
                let frame = self.pane_frame(Some(&p.content));
                let controls = self.video_controls(frame);
                let s = self.px(size::ICON);
                self.icons.draw(
                    c,
                    Icon::Play,
                    controls.play.x + (controls.play.w - s) / 2,
                    controls.play.y + (controls.play.h - s) / 2,
                    s,
                    co.foreground,
                );
                let by = self.baseline(area.bottom(), self.foot_h());
                self.text.draw_str(
                    c,
                    if p.plays { "Starting…" } else { "Play" },
                    controls.time_x as f32,
                    by,
                    co.muted,
                );
            }
            Content::Video(v) => {
                let (state, sound) = (v.state, v.sound.as_ref().map(|i| i.icon));
                match (sound, v.frame.is_none().then(|| p.poster.clone()).flatten()) {
                    (Some(icon), _) => self.pane_icon(c, area, icon, false, None),
                    (_, Some(image)) => Self::pane_picture(c, area, &image, f64::INFINITY),
                    _ => self.paint_content(c, area, p, None),
                }
                let by = self.baseline(area.bottom(), self.foot_h());
                let frame = self.pane_frame(Some(&p.content));
                self.paint_video_controls(c, frame, state, by);
            }
            _ => self.paint_content(c, area, p, None),
        }
    }

    /// A picture as big as fits, but no more than `most` times its size.
    fn pane_picture(c: &mut Canvas, area: Rect, image: &ImageBuf, most: f64) {
        let (scale, fit) = image_scale((area.w, area.h), image.w, image.h, true, None);
        let dest = place(area, image.w, image.h, scale.min(most), fit, (0.0, 0.0)).dest;
        App::with_clip(c, area, |c| {
            c.image(image.pixels(), image.w as i32, image.h as i32, dest)
        });
    }

    /// An icon in the middle, with words under it if there are any.
    fn pane_icon(
        &mut self,
        c: &mut Canvas,
        area: Rect,
        icon: Icon,
        folder: bool,
        words: Option<&str>,
    ) {
        let co = self.colors;
        let grid = self.px(size::ICON).max(1);
        // A whole multiple of the icons' grid, so it's sharp.
        let side = (self.px(size::PANE_ICON).min(area.w).min(area.h) / grid).max(1) * grid;
        let line = self.px(size::PANE_ROW);
        let lines = words
            .map(|w| wrapped(w, area.w as f32, |s| self.text.measure(s)))
            .unwrap_or_default();
        let gap = if lines.is_empty() {
            0
        } else {
            self.px(spacing::SPACE_12)
        };
        let mut y = area.y + (area.h - side - gap - line * lines.len() as i32).max(0) / 2;
        Self::with_clip(c, area, |c| {
            self.icons.draw(
                c,
                icon,
                area.x + (area.w - side) / 2,
                y,
                side,
                if folder { co.accent_mark } else { co.muted },
            );
            y += side + gap;
            for l in &lines {
                let x = area.x as f32 + (area.w as f32 - self.text.measure(l)) / 2.0;
                let by = self.baseline(y, line);
                self.text.draw_str(c, l, x, by, co.muted);
                y += line;
            }
        });
    }

    /// The pictures, each a little lower and further right than the one under it.
    fn pane_stack(&mut self, c: &mut Canvas, area: Rect, stack: &[Arc<ImageBuf>]) {
        let (w, h) = self.stack_size();
        let (step_x, step_y, edge) = (w / 8, h / 8, self.px(spacing::SPACE_2));
        let n = stack.len() as i32 - 1;
        let base = self.colors.base;
        Self::with_clip(c, area, |c| {
            for (i, image) in stack.iter().enumerate() {
                let at = |step: i32| step * (2 * i as i32 - n) / 2;
                let (iw, ih) = ((image.w as i32).min(w), (image.h as i32).min(h));
                let r = Rect::new(
                    area.x + (area.w - iw) / 2 + at(step_x),
                    area.y + (area.h - ih) / 2 + at(step_y),
                    iw,
                    ih,
                );
                c.fill(
                    Rect::new(r.x - edge, r.y - edge, r.w + edge * 2, r.h + edge * 2),
                    base,
                );
                c.image(image.pixels(), image.w as i32, image.h as i32, r);
            }
        });
    }

    /// What the pane is doing, for the tests' state.
    #[cfg(feature = "bench")]
    pub fn pane_about(&self) -> &'static str {
        match &self.pane.subject {
            None => "",
            Some(Subject::File(_)) => "file",
            Some(Subject::Several(..)) => "several",
            Some(Subject::Here(_)) => "here",
        }
    }

    /// Whether the last file's picture is standing in for one that isn't ready.
    #[cfg(feature = "bench")]
    pub fn pane_standing_in(&self) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|p| matches!(p.content, Content::Waiting) && p.before.is_some())
    }
}

/// Where the pane's state is kept.
pub fn state_file(state_home: &Path) -> PathBuf {
    state_home.join(pane_state::FILE)
}
