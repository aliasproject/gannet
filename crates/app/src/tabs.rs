//! Tabs: several folders in one window.
//!
//! Only the tab in front is live: what it shows is the window's own folder, list and selection.
//! A tab behind it is parked, which is only what's needed to show it again as it was. It isn't
//! read, watched or drawn, so it costs nothing until it comes to the front, when it shows at once
//! if the window still remembers its folder, and is read again either way.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gannet_core::history::{History, Stop};
use gannet_core::places::PlaceKind;
use gannet_core::tokens::{radius, size, spacing};

use crate::app::{Action, App, DropTarget, HAIRLINE, Hit, Menu, MenuItem, TARGET};
use crate::canvas::{Canvas, Rect};
use crate::icons::Icon;

/// How many closed tabs can be opened again.
const CLOSED_KEPT: usize = 20;
/// Opening more folders than this at once is more likely a slip.
const MANY: usize = 20;

/// What was selected and in view in a tab, put back once its folder's rows are there.
#[derive(Clone, Default)]
pub(crate) struct View {
    /// By `Listing::key`, as the folder may have changed since.
    selected: Vec<Vec<u8>>,
    anchor: Option<Vec<u8>>,
    /// In logical pixels, as the window's scale can change meanwhile.
    scroll: f64,
    /// `App::selection_epoch` as the tab came to the front: a selection made since stays.
    epoch: u64,
}

/// A tab that isn't in front.
#[derive(Default)]
pub(crate) struct Parked {
    stop: Option<Stop>,
    history: History,
    /// What filters its own folder. A search is in `stop`.
    filter: String,
    view: Option<View>,
}

impl Parked {
    fn at(dir: PathBuf) -> Self {
        Parked {
            stop: Some(Stop {
                dir,
                cursor_name: None,
                search: None,
            }),
            ..Default::default()
        }
    }
}

struct Tab {
    /// Stays the tab's own as others come, go and move.
    id: u64,
    /// `None` for the one in front.
    parked: Option<Parked>,
}

/// A tab held down by the pointer, which carries it along the bar.
struct Drag {
    id: u64,
    from: i32,
    active: bool,
}

pub(crate) struct Tabs {
    all: Vec<Tab>,
    /// The one in front.
    at: usize,
    next_id: u64,
    /// The last ones closed, each with its place, newest last.
    closed: Vec<(usize, Parked)>,
    /// How far the bar is scrolled, in device pixels.
    scroll: i32,
    drag: Option<Drag>,
    /// The tab a menu is open for.
    menu: Option<u64>,
    /// The folder of the sidebar place a menu is open for.
    pub(crate) place: Option<PathBuf>,
    /// How many times tabs have opened behind this one, and what was said of the last, so a screen
    /// reader hears of each.
    pub(crate) said: (u64, String),
}

impl Default for Tabs {
    fn default() -> Self {
        Tabs {
            all: vec![Tab {
                id: 0,
                parked: None,
            }],
            at: 0,
            next_id: 1,
            closed: Vec::new(),
            scroll: 0,
            drag: None,
            menu: None,
            place: None,
            said: Default::default(),
        }
    }
}

impl Tabs {
    pub(crate) fn len(&self) -> usize {
        self.all.len()
    }

    pub(crate) fn at(&self) -> usize {
        self.at
    }

    pub(crate) fn id(&self, i: usize) -> Option<u64> {
        self.all.get(i).map(|t| t.id)
    }

    pub(crate) fn find(&self, id: u64) -> Option<usize> {
        self.all.iter().position(|t| t.id == id)
    }

    fn add(&mut self, at: usize, p: Parked) {
        self.all.insert(
            at,
            Tab {
                id: self.next_id,
                parked: Some(p),
            },
        );
        self.next_id += 1;
        if at <= self.at {
            self.at += 1;
        }
    }
}

/// Where the bar's parts are.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Strip {
    /// Where tabs show. They're cut at its edges when scrolled.
    pub view: Rect,
    /// Each tab's width.
    tab_w: i32,
    scroll: i32,
    /// How far it can scroll: 0 when all the tabs fit.
    most: i32,
    /// The arrows at each end, when they don't.
    pub arrows: Option<(Rect, Rect)>,
    pub new: Rect,
    /// A tab's × takes this much of its right end.
    close_w: i32,
}

impl Strip {
    pub fn tab(&self, i: usize) -> Rect {
        Rect::new(
            self.view.x + i as i32 * self.tab_w - self.scroll,
            self.view.y,
            self.tab_w,
            self.view.h,
        )
    }

    pub fn close(&self, i: usize) -> Rect {
        let t = self.tab(i);
        Rect::new(t.right() - self.close_w, t.y, self.close_w, t.h)
    }

    fn at(&self, x: i32) -> usize {
        ((x - self.view.x + self.scroll) / self.tab_w.max(1)).max(0) as usize
    }
}

impl App {
    /// Whether this window can have tabs: not a chooser's or the preview's.
    pub(crate) fn has_tabs(&self) -> bool {
        self.chooser.is_none() && !self.viewer
    }

    /// The bar shows from the second tab.
    pub(crate) fn tab_bar_h(&self) -> i32 {
        if self.tabs.len() > 1 {
            self.px(size::TAB_BAR)
        } else {
            0
        }
    }

    /// The bar's parts, while it shows.
    pub(crate) fn tab_strip(&self) -> Option<Strip> {
        if self.tabs.len() < 2 {
            return None;
        }
        let bar = self.layout().tab_bar;
        let (n, button) = (self.tabs.len() as i32, self.px(TARGET));
        let room = (bar.w - button).max(1);
        let tab_w = (room / n).clamp(self.px(size::TAB_MIN_WIDTH), self.px(size::TAB_MAX_WIDTH));
        let all = tab_w * n;
        if all <= room {
            let view = Rect::new(bar.x, bar.y, all, bar.h);
            return Some(Strip {
                view,
                tab_w,
                scroll: 0,
                most: 0,
                arrows: None,
                new: Rect::new(view.right(), bar.y, button, bar.h),
                close_w: button,
            });
        }
        let view = Rect::new(bar.x + button, bar.y, (room - 2 * button).max(0), bar.h);
        let most = all - view.w;
        let arrow = |x| Rect::new(x, bar.y, button, bar.h);
        Some(Strip {
            view,
            tab_w,
            scroll: self.tabs.scroll.clamp(0, most),
            most,
            arrows: Some((arrow(bar.x), arrow(view.right()))),
            new: arrow(view.right() + button),
            close_w: button,
        })
    }

    pub(crate) fn tab_hit(&self, x: i32, y: i32) -> Hit {
        let Some(s) = self.tab_strip() else {
            return Hit::None;
        };
        if s.new.contains(x, y) {
            return Hit::NewTab;
        }
        if let Some((earlier, later)) = s.arrows {
            if earlier.contains(x, y) {
                return if s.scroll > 0 {
                    Hit::EarlierTabs
                } else {
                    Hit::None
                };
            }
            if later.contains(x, y) {
                return if s.scroll < s.most {
                    Hit::LaterTabs
                } else {
                    Hit::None
                };
            }
        }
        let i = s.at(x);
        if !s.view.contains(x, y) || i >= self.tabs.len() {
            return Hit::None;
        }
        if s.close(i).contains(x, y) {
            Hit::CloseTab(i)
        } else {
            Hit::Tab(i)
        }
    }

    /// The folder a tab is on.
    pub(crate) fn tab_dir(&self, i: usize) -> &Path {
        self.tabs
            .all
            .get(i)
            .and_then(|t| t.parked.as_ref())
            .and_then(|p| p.stop.as_ref())
            .map_or(&self.dir, |s| &s.dir)
    }

    /// What each tab says: its folder's name, and for two of one name, the folder each is in too.
    pub(crate) fn tab_labels(&self) -> Vec<String> {
        let names: Vec<String> = (0..self.tabs.len())
            .map(|i| self.crumb_label(self.tab_dir(i)))
            .collect();
        (0..names.len())
            .map(|i| {
                let dir = self.tab_dir(i);
                let shared =
                    (0..names.len()).any(|j| names[j] == names[i] && self.tab_dir(j) != dir);
                match dir.parent().filter(|_| shared) {
                    Some(up) => format!("{} · {}", names[i], self.crumb_label(up)),
                    None => names[i].clone(),
                }
            })
            .collect()
    }

    // ---- Opening, switching and closing ----

    /// Puts away the tab in front, as it is now.
    fn park(&mut self) -> Parked {
        // Its folder may not have been read yet since it came to the front. Then what it's
        // waiting to show is what's kept, unless rows have been selected since among the first
        // ones read.
        let waiting = self
            .tab_view
            .take()
            .filter(|v| v.epoch == self.selection_epoch);
        let mut stop = self.current_stop();
        let view = waiting.or_else(|| {
            let l = self.listing.clone()?;
            let key = |i: u32| l.key(i).into_owned();
            let anchor = self.rows.get(self.anchor).map(|&i| key(i));
            Some(View {
                selected: self.selected_ids().into_iter().map(key).collect(),
                anchor,
                scroll: self.scroll / self.scale,
                epoch: 0,
            })
        });
        if stop.cursor_name.is_none() {
            stop.cursor_name = self.pending_cursor.clone();
        }
        let filter = if stop.search.is_some() {
            String::new()
        } else {
            self.filter.clone()
        };
        Parked {
            stop: Some(stop),
            history: std::mem::take(&mut self.history),
            filter,
            view,
        }
    }

    /// Shows the parked tab at `i`, which is in front from now on.
    fn unpark(&mut self, i: usize) {
        self.tabs.at = i;
        let Some(p) = self.tabs.all[i].parked.take() else {
            return;
        };
        let Some(stop) = p.stop else { return };
        self.history = p.history;
        self.selection_epoch += 1;
        let view = p.view.map(|v| View {
            epoch: self.selection_epoch,
            ..v
        });
        // One deleted while its tab was behind says so, as one gone back to does.
        let seen = self.seen_before(&stop.dir);
        self.show_stop(stop, p.filter, view);
        self.shown_before = seen;
        self.tab_reveal();
        self.clamp_scroll();
        self.invalidate_all();
    }

    /// Ends what's only for the folder showing, as clicking elsewhere would.
    fn before_tabs_change(&mut self) {
        self.leave_field();
        self.leave_sidebar();
        self.tabs.drag = None;
    }

    pub(crate) fn switch_tab(&mut self, i: usize) {
        if i >= self.tabs.len() || i == self.tabs.at {
            return;
        }
        self.before_tabs_change();
        let here = self.park();
        let at = self.tabs.at;
        self.tabs.all[at].parked = Some(here);
        self.unpark(i);
    }

    /// The next tab, or the last before it, going round at each end.
    pub(crate) fn step_tab(&mut self, back: bool) {
        let n = self.tabs.len();
        self.switch_tab((self.tabs.at + if back { n - 1 } else { 1 }) % n);
    }

    /// A new tab on the folder showing, beside this one and in front.
    pub(crate) fn new_tab(&mut self) {
        if !self.has_tabs() {
            return;
        }
        self.tabs
            .add(self.tabs.at + 1, Parked::at(self.dir.clone()));
        self.switch_tab(self.tabs.at + 1);
    }

    /// Opens folders in tabs behind this one, after the last.
    pub(crate) fn open_in_tabs(&mut self, dirs: Vec<PathBuf>) {
        if !self.has_tabs() || dirs.is_empty() {
            return;
        }
        if dirs.len() > MANY {
            self.notice(format!(
                "Select {MANY} folders or fewer to open them in tabs"
            ));
            return self.invalidate_all();
        }
        self.tabs.said.1 = match dirs.as_slice() {
            [one] => format!("Opened {} in a new tab", self.crumb_label(one)),
            many => format!("Opened {} folders in new tabs", many.len()),
        };
        self.tabs.said.0 += 1;
        for d in dirs {
            self.tabs.add(self.tabs.len(), Parked::at(d));
        }
        // The bar may have just taken some of the list's room.
        self.clamp_scroll();
        self.tab_reveal();
        self.invalidate_all();
    }

    /// The rows that can open in tabs: the folders selected, or the one the cursor's on with
    /// nothing selected.
    pub(crate) fn rows_for_tabs(&self) -> Vec<u32> {
        let Some(l) = self
            .listing
            .as_ref()
            .filter(|l| self.has_tabs() && !l.is_trash())
        else {
            return Vec::new();
        };
        let mut ids = self.selected_ids();
        if ids.is_empty() && self.cursor_shown {
            ids.extend(self.rows.get(self.cursor));
        }
        ids.retain(|&i| l.kind(i).is_dirlike());
        ids
    }

    pub(crate) fn open_rows_in_tabs(&mut self) {
        let (rows, Some(l)) = (self.rows_for_tabs(), self.listing.clone()) else {
            return;
        };
        self.open_in_tabs(rows.into_iter().map(|i| l.path(i)).collect());
    }

    pub(crate) fn close_tab(&mut self, i: usize) {
        let n = self.tabs.len();
        if n < 2 || i >= n {
            return;
        }
        let parked = if i == self.tabs.at {
            self.before_tabs_change();
            let here = self.park();
            self.tabs.all.remove(i);
            // The one after it takes its place, or the one before the last.
            self.unpark(i.min(n - 2));
            here
        } else {
            let t = self.tabs.all.remove(i);
            if i < self.tabs.at {
                self.tabs.at -= 1;
            }
            t.parked.unwrap_or_default()
        };
        self.tabs.drag = None;
        self.tabs.closed.push((i, parked));
        if self.tabs.closed.len() > CLOSED_KEPT {
            self.tabs.closed.remove(0);
        }
        self.tab_reveal();
        self.clamp_scroll();
        self.invalidate_all();
        // Another tab, or none, is under the pointer now.
        let (x, y) = self.pointer;
        if x >= 0 && self.dialog.is_none() && self.menu.is_none() {
            let h = self.hit(x, y);
            self.set_hover(h);
        }
    }

    /// Ctrl+W: the tab, or the window with its last one.
    pub(crate) fn close_tab_or_window(&mut self) {
        if self.tabs.len() > 1 {
            self.close_tab(self.tabs.at)
        } else {
            self.request_close()
        }
    }

    /// Opens the last tab closed again, where it was and in front.
    pub(crate) fn reopen_tab(&mut self) {
        let Some((i, p)) = self.tabs.closed.pop() else {
            return;
        };
        let i = i.min(self.tabs.len());
        self.tabs.add(i, p);
        self.switch_tab(i);
    }

    fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let front = self.tabs.id(self.tabs.at);
        let t = self.tabs.all.remove(from);
        self.tabs.all.insert(to, t);
        self.tabs.at = front.and_then(|id| self.tabs.find(id)).unwrap_or(0);
        self.invalidate(self.layout().tab_bar);
    }

    /// Moves the tab in front one place along.
    pub(crate) fn shift_tab(&mut self, back: bool) {
        let at = self.tabs.at;
        self.move_tab(at, if back { at.wrapping_sub(1) } else { at + 1 });
        self.tab_reveal();
    }

    /// A drive or share has gone, or is about to: tabs behind that are on it go home, as the one
    /// in front does.
    pub(crate) fn tabs_leave(&mut self, mounts: &[PathBuf]) {
        let Some(home) = self.standard_places.first().map(|p| p.path.clone()) else {
            return;
        };
        for p in self.tabs.all.iter_mut().filter_map(|t| t.parked.as_mut()) {
            if let Some(stop) = p
                .stop
                .take_if(|s| mounts.iter().any(|m| s.dir.starts_with(m)))
            {
                p.history.visit(stop);
                *p = Parked {
                    history: std::mem::take(&mut p.history),
                    ..Parked::at(home.clone())
                };
            }
        }
        self.invalidate(self.layout().tab_bar);
    }

    /// Puts back what was selected and in view in a tab, now that its folder's rows are there.
    pub(crate) fn restore_tab_view(&mut self) {
        let Some(v) = self
            .tab_view
            .take()
            .filter(|v| v.epoch == self.selection_epoch)
        else {
            return;
        };
        let Some(l) = self.listing.clone() else {
            return;
        };
        // The cursor's row was selected as it was found, which it may not have been.
        self.clear_selection();
        if !v.selected.is_empty() {
            let ids: HashMap<std::borrow::Cow<[u8]>, u32> =
                self.rows.iter().map(|&i| (l.key(i), i)).collect();
            for &i in v.selected.iter().filter_map(|k| ids.get(k.as_slice())) {
                self.set_selected(i, true);
            }
        }
        if let Some(row) = v
            .anchor
            .and_then(|k| self.rows.iter().position(|&i| *l.key(i) == *k.as_slice()))
        {
            self.anchor = row;
        }
        self.scroll = v.scroll * self.scale;
        self.clamp_scroll();
    }

    // ---- The bar ----

    /// Scrolls the bar so the tab in front is all in view.
    pub(crate) fn tab_reveal(&mut self) {
        let Some(s) = self.tab_strip() else {
            self.tabs.scroll = 0;
            return;
        };
        let left = self.tabs.at as i32 * s.tab_w;
        self.tab_scroll_to(s.scroll.max(left + s.tab_w - s.view.w).min(left));
    }

    fn tab_scroll_to(&mut self, to: i32) {
        let Some(s) = self.tab_strip() else { return };
        self.tabs.scroll = to.clamp(0, s.most);
        self.invalidate(self.layout().tab_bar);
    }

    pub(crate) fn tab_arrow(&mut self, back: bool) {
        if let Some(s) = self.tab_strip() {
            self.tab_scroll_to(s.scroll + if back { -s.tab_w } else { s.tab_w });
        }
    }

    /// The wheel over the bar. Whether it was, with more tabs than fit.
    pub(crate) fn tab_wheel(&mut self, lines: f64, pixels: f64) -> bool {
        let (x, y) = self.pointer;
        let Some(s) = self
            .tab_strip()
            .filter(|s| s.most > 0 && self.layout().tab_bar.contains(x, y))
        else {
            return false;
        };
        self.tab_scroll_to(
            s.scroll + (lines * s.tab_w as f64 / 2.0 + pixels * self.scale).round() as i32,
        );
        let h = self.hit(x, y);
        self.set_hover(h);
        true
    }

    pub(crate) fn press_tab(&mut self, i: usize, x: i32) {
        self.switch_tab(i);
        self.tabs.drag = self.tabs.id(i).map(|id| Drag {
            id,
            from: x,
            active: false,
        });
    }

    /// The pointer moved with a tab held. Whether one is being carried.
    pub(crate) fn tab_drag_moved(&mut self, x: i32) -> bool {
        let reach = self.px(crate::app::DRAG_START);
        let Some(d) = self.tabs.drag.as_mut() else {
            return false;
        };
        d.active |= (x - d.from).abs() >= reach;
        let (id, active) = (d.id, d.active);
        let (Some(s), Some(from)) = (self.tab_strip(), self.tabs.find(id)) else {
            return false;
        };
        if active {
            self.move_tab(
                from,
                s.at(x.min(s.view.right() - 1).max(s.view.x))
                    .min(self.tabs.len() - 1),
            );
        }
        active
    }

    pub(crate) fn tab_released(&mut self) {
        if self.tabs.drag.take().is_some_and(|d| d.active) {
            let h = self.hit(self.pointer.0, self.pointer.1);
            self.set_hover(h);
        }
    }

    pub(crate) fn open_tab_menu(&mut self, i: usize, x: i32, y: i32) {
        let Some(id) = self.tabs.id(i) else { return };
        let item = |label, keys, action, enabled| MenuItem {
            label,
            keys,
            action,
            enabled,
        };
        // Their keys are for the tab in front.
        let key = |k| if i == self.tabs.at { k } else { "" };
        let items = vec![
            item("New tab", "Ctrl+T", Action::NewTab, true),
            item(
                "Reopen closed tab",
                "Ctrl+Shift+T",
                Action::ReopenTab,
                !self.tabs.closed.is_empty(),
            ),
            MenuItem::SEPARATOR,
            item("Move left", key("Ctrl+Shift+Left"), Action::TabLeft, i > 0),
            item(
                "Move right",
                key("Ctrl+Shift+Right"),
                Action::TabRight,
                i + 1 < self.tabs.len(),
            ),
            MenuItem::SEPARATOR,
            item("Close tab", key("Ctrl+W"), Action::CloseTab, true),
            item("Close other tabs", "", Action::CloseOtherTabs, true),
        ];
        self.tabs.menu = Some(id);
        let width = self.menu_fit(&items, size::MENU_WIDTH, false);
        self.menu = Some(Menu {
            width,
            ..Menu::new(items, x, y)
        });
        self.invalidate_all();
    }

    /// An item of a tab's menu.
    pub(crate) fn tab_action(&mut self, a: Action) {
        let Some(i) = self.tabs.menu.take().and_then(|id| self.tabs.find(id)) else {
            return;
        };
        match a {
            Action::TabLeft => self.move_tab(i, i.wrapping_sub(1)),
            Action::TabRight => self.move_tab(i, i + 1),
            Action::CloseTab => self.close_tab(i),
            Action::CloseOtherTabs => {
                self.switch_tab(i);
                for j in (0..self.tabs.len()).rev() {
                    if j != self.tabs.at {
                        self.close_tab(j);
                    }
                }
            }
            _ => {}
        }
        self.tab_reveal();
    }

    /// The folder a place in the sidebar can open in a tab: not a drive that isn't mounted, or
    /// the row for connecting.
    pub(crate) fn place_tab_folder(&self, i: usize) -> Option<PathBuf> {
        let p = self.places.get(i).filter(|p| {
            self.has_tabs() && p.kind != PlaceKind::Connect && !p.path.as_os_str().is_empty()
        })?;
        Some(self.place_folder(p))
    }

    /// Where files dropped on a tab go. With no `dragged`, they're from another window.
    pub(crate) fn tab_drop(
        &self,
        i: usize,
        dragged: Option<&[PathBuf]>,
        can_trash: bool,
    ) -> Option<DropTarget> {
        if i >= self.tabs.len() {
            return None;
        }
        let dir = self.tab_dir(i).to_path_buf();
        let target = |trash| {
            Some(DropTarget {
                hit: Hit::Tab(i),
                dest: dir.clone(),
                trash,
                pin: None,
            })
        };
        // They're there already, or it would be inside itself.
        if dragged.is_some_and(|paths| dir == self.dir || paths.iter().any(|p| dir.starts_with(p)))
        {
            return None;
        }
        if dir == self.trash_dir {
            return if can_trash { target(true) } else { None };
        }
        // Recent isn't a folder, and what's in the Trash isn't added to by hand.
        if self.is_recent_dir(&dir) || self.trash_files_root(&dir).is_some() {
            return None;
        }
        target(false)
    }

    pub(crate) fn paint_tabs(&mut self, c: &mut Canvas) {
        let Some(s) = self.tab_strip() else { return };
        let (co, bar) = (self.colors, self.layout().tab_bar);
        let (icon, small) = (self.px(size::ICON), self.px(size::ICON_SMALL));
        c.fill(bar, co.surface);
        c.fill(
            Rect::new(bar.x, bar.bottom() - HAIRLINE, bar.w, HAIRLINE),
            co.border,
        );
        let labels = self.tab_labels();
        Self::with_clip(c, s.view, |c| {
            for (i, label) in labels.iter().enumerate() {
                let r = s.tab(i);
                if !r.intersects(s.view) {
                    continue;
                }
                let (front, drop) = (i == self.tabs.at, self.is_drop_target(Hit::Tab(i)));
                let hover = matches!(self.hover, Hit::Tab(h) | Hit::CloseTab(h) if h == i);
                // The one in front runs into the list under it, with no line between them.
                let body = Rect::new(
                    r.x,
                    r.y,
                    r.w - HAIRLINE,
                    r.h - if front { 0 } else { HAIRLINE },
                );
                c.fill(
                    body,
                    if drop {
                        co.drop_target
                    } else if front {
                        co.base
                    } else if hover {
                        co.hover
                    } else {
                        co.surface
                    },
                );
                c.fill(
                    Rect::new(r.right() - HAIRLINE, r.y, HAIRLINE, r.h),
                    co.border,
                );
                // A bar as well as its fill, so it isn't told by colour alone.
                if front {
                    c.fill(
                        Rect::new(body.x, body.y, body.w, self.px(size::SELECTION_BAR)),
                        co.accent_mark,
                    );
                }
                if drop {
                    c.frame(body, self.px(size::FOCUS_OUTLINE).max(1), co.accent_mark);
                }
                let x = r.x + self.px(spacing::SPACE_12);
                let close = s.close(i);
                let by = self.baseline(r.y, r.h);
                self.text.draw_fitted(
                    c,
                    label,
                    x as f32,
                    by,
                    (close.x - x) as f32,
                    if front || hover || drop {
                        co.foreground
                    } else {
                        co.muted
                    },
                );
                if self.hover == Hit::CloseTab(i) {
                    let inset = self.px(spacing::SPACE_8);
                    c.rrect(
                        Rect::new(
                            close.x + inset,
                            close.y + inset,
                            close.w - 2 * inset,
                            close.h - 2 * inset,
                        ),
                        self.px(radius::CONTROL),
                        co.border,
                    );
                }
                self.icons.draw(
                    c,
                    Icon::Close,
                    close.x + (close.w - small) / 2,
                    close.y + (close.h - small) / 2,
                    small,
                    if front || hover {
                        co.foreground
                    } else {
                        co.muted
                    },
                );
            }
        });
        let arrows = s.arrows.map(|(a, b)| {
            [
                (Hit::EarlierTabs, Icon::Back, a, s.scroll > 0),
                (Hit::LaterTabs, Icon::Forward, b, s.scroll < s.most),
            ]
        });
        for (hit, ic, r, on) in
            arrows
                .into_iter()
                .flatten()
                .chain([(Hit::NewTab, Icon::Connect, s.new, true)])
        {
            if on && self.hover == hit {
                let inset = self.px(spacing::SPACE_6);
                c.rrect(
                    Rect::new(r.x, r.y + inset, r.w, r.h - 2 * inset),
                    self.px(radius::CONTROL),
                    co.hover,
                );
            }
            self.icons.draw(
                c,
                ic,
                r.x + (r.w - icon) / 2,
                r.y + (r.h - icon) / 2,
                icon,
                if on { co.foreground } else { co.border },
            );
        }
    }
}
