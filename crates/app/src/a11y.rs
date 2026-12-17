//! What a screen reader sees: a snapshot of the window's parts, built from the app on the UI
//! thread and served over AT-SPI by `a11y_atspi` on threads of its own.
//!
//! Nothing here runs unless a screen reader is listening: `Link::update` returns at once
//! otherwise. The file list's rows aren't copied into the snapshot one by one. It shares the
//! app's listing and row order, and the server reads each row from them when it's asked, so a
//! folder of a hundred thousand files takes no more memory to serve than one of ten, and a
//! question about one row costs the same in either. A change to the rows still costs time in
//! proportion to the folder, as it does for the app itself.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use gannet_core::listing::{Kind, Listing, SortKey, Stat};
use gannet_core::tokens::{size, spacing};

use crate::app::{App, Edit, GoneButton, Layout};
use crate::canvas::Rect;
use crate::field::Field;
use crate::preview::pane::Stop as PaneStop;
use crate::tooltip::Spot;

/// Ids of the window's fixed parts. Places are by their place in the sidebar.
pub const FRAME: u64 = 1;
pub const SIDEBAR: u64 = 2;
pub const LIST: u64 = 3;
pub const BACK: u64 = 4;
/// The typed path, while it's open.
pub const PATH_FIELD: u64 = 5;
/// The box that filters the list or searches below, while it's showing.
pub const FILTER: u64 = 6;
/// The field a row is renamed in, or a new folder named in.
pub const NAME_FIELD: u64 = 7;
/// The Trash strip's Empty Trash button.
pub const EMPTY_TRASH: u64 = 8;
/// The buttons in place of a folder that's gone: Restore it from the Trash, and Go to the
/// nearest folder above it.
pub const GONE_RESTORE: u64 = 9;
pub const GONE_GO_TO: u64 = 10;
pub const FORWARD: u64 = 11;
pub const UP: u64 = 12;
/// The tab bar, while there are two tabs or more, and its New tab button. A tab and its close
/// button are by the tab's own number, which it keeps as others come, go and move.
pub const TABS: u64 = 13;
pub const NEW_TAB: u64 = 14;
/// The preview pane, its button in the toolbar, the line that sizes it, and its details from 65. What it
/// shows, Play and Mute have the preview window's ids.
pub const PANE: u64 = 15;
pub const PANE_BUTTON: u64 = 16;
pub const PANE_LINE: u64 = 17;
pub const PANE_NAME: u64 = 65;
pub const PANE_DETAIL0: u64 = 66;
pub const TAB0: u64 = 1 << 23;
pub const CLOSE_TAB0: u64 = 1 << 24;

fn gone_id(b: GoneButton) -> u64 {
    if b == GoneButton::Restore {
        GONE_RESTORE
    } else {
        GONE_GO_TO
    }
}
pub const PLACE0: u64 = 100;
// The Open and Save dialog's bar. Its file types are by their place among the request's.
pub const CHOOSER_ACCEPT: u64 = 20;
pub const CHOOSER_CANCEL: u64 = 21;
pub const CHOOSER_SAVE_NAME: u64 = 22;
pub const CHOOSER_INFO: u64 = 23;
pub const CHOOSER_TYPES: u64 = 24;
pub const CHOOSER_TYPE0: u64 = 1 << 16;
// The preview window.
pub const PREVIEW: u64 = 50;
pub const PREVIEW_NAME: u64 = 51;
pub const PREVIEW_KIND: u64 = 52;
pub const PREVIEW_SHOWS: u64 = 53;
pub const PREVIEW_PREVIOUS: u64 = 54;
pub const PREVIEW_NEXT: u64 = 55;
pub const PREVIEW_CLOSE: u64 = 56;
/// The line of a document the caret is on, in caret mode.
pub const PREVIEW_CARET_LINE: u64 = 57;
/// A video's or a sound's buttons.
pub const PREVIEW_PLAY: u64 = 58;
pub const PREVIEW_MUTE: u64 = 59;
// The Open With window. Its apps and headings are numbered from `OPEN_WITH_ROW0`, each keeping
// its number while the window is open.
pub const OPEN_WITH_SEARCH: u64 = 60;
pub const OPEN_WITH_APPS: u64 = 61;
pub const OPEN_WITH_ALWAYS: u64 = 62;
pub const OPEN_WITH_CANCEL: u64 = 63;
pub const OPEN_WITH_OPEN: u64 = 64;
pub const OPEN_WITH_ROW0: u64 = 1 << 20;
// The list's column headings, the path bar, the sidebar's headings, and the panel of jobs and
// notices. A part of the path is by its place in the path, an eject button by its drive's place
// in the sidebar, a notice by its place among the notices, and a job by its number.
pub const COLUMN_NAME: u64 = 80;
pub const COLUMN_LOCATION: u64 = 81;
pub const COLUMN_SIZE: u64 = 82;
pub const COLUMN_MODIFIED: u64 = 83;
pub const PATH: u64 = 84;
pub const HEADING_PLACES: u64 = 85;
pub const HEADING_PINNED: u64 = 86;
pub const HEADING_DEVICES: u64 = 87;
pub const NOTICES: u64 = 88;
pub const HEADING_NETWORK: u64 = 89;
pub const CRUMB0: u64 = 1 << 12;
pub const EJECT0: u64 = 1 << 13;
pub const NOTICE0: u64 = 1 << 14;
pub const DISMISS0: u64 = 1 << 15;
pub const JOB0: u64 = 1 << 32;
pub const STOP0: u64 = 1 << 33;
// A menu or dialog open over the window, and the dialog's parts. A menu's items and a dialog's
// buttons are by their place in it, and the rename dialog's names by theirs.
pub const MENU: u64 = 30;
pub const DIALOG: u64 = 31;
/// The clash dialog's "Do the same for the rest".
pub const DIALOG_CHECK: u64 = 32;
/// The drive-unlock prompt's passphrase.
pub const PASSPHRASE: u64 = 33;
pub const RENAME_FIND: u64 = 34;
pub const RENAME_REPLACE: u64 = 35;
pub const RENAME_NAMES: u64 = 36;
/// A server's login dialog's user name and domain. Its password is `PASSPHRASE`, and its
/// "Remember password" `DIALOG_CHECK`.
pub const SERVER_USER: u64 = 37;
pub const SERVER_DOMAIN: u64 = 38;
/// The recent servers offered under the path bar, and each by its place among them.
pub const SUGGESTIONS: u64 = 39;
/// The format dialog's name, its group of formats, and each format by its place in
/// `FsKind::ALL`.
pub const FORMAT_NAME: u64 = 40;
pub const FORMAT_KINDS: u64 = 41;
pub const FORMAT_KIND0: u64 = 42;
pub const SUGGESTION0: u64 = 1 << 21;
pub const MENU_ITEM0: u64 = 1 << 17;
/// The items of the submenu open beside the menu, by their place in it.
pub const SUBMENU_ITEM0: u64 = 1 << 22;
pub const DIALOG_BUTTON0: u64 = 1 << 18;
pub const RENAME_NAME0: u64 = 1 << 19;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Frame,
    Dialog,
    List,
    ListItem,
    PushButton,
    CheckBox,
    /// A line of text that can be typed in. Its text is the node's `field`.
    Entry,
    Label,
    Heading,
    /// What the preview window shows.
    Document,
    /// A line of a document that can be read and selected from, not typed in: the caret's in
    /// caret mode. Its text is the node's `field`.
    Paragraph,
    /// The file list, whose rows are table rows of cells.
    Table,
    ColumnHeader,
    /// A part of the path.
    Link,
    /// A job under way. Its value is in `News::jobs`.
    ProgressBar,
    Panel,
    /// A dialog that asks before going on, like whether to delete for good.
    Alert,
    /// A passphrase being typed. Its `field` has a dot for each character, never the text.
    PasswordText,
    /// A menu, or a menu's item that opens a submenu ("Sort by"), whose items are its children
    /// while it's open, and which is expandable.
    Menu,
    MenuItem,
    /// One of a submenu's choices, of which one is in use: its `checked`.
    RadioMenuItem,
    /// A button that stays on or off: its `checked`.
    ToggleButton,
    /// The line between two groups of a menu's items, or, with a `value`, between the list and
    /// the preview pane.
    Separator,
    /// One of a group of choices, of which one is picked: its `checked`.
    RadioButton,
    /// The tab bar, and a tab in it. The one in front is `selected`.
    TabList,
    Tab,
}

/// A thing a part does when a screen reader asks: its name and description, as AT-SPI has
/// them, and the key that does it too.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Action {
    pub name: &'static str,
    pub description: &'static str,
    pub keys: &'static str,
}

impl Action {
    pub const fn new(name: &'static str, description: &'static str, keys: &'static str) -> Self {
        Self {
            name,
            description,
            keys,
        }
    }
}

/// One of the window's fixed parts: everything but the file list's rows.
#[derive(Clone, PartialEq, Debug)]
pub struct Node {
    pub id: u64,
    pub role: Role,
    pub name: String,
    /// Said after the name: an app being the default, or what the preview shows.
    pub description: String,
    /// In the window's own pixels. Wayland never says where a window is on screen.
    pub rect: Rect,
    pub children: Vec<u64>,
    /// 0 for the frame, whose parent is the application.
    pub parent: u64,
    pub selected: bool,
    pub enabled: bool,
    /// Whether any of it is in view: a place can be scrolled out of the sidebar.
    pub showing: bool,
    pub action: Option<Action>,
    /// A second thing it does, after `action`: a place's menu.
    pub more: Option<Action>,
    /// A check box's state.
    pub checked: Option<bool>,
    /// Whether a part that opens more, as "Sort by" does its submenu, has it open.
    pub expanded: Option<bool>,
    /// An entry's text, caret and selection.
    pub field: Option<crate::field::Field>,
    /// A line that can be moved: where it is, and the least and most it can be.
    pub value: Option<(f64, f64, f64)>,
}

impl Node {
    /// A part with nothing selected, checked or typed in, enabled and showing.
    pub fn new(id: u64, role: Role, name: impl Into<String>, rect: Rect, parent: u64) -> Self {
        Node {
            id,
            role,
            name: name.into(),
            description: String::new(),
            rect,
            children: Vec::new(),
            parent,
            selected: false,
            enabled: true,
            showing: true,
            action: None,
            more: None,
            checked: None,
            expanded: None,
            field: None,
            value: None,
        }
    }

    pub fn described(mut self, d: impl Into<String>) -> Self {
        self.description = d.into();
        self
    }

    pub fn with_children(mut self, c: Vec<u64>) -> Self {
        self.children = c;
        self
    }

    pub fn doing(mut self, a: Action) -> Self {
        self.action = Some(a);
        self
    }

    /// Adds a second action, when there's one.
    pub fn also(mut self, a: Option<Action>) -> Self {
        self.more = a;
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }

    pub fn selected(mut self, on: bool) -> Self {
        self.selected = on;
        self
    }

    pub fn showing(mut self, on: bool) -> Self {
        self.showing = on;
        self
    }
}

/// A place's second action, which opens the menu the Menu key opens on it.
pub const SHOW_MENU: Action = Action::new("menu", "Show menu", "Shift+F10");

/// A push button's action.
pub const fn click(description: &'static str, keys: &'static str) -> Action {
    Action::new("click", description, keys)
}

/// Where a field's characters are drawn, for a screen reader that shows or magnifies them.
#[derive(Clone, PartialEq, Debug)]
pub struct TextGeometry {
    /// The text, its width, and how far from its start each character's left edge is, and the
    /// last one's right edge. Measured once for each text and size: the field scrolling with
    /// its caret only moves it.
    measured: Arc<(String, f32, Vec<f32>)>,
    /// The left edge of each character, and the right edge of the last.
    pub edges: Vec<i32>,
    /// The line the text is on.
    pub line: Rect,
}

impl TextGeometry {
    /// Where a field's characters are, its text starting at `x0` on `line`. The measuring is
    /// kept from `prev` while the text and its width are the same, so a field scrolling with its
    /// caret only moves them, and a new scale or font measures them again. Measuring up to each
    /// character, as the caret is placed, takes time in proportion to the square of the length,
    /// so a longer text, such as a deep path, is measured a character at a time. That can be a
    /// pixel or two off where letters kern.
    pub fn measure(
        text: &mut crate::text::Text,
        f: &Field,
        x0: f32,
        line: Rect,
        prev: Option<&TextGeometry>,
    ) -> Self {
        let width = text.measure(&f.text);
        let measured = match prev
            .map(|g| &g.measured)
            .filter(|m| m.0 == f.text && m.1 == width)
        {
            Some(m) => m.clone(),
            None => {
                let s = &f.text;
                let mut offsets = vec![0.0];
                if s.len() <= 128 {
                    offsets.extend(
                        s.char_indices()
                            .map(|(i, c)| text.measure(&s[..i + c.len_utf8()])),
                    );
                } else {
                    let mut x = 0.0;
                    for c in s.chars() {
                        x += text.measure(c.encode_utf8(&mut [0; 4]));
                        offsets.push(x);
                    }
                }
                Arc::new((s.clone(), width, offsets))
            }
        };
        let edges = measured.2.iter().map(|o| (x0 + o).round() as i32).collect();
        TextGeometry {
            measured,
            edges,
            line,
        }
    }

    /// A character's box, or an empty box at the end, past the last one.
    pub fn char_rect(&self, at: usize) -> Rect {
        let last = self.edges.len().saturating_sub(1);
        let (a, b) = (
            self.edges.get(at.min(last)).copied().unwrap_or(0),
            self.edges.get((at + 1).min(last)).copied().unwrap_or(0),
        );
        Rect::new(a, self.line.y, b - a, self.line.h)
    }

    /// The character at a point on the line, if there's one there.
    pub fn char_at(&self, x: i32, y: i32) -> Option<usize> {
        if y < self.line.y || y >= self.line.y + self.line.h {
            return None;
        }
        self.edges.windows(2).position(|e| x >= e[0] && x < e[1])
    }
}

/// The folder shown, and what's needed to say where a row of Recent, the Trash or a search is.
#[derive(Default, Debug)]
pub struct Here {
    pub dir: PathBuf,
    /// What the folder's called, as the window's title says it.
    pub title: String,
    pub home: Option<PathBuf>,
}

/// The file list's rows, read from the app's own listing.
#[derive(Clone, Default)]
pub struct Rows {
    /// Changes whenever the window shows another folder. A row is known by this and its key
    /// (`Listing::key`: the file's name, or its path in the Trash, Recent and search results,
    /// where two rows can share a name), which stay the same however often the folder is read again, so a
    /// screen reader isn't told of a new row every time a file in the folder changes. The key
    /// is part of what it's known by, so a screen reader that kept it can't be handed another
    /// file's.
    pub era: u64,
    pub listing: Option<Arc<Listing>>,
    /// Listing entries, in the order shown.
    pub order: Arc<Vec<u32>>,
    /// Where each key is in `order`.
    pub index: Arc<HashMap<Box<[u8]>, u32>>,
    /// One bit for each listing entry, as the app keeps them.
    pub selected: Arc<Vec<u64>>,
    /// The files cut to the clipboard, which a row's description says.
    pub cut: Arc<Vec<PathBuf>>,
    /// The list's area, the height of a row and how far it's scrolled.
    pub area: Rect,
    pub row_h: i32,
    pub scroll: f64,
    /// Changes only with `era`.
    pub here: Arc<Here>,
    /// The columns, in the order shown, and where each is across a row.
    pub columns: Vec<Col>,
    /// The column the list is sorted by, and whether it's in descending order.
    pub sort: (Column, bool),
    /// Whether hidden files show, which a folder's count of items follows.
    pub show_hidden: bool,
}

/// One of the file list's columns.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Column {
    #[default]
    Name,
    /// Where a row of Recent, the Trash or a search is.
    Location,
    Size,
    Modified,
}

impl Column {
    /// Its heading's id.
    pub fn heading(self) -> u64 {
        match self {
            Column::Name => COLUMN_NAME,
            Column::Location => COLUMN_LOCATION,
            Column::Size => COLUMN_SIZE,
            Column::Modified => COLUMN_MODIFIED,
        }
    }
}

/// A column as it's shown: what it is, what its heading says, and where it is across the list.
/// A column too narrow to be drawn has no width.
#[derive(Clone, PartialEq, Debug)]
pub struct Col {
    pub column: Column,
    pub name: &'static str,
    pub x: i32,
    pub w: i32,
}

impl std::fmt::Debug for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Rows {{ era: {}, rows: {}, scroll: {} }}",
            self.era,
            self.order.len(),
            self.scroll
        )
    }
}

impl PartialEq for Rows {
    fn eq(&self, o: &Self) -> bool {
        let same_listing = match (&self.listing, &o.listing) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        self.era == o.era
            && same_listing
            && Arc::ptr_eq(&self.order, &o.order)
            && Arc::ptr_eq(&self.selected, &o.selected)
            && Arc::ptr_eq(&self.cut, &o.cut)
            && self.area == o.area
            && self.row_h == o.row_h
            && self.scroll == o.scroll
            && self.columns == o.columns
            && self.sort == o.sort
            && self.show_hidden == o.show_hidden
    }
}

impl Rows {
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// The listing entry at a place in the list.
    pub fn entry(&self, at: usize) -> Option<u32> {
        self.order.get(at).copied()
    }

    /// The file name of a listing entry, as it is on disk.
    pub fn raw_name(&self, entry: u32) -> &[u8] {
        self.listing
            .as_deref()
            .filter(|l| (entry as usize) < l.len())
            .map_or(&[], |l| l.name(entry))
    }

    pub fn name(&self, entry: u32) -> String {
        String::from_utf8_lossy(self.raw_name(entry)).into_owned()
    }

    /// Where a row is, as the list's Location column says it, in the views whose rows come
    /// from many folders: Recent, the Trash and search results.
    pub fn location(&self, entry: u32) -> Option<String> {
        let l = self
            .listing
            .as_deref()
            .filter(|l| (entry as usize) < l.len())?;
        let folder = l.location(entry)?;
        Some(if l.search().is_some() {
            crate::app::search_location(folder, &self.here.dir, &self.here.title)
        } else {
            crate::app::home_location(folder, self.here.home.as_deref())
        })
    }

    /// What a row's cell in a column says, as the list shows it. A folder's size is how many
    /// items it holds, and a row not looked at yet has none of either.
    pub fn cell(&self, entry: u32, column: Column, now: i64) -> String {
        let Some(l) = self
            .listing
            .as_deref()
            .filter(|l| (entry as usize) < l.len())
        else {
            return String::new();
        };
        match (column, l.stat(entry)) {
            (Column::Name, _) => self.name(entry),
            (Column::Location, _) => self.location(entry).unwrap_or_default(),
            (Column::Size, _) => crate::format::size_cell(l, entry, self.show_hidden),
            (Column::Modified, Stat::Known { mtime, .. }) => crate::format::date(mtime, now),
            (Column::Modified, Stat::Failed) => "unknown".into(),
            _ => String::new(),
        }
    }

    /// What a row says besides its name: its other cells, in the order shown, so the row read
    /// out as the cursor moves to it sounds as it looks.
    /// A folder's icon says it's a folder, and so does its description, first.
    pub fn summary(&self, entry: u32, now: i64) -> String {
        let listing = self
            .listing
            .as_deref()
            .filter(|l| (entry as usize) < l.len());
        let folder = listing.is_some_and(|l| matches!(l.kind(entry), Kind::Dir | Kind::LinkDir));
        // A cut file says so, as its scissors badge does.
        let cut =
            !self.cut.is_empty() && listing.is_some_and(|l| self.cut.contains(&l.path(entry)));
        let cells = self
            .columns
            .iter()
            .filter(|c| c.column != Column::Name)
            .map(|c| self.cell(entry, c.column, now))
            .filter(|t| !t.is_empty());
        let cells: Vec<String> = folder
            .then(|| "folder".to_string())
            .into_iter()
            .chain(cut.then(|| "cut".to_string()))
            .chain(cells)
            .collect();
        cells.join(", ")
    }

    /// Where a cell is: its column across the row's area.
    pub fn cell_rect(&self, at: usize, col: usize) -> Rect {
        let r = self.rect(at);
        self.columns
            .get(col)
            .map_or(Rect::new(r.x, r.y, 0, r.h), |c| {
                Rect::new(c.x, r.y, c.w, r.h)
            })
    }

    /// What tells a listing entry's row apart from the others: `Listing::key`.
    pub fn key(&self, entry: u32) -> Cow<'_, [u8]> {
        self.listing
            .as_deref()
            .filter(|l| (entry as usize) < l.len())
            .map_or(Cow::Borrowed(&[]), |l| l.key(entry))
    }

    /// Where the row of that key is in the list, if it's shown.
    pub fn position_of(&self, key: &[u8]) -> Option<usize> {
        self.index.get(key).map(|&at| at as usize)
    }

    /// Where a listing entry is in the list, if it's shown.
    pub fn position(&self, entry: u32) -> Option<usize> {
        self.position_of(&self.key(entry))
            .filter(|&at| self.entry(at) == Some(entry))
    }

    pub fn is_selected(&self, entry: u32) -> bool {
        self.selected
            .get(entry as usize / 64)
            .is_some_and(|w| w >> (entry % 64) & 1 == 1)
    }

    /// The keys of the selected rows.
    pub fn selected_keys(&self) -> HashSet<Cow<'_, [u8]>> {
        let mut out = HashSet::new();
        for (w, &word) in self.selected.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let e = w as u32 * 64 + bits.trailing_zeros();
                bits &= bits - 1;
                if self.position(e).is_some() {
                    out.insert(self.key(e));
                }
            }
        }
        out
    }

    /// The row's area, in the window. A row scrolled out of view is outside the list's area.
    pub fn rect(&self, at: usize) -> Rect {
        let y = self.area.y + (at as f64 * self.row_h as f64 - self.scroll).round() as i32;
        Rect::new(self.area.x, y, self.area.w, self.row_h)
    }

    /// Whether any of the row is in view.
    pub fn showing(&self, at: usize) -> bool {
        let r = self.rect(at);
        r.y + r.h > self.area.y && r.y < self.area.y + self.area.h
    }
}

/// What has the keyboard.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus {
    Node(u64),
    /// A listing entry.
    Row(u32),
}

#[derive(Clone, PartialEq, Debug)]
pub struct Snapshot {
    /// The frame first.
    pub fixed: Vec<Node>,
    pub rows: Rows,
    pub focus: Focus,
    pub window_focused: bool,
    /// The folder shown.
    pub dir: Arc<PathBuf>,
    /// Where each field's characters are, by the field's id. A field with none has no boxes.
    pub text_geometry: Vec<(u64, Arc<TextGeometry>)>,
    /// Which field is open, as `App::edit_gen` counts them: a request about one since closed
    /// is dropped.
    pub edit_gen: u64,
    pub news: News,
    /// The menu or dialog open over the window, if one is.
    pub modal: Option<Modal>,
}

/// A menu or dialog open over the window. While one is, only it can be used, as with the
/// pointer and the keyboard: everything else is neither enabled nor sensitive, and asking it
/// to do anything does nothing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Modal {
    pub id: u64,
    /// The button Enter presses.
    pub default: Option<u64>,
    /// When a paste's clash was asked: the next clash can ask the same, and is still a new
    /// question.
    pub asked: Option<std::time::Instant>,
}

/// What the window has to tell, besides its parts: its notices and the jobs under way. A
/// screen reader hears what's new in it as it comes.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct News {
    /// How many notices have been posted since the window opened, so a new one can be told
    /// from an old one that says the same.
    pub posted: u64,
    pub notices: Vec<String>,
    /// Which of them only tell, so they're read out politely rather than at once.
    pub info: Vec<String>,
    pub jobs: Vec<JobNews>,
    /// The last few jobs to end, each with whether it did all it was asked.
    pub ended: Vec<(u64, bool)>,
    /// How many names the rename or new folder field has refused, and why the last was.
    pub name_refused: (u64, String),
    /// How many times the folder showing has gone, and what was said the last time.
    pub gone_said: (u64, String),
    /// How many times folders have opened in tabs behind this one, and what was said the last time.
    pub tabs_said: (u64, String),
    /// Whether the preview window's caret mode is on.
    pub caret_mode: bool,
}

/// A job as the panel shows it.
#[derive(Clone, PartialEq, Debug)]
pub struct JobNews {
    pub id: u64,
    pub label: String,
    /// How far along it is, while that's known.
    pub percent: Option<u8>,
    /// What the panel says of its progress: "4.1 MB of 10 MB", or that it's measuring or stopping.
    pub progress: String,
    pub stopping: bool,
}

impl Snapshot {
    pub fn get(&self, id: u64) -> Option<&Node> {
        self.fixed.iter().find(|n| n.id == id)
    }

    /// What to announce on going from `old` to this, each with whether it's urgent: notices
    /// posted, which are, and jobs that finished and the list sorted another way, which aren't.
    /// A job stopped, or one with errors, isn't finished: it posts a notice of its own.
    pub fn news_since(&self, old: &Snapshot) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        if old.rows.era == self.rows.era && old.rows.sort != self.rows.sort {
            let (column, descending) = self.rows.sort;
            if let Some(c) = self.rows.columns.iter().find(|c| c.column == column) {
                out.push((
                    format!(
                        "Sorted by {}, {}",
                        c.name.to_lowercase(),
                        if descending {
                            "descending"
                        } else {
                            "ascending"
                        }
                    ),
                    false,
                ));
            }
        }
        let (was, is) = (&old.news, &self.news);
        let clean = |id: u64| is.ended.iter().any(|&(e, ok)| e == id && ok);
        for j in was
            .jobs
            .iter()
            .filter(|j| !is.jobs.iter().any(|n| n.id == j.id) && clean(j.id))
        {
            out.push((format!("Finished: {}", j.label), false));
        }
        // Notices are added at the end, so the new ones are the last.
        let fresh = is
            .posted
            .saturating_sub(was.posted)
            .min(is.notices.len() as u64) as usize;
        out.extend(
            is.notices[is.notices.len() - fresh..]
                .iter()
                .map(|t| (t.clone(), !is.info.contains(t))),
        );
        // A name refused on Enter. The field keeps the keyboard, so nothing else would say so.
        if is.name_refused.0 > was.name_refused.0 {
            out.push((is.name_refused.1.clone(), true));
        }
        // The folder showing has gone. The list's description says so too, but that's read only
        // while the list has the keyboard, and isn't sent this time (see `a11y_atspi`).
        if is.gone_said.0 > was.gone_said.0 {
            out.push((is.gone_said.1.clone(), false));
        }
        if is.tabs_said.0 > was.tabs_said.0 {
            out.push((is.tabs_said.1.clone(), false));
        }
        // Caret mode going on or off, whatever turned it: F7, Escape, or another file.
        if is.caret_mode != was.caret_mode {
            out.push((
                if is.caret_mode {
                    "Caret mode on"
                } else {
                    "Caret mode off"
                }
                .to_string(),
                false,
            ));
        }
        out
    }
    /// Whether a part is behind the menu or dialog that's open, so it can't be used. What's in
    /// the menu or dialog isn't, nor is the window around it.
    pub fn behind(&self, id: u64) -> bool {
        self.behind_in(id, |at| self.get(at))
    }

    /// The same, finding parts through `get`, which can be quicker than `Snapshot::get`.
    pub fn behind_in<'a>(&'a self, id: u64, get: impl Fn(u64) -> Option<&'a Node>) -> bool {
        let Some(m) = self.modal else { return false };
        let up = |from: u64| {
            std::iter::successors(Some(from), |&at| {
                get(at).map(|n| n.parent).filter(|&p| p != 0)
            })
        };
        !(up(id).any(|at| at == m.id) || up(m.id).any(|at| at == id))
    }

    /// Whether the file list's rows are behind a menu or dialog.
    pub fn rows_behind(&self) -> bool {
        self.modal.is_some()
    }

    pub fn geometry(&self, id: u64) -> Option<&TextGeometry> {
        self.text_geometry
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, g)| &**g)
    }
}

/// A change a screen reader asks of a field. Offsets are in characters, as AT-SPI counts.
#[derive(Clone, PartialEq, Debug)]
pub enum TextEdit {
    /// Move the caret, leaving nothing selected.
    Caret(usize),
    /// Select from the first to the second.
    Select(usize, usize),
    /// Put the text in place of the characters between the two, as typing over them does.
    Replace(usize, usize, String),
    /// Copy the characters between the two to the clipboard.
    Copy(usize, usize),
    /// Copy them, then delete them.
    Cut(usize, usize),
    /// Paste the clipboard at a place.
    Paste(usize),
}

/// Something a screen reader asked for.
pub enum Act {
    /// Do a part's action: press a button, tick a box, open with an app, sort by a column, or
    /// stop a job.
    Press(u64),
    /// Give a part the keyboard: an entry, or an item of a list other than the file list, which
    /// picks it, as moving to it does with the keyboard.
    Focus(u64),
    /// Move a part with a `value` there.
    Value(u64, f64),
    /// Press a menu's item or a dialog's button, by its id, if it's still called that: the menu
    /// or dialog can have closed, and another opened in its place. One with the same buttons,
    /// like the next clash, takes no answer for a moment after it's asked, as with a key.
    Choose(u64, String),
    /// Open a place in the sidebar.
    OpenPlace(usize),
    /// Open the menu of the place at that place in the sidebar, if it's still the one of that
    /// name.
    PlaceMenu(usize, String),
    /// Scroll the sidebar to show a place.
    ShowPlace(usize),
    /// Go to a part of the path, by its place in it, if the window is still in that folder.
    OpenCrumb(Arc<PathBuf>, usize),
    /// Eject the drive at that place in the sidebar, if it's still the one of that name.
    Eject(usize, String),
    /// Dismiss the notice at that place among them, if it still says that.
    Dismiss(usize, String),
    /// Put the cursor on a row without changing the selection: the row of that key
    /// (`Listing::key`) in that folder. A request about a folder the window has left is dropped,
    /// here and for each request about a row.
    FocusRow(Arc<PathBuf>, Vec<u8>),
    /// Add a row to the selection (true) or take it out, leaving the rest as it is.
    SelectRow(Arc<PathBuf>, Vec<u8>, bool),
    /// Scroll a row into view without moving the cursor.
    ShowRow(Arc<PathBuf>, Vec<u8>),
    /// Change a field's text, caret or selection, through what typing in it does. The number
    /// is the snapshot's `edit_gen`.
    EditText(u64, u64, TextEdit),
    /// Someone started listening: hand over a snapshot.
    Wake,
}

/// What the server is told.
pub enum ToServer {
    /// The window as it is now.
    Snapshot(Box<Snapshot>),
    /// The registry restarted: introduce the app again.
    Embed,
    /// Stop serving: the screen reader has gone.
    Stop,
    /// The connection to the accessibility bus closed.
    Lost,
}

/// Shared by the UI thread's `Link`, the session watcher and the server, while there is one.
#[derive(Default)]
pub struct Shared {
    live: AtomicBool,
    /// Which server is current. Each start bumps it, so the next snapshot goes to the new one
    /// whole, and an old one stopping late can't disconnect its successor.
    epoch: AtomicU64,
    to_server: Mutex<Option<(u64, Sender<ToServer>)>>,
}

impl Shared {
    /// A new server's number, for `connect` and `stopped`.
    pub fn next_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Server `epoch` is serving: snapshots go to `tx` from now on. False if it has been
    /// stopped, or a newer one started, while it was getting ready: then it should stop.
    pub fn connect(&self, epoch: u64, tx: Sender<ToServer>) -> bool {
        let mut to = self.to_server.lock().unwrap();
        if self.epoch.load(Ordering::SeqCst) != epoch {
            return false;
        }
        *to = Some((epoch, tx));
        self.live.store(true, Ordering::SeqCst);
        true
    }

    /// Stops the current server, and any still getting ready.
    pub fn disconnect(&self) {
        let _to = self.to_server.lock().unwrap();
        self.epoch.fetch_add(1, Ordering::SeqCst);
        drop(_to);
        self.live.store(false, Ordering::SeqCst);
        if let Some((_, tx)) = self.to_server.lock().unwrap().take() {
            let _ = tx.send(ToServer::Stop);
        }
    }

    /// Server `epoch` has stopped on its own, as when its bus went away.
    pub fn stopped(&self, epoch: u64) {
        let mut to = self.to_server.lock().unwrap();
        if to.as_ref().is_some_and(|(e, _)| *e == epoch) {
            self.live.store(false, Ordering::SeqCst);
            to.take();
        }
    }

    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::SeqCst)
    }

    fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }
}

/// The tab bar, its tabs, each with its close button in it, and New tab. Nothing with one tab, when
/// there's no bar.
fn tabs(app: &App, l: &Layout) -> Vec<Node> {
    let Some(s) = app.tab_strip() else {
        return Vec::new();
    };
    let mut out = vec![Node::new(TABS, Role::TabList, "Tabs", l.tab_bar, FRAME)];
    for (i, label) in app.tab_labels().into_iter().enumerate() {
        let Some(id) = app.tabs.id(i) else { continue };
        let (front, shows) = (i == app.tabs.at(), s.tab(i).intersects(s.view));
        out[0].children.push(TAB0 + id);
        out.push(
            Node::new(
                CLOSE_TAB0 + id,
                Role::PushButton,
                format!("Close {label}"),
                s.close(i),
                TAB0 + id,
            )
            .showing(shows)
            .doing(click(
                "Close the tab",
                if front { "<Control>w" } else { "" },
            )),
        );
        out.push(
            Node::new(TAB0 + id, Role::Tab, label, s.tab(i), TABS)
                .selected(front)
                .showing(shows)
                .with_children(vec![CLOSE_TAB0 + id])
                .doing(click("Show the tab", "")),
        );
    }
    out.push(
        Node::new(NEW_TAB, Role::PushButton, "New tab", s.new, FRAME)
            .doing(click("Open a tab on this folder", "<Control>t")),
    );
    out
}

/// The UI thread's side: builds a snapshot after each change, while someone is listening.
pub struct Link {
    pub shared: Arc<Shared>,
    last: Option<Snapshot>,
    epoch: u64,
    dir: Arc<PathBuf>,
    era: u64,
    here: Arc<Here>,
    no_rows: Rows,
}

impl Link {
    pub fn new() -> Self {
        Self {
            shared: Arc::default(),
            last: None,
            epoch: 0,
            dir: Arc::default(),
            era: 0,
            here: Arc::default(),
            no_rows: Rows::default(),
        }
    }

    /// Hands the server a snapshot of the app's window if anything changed. Costs nothing
    /// while no one listens.
    pub fn update(&mut self, app: &mut App) {
        if self.listening() {
            let snap = self.build(app);
            self.offer(snap);
        }
    }

    /// Whether a screen reader is listening, so a snapshot is wanted. Forgets the last one
    /// when not, and when a new server started, which is sent the next one whole.
    pub fn listening(&mut self) -> bool {
        if !self.shared.is_live() {
            self.last = None;
            return false;
        }
        let epoch = self.shared.current_epoch();
        if epoch != self.epoch {
            self.epoch = epoch;
            self.last = None;
        }
        true
    }

    /// Hands the server a snapshot built elsewhere, as the Open With window's is, if it isn't
    /// the same as the last. Ask `listening` first.
    pub fn offer(&mut self, snap: Snapshot) {
        if self.last.as_ref() == Some(&snap) {
            return;
        }
        if let Some((_, tx)) = self.shared.to_server.lock().unwrap().as_ref() {
            let _ = tx.send(ToServer::Snapshot(Box::new(snap.clone())));
        }
        self.last = Some(snap);
    }

    /// Where a field's characters were in the last snapshot handed over, so a window building
    /// its own needn't measure them again while its text is the same.
    pub fn geometry(&self, id: u64) -> Option<&TextGeometry> {
        self.last.as_ref().and_then(|s| s.geometry(id))
    }

    /// No rows, the same each time, so a window without a file list compares as unchanged.
    pub fn no_rows(&self) -> Rows {
        self.no_rows.clone()
    }

    pub(crate) fn build(&mut self, app: &mut App) -> Snapshot {
        if app.viewer {
            return self.build_viewer(app);
        }
        if *self.dir != app.dir {
            self.dir = Arc::new(app.dir.clone());
            self.era += 1;
            // The same home as the Location column uses.
            self.here = Arc::new(Here {
                dir: app.dir.clone(),
                title: app.crumb_label(&app.dir),
                home: std::env::var_os("HOME").map(PathBuf::from),
            });
        }
        let prev = self
            .last
            .as_ref()
            .map(|s| &s.rows)
            .filter(|r| r.era == self.era);
        let same_listing = |r: &Rows| match (&r.listing, &app.listing) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        // The row order and selection are shared with the last snapshot while they're the same,
        // which is what makes comparing snapshots cheap.
        let (order, index) = match prev {
            Some(r) if same_listing(r) && r.order.as_slice() == app.rows.as_slice() => {
                (r.order.clone(), r.index.clone())
            }
            _ => {
                let names = app.listing.as_deref();
                let index: HashMap<Box<[u8]>, u32> = app
                    .rows
                    .iter()
                    .enumerate()
                    .filter_map(|(at, &e)| {
                        Some((
                            Box::from(&*names.filter(|l| (e as usize) < l.len())?.key(e)),
                            at as u32,
                        ))
                    })
                    .collect();
                (Arc::new(app.rows.clone()), Arc::new(index))
            }
        };
        let selected = match prev {
            Some(r) if same_listing(r) && r.selected.as_slice() == app.selected_bits() => {
                r.selected.clone()
            }
            _ => Arc::new(app.selected_bits().to_vec()),
        };
        let l = app.layout();
        let sort = app.view_sort();
        let column = match sort.key {
            SortKey::Name => Column::Name,
            SortKey::Size => Column::Size,
            SortKey::Modified => Column::Modified,
        };
        let rows = Rows {
            era: self.era,
            listing: app.listing.clone(),
            order,
            index,
            selected,
            cut: app.cut_paths.clone(),
            area: l.list,
            row_h: l.row_h.max(1),
            scroll: app.scroll,
            here: self.here.clone(),
            columns: columns(app, &l),
            sort: (column, sort.descending),
            show_hidden: app.show_hidden,
        };

        let place_h = app.place_h();
        let places: Vec<Node> = app
            .places
            .iter()
            .enumerate()
            .map(|(i, p)| {
                // Placed as drawn, with the sidebar scrolled.
                let rect = Rect::new(l.sidebar.x, app.place_top(i), l.sidebar.w, place_h);
                let showing = rect.y + rect.h > l.sidebar.y && rect.y < l.sidebar.y + l.sidebar.h;
                // The row for connecting says what it opens, as its label is short, and a share
                // says which server it's on.
                let what = match app.share_at(i) {
                    _ if p.kind == gannet_core::places::PlaceKind::Connect => {
                        "Connect to a server: type its address in the path bar".to_string()
                    }
                    Some(s) if s.name != s.label => s.name,
                    _ => String::new(),
                };
                Node::new(
                    PLACE0 + i as u64,
                    Role::ListItem,
                    p.label.clone(),
                    rect,
                    SIDEBAR,
                )
                .described(what)
                .selected(app.is_here(p))
                .showing(showing)
                .doing(Action::new("activate", "Open", ""))
                .also(app.place_has_menu(i).then_some(SHOW_MENU))
            })
            .collect();
        // As the window's title says it, so Recent and the Trash are called that.
        let title = app.crumb_label(&app.dir);
        let (side, sidebar) = sidebar(app, &l, places);
        let headings: Vec<Node> = rows.columns.iter().map(|c| heading(app, &l, c)).collect();
        let (path, crumbs) = path_bar(app, &l);
        let (panel, panel_parts, mut news) = panel(app, &l);
        let (pane, pane_line) = pane(app, &l);
        let fields = Self::fields(app);
        let field = |id: u64| fields.iter().any(|n| n.id == id).then_some(id);
        // In the order they're drawn: the toolbar, with the typed path in the path bar's place,
        // the sidebar, the list's headings, the list, the panel below it, and last, as it's on
        // top of the list, the field a row is renamed in.
        let mut frame_kids = vec![BACK, FORWARD, UP];
        frame_kids.extend(field(PATH_FIELD));
        let suggestions = suggestions(app);
        frame_kids.extend(suggestions.first().map(|n| n.id));
        frame_kids.push(PATH);
        frame_kids.extend(field(FILTER));
        frame_kids.extend(pane.iter().filter(|n| n.id == PANE_BUTTON).map(|n| n.id));
        let empty_trash = app.empty_trash_rect().map(|r| {
            Node::new(EMPTY_TRASH, Role::PushButton, "Empty Trash", r, FRAME)
                .enabled(app.can_empty_trash())
                .doing(click("Ask to empty the Trash", ""))
        });
        frame_kids.extend(empty_trash.as_ref().map(|n| n.id));
        frame_kids.push(SIDEBAR);
        let tabs = tabs(app, &l);
        frame_kids.extend(tabs.iter().filter(|n| n.parent == FRAME).map(|n| n.id));
        frame_kids.extend(headings.iter().map(|n| n.id));
        frame_kids.push(LIST);
        // On the list, where its rows would be.
        let gone: Vec<Node> = app
            .gone_buttons()
            .into_iter()
            .map(|(b, label, r)| match b {
                GoneButton::Restore => Node::new(GONE_RESTORE, Role::PushButton, label, r, FRAME)
                    .doing(click("Move the folder back from the Trash", "")),
                GoneButton::GoTo => Node::new(GONE_GO_TO, Role::PushButton, label, r, FRAME)
                    .doing(click("Open the nearest folder above it", "")),
            })
            .collect();
        frame_kids.extend(gone.iter().map(|n| n.id));
        frame_kids.extend(
            pane.iter()
                .filter(|n| n.parent == FRAME && n.id != PANE_BUTTON)
                .map(|n| n.id),
        );
        frame_kids.push(NOTICES);
        frame_kids.extend(field(NAME_FIELD));
        let mut fixed = vec![
            Node::new(
                FRAME,
                Role::Frame,
                format!("{title} - Gannet"),
                Rect::new(0, 0, app.w, app.h),
                0,
            )
            .with_children(frame_kids),
            Node::new(BACK, Role::PushButton, "Back", app.nav_rect(0), FRAME)
                .enabled(app.history.can_go_back())
                .doing(click("Go back", "<Alt>Left")),
            Node::new(FORWARD, Role::PushButton, "Forward", app.nav_rect(1), FRAME)
                .enabled(app.history.can_go_forward())
                .doing(click("Go forward", "<Alt>Right")),
            Node::new(UP, Role::PushButton, "Up", app.nav_rect(2), FRAME)
                .enabled(app.up_target().is_some())
                .doing(click("Go to the folder above", "<Alt>Up")),
            Node::new(SIDEBAR, Role::List, "Places", l.sidebar, FRAME).with_children(side),
            // What the list says when it has no rows: that the folder's empty, or why it can't be shown.
            // Not while a new folder is being named in it, which takes that message's place.
            Node::new(LIST, Role::Table, title.clone(), l.list, FRAME).described(
                app.list_message()
                    .filter(|_| !matches!(app.edit, Edit::NewFolder(_)))
                    .map(|m| m.0)
                    .unwrap_or_default(),
            ),
            path,
            panel,
        ];
        fixed.extend(tabs);
        fixed.extend(empty_trash);
        fixed.extend(gone);
        fixed.extend(suggestions);
        fixed.extend(sidebar);
        fixed.extend(headings);
        fixed.extend(crumbs);
        fixed.extend(panel_parts);
        fixed.extend(pane);
        // The filter box can show what it filters by without being typed in.
        let typing = fields
            .iter()
            .map(|n| n.id)
            .find(|&id| id != FILTER || matches!(app.edit, Edit::Filter(_)));
        fixed.extend(fields);
        let mut focus = match (typing, app.side_focus(), rows.entry(app.cursor)) {
            // A field being typed in has the keyboard.
            (Some(id), ..) => Focus::Node(id),
            (None, Some(i), _) => Focus::Node(PLACE0 + i as u64),
            (None, None, _) if app.pane.focus == Some(PaneStop::Line) => Focus::Node(PANE_LINE),
            (None, None, _) if app.pane.focus.is_some() => Focus::Node(if pane_line.is_some() {
                PREVIEW_CARET_LINE
            } else {
                PREVIEW
            }),
            // Only a button that's there: a search's results, for one, take their place.
            (None, None, _)
                if let Some(b) = app
                    .gone
                    .as_ref()
                    .and_then(|g| g.focus)
                    .filter(|b| fixed.iter().any(|n| n.id == gone_id(*b))) =>
            {
                Focus::Node(gone_id(b))
            }
            (None, None, Some(e)) if app.cursor_shown => Focus::Row(e),
            _ => Focus::Node(LIST),
        };
        if let Some(c) = app.chooser.as_ref() {
            // A dialog for another program, named for what it asked, and where it is.
            fixed[0].role = Role::Dialog;
            fixed[0].name = format!("{} - {title}", c.spec.title());
            let parts = app.a11y_chooser_parts();
            fixed[0]
                .children
                .extend(parts.iter().filter(|n| n.parent == FRAME).map(|n| n.id));
            if parts
                .iter()
                .any(|n| n.id == CHOOSER_SAVE_NAME && n.field.is_some())
                && app.a11y_name_has_keyboard()
            {
                focus = Focus::Node(CHOOSER_SAVE_NAME);
            }
            fixed.extend(parts);
        }
        // What's open over the window, drawn last: a menu, then a dialog, which has the keyboard
        // if both are open.
        let mut modal = None;
        for (parts, m, has) in [menu(app), dialog(app)].into_iter().flatten() {
            fixed[0].children.push(m.id);
            fixed.extend(parts);
            focus = Focus::Node(has);
            modal = Some(m);
        }
        // Where every field's characters are, the Save dialog's name among them. Each is drawn by
        // `paint_field` in its node's box.
        let mut text_geometry = Vec::new();
        for n in &fixed {
            let Some(f) = n.field.as_ref() else { continue };
            let prev = self.last.as_ref().and_then(|s| s.geometry(n.id));
            let x0 = app.field_text_x(n.rect, f);
            let line = app.field_line(n.rect);
            text_geometry.push((
                n.id,
                Arc::new(TextGeometry::measure(&mut app.text, f, x0, line, prev)),
            ));
        }
        // As in the preview window, each line the caret goes to is a new one.
        news.caret_mode = focus == Focus::Node(PREVIEW_CARET_LINE);
        let edit_gen = pane_line
            .filter(|_| news.caret_mode)
            .map_or(app.edit_gen(), |line| line.wrapping_add(1));
        Snapshot {
            fixed,
            rows,
            focus,
            window_focused: app.has_keyboard,
            dir: self.dir.clone(),
            text_geometry,
            edit_gen,
            news,
            modal,
        }
    }

    /// The text fields of the file manager's own window showing.
    fn fields(app: &mut App) -> Vec<Node> {
        let mut out = Vec::new();
        let list = app.layout().list;
        let mut add = |id, name: String, description: &str, rect: Rect, f: Field| {
            // The row being renamed can be scrolled out of view.
            let showing = id != NAME_FIELD || rect.intersects(list);
            let mut n = Node::new(id, Role::Entry, name, rect, FRAME)
                .described(description)
                .showing(showing);
            n.field = Some(f);
            out.push(n);
        };
        if let Edit::Path(f) = &app.edit {
            let f = f.clone();
            add(
                PATH_FIELD,
                "Path".into(),
                "Enter a full path, starting with / or ~, or a server's address, like sftp://nas",
                app.path_box(),
                f,
            );
        }
        if let Some(r) = app.filter_rect() {
            let f = match &app.edit {
                Edit::Filter(f) => f.clone(),
                _ => Field::new(&app.filter),
            };
            // Named for what it does, and described as its empty box says it.
            let (name, hint) = if app.search_below {
                ("Search", "Search here and below")
            } else {
                ("Filter", "Filter this folder")
            };
            add(FILTER, name.into(), hint, r, f);
        }
        let named = match &app.edit {
            Edit::Rename { field, name, .. } => Some((
                field.clone(),
                format!("Rename {}", String::from_utf8_lossy(name)),
            )),
            Edit::NewFolder(field) => Some((field.clone(), "New folder name".to_string())),
            _ => None,
        };
        if let Some((f, name)) = named
            && let Some(r) = app.name_field_rect()
        {
            // Why what's typed can't be used, as shown under the field.
            let why = f.error.clone().unwrap_or_default();
            add(NAME_FIELD, name, &why, r, f);
        }
        out
    }

    /// The preview window: the file's name, its kind and what's shown of it, and buttons to
    /// walk its folder and close it.
    fn build_viewer(&mut self, app: &App) -> Snapshot {
        let mut s = app.a11y_preview();
        let (caret, area) = (s.caret.take(), s.area);
        // In caret mode the arrows and Escape move the caret and leave the mode, so they aren't
        // the buttons' keys then.
        let keys = |k: &'static str| if caret.is_some() { "" } else { k };
        let r = Rect::new(0, 0, app.w, app.h);
        let mut fixed = vec![
            Node::new(
                FRAME,
                Role::Frame,
                if s.name.is_empty() {
                    "Preview".to_string()
                } else {
                    format!("{} - Preview", s.name)
                },
                r,
                0,
            )
            .with_children(vec![
                PREVIEW,
                PREVIEW_PREVIOUS,
                PREVIEW_NEXT,
                PREVIEW_CLOSE,
            ]),
            // What has the keyboard, so moving to another file reads out its name, and the rest
            // is there to be read.
            Node::new(PREVIEW, Role::Document, s.name.clone(), s.area, FRAME)
                .described(
                    [s.kind.as_str(), s.shows.as_str()]
                        .into_iter()
                        .filter(|t| !t.is_empty())
                        .collect::<Vec<_>>()
                        .join(", "),
                )
                .with_children(vec![PREVIEW_NAME, PREVIEW_KIND, PREVIEW_SHOWS]),
            Node::new(PREVIEW_NAME, Role::Label, s.name, s.title, PREVIEW),
            Node::new(PREVIEW_KIND, Role::Label, s.kind, s.area, PREVIEW),
            Node::new(PREVIEW_SHOWS, Role::Label, s.shows, s.foot, PREVIEW),
            // Placed as the keys that do the same: there are no buttons on screen.
            Node::new(
                PREVIEW_PREVIOUS,
                Role::PushButton,
                "Previous file",
                Rect::default(),
                FRAME,
            )
            .enabled(s.can_step.0)
            .doing(click("Show the previous file in the folder", keys("Left"))),
            Node::new(
                PREVIEW_NEXT,
                Role::PushButton,
                "Next file",
                Rect::default(),
                FRAME,
            )
            .enabled(s.can_step.1)
            .doing(click("Show the next file in the folder", keys("Right"))),
            Node::new(
                PREVIEW_CLOSE,
                Role::PushButton,
                "Close",
                Rect::default(),
                FRAME,
            )
            .doing(click("Close the preview", keys("Escape"))),
        ];
        // A video's or a sound's own, named for what they do now.
        for (id, spot, what) in [
            (PREVIEW_PLAY, Spot::Play, "Play or pause"),
            (PREVIEW_MUTE, Spot::Mute, "Turn the sound off or on"),
        ] {
            if let Some(b) = app.tip_button(spot) {
                fixed[0].children.push(id);
                fixed.push(
                    Node::new(id, Role::PushButton, b.name, b.rect, FRAME)
                        .doing(click(what, b.key)),
                );
            }
        }
        // In caret mode the keyboard is on the caret's line, which a screen reader reads as the
        // caret moves. Each line is a new one, not an edit of the last (`edit_gen`): its caret is
        // said to move, and the line is read from there.
        let (mut focus, mut edit_gen) = (Focus::Node(PREVIEW), 0);
        if let Some(c) = caret {
            fixed[1].children.push(PREVIEW_CARET_LINE);
            let mut n = Node::new(
                PREVIEW_CARET_LINE,
                Role::Paragraph,
                "",
                c.rect.intersect(area),
                PREVIEW,
            );
            n.field = Some(c.field);
            fixed.push(n);
            focus = Focus::Node(PREVIEW_CARET_LINE);
            edit_gen = c.line.wrapping_add(1);
        }
        let news = News {
            caret_mode: focus != Focus::Node(PREVIEW),
            ..News::default()
        };
        Snapshot {
            fixed,
            rows: self.no_rows(),
            focus,
            window_focused: app.has_keyboard,
            dir: self.dir.clone(),
            text_geometry: Vec::new(),
            edit_gen,
            news,
            modal: None,
        }
    }
}

/// The preview pane's button, and while it shows, the line that sizes it and what's in it. Then
/// the line of a document its caret is on, in caret mode.
fn pane(app: &App, l: &Layout) -> (Vec<Node>, Option<u64>) {
    let Some(b) = app.pane_button() else {
        return (Vec::new(), None);
    };
    let room = app.pane_has_room();
    let mut button = Node::new(PANE_BUTTON, Role::ToggleButton, "Preview pane", b, FRAME)
        .enabled(room)
        .doing(click("Show or hide the preview pane", "<Alt>p"));
    button.checked = Some(app.pane_shows());
    if !room {
        button.description = "Make the window wider to see the preview pane".into();
    }
    if !app.pane_shows() {
        return (vec![button], None);
    }
    let mut line = Node::new(
        PANE_LINE,
        Role::Separator,
        "Preview pane size",
        app.pane_grip().unwrap_or_default(),
        FRAME,
    );
    line.value = Some(app.pane_range());
    let mut s = app.a11y_preview();
    let (name, details) = app.pane_text();
    let mut kids = vec![PREVIEW, PANE_NAME];
    let mut body = Node::new(PREVIEW, Role::Document, name.clone(), s.area, PANE);
    // Why a file can't be shown, or that it's still being read. The rest is in the details.
    if s.kind.is_empty() {
        body.description = s.shows;
    }
    let mut out = vec![Node::new(PANE_NAME, Role::Label, name, l.pane, PANE)];
    for (i, (what, value)) in details.into_iter().enumerate() {
        let id = PANE_DETAIL0 + i as u64;
        kids.push(id);
        out.push(Node::new(
            id,
            Role::Label,
            if what.is_empty() {
                value
            } else {
                format!("{what}: {value}")
            },
            l.pane,
            PANE,
        ));
    }
    for (id, spot, what) in [
        (PREVIEW_PLAY, Spot::Play, "Play or pause"),
        (PREVIEW_MUTE, Spot::Mute, "Turn the sound off or on"),
    ] {
        if let Some(b) = app.tip_button(spot) {
            kids.push(id);
            out.push(
                Node::new(id, Role::PushButton, b.name, b.rect, PANE).doing(click(what, b.key)),
            );
        }
    }
    let caret = s.caret.take().map(|c| {
        body.children.push(PREVIEW_CARET_LINE);
        let mut n = Node::new(
            PREVIEW_CARET_LINE,
            Role::Paragraph,
            "",
            c.rect.intersect(s.area),
            PREVIEW,
        );
        n.field = Some(c.field);
        out.push(n);
        c.line
    });
    let panel = Node::new(PANE, Role::Panel, "Preview", l.pane, FRAME).with_children(kids);
    out.extend([button, line, panel, body]);
    (out, caret)
}

/// What the preview window says about the file it shows.
pub struct PreviewText {
    pub name: String,
    /// Its kind, like "PNG image".
    pub kind: String,
    /// What's shown of it: a picture's size, a document's lines, or why it can't be shown.
    pub shows: String,
    pub title: Rect,
    pub area: Rect,
    pub foot: Rect,
    /// Whether there's a file before it and after it.
    pub can_step: (bool, bool),
    /// In caret mode, the line the caret is on.
    pub caret: Option<CaretLine>,
}

/// The line of a document the caret is on, its caret and selection, as a field has them.
pub struct CaretLine {
    pub field: Field,
    /// Which line of which layout it is, so moving to another, or the same laid out again, is a
    /// new line, not an edit.
    pub line: u64,
    pub rect: Rect,
}

/// The menu open, if one is: its parts, the menu first, and the part with the keyboard. That's
/// the item picked, in the submenu if one is, or the menu while none is, as when the pointer
/// opened it. Separators are parts too, so a screen reader hears where the groups end. "Sort by"
/// is a menu of its own, expandable, with the submenu's items as its children while it's open.
fn menu(app: &App) -> Option<(Vec<Node>, Modal, u64)> {
    let m = app.menu.as_ref()?;
    let item_rect = |r: Rect, at: Rect| {
        Rect::new(
            r.x + app.px(spacing::SPACE_4),
            at.y,
            r.w - app.px(spacing::SPACE_8),
            at.h,
        )
    };
    let sub = m.sub.as_deref().map(|s| {
        let (r, sc) = (app.menu_rect(s), app.menu_scroller(s));
        let current = crate::app::Action::SortBy(app.view_sort().key);
        s.items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let mut n = Node::new(
                    SUBMENU_ITEM0 + i as u64,
                    Role::RadioMenuItem,
                    item.label,
                    item_rect(r, sc.item(i)),
                    0,
                )
                .described(item.keys)
                .enabled(item.enabled)
                .selected(i == s.at && item.enabled)
                .showing(sc.shows(i))
                .doing(click("Choose it", ""));
                n.checked = Some(item.action == current);
                n
            })
            .collect::<Vec<_>>()
    });
    let in_sub = m
        .sub
        .as_deref()
        .filter(|s| s.items.get(s.at).is_some_and(|i| i.enabled))
        .map(|s| SUBMENU_ITEM0 + s.at as u64);
    let (r, sc) = (app.menu_rect(m), app.menu_scroller(m));
    let mut subs = Vec::new();
    let items: Vec<Node> = m
        .items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let at = sc.item(i);
            if item.is_separator() {
                return Node::new(
                    MENU_ITEM0 + i as u64,
                    Role::Separator,
                    "",
                    Rect::new(r.x, at.y, r.w, at.h),
                    MENU,
                )
                .enabled(false)
                .showing(sc.shows(i));
            }
            if item.action == crate::app::Action::SortMenu {
                let id = MENU_ITEM0 + i as u64;
                let mut n = Node::new(id, Role::Menu, item.label, item_rect(r, at), MENU)
                    .enabled(item.enabled)
                    .selected(i == m.at && item.enabled && in_sub.is_none())
                    .showing(sc.shows(i))
                    .doing(click("Open it", "Right"));
                n.expanded = Some(sub.is_some());
                if let Some(sub) = &sub {
                    n.children = sub.iter().map(|c| c.id).collect();
                    subs.extend(sub.iter().cloned().map(|mut c| {
                        c.parent = id;
                        c
                    }));
                }
                return n;
            }
            // The shortcut is said after the name, as it's drawn after it. An item a long menu
            // has scrolled out of view keeps where it would be, and isn't showing.
            Node::new(
                MENU_ITEM0 + i as u64,
                Role::MenuItem,
                item.label,
                item_rect(r, at),
                MENU,
            )
            .described(item.keys)
            .enabled(item.enabled)
            .selected(i == m.at && item.enabled)
            .showing(sc.shows(i))
            .doing(click("Choose it", ""))
        })
        .collect();
    let picked = in_sub.unwrap_or_else(|| {
        m.items
            .get(m.at)
            .filter(|i| i.enabled)
            .map_or(MENU, |_| MENU_ITEM0 + m.at as u64)
    });
    let mut parts = vec![
        Node::new(MENU, Role::Menu, "", r, FRAME)
            .with_children(items.iter().map(|n| n.id).collect()),
    ];
    parts.extend(items);
    parts.extend(subs);
    Some((
        parts,
        Modal {
            id: MENU,
            default: None,
            asked: None,
        },
        picked,
    ))
}

/// The dialog open, if one is: its parts, the dialog first, and the part with the keyboard.
/// It's named for its question and described by what it says under it, and one that asks
/// before going on is an alert.
fn dialog(app: &mut App) -> Option<(Vec<Node>, Modal, u64)> {
    use crate::app::Dialog;
    use crate::rename_many::Focus as RenameFocus;
    let d = app.dialog.take()?;
    let r = app.dialog_rect_for(&d);
    let (title, message) = app.dialog_text(&d);
    let rects = app.dialog_button_rects(&d);
    // The format dialog has no default while the keyboard isn't on Cancel.
    let default = Some(App::dialog_default(&d))
        .filter(|&i| i < App::dialog_buttons(&d).len())
        .map(|i| DIALOG_BUTTON0 + i as u64);
    // A question a job just asked, as a clash, takes no answer for a moment, as with the
    // keyboard and the pointer, but its buttons aren't drawn as unavailable meanwhile, and aren't
    // said to be: a screen reader would read "grayed" as the dialog opens, and never hear that
    // it's over. The server refuses a press meanwhile, as the app would drop it.
    let mut parts = Vec::new();
    let mut has = default.unwrap_or(DIALOG);
    match &d {
        Dialog::Conflict { apply_to_all, .. } => {
            let mut check = Node::new(
                DIALOG_CHECK,
                Role::CheckBox,
                "Do the same for the rest",
                app.dialog_check_rect_in(r),
                DIALOG,
            )
            .doing(Action::new("toggle", "Answer the rest the same way", "a"));
            check.checked = Some(*apply_to_all);
            parts.push(check);
        }
        Dialog::Unlock { field, waiting, .. } => {
            // A dot for each character, as it's drawn, with the caret where it is among them.
            let dot = |b: usize| field.text[..b].chars().count() * '•'.len_utf8();
            let mut f = crate::field::Field::new(&"•".repeat(field.text.chars().count()));
            (f.caret, f.anchor) = (dot(field.caret), dot(field.anchor));
            let mut n = Node::new(
                PASSPHRASE,
                Role::PasswordText,
                "Passphrase",
                app.dialog_check_rect_in(r),
                DIALOG,
            )
            .enabled(!*waiting);
            n.field = Some(f);
            parts.push(n);
            // Typing goes to it, whichever button Enter presses.
            has = PASSPHRASE;
        }
        Dialog::Server(a) => {
            use crate::connect::Stop;
            let l = app.server_layout(a);
            for (stop, label, rect) in &l.fields {
                let Some(f) = a.field(*stop) else { continue };
                // The password as it's drawn, a dot for each character, never as itself.
                let (id, role, field) = match stop {
                    Stop::Password => (PASSPHRASE, Role::PasswordText, crate::paint::dotted(f)),
                    Stop::Domain => (SERVER_DOMAIN, Role::Entry, f.clone()),
                    _ => (SERVER_USER, Role::Entry, f.clone()),
                };
                let mut n = Node::new(id, role, *label, *rect, DIALOG);
                n.field = Some(field);
                parts.push(n);
            }
            if let Some(cr) = l.check {
                let mut check = Node::new(
                    DIALOG_CHECK,
                    Role::CheckBox,
                    "Remember password",
                    cr,
                    DIALOG,
                )
                .doing(Action::new(
                    "toggle",
                    "Keep the password in the keyring",
                    "",
                ));
                check.checked = Some(a.saving());
                parts.push(check);
            }
            has = match a.focus {
                Stop::User => SERVER_USER,
                Stop::Domain => SERVER_DOMAIN,
                Stop::Password => PASSPHRASE,
                Stop::Remember => DIALOG_CHECK,
                Stop::Button(i) => DIALOG_BUTTON0 + i as u64,
            };
        }
        Dialog::Format(a) => {
            use crate::format_drive::Stop;
            let l = app.format_layout(a);
            // The name, described by why it can't be used or by the format's rule for names, so
            // the error is heard with the field it's about.
            let mut name = Node::new(FORMAT_NAME, Role::Entry, "Name", l.name, DIALOG)
                .described(a.name_line());
            name.field = Some(a.name.clone());
            let kinds: Vec<Node> = gannet_core::disks::FsKind::ALL
                .into_iter()
                .zip(&l.kinds)
                .enumerate()
                .map(|(i, (kind, rect))| {
                    let mut n = Node::new(
                        FORMAT_KIND0 + i as u64,
                        Role::RadioButton,
                        kind.name(),
                        *rect,
                        FORMAT_KINDS,
                    )
                    .described(a.note(kind))
                    .enabled(a.missing(kind).is_none())
                    .showing(l.kinds_view.shows(i))
                    .doing(click("Choose it", ""));
                    n.checked = Some(a.kind == kind);
                    n
                })
                .collect();
            // Where the formats show, with their heading. One scrolled out of view keeps where
            // it would be, and isn't showing; choosing it, or moving to it, brings it into view.
            let view = l.kinds_view.view;
            let group = Rect::new(
                l.kinds_label.x,
                view.y,
                view.right() - l.kinds_label.x,
                view.h,
            );
            parts.extend([
                name,
                Node::new(FORMAT_KINDS, Role::Panel, "Format", group, DIALOG)
                    .with_children(kinds.iter().map(|n| n.id).collect()),
            ]);
            parts.extend(kinds);
            has = match a.focus {
                Stop::Name => FORMAT_NAME,
                Stop::Kind => {
                    FORMAT_KIND0
                        + gannet_core::disks::FsKind::ALL
                            .iter()
                            .position(|k| *k == a.kind)
                            .unwrap_or(0) as u64
                }
                Stop::Button(i) => DIALOG_BUTTON0 + i as u64,
            };
        }
        Dialog::RenameMany(rm) => {
            let l = app.rename_layout(rm.names.len());
            let mut find = Node::new(RENAME_FIND, Role::Entry, "Find", l.find, DIALOG);
            find.field = Some(rm.find.clone());
            let mut replace = Node::new(
                RENAME_REPLACE,
                Role::Entry,
                "Replace with",
                l.replace,
                DIALOG,
            );
            replace.field = Some(rm.replace.clone());
            // Each old name, described by what it becomes. Those scrolled out of the list aren't
            // showing.
            let shown = rm.scroll..rm.scroll + (l.list.h / l.row_h).max(1) as usize;
            let names: Vec<Node> = rm
                .names
                .iter()
                .enumerate()
                .map(|(i, old)| {
                    let rect = Rect::new(
                        l.list.x,
                        l.list.y + (i as i32 - rm.scroll as i32) * l.row_h,
                        l.list.w,
                        l.row_h,
                    );
                    Node::new(
                        RENAME_NAME0 + i as u64,
                        Role::ListItem,
                        String::from_utf8_lossy(old),
                        rect,
                        RENAME_NAMES,
                    )
                    .described(rm.outcome(i))
                    .showing(shown.contains(&i))
                })
                .collect();
            parts.extend([
                find,
                replace,
                Node::new(RENAME_NAMES, Role::List, "Names", l.list, DIALOG)
                    .with_children(names.iter().map(|n| n.id).collect()),
            ]);
            parts.extend(names);
            has = match rm.focus {
                RenameFocus::Find => RENAME_FIND,
                RenameFocus::Replace => RENAME_REPLACE,
                RenameFocus::Button(i) => DIALOG_BUTTON0 + i as u64,
            };
        }
        _ => {}
    }
    for (i, (b, rect)) in App::dialog_buttons(&d).iter().zip(rects).enumerate() {
        // The rename dialog's Rename waits until something changes and nothing clashes, and the
        // format dialog's Erase and Format until the name fits the format.
        let can = !matches!(&d, Dialog::RenameMany(rm) if i == 0 && !rm.can_rename())
            && !matches!(&d, Dialog::Format(a) if i == 0 && a.ready().is_none());
        let keys = if b.key == "Esc" { "Escape" } else { b.key };
        parts.push(
            Node::new(
                DIALOG_BUTTON0 + i as u64,
                Role::PushButton,
                b.label.as_ref(),
                rect,
                DIALOG,
            )
            .enabled(can)
            .doing(click("Press it", keys)),
        );
    }
    // A login is a form to fill in; a question that has to be answered first is an alert.
    // Formatting a drive asks before erasing it, so it's an alert, and its warning is heard.
    let role = if matches!(&d, Dialog::Unlock { .. } | Dialog::RenameMany(_))
        || matches!(&d, Dialog::Server(a) if a.is_login())
    {
        Role::Dialog
    } else {
        Role::Alert
    };
    let kids = parts
        .iter()
        .filter(|n| n.parent == DIALOG)
        .map(|n| n.id)
        .collect();
    // Lines drawn one under another are heard as one.
    parts.insert(
        0,
        Node::new(DIALOG, role, title, r, FRAME)
            .described(message.replace('\n', " "))
            .with_children(kids),
    );
    let asked = matches!(
        d,
        Dialog::Conflict { .. } | Dialog::Expands { .. } | Dialog::Server(_)
    )
    .then(|| app.dialog_asked())
    .flatten();
    app.dialog = Some(d);
    Some((
        parts,
        Modal {
            id: DIALOG,
            default,
            asked,
        },
        has,
    ))
}

/// The list's columns, placed as `paint_header` draws them. Recent, the Trash and search
/// results say where each row is, in a column that's left out of the drawing when the window is
/// too narrow for it, but not out of what a screen reader hears.
fn columns(app: &App, l: &Layout) -> Vec<Col> {
    let area = l.list;
    let date_x = area.right() - app.px(spacing::SPACE_14) - l.col_date;
    let size_x = date_x - l.col_size;
    let name_x = area.x + app.px(size::NAME_INSET);
    let listing = app.listing.as_deref();
    let trash = listing.is_some_and(|l| l.is_trash());
    let recent = listing.is_some_and(|l| l.is_recent());
    let search = listing.is_some_and(|l| l.search().is_some());
    let origin = (trash || recent || search).then(|| app.origin_column(area, size_x));
    let name_end = origin.flatten().map_or(size_x, |(ox, _)| ox) - app.px(spacing::SPACE_10);
    let mut out = vec![Col {
        column: Column::Name,
        name: "Name",
        x: name_x,
        w: (name_end - name_x).max(0),
    }];
    if let Some(o) = origin {
        let (x, w) = o.unwrap_or((size_x, 0));
        out.push(Col {
            column: Column::Location,
            name: if trash {
                "Original location"
            } else {
                "Location"
            },
            x,
            w,
        });
    }
    let date = if trash {
        "Deleted"
    } else if recent {
        "Used"
    } else {
        "Modified"
    };
    out.push(Col {
        column: Column::Size,
        name: "Size",
        x: size_x,
        w: l.col_size,
    });
    out.push(Col {
        column: Column::Modified,
        name: date,
        x: date_x,
        w: l.col_date,
    });
    out
}

/// A column's heading, which sorts the list by it, as clicking it does. Recent's order is fixed,
/// and nothing sorts by where a row is.
fn heading(app: &App, l: &Layout, c: &Col) -> Node {
    // The Name heading starts left of the names, over their icons, as it's drawn.
    let x = if c.column == Column::Name {
        l.header.x + app.px(spacing::SPACE_14)
    } else {
        c.x
    };
    let n = Node::new(
        c.column.heading(),
        Role::ColumnHeader,
        c.name,
        Rect::new(x, l.header.y, c.x + c.w - x, l.header.h),
        FRAME,
    )
    .showing(c.w > 0);
    let action = match c.column {
        Column::Name => click("Sort by name", "<Control>1"),
        Column::Size => click("Sort by size", "<Control>2"),
        Column::Modified => click("Sort by date", "<Control>3"),
        Column::Location => return n,
    };
    if app.is_recent_view() {
        n
    } else {
        n.doing(action)
    }
}

/// The sidebar's children, its headings among its places, and the parts in it: the places,
/// the headings, and the eject buttons of drives that can be taken out and the disconnect buttons
/// of network shares, each inside its place.
fn sidebar(app: &App, l: &Layout, mut places: Vec<Node>) -> (Vec<u64>, Vec<Node>) {
    let heads = app.sidebar_headings();
    let heading_h = app.px(crate::app::SIDEBAR_HEADING);
    let in_view = |r: Rect| r.y + r.h > l.sidebar.y && r.y < l.sidebar.y + l.sidebar.h;
    let mut side = Vec::new();
    let mut extra = Vec::new();
    for (i, n) in places.iter_mut().enumerate() {
        if let Some(&(_, label)) = heads.iter().find(|(at, _)| *at == i) {
            let id = match label {
                "Pinned" => HEADING_PINNED,
                "Devices" => HEADING_DEVICES,
                "Network" => HEADING_NETWORK,
                _ => HEADING_PLACES,
            };
            let r = Rect::new(
                l.sidebar.x,
                app.place_top(i) - heading_h,
                l.sidebar.w,
                heading_h,
            );
            side.push(id);
            extra.push(Node::new(id, Role::Heading, label, r, SIDEBAR).showing(in_view(r)));
        }
        side.push(n.id);
        let Some(r) = app.eject_rect(i) else { continue };
        let id = EJECT0 + i as u64;
        let button = if let Some(v) = app.places.get(i).and_then(|p| p.volume.as_ref()) {
            Node::new(
                id,
                Role::PushButton,
                app.eject_label(i).unwrap_or_default(),
                r,
                n.id,
            )
            .enabled(!app.drive_busy(v))
            .doing(click("Eject the drive", ""))
        } else if let Some(share) = app.share_at(i) {
            Node::new(
                id,
                Role::PushButton,
                app.eject_label(i).unwrap_or_default(),
                r,
                n.id,
            )
            .enabled(!app.shares_busy.contains(&share.path))
            .doing(click("Disconnect the share", ""))
        } else {
            continue;
        };
        n.children = vec![id];
        extra.push(button.showing(n.showing));
    }
    places.extend(extra);
    (side, places)
}

/// The recent servers or folders offered under the path bar while it's typed in: a list, and
/// each one in it, with the one picked by Up, Down or Tab selected. Picking one puts it in the
/// field, which is what a screen reader hears; the list says what else there is.
fn suggestions(app: &mut App) -> Vec<Node> {
    let Some((r, _)) = app.suggestions_rect() else {
        return Vec::new();
    };
    let Some(sc) = app.suggest_scroller() else {
        return Vec::new();
    };
    let Some(s) = app.suggest.as_ref() else {
        return Vec::new();
    };
    let action = if s.folders {
        "Go to it"
    } else {
        "Connect to it"
    };
    // One scrolled out of view keeps where it would be, and isn't showing.
    let items: Vec<Node> = (0..s.items.len())
        .map(|i| {
            let rect = sc.item(i);
            Node::new(
                SUGGESTION0 + i as u64,
                Role::ListItem,
                s.label(i).to_string(),
                rect,
                SUGGESTIONS,
            )
            .selected(s.at == Some(i))
            .showing(sc.shows(i))
            .doing(click(action, ""))
        })
        .collect();
    let list = if s.folders {
        let more = if s.more > 0 {
            format!("{}. ", crate::connect::more_label(s.more))
        } else {
            String::new()
        };
        Node::new(SUGGESTIONS, Role::List, "Folders", r, FRAME).described(format!(
            "{more}Tab completes the name, Up and Down pick one"
        ))
    } else {
        Node::new(SUGGESTIONS, Role::List, "Recent servers", r, FRAME)
            .described("Up and Down pick one, Shift+Delete forgets it")
    };
    let mut out = vec![list.with_children(items.iter().map(|n| n.id).collect())];
    out.extend(items);
    out
}

/// The path bar: a list of links, one for each folder of the path, and the parts in it. The
/// parts cut off its left aren't showing, and nor is any while the path is being typed.
fn path_bar(app: &mut App, l: &Layout) -> (Node, Vec<Node>) {
    let typing = matches!(app.edit, Edit::Path(_));
    let laid = if typing { Vec::new() } else { app.crumbs() };
    let crumbs: Vec<Node> = app
        .crumb_parts()
        .into_iter()
        .enumerate()
        .map(|(i, (_, path))| {
            // As tall as the toolbar, which is how much of it takes the crumb's clicks.
            let at = laid
                .iter()
                .find(|(_, _, p)| *p == path)
                .map(|&(x, w, _)| Rect::new(x, l.toolbar.y, w, l.toolbar.h));
            Node::new(
                CRUMB0 + i as u64,
                Role::Link,
                app.crumb_label(&path),
                at.unwrap_or_default(),
                PATH,
            )
            .selected(path == app.dir)
            .showing(at.is_some() && !typing)
            .doing(Action::new("jump", "Go to this folder", ""))
        })
        .collect();
    let x = laid.first().map_or(l.toolbar.x, |c| c.0);
    let right = laid.last().map_or(x, |c| c.0 + c.1);
    let bar = Node::new(
        PATH,
        Role::List,
        "Path",
        Rect::new(x, 0, right - x, l.toolbar.h),
        FRAME,
    )
    .showing(!typing)
    .with_children(crumbs.iter().map(|n| n.id).collect());
    (bar, crumbs)
}

/// The panel above the status bar, its parts, and the news a screen reader hears of: each job
/// under way, with its Stop button, then each notice, with its Dismiss button. Only the first
/// four of each are drawn.
fn panel(app: &App, l: &Layout) -> (Node, Vec<Node>, News) {
    let row = app.panel_row_h();
    let mut parts = Vec::new();
    let mut jobs = Vec::new();
    let place = |k: usize| Rect::new(l.notices.x, l.notices.y + k as i32 * row, l.notices.w, row);
    let close = |k: usize| app.panel_close_rect(k);
    for (k, j) in app.visible_jobs().enumerate() {
        let p = &j.job.progress;
        let (total, done) = (
            p.total_bytes.load(Ordering::Relaxed),
            p.done_bytes.load(Ordering::Relaxed),
        );
        let (items, done_items) = (
            p.total_items.load(Ordering::Relaxed),
            p.done_items.load(Ordering::Relaxed),
        );
        let scanning = p.scanning.load(Ordering::Relaxed);
        let stopping = j.job.is_cancelled();
        // By bytes, or by items when there are no bytes to count.
        let percent = if scanning {
            None
        } else {
            (done.min(total) * 100)
                .checked_div(total)
                .or_else(|| (done_items.min(items) * 100).checked_div(items))
                .map(|p| p as u8)
        };
        // As the panel says it.
        let progress = if stopping {
            "stopping".to_string()
        } else if scanning {
            "measuring".to_string()
        } else if total > 0 {
            format!(
                "{} of {}",
                crate::format::size(done),
                crate::format::size(total)
            )
        } else {
            String::new()
        };
        let shown = k < 4;
        parts.push(
            Node::new(
                JOB0 + j.job.id,
                Role::ProgressBar,
                j.job.label.clone(),
                place(k),
                NOTICES,
            )
            .showing(shown),
        );
        parts.push(
            Node::new(
                STOP0 + j.job.id,
                Role::PushButton,
                "Stop",
                close(k),
                NOTICES,
            )
            .described(j.job.label.clone())
            .showing(shown)
            .enabled(!stopping)
            .doing(click("Stop the job", "")),
        );
        jobs.push(JobNews {
            id: j.job.id,
            label: j.job.label.clone(),
            percent,
            progress,
            stopping,
        });
    }
    let first = jobs.len().min(4);
    for (i, text) in app.notices.iter().enumerate() {
        let shown = i < 4;
        parts.push(
            Node::new(
                NOTICE0 + i as u64,
                Role::Label,
                text.clone(),
                place(first + i),
                NOTICES,
            )
            .showing(shown),
        );
        parts.push(
            Node::new(
                DISMISS0 + i as u64,
                Role::PushButton,
                "Dismiss",
                close(first + i),
                NOTICES,
            )
            .described(text.clone())
            .showing(shown)
            .doing(click("Dismiss the notice", "")),
        );
    }
    let panel = Node::new(NOTICES, Role::Panel, "Notices", l.notices, FRAME)
        .showing(l.notices.h > 0)
        .with_children(parts.iter().map(|n| n.id).collect());
    let news = News {
        posted: app.notices_posted,
        notices: app.notices.clone(),
        info: app.info_notices.clone(),
        jobs,
        ended: app.jobs_ended.clone(),
        name_refused: app.name_refused.clone(),
        gone_said: app.gone_said.clone(),
        tabs_said: app.tabs.said.clone(),
        caret_mode: false,
    };
    (panel, parts, news)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(n: usize, scroll: f64) -> Rows {
        let order: Vec<u32> = (0..n as u32).rev().collect();
        Rows {
            era: 1,
            listing: None,
            order: Arc::new(order),
            index: Arc::default(),
            selected: Arc::new(vec![0b100]),
            area: Rect::new(10, 100, 300, 200),
            row_h: 20,
            scroll,
            ..Rows::default()
        }
    }

    #[test]
    fn rows_are_placed_by_scroll() {
        let r = rows(50, 30.0);
        assert_eq!(r.entry(0), Some(49));
        assert!(r.is_selected(2) && !r.is_selected(3));
        assert_eq!(r.rect(2), Rect::new(10, 110, 300, 20));
        assert!(!r.showing(0), "scrolled out of view above");
        assert!(r.showing(1), "partly in view");
        assert!(r.showing(11) && !r.showing(12), "the list is 200 high");
    }

    #[test]
    fn only_whats_open_over_the_window_can_be_used() {
        let n = |id, parent| Node::new(id, Role::PushButton, "", Rect::default(), parent);
        let fixed = vec![
            n(FRAME, 0).with_children(vec![BACK, DIALOG]),
            n(BACK, FRAME),
            n(DIALOG, FRAME).with_children(vec![DIALOG_BUTTON0]),
            n(DIALOG_BUTTON0, DIALOG),
        ];
        let mut s = Snapshot {
            fixed,
            rows: rows(3, 0.0),
            focus: Focus::Node(BACK),
            window_focused: true,
            dir: Arc::default(),
            text_geometry: Vec::new(),
            edit_gen: 0,
            news: News::default(),
            modal: None,
        };
        assert!(!s.behind(BACK) && !s.rows_behind(), "nothing's open");
        s.modal = Some(Modal {
            id: DIALOG,
            default: Some(DIALOG_BUTTON0),
            asked: None,
        });
        assert!(s.behind(BACK) && s.rows_behind());
        assert!(
            !s.behind(DIALOG) && !s.behind(DIALOG_BUTTON0),
            "the dialog and what's in it"
        );
        assert!(!s.behind(FRAME), "nor the window around it");
    }

    #[test]
    fn a_fields_characters_are_found_by_place() {
        let g = TextGeometry {
            measured: Arc::default(),
            edges: vec![10, 17, 25, 31],
            line: Rect::new(0, 20, 100, 16),
        };
        assert_eq!(g.char_rect(1), Rect::new(17, 20, 8, 16));
        assert_eq!(
            g.char_rect(3),
            Rect::new(31, 20, 0, 16),
            "past the end, an empty box"
        );
        assert_eq!(g.char_at(17, 20), Some(1));
        assert_eq!(g.char_at(30, 35), Some(2));
        assert_eq!(
            (g.char_at(31, 25), g.char_at(9, 25), g.char_at(12, 36)),
            (None, None, None),
            "beside the text, or below the line"
        );
    }

    #[test]
    fn rows_compare_by_what_they_share() {
        let a = rows(5, 0.0);
        let mut b = a.clone();
        assert_eq!(a, b);
        b.order = Arc::new(a.order.to_vec());
        assert_ne!(
            a, b,
            "a new order is a change, even with the same contents: the link shares it while nothing changes"
        );
        let mut c = a.clone();
        c.era += 1;
        assert_ne!(a, c);
    }
}
