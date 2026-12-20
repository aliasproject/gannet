//! The window's state and everything the user can do to it. No Wayland in here: input
//! arrives as plain values and requests for the platform go out through `cmds`.

use std::collections::HashMap;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gannet_core::clipboard;
use gannet_core::complete::{self, Folders};
use gannet_core::history::{History, Stop, parent_stop};
use gannet_core::listing::{Kind, LoadEvent, LoadHandle, LoadRequest, Listing, Loaded, SortKey, SortSpec, Stat, Stater, DISKS_GIVE_UP, TrashSpec, sort_entries, spawn_load_watching, visible_rows};
use gannet_core::folder_sorts::FolderSorts;
use gannet_core::mounts::Mount;
use gannet_core::trash;
use gannet_core::ops::{self, Answer, Choice, Conflict, Engine, Expands, Job, Request, Undo};
use gannet_core::watch::Watch;
use gannet_core::disks::{DiskError, FormatFailed, FormatTarget, FsKind, Volume};
use gannet_core::gvfs::{ConnectError, Share, ShareError};
use gannet_core::servers::{self, Address};
use gannet_core::bookmarks::{self, Spot};
use gannet_core::places::{Place, PlaceKind};
use gannet_core::tokens::{motion, size, spacing};
use crate::drives::Doing;
use gannet_core::theme::{Colors, Source};
use rustix::fd::OwnedFd;
use xkbcommon::xkb::keysyms as k;

use crate::canvas::Rect;
use crate::connect::{ServerAsk, Stop as ServerStop, Suggest};
use crate::field::Field;
use crate::ime::{Composing, FieldId, Step, Typing};
use crate::format_drive::{FormatAsk, Stop as FormatStop};
use crate::icons::Icons;
use crate::preview::pane::Stop as PaneStop;
use crate::preview::{self, Preview};
use crate::rename_many::{Focus, RenameMany};
use crate::text::Text;
use crate::wl::{Cursor, Input, Mods};

pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;
pub const BTN_SIDE: u32 = 0x113;
pub const BTN_EXTRA: u32 = 0x114;

/// The height of a heading in the sidebar, like "Devices", and the space above each after the
/// first, in unscaled pixels.
pub const SIDEBAR_HEADING: f32 = size::SIDEBAR_HEADING;
pub const SIDEBAR_GAP: f32 = spacing::SIDEBAR_GAP;
/// The least a target measures each way, in unscaled pixels: WCAG 2.2's enhanced target size.
/// Back, Forward and Up always have it, and every target does with larger targets on.
pub const TARGET: f32 = size::TARGET;
/// Lines between parts of the window and outlines: one device pixel at any scale, so unscaled.
pub const HAIRLINE: i32 = size::HAIRLINE as i32;
/// The width of the eject button drawn at a place's right. It takes clicks over [`TARGET`]
/// wide, reaching left from there.
const SMALL_BUTTON: f32 = size::SMALL_BUTTON;
const DOUBLE_CLICK: Duration = motion::DOUBLE_CLICK;
const TYPE_AHEAD_RESET: Duration = motion::TYPE_AHEAD_RESET;
const HOLD_FOR_LOAD: Duration = motion::HOLD_FOR_LOAD;
/// How long after a counted folder changes it's counted again, so a burst of changes is one
/// count. It paces work, so it stays here rather than in the design tokens.
const RECOUNT_AFTER: Duration = Duration::from_millis(100);
/// A folder counted again sooner than this after its last count waits twice as long as last
/// time for the next; one quiet this long goes back to `RECOUNT_AFTER`.
const RECOUNT_QUIET: Duration = Duration::from_millis(1000);
/// The longest a folder that keeps changing waits to be counted again, so a busy folder's count
/// updates at most this often.
const RECOUNT_MAX_WAIT: Duration = Duration::from_millis(2000);
const JOB_SHOW_AFTER: Duration = motion::JOB_SHOW_AFTER;
const UNDO_DEPTH: usize = 20;
pub(crate) const DIALOG_GUARD: Duration = motion::DIALOG_GUARD;
const CACHE_ENTRIES: usize = 8;
const CACHE_TOTAL_ROWS: usize = 300_000;
/// Below this, filtering on the UI thread takes well under a frame.
const SYNC_DERIVE_LIMIT: usize = 20_000;

/// Wakes the main loop from worker threads.
#[derive(Clone)]
pub struct Hub {
    pub tx: Sender<Msg>,
    pub wake: Arc<OwnedFd>,
}

impl Hub {
    pub fn send(&self, m: Msg) {
        if self.tx.send(m).is_ok() {
            let _ = rustix::io::write(&*self.wake, &1u64.to_ne_bytes());
        }
    }
}

pub enum Msg {
    Load(LoadEvent),
    /// Where the folder that went is in a Trash, if it is: the answer to `App::folder_gone`.
    GoneLooked { dir: PathBuf, looking: u64, trashed: Option<trash::Trashed> },
    /// The folder showing isn't the one at its path any more: the answer to `App::check_folder`.
    NotTheSame(PathBuf),
    /// The folders in a parent typed in the path bar: the answer to `App::list_folders`.
    PathFolders(Box<Folders>),
    Stats(u64),
    /// `sorted_hidden` is the show-hidden setting it was sorted again with, if it was.
    Derived { generation: u64, listing: Arc<Listing>, sorted: Arc<Vec<u32>>, rows: Vec<u32>, sort: SortSpec, sorted_hidden: Option<bool> },
    Font(PathBuf, u32),
    PrimaryFont(PathBuf, u32),
    /// What fontconfig chose for one of the preview's document fonts.
    DocFont(crate::docview::Role, PathBuf, u32),
    /// The drives udisks2 knows about now.
    Volumes(Vec<Volume>),
    /// udisks2 has stopped, so what it said about drives no longer holds. Unlike a drive going,
    /// that doesn't mean anything's been unmounted.
    NoUdisks,
    /// A mount, unlock, unmount or eject has finished: where it's mounted, for the first two.
    DiskDone { volume: Volume, doing: Doing, result: Result<Option<PathBuf>, DiskError> },
    /// What's on a drive picked to be formatted, or why it can't be.
    FormatLooked { volume: Volume, result: Result<FormatTarget, DiskError> },
    /// Formatting has finished: where the new filesystem is mounted, if it could be.
    FormatDone { job: u64, target: FormatTarget, kind: FsKind, result: Result<Option<PathBuf>, FormatFailed> },
    /// The network shares GVfs has connected now.
    Shares(Vec<Share>),
    /// A share has been disconnected, or couldn't be.
    ShareDone { share: Share, result: Result<(), ShareError> },
    /// GVfs asks something while it connects to a server.
    ServerAsks(crate::network::Asked),
    /// GVfs gave up on its question while connecting.
    ServerAskGone { connect: u64 },
    /// Connecting to a server has finished: where to show it, or why it couldn't.
    Connected { connect: u64, address: Address, result: Result<crate::network::Arrived, ConnectError> },
    DesktopDark(bool),
    /// Whether the desktop portal can set the background now.
    CanSetBackground(bool),
    Notice(String),
    Op(ops::Event),
    /// `data` is `None` if it was too big to trust.
    Clipboard(Option<Vec<u8>>, String, Paste),
    Preview(preview::Event),
    /// The types of files are known, for the pane's details.
    KindsRead,
    /// The preview window stepped to another file.
    PreviewStepped {
        generation: u64,
        path: PathBuf,
    },
    /// The preview window has gone, and whether it went wrong.
    PreviewEnded {
        generation: u64,
        crashed: bool,
    },
    /// In the preview window: the list's cursor is on another file, or its order has changed.
    PreviewShow(PathBuf, SortSpec),
    /// In the preview window: the list that opened it has gone.
    ListGone,
    /// A file list dropped from a Wayland drag, read and looked at off the main thread.
    Dropped(Dropped),
    DragSource { drag: u64, facts: Option<(u64, bool)> },
    DragDevice { drag: u64, path: PathBuf, device: Option<u64> },
    /// A screen reader asked for something.
    A11y(crate::a11y::Act),
    /// The folders among what was dropped to pin, and how many items weren't folders.
    PinDropped { folders: Vec<PathBuf>, at: Spot, not_folders: usize },
    /// A row's thumbnail, or that it hasn't one.
    Thumbnail(crate::thumbs::Done),
}

#[derive(Clone)]
pub struct Dropped {
    pub paths: Vec<PathBuf>,
    pub dest: PathBuf,
    pub trash: bool,
    /// What the other program allows.
    pub can_copy: bool,
    pub can_move: bool,
    /// What a drag from another Gannet window does, worked out at the drop.
    pub decided: Option<DropAction>,
    /// Every entry was a local path.
    pub all_local: bool,
    /// No files, but a picture, as a browser offers, saved as a new file: where, or why not.
    pub saved: Option<Result<PathBuf, String>>,
    /// No files and no picture, but a web address.
    pub link: bool,
    /// Where to pin what was dropped, rather than moving it.
    pub pin: Option<Spot>,
}

/// What a clipboard read is for.
#[derive(Clone, Debug, PartialEq)]
pub enum Paste {
    /// Into the folder that was showing when the paste was asked for. The other program
    /// might take its time, and by then a different folder could be up.
    Files { dest: PathBuf },
    /// Into the field that was open, identified by its `edit_gen`.
    IntoField { edit: u64 },
}

/// What the app asks of the platform.
pub enum Cmd {
    Title(String),
    Cursor(Cursor),
    SetClipboard(Vec<(&'static str, Vec<u8>)>),
    ClearClipboard,
    ReadClipboard(Paste),
    /// Hands the drag over to the compositor, which then carries it to other programs.
    StartDrag { formats: Vec<(&'static str, Vec<u8>)>, marker: Option<clipboard::DragMarker>, move_only: bool, icon: Option<crate::wl::DragIcon> },
    CancelDrag,
    AcceptDrop(bool),
    ReadDrop { dest: PathBuf, trash: bool, decided: Option<DropAction>, pin: Option<Spot> },
    FinishDrop,
    AbandonDrop,
    /// Starts the preview window on a file, sorted and filtered as this list is.
    OpenPreview {
        generation: u64,
        path: PathBuf,
        hidden: bool,
        sort: SortSpec,
    },
    ClosePreview,
    /// Tells the preview window to show another file, in the list's order.
    PreviewShow(PathBuf, SortSpec),
    /// In the preview window: tells the list which file is showing now.
    PreviewStepped(PathBuf),
    /// Asks which app to open these files with, in a window over this one.
    OpenWith(Vec<PathBuf>),
    Quit,
}

/// A running operation shown in the panel once it's lasted long enough to matter.
pub struct JobView {
    pub job: Job,
    pub started: Instant,
    kind: JobKind,
    selection_epoch: u64,
    /// `App::change_epoch` when it started, so an undo that finishes after something new has
    /// begun doesn't offer a redo.
    change_epoch: u64,
    /// Say where what it made went, when that won't show where it was started, as in Recent.
    say_made: bool,
}

/// A trash or delete of the selection, from when it starts until its items have left the list.
/// Then, if nothing is selected, the item that took the first one's place is, so Delete can be
/// pressed again.
struct Removing {
    job: u64,
    /// The items' keys in the list, as `Listing::key` gives them.
    keys: std::collections::HashSet<Vec<u8>>,
    /// And their names, which are quicker to look for: in the Trash and search results a key is
    /// a path, made for each row asked about.
    names: std::collections::HashSet<Vec<u8>>,
    /// The row the first of them was on.
    row: usize,
    /// `App::selection_epoch` when it started: a selection the user changed since is theirs.
    selection_epoch: u64,
    /// The job has finished, so once the list is read again, it's settled either way.
    finished: bool,
}

/// What a finished job means for undo and redo.
#[derive(Clone, Copy, PartialEq)]
enum JobKind {
    /// Something new: what it did goes on the undo list.
    Change,
    /// Deleting for good, or a copy or link that left no undo (a copy that only merged, say): it can't be
    /// undone, and undoing something older right after would be a surprise. What a copy can
    /// undo still goes on the undo list.
    EndsUndo,
    /// What it reversed goes on the redo list.
    Undo,
    /// What it put back goes on the undo list again.
    Redo,
    /// Formatting a drive, which udisks2 does: nothing to undo, and the undo list is kept.
    Format,
}

/// A question that has to be answered before anything else happens.
pub enum Dialog {
    Conflict { conflict: Conflict, apply_to_all: bool, at: usize },
    /// An archive is unpacking to far more than its size, as a zip bomb does, and is paused
    /// until this is answered.
    Expands { question: Expands, at: usize },
    /// `empty` is for emptying the Trash, which words the question differently.
    ConfirmDelete { paths: Vec<PathBuf>, at: usize, empty: bool },
    ConfirmQuit { at: usize },
    /// Saving from a chooser onto files that are there. `existing` are the ones that are.
    ConfirmReplace { paths: Vec<PathBuf>, existing: Vec<PathBuf>, at: usize },
    /// The passphrase for an encrypted drive. `error` says why the last one didn't work, and
    /// `waiting` is set while udisks2 tries it.
    Unlock { volume: Volume, field: Field, at: usize, error: Option<String>, waiting: bool },
    /// Renaming the items selected, each old name beside its new one.
    RenameMany(Box<RenameMany>),
    /// A password, or a question, GVfs asks while connecting to a server.
    Server(Box<ServerAsk>),
    /// Formatting a drive: its new name and format, and what will be erased.
    Format(Box<FormatAsk>),
}

/// A question a job is waiting on, kept while another dialog is open.
pub enum Asked {
    Conflict(Conflict),
    Expands(Expands),
    Server(Box<ServerAsk>),
}

/// Where the rename dialog's parts are. See [`App::rename_layout`].
pub struct RenameLayout {
    pub find: Rect,
    pub replace: Rect,
    pub headings: Rect,
    pub list: Rect,
    pub summary: Rect,
    pub row_h: i32,
}

/// Where the format dialog's parts are. See [`App::format_layout`].
pub struct FormatLayout {
    pub rect: Rect,
    /// Where the title's lines start: less far down in a window too short for all the space.
    pub top: i32,
    /// The title's lines: one, or two for a long one.
    pub title: Vec<String>,
    /// The warning's lines, under the title.
    pub lines: Vec<String>,
    pub name: Rect,
    /// The lines under the name: why it can't be used, or the format's rule for names, wrapped
    /// to its width. It's as tall as the rule of the format picked, which is never shorter than
    /// why a name can't be used, so it doesn't jump as a name is typed.
    pub name_line: Rect,
    pub name_lines: Vec<String>,
    /// Where the formats' heading is drawn, beside the first.
    pub kinds_label: Rect,
    /// The formats' rows, in `FsKind::ALL`'s order, in a view that scrolls when the dialog is
    /// too short for them all. No cues: a thin scroll bar beside them says there's more.
    pub kinds_view: Scroller,
    /// Each format's row, in `FsKind::ALL`'s order, where it is scrolled to: above or below the
    /// view when it's scrolled out of it.
    pub kinds: Vec<Rect>,
}

/// Where a server dialog's parts are. See [`App::server_layout`].
pub struct ServerLayout {
    pub rect: Rect,
    /// Where the title's lines start: less far down in a window too short for all the space.
    pub top: i32,
    /// The title's lines: one, or two for a long one.
    pub title: Vec<String>,
    /// The lines under the title.
    pub lines: Vec<String>,
    /// Each field, with its label, top to bottom.
    pub fields: Vec<(ServerStop, &'static str, Rect)>,
    /// "Remember password", where GVfs can keep it.
    pub check: Option<Rect>,
}

/// How many recent servers or folders are offered under the path bar at most.
pub const SUGGESTIONS: usize = 8;

/// One dialog button: its label and the key that presses it.
pub struct DialogButton {
    pub label: std::borrow::Cow<'static, str>,
    pub key: &'static str,
    pub danger: bool,
}

/// A part of the window that scrolls when what's in it doesn't fit: the list of names, or the
/// sidebar's places. Both scroll by the same rules and show the same scroll bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    List,
    Sidebar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    None,
    Back,
    Forward,
    Up,
    EmptyTrash,
    Gone(GoneButton),
    PathBar,
    Crumb(usize),
    FilterBox,
    Place(usize),
    /// A drive's eject button in the sidebar.
    Eject(usize),
    /// A tab, its close button, and the tab bar's other buttons.
    Tab(usize),
    CloseTab(usize),
    NewTab,
    EarlierTabs,
    LaterTabs,
    /// Between pins, where a drag of folders would pin them: in front of the pin this far down
    /// the pins, or after the last. Only a drop target, never under the pointer otherwise.
    PinGap(usize),
    Header(SortKey),
    Row(usize),
    ListEmpty,
    Scrollbar(Pane),
    NoticeClose(usize),
    MenuItem(usize),
    /// An item of the submenu open beside the menu.
    SubmenuItem(usize),
    Outside,
    JobCancel(usize),
    DialogButton(usize),
    DialogCheck,
    /// One of the rename dialog's fields: Find or Replace.
    DialogField(Focus),
    /// A field, or the "Remember password" box, in a server's login dialog.
    ServerField(ServerStop),
    /// The format dialog's name field.
    FormatName,
    /// One of the format dialog's formats, by its place in `FsKind::ALL`.
    FormatKind(usize),
    /// A recent server offered under the path bar.
    Suggestion(usize),
    /// Inside a menu or the suggestions, off any item: the padding, a cue saying there's more,
    /// or the line saying how many more folders. A click there does nothing, and closes nothing.
    Popup,
    /// In the preview, or the preview pane.
    PreviewBody,
    /// The preview pane's button in the toolbar, and the line between it and the list.
    PaneButton,
    PaneLine,
    /// A chooser's bar: its name field, file-type list and buttons.
    ChooserName,
    ChooserFilter,
    ChooserAccept,
    ChooserCancel,
}

/// How far the pointer has to travel before a press on a row becomes a drag, in logical pixels.
pub(crate) const DRAG_START: f64 = 6.0;
/// How long pointer events can keep arriving after a drag is handed to the compositor.
const WAYLAND_DRAG_GRACE: Duration = Duration::from_millis(300);
/// How near the top or bottom of a pin a dragged folder has to be to go between pins rather than
/// into that pin's folder, in logical pixels. A sidebar row is 30.
const PIN_EDGE: f64 = 7.0;
/// A row's thumbnail, square, in logical pixels: a little bigger than the 16-pixel icon it
/// replaces, in a 26-pixel row.
pub(crate) const THUMBNAIL_PX: f64 = size::THUMBNAIL as f64;

/// A pin pressed in the sidebar. It opens on the release, unless the pointer moves far enough
/// first, and then it's carried up or down the pins to put them in another order.
pub(crate) struct PinDrag {
    at: (i32, i32),
    /// Which pin, by its folder, so another window changing the pins can't swap it for another.
    path: PathBuf,
    pub(crate) active: bool,
    /// Where it would land among the pins, if that moves it.
    pub(crate) gap: Option<usize>,
}

/// A drag of files inside the window. It's pointer state and not a Wayland drag, because
/// compositors may keep keys from the app during one, and Escape and the keys held at the
/// drop have to work.
pub(crate) enum FileDrag {
    Pressed {
        at: (i32, i32),
        row: usize,
        /// What the row was, so a reload or a new folder can't redirect the press.
        dir: PathBuf,
        name: Vec<u8>,
        /// The press landed on a row in a multi-selection. If this doesn't become a drag,
        /// the release narrows the selection to that row, as the press normally would.
        narrow: bool,
        /// The press was beside the row's name, so a drag from here draws a box instead. This is
        /// what was selected, and where in the whole list the press was, as the list can scroll.
        band: Option<(SavedSelection, f64)>,
    },
    Active(ActiveDrag),
    Band(Band),
}

/// The selection as it was before a press, to build on or go back to.
pub(crate) struct SavedSelection {
    selected: Vec<u64>,
    count: usize,
    cursor: usize,
    anchor: usize,
    shown: bool,
    /// Ctrl or Shift was held, so what a box touches adds to this.
    add: bool,
}

/// A box being dragged over the rows to select them.
pub(crate) struct Band {
    at: (i32, i32),
    /// Still just a press, until the pointer has moved far enough.
    pub(crate) active: bool,
    /// Where it started, measured down the whole list so that it stays put when that scrolls.
    start_y: f64,
    saved: SavedSelection,
    /// The rows it touches, first and last.
    range: Option<(usize, usize)>,
    /// What's on screen, in the list.
    pub(crate) rect: Rect,
    /// When to scroll next, with the pointer past the end of a list that has further to go.
    scroll_at: Option<Instant>,
}

const BAND_SCROLL_EVERY: Duration = Duration::from_millis(16);
/// How near the sidebar's top or bottom a drag has to be to scroll it, in logical pixels.
const SIDE_SCROLL_EDGE: f64 = 20.0;

pub(crate) struct ActiveDrag {
    pub paths: Vec<PathBuf>,
    /// The folder they're from. Rows and places are judged against the folder showing.
    dir: PathBuf,
    /// Told which folders to look at. Asking a disk can hang, so that happens on a thread,
    /// and until the answer comes, the drop rule copies.
    probe: Sender<PathBuf>,
    id: u64,
    /// The source folder's device and whether its items can be deleted.
    source: Option<(u64, bool)>,
    /// The device of each folder hovered so far. `None` means it couldn't be read.
    devices: HashMap<PathBuf, Option<u64>>,
    pub target: Option<DropTarget>,
    pub label: Rect,
    /// What the pointer carries, drawn like the row it came from.
    pub ghost: DragGhost,
    pub ghost_at: Rect,
    /// The compositor has the drag now, because the pointer left the window.
    wayland: bool,
    /// When that happened. Pointer events can still be on their way for a moment after.
    handed_over: Option<Instant>,
    /// A Wayland drag that has come back over this window.
    inside: bool,
    /// The pointer has really moved since it came back. See `drag_entered`.
    moved_inside: bool,
    accepting: bool,
    /// Everything carried is a folder, which can be pinned. Not from the Trash.
    folders: bool,
}

impl ActiveDrag {
    /// Out over other programs, with nothing of it in this window.
    #[cfg(feature = "bench")]
    pub fn is_out(&self) -> bool {
        self.wayland && !self.inside
    }
}

#[derive(Clone)]
pub(crate) struct DragGhost {
    pub name: Vec<u8>,
    pub kind: Kind,
    pub count: usize,
}

/// A Wayland drag over this window, from another program or window.
pub(crate) struct IncomingDrag {
    files: bool,
    /// It carries a picture, as a browser does. That's saved as a new file, so it can't go to
    /// the Trash, which doesn't light up for it.
    picture: bool,
    pub can_copy: bool,
    pub can_move: bool,
    /// Set when it comes from another Gannet window.
    marker: Option<clipboard::DragMarker>,
    /// Asks a thread for each folder's device. Only for a drag with a marker.
    probe: Option<Sender<PathBuf>>,
    id: u64,
    /// The device of each folder hovered so far. `None` means it couldn't be read.
    devices: HashMap<PathBuf, Option<u64>>,
    /// The pointer has really moved since the drag arrived. See `drag_entered`.
    moved: bool,
    pub target: Option<DropTarget>,
    pub label: Rect,
    accepting: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DropTarget {
    pub hit: Hit,
    pub dest: PathBuf,
    pub(crate) trash: bool,
    /// Where the folders would be pinned, for a drop between pins. `dest` means nothing then.
    pub(crate) pin: Option<Spot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropAction {
    Move,
    Copy,
    Link,
    Trash,
    Pin,
}

#[derive(Clone, Debug, PartialEq, Eq, Copy)]
pub enum Action {
    Open,
    /// Opens the files selected with an app picked from a list.
    OpenWith,
    Preview,
    ToggleHidden,
    SortBy(SortKey),
    Reload,
    NewWindow,
    Cut,
    Copy,
    Paste,
    Rename,
    Trash,
    DeleteForGood,
    NewFolder,
    Undo,
    Redo,
    Restore,
    EmptyTrash,
    /// Goes to the folder a recent file is in, with it selected.
    ShowInFolder,
    /// Makes the one picture selected the desktop background.
    SetBackground,
    /// Unpacks the archives selected, each into a folder beside it.
    Extract,
    Compress,
    /// Opens the person's terminal in the folder selected, or the one on screen.
    OpenTerminal,
    /// For the pin whose menu it is.
    OpenPin,
    Unpin,
    /// For the drive whose menu it is.
    OpenDrive,
    Unmount,
    Eject,
    FormatDrive,
    /// For the network share whose menu it is.
    OpenShare,
    Disconnect,
    /// In a chooser, shows the files of the filter at this place in its list.
    ChooseFilter(usize),
    NewTab,
    ReopenTab,
    /// Opens the folders selected in tabs behind this one.
    OpenInTab,
    /// For the place whose menu it is.
    PlaceInTab,
    /// For the tab whose menu it is.
    TabLeft,
    TabRight,
    CloseTab,
    CloseOtherTabs,
    /// Opens "Sort by"'s submenu beside the item, rather than closing the menu.
    SortMenu,
    /// A line between two groups of a menu's items, which does nothing.
    Separator,
}

pub struct MenuItem {
    pub label: &'static str,
    pub keys: &'static str,
    pub action: Action,
    pub enabled: bool,
}

impl MenuItem {
    /// The hairline between two groups of a menu's items. It can't be picked or pressed.
    pub const SEPARATOR: MenuItem = MenuItem { label: "", keys: "", action: Action::Separator, enabled: false };

    pub fn is_separator(&self) -> bool {
        self.action == Action::Separator
    }
}

pub struct Menu {
    pub items: Vec<MenuItem>,
    pub x: i32,
    pub y: i32,
    pub at: usize,
    /// How far a menu taller than the window is scrolled, in device pixels. It's held to what
    /// the menu can scroll where it's used ([`App::menu_scroll`]), so a resize can't strand it.
    pub scroll: i32,
    /// Its width, as a size token at scale 1: menus are `MENU_WIDTH`, "Sort by"'s submenu
    /// `SUBMENU_WIDTH`.
    pub width: f32,
    /// The submenu open beside it, if one is: "Sort by"'s. Its place follows the item it's
    /// opened from ([`App::place_submenu`]).
    pub sub: Option<Box<Menu>>,
}

impl Menu {
    /// A menu at a point, with nothing picked, as the pointer opens one.
    pub fn new(items: Vec<MenuItem>, x: i32, y: i32) -> Self {
        Menu { items, x, y, at: usize::MAX, scroll: 0, width: size::MENU_WIDTH, sub: None }
    }

    /// Which of its items are separators, one bit each, for [`Scroller`]. Only the first 64
    /// can be: no menu has a separator past that.
    pub fn separators(&self) -> u64 {
        debug_assert!(!self.items.iter().skip(64).any(MenuItem::is_separator), "a separator past a menu's 64th item");
        self.items.iter().take(64).enumerate().filter(|(_, i)| i.is_separator()).fold(0, |m, (i, _)| m | 1 << i)
    }
}

/// A column of rows in a view that can be shorter than all of them: a menu, or the path's
/// suggestions. Rows are one height, but for a menu's separators, which are shorter. Taller
/// than its view, it scrolls, with a cue at each edge it goes on past that covers the row under
/// it there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scroller {
    /// Where the rows show.
    pub view: Rect,
    pub row: i32,
    pub n: usize,
    /// How far it's scrolled, in device pixels, held to how far it can be.
    pub scroll: i32,
    /// A cue's height.
    pub cue: i32,
    /// Which rows are separators, a bit each for the first 64, and how tall one is.
    pub seps: u64,
    pub sep: i32,
}

impl Scroller {
    pub fn new(view: Rect, row: i32, n: usize, scroll: i32, cue: i32) -> Self {
        Self::grouped(view, row, n, scroll, cue, 0, 0)
    }

    /// One with separators: `seps` has a bit for each row that's one, and `sep` is how tall.
    pub fn grouped(view: Rect, row: i32, n: usize, scroll: i32, cue: i32, seps: u64, sep: i32) -> Self {
        let seps = if n < 64 { seps & ((1u64 << n) - 1) } else { seps };
        let mut s = Scroller { view, row: row.max(1), n, scroll: 0, cue, seps, sep: sep.max(1) };
        s.scroll = scroll.clamp(0, s.most());
        s
    }

    /// Whether row `i` is a separator.
    pub fn is_sep(&self, i: usize) -> bool {
        i < 64 && self.seps >> i & 1 == 1
    }

    /// How far down its rows row `i` starts, unscrolled.
    fn top(&self, i: usize) -> i32 {
        let k = (self.seps & if i >= 64 { u64::MAX } else { (1u64 << i) - 1 }).count_ones() as i32;
        (i as i32 - k) * self.row + k * self.sep
    }

    /// How tall row `i` is.
    fn height(&self, i: usize) -> i32 {
        if self.is_sep(i) { self.sep } else { self.row }
    }

    /// How tall all its rows are.
    pub fn total(&self) -> i32 {
        self.top(self.n)
    }

    /// How far it can scroll: none when every row shows.
    pub fn most(&self) -> i32 {
        (self.total() - self.view.h).max(0)
    }

    /// Where row `i` is, across the view's width: above or below it when scrolled out of it.
    pub fn item(&self, i: usize) -> Rect {
        Rect::new(self.view.x, self.view.y + self.top(i) - self.scroll, self.view.w, self.height(i))
    }

    /// The cues showing, above and below.
    pub fn cues(&self) -> (Option<Rect>, Option<Rect>) {
        let v = self.view;
        ((self.scroll > 0).then(|| Rect::new(v.x, v.y, v.w, self.cue)), (self.scroll < self.most()).then(|| Rect::new(v.x, v.bottom() - self.cue, v.w, self.cue)))
    }

    /// Whether any of row `i` shows, clear of the cues.
    pub fn shows(&self, i: usize) -> bool {
        let (above, below) = self.cues();
        let (top, bottom) = (above.map_or(self.view.y, |c| c.bottom()), below.map_or(self.view.bottom(), |c| c.y));
        let r = self.item(i);
        i < self.n && r.y < bottom && r.bottom() > top
    }

    /// The row at a point, if one shows there and isn't under a cue. A separator isn't one.
    pub fn at(&self, x: i32, y: i32) -> Option<usize> {
        let (above, below) = self.cues();
        if !self.view.contains(x, y) || above.is_some_and(|c| c.contains(x, y)) || below.is_some_and(|c| c.contains(x, y)) {
            return None;
        }
        let down = y - self.view.y + self.scroll;
        let i = if self.seps == 0 { (down / self.row) as usize } else { (0..self.n).find(|&i| down < self.top(i + 1)).unwrap_or(self.n) };
        (i < self.n && !self.is_sep(i)).then_some(i)
    }

    /// The scroll that shows row `i` whole, clear of the cues, moving as little as it can. The
    /// first row shows with no cue above it, and the last with none below.
    pub fn reveal(&self, i: usize) -> i32 {
        if i >= self.n {
            return self.scroll;
        }
        let top = self.top(i) - if i > 0 { self.cue } else { 0 };
        let bottom = self.top(i) + self.height(i) + if i < self.n - 1 { self.cue } else { 0 } - self.view.h;
        (if self.scroll > top { top } else if self.scroll < bottom { bottom } else { self.scroll }).clamp(0, self.most())
    }

    /// The scroll after the wheel moves it: three rows a line, as the list scrolls.
    pub fn wheel(&self, lines: f64, pixels: f64, scale: f64) -> i32 {
        ((self.scroll as f64 + lines * 3.0 * self.row as f64 + pixels * scale).round() as i32).clamp(0, self.most())
    }
}

/// Which text field has the keyboard, if any.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    None,
    Path(Field),
    Filter(Field),
    Rename { initial: String, name: Vec<u8>, path: PathBuf, field: Field },
    NewFolder(Field),
}

/// Where the field with the keyboard is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldIn {
    /// The path, filter, rename or new folder field.
    Window,
    Chooser,
    RenameMany,
    Server,
    Format,
    Unlock,
}

pub struct Layout {
    pub toolbar: Rect,
    /// The Trash's own strip under the toolbar, with its count and Empty Trash. Empty elsewhere.
    pub trash_bar: Rect,
    /// Over the list, with no height until there are two tabs.
    pub tab_bar: Rect,
    pub sidebar: Rect,
    pub header: Rect,
    pub list: Rect,
    pub notices: Rect,
    pub status: Rect,
    /// The preview pane, down the right of the list. Empty while it isn't showing.
    pub pane: Rect,
    pub row_h: i32,
    pub col_size: i32,
    pub col_date: i32,
}

pub struct App {
    pub hub: Hub,
    pub colors: Colors,
    pub theme_source: Source,
    pub text: Text,
    pub icons: Icons,
    pub w: i32,
    pub h: i32,
    pub scale: f64,
    /// Every row, button and menu item is at least [`TARGET`] each way, as the settings file
    /// can ask. See [`App::target`].
    pub large_targets: bool,
    pub dirty: Rect,
    /// The list, and the status bar under it, have moved or changed. Most of a wide list is the
    /// blank between its columns, so what to draw again is worked out from `list_drawn`.
    pub(crate) list_dirty: bool,
    pub(crate) list_drawn: Option<crate::paint::ListInk>,
    pub cmds: Vec<Cmd>,

    pub dir: PathBuf,
    pub listing: Option<Arc<Listing>>,
    pub sorted: Arc<Vec<u32>>,
    pub rows: Vec<u32>,
    pub sort: SortSpec,
    /// The order each folder was last sorted in.
    pub folder_sorts: FolderSorts,
    pub show_hidden: bool,
    pub filter: String,
    /// The filter reaches into the folders below as well, as a search.
    pub search_below: bool,
    pub loading: bool,
    pub load_error: Option<String>,
    /// The folder showing was deleted or moved away while it showed.
    pub gone: Option<Gone>,
    /// How many times that's been said, and what was, so a screen reader hears it once each time.
    pub gone_said: (u64, String),
    /// The folder being gone back or forward to, and when it last showed.
    pub(crate) shown_before: Option<(PathBuf, i64)>,
    /// When each folder read lately last showed, so one gone back to that's gone since says so,
    /// and is found in the Trash only among items trashed after it showed. The newest last.
    seen: Vec<(PathBuf, i64)>,
    /// How many looks in the Trash for a folder gone have started, so a late answer is dropped.
    gone_looks: u64,
    /// A look at whether the folder showing is still the one at its path is under way.
    checking: Arc<AtomicBool>,
    load: Option<LoadHandle>,
    load_gen: u64,
    derive_gen: u64,
    derive_cancel: Arc<AtomicBool>,
    req_hidden: bool,
    req_filter: String,
    /// What the load under way searches for, if it's a search.
    req_search: Option<String>,
    stater: Option<Stater>,
    stats_range: (usize, usize),
    pub(crate) pending_cursor: Option<Vec<u8>>,
    pub hold_paint: Option<Instant>,
    pub reload_at: Option<Instant>,
    load_started: Instant,
    last_load_cost: Duration,

    pub cursor: usize,
    pub cursor_shown: bool,
    /// The place the keyboard is on while the sidebar has it, which F6 gives it: its index then,
    /// and what it is (`place_identity`). Read through `side_focus`, as places can come and go
    /// while it's there.
    side_cursor: Option<(usize, String)>,
    pub(crate) anchor: usize,
    selected: Vec<u64>,
    pub sel_count: usize,
    pub scroll: f64,
    /// How far the sidebar is scrolled, when its places don't fit.
    pub side_scroll: f64,
    /// When a drag held near the sidebar's top or bottom edge scrolls it next.
    side_scroll_at: Option<Instant>,

    pub history: History,
    pub(crate) tabs: crate::tabs::Tabs,
    /// What to put back in the tab just brought to the front, once its folder's rows are there.
    pub(crate) tab_view: Option<crate::tabs::View>,
    cache: Vec<Cached>,
    pub places: Vec<Place>,
    /// The places that aren't disks, which stay as they are when drives come and go.
    pub(crate) standard_places: Vec<Place>,
    /// Where the system bus is, for udisks2. `None` until drives are being watched.
    pub system_bus: Option<String>,
    /// Where the session bus is, for the desktop portal. `None` until it's being watched.
    pub session_bus: Option<String>,
    /// Whether the desktop portal can set the background, which "Set as background" needs.
    pub can_set_background: bool,
    /// How to open a terminal, where `xdg-terminal-exec` is installed.
    pub terminal: Option<gannet_core::terminal::Terminal>,
    /// The drives udisks2 reported last.
    pub volumes: Vec<Volume>,
    /// The drive a sidebar menu is open for.
    drive_menu: Option<Volume>,
    /// The network shares GVfs reported last.
    pub shares: Vec<Share>,
    /// The share a sidebar menu is open for.
    share_menu: Option<Share>,
    /// The shares being disconnected, by their folder.
    pub shares_busy: Vec<PathBuf>,
    /// Where the session bus is, for GVfs. `None` until shares are being followed.
    pub network_bus: Option<String>,
    /// Where the recent servers are kept, `$XDG_STATE_HOME/gannet/servers`.
    pub servers_file: Option<PathBuf>,
    /// The recent servers, read as the path bar opens.
    recent_servers: Vec<String>,
    /// The recent servers or folders offered under the path bar for what's typed in it.
    pub suggest: Option<Suggest>,
    /// How far the suggestions are scrolled, in device pixels, when they're taller than the
    /// window: back to the top whenever what's offered changes.
    pub suggest_scroll: i32,
    /// The folders in the parent typed in the path bar, once listed. Only the last parent's are
    /// kept, and only while the path bar is open.
    path_folders: Option<Box<Folders>>,
    /// The parent whose folders the path bar wants now.
    path_wanted: Option<PathBuf>,
    /// Whether a parent's folders are being listed. One at a time: the parent wanted when it's
    /// done is listed then.
    path_listing: bool,
    /// What was in the path bar when Escape closed its suggestions. They stay closed until it
    /// changes.
    suggest_closed: Option<String>,
    /// What was in the path bar when Tab was pressed before its parent had been listed, to
    /// complete once it has, if it's still what's there.
    tab_pending: Option<String>,
    /// The connection under way, by its number, and the server.
    pub connecting: Option<(u64, Address)>,
    next_connect: u64,
    /// A connection whose question was cancelled, which needn't say it didn't connect.
    connect_cancelled: Option<u64>,
    /// The notice saying a connection is under way, taken away when it's done.
    connect_note: Option<String>,
    /// The connection a password was last asked for, so asking again says the last one wasn't
    /// accepted.
    asked_password: Option<(u64, String)>,
    /// Where GVfs puts its shares' folders, `$XDG_RUNTIME_DIR/gvfs`. Files there are fetched over
    /// the network, so they get no thumbnails.
    pub gvfs_root: Option<PathBuf>,
    /// GTK's bookmarks file, where pins are kept. `None` in a window with no sidebar to pin to.
    pub bookmarks: Option<PathBuf>,
    /// The pinned folders, in order. They follow the standard places in the sidebar.
    pins: Vec<Place>,
    /// The pin a sidebar menu is open for, by its folder.
    pin_menu: Option<PathBuf>,
    pub(crate) pin_drag: Option<PinDrag>,
    /// The drive whose eject button was pressed, by its block. Ejecting can't be taken back, so
    /// it happens on the release, and only if the pointer is still on that drive's button: the
    /// sidebar can change in between, putting another drive in that row.
    eject_pressed: Option<String>,
    /// Drives with something under way, so a second click doesn't start it again.
    pub drives_busy: Vec<String>,
    /// A drive looked at to format while another dialog was open: its dialog opens once that's
    /// answered, if the drive's still there.
    pending_format: Option<FormatTarget>,
    /// The drive being opened, and the folder the window was on then. The window only goes to
    /// the drive if it's still there, as the user may have gone elsewhere meanwhile.
    opening: Option<(String, PathBuf)>,
    pub edit: Edit,
    pub menu: Option<Menu>,
    pub notices: Vec<String>,
    /// Notices that only tell, rather than say something went wrong, by their text: drawn
    /// without the red, and read out politely. Only `note` posts these texts, and no failure
    /// says the same, so the text is enough to know one by.
    pub info_notices: Vec<String>,
    /// How many notices have been posted, so a screen reader can tell which are new.
    pub notices_posted: u64,
    /// How many times a name typed in the rename or new folder field has been refused, and why
    /// the last was, so a screen reader hears each refusal, even one the same as the last.
    pub name_refused: (u64, String),
    /// The last few jobs to end, each with whether it did all it was asked: not stopped, and
    /// without errors. A screen reader announces only those as finished.
    pub jobs_ended: Vec<(u64, bool)>,

    pub engine: Engine,
    pub trash_dir: PathBuf,
    /// The shared list of recently used files, `$XDG_DATA_HOME/recently-used.xbel`, which is
    /// also the Recent view's place in history and the sidebar.
    recent_file: PathBuf,
    pub jobs: Vec<JobView>,
    pub dialog: Option<Dialog>,
    pending_questions: Vec<Asked>,
    pub undo: Vec<Undo>,
    /// What undo reversed, newest last. Anything new clears it.
    pub redo: Vec<Undo>,
    pending_select: Vec<Vec<u8>>,
    /// The selection's trash or delete, until its items have left the list.
    removing: Option<Removing>,
    /// A new folder's name, and its job, from Enter until the folder is in the list. Its row
    /// stays above the first file meanwhile, so the files don't move up and back.
    pub(crate) landing: Option<(String, u64)>,
    /// Goes up whenever the user changes the selection, so a finishing job can tell.
    pub(crate) selection_epoch: u64,
    /// Counts the changes started, each of which clears redo.
    change_epoch: u64,
    /// Which field is open: each one opened or closed, and each rename or new folder, is a new
    /// one, so a late paste or screen reader request about an earlier one is dropped.
    edit_gen: u64,
    /// What an input method is composing in the field with the keyboard, and which field that is.
    pub(crate) composing: Option<(Composing, FieldId)>,
    /// How many times a click has settled what was being composed, which starts the input
    /// method afresh in the same field.
    settled: u64,
    /// Which field has the keyboard, for the frame being painted, as painting a dialog takes it
    /// out of the window.
    pub(crate) typing_drawn: Option<(FieldIn, u8, bool)>,
    pub(crate) typing_drawn_id: Option<FieldId>,
    /// Where the caret of the field with the keyboard was last drawn, and which field that was.
    pub(crate) caret_drawn: Option<(FieldId, Rect)>,
    paste_in_flight: bool,
    /// When an unasked-for dialog appeared. Input right after that was meant for
    /// whatever was there before, so it doesn't answer the dialog.
    dialog_guard: Option<Instant>,
    /// What a pending cut will move, for dimming those rows.
    /// Shared with the screen reader's snapshot, which says "cut" on these rows.
    pub cut_paths: Arc<Vec<PathBuf>>,
    quit_when_idle: bool,

    type_ahead: String,
    type_ahead_at: Instant,
    pub pointer: (i32, i32),
    pub hover: Hit,
    pub tips: crate::tooltip::Tips,
    last_click: Option<(Instant, Vec<u8>)>,
    /// A scroll bar's thumb being dragged, and where in it the pointer holds it.
    drag_scroll: Option<(Pane, i32)>,
    pub(crate) file_drag: Option<FileDrag>,
    pub(crate) incoming: Option<IncomingDrag>,
    /// The job whose result decides how a drop is answered, and whether the list was all local.
    drop_job: Option<(u64, bool)>,
    /// The cursor last asked for, so the same one isn't asked for again.
    pointer_cursor: Cursor,
    next_drag: u64,
    pub mods_now: Mods,
    /// Whether this window has the keyboard, so `mods_now` is worth believing during a drag
    /// from another window. Many compositors keep the keyboard from a window during one.
    pub(crate) has_keyboard: bool,
    pub watch: Option<Arc<Watch>>,
    /// The watches on folders whose items are counted, which the window polls.
    pub counts: Option<Arc<gannet_core::counts::Watches>>,
    /// When the soonest folder that changed is counted again.
    recount_at: Option<Instant>,
    /// Folders that changed, by row, and when each is counted again: a moment after its first
    /// change, so a burst of them is one count.
    recount_due: HashMap<u32, Instant>,
    /// When each folder was last counted again, and how long it waited: one that keeps
    /// changing waits twice as long each time, up to `RECOUNT_MAX_WAIT`.
    recounted: HashMap<u32, (Instant, Duration)>,
    /// A re-sort is on its way, so a lighter request mustn't replace it.
    resort_pending: bool,
    /// Whether hidden files showed when `sorted` was sorted, as a sort by size goes by them.
    sorted_hidden: bool,
    /// How wide the rename field was last drawn, narrower than a name's room when the row's
    /// count is wide, so clicks and the screen reader find it where it is.
    pub(crate) rename_room: Option<i32>,
    /// A change arrived during a load, so another load follows it.
    reload_after_load: bool,
    stater_gen: u64,
    /// The folder named on the command line might be a file. We only learn that by trying.
    first_load: bool,
    pub slow_read: Option<Duration>,
    /// Test seam: the mount table the Trash view looks for other disks' Trash folders in.
    pub trash_mounts: Option<Vec<Mount>>,

    pub preview: Option<Preview>,
    pub(crate) preview_gen: u64,
    /// This app is the preview window rather than a file manager.
    pub viewer: bool,
    /// The order was given, by the list or by `--sort`, so going to a folder doesn't look up the
    /// one saved for it.
    pub fixed_sort: bool,
    /// The file the other side last heard about. In the list, `Some` while a preview window is
    /// open.
    pub previewer: Option<PathBuf>,
    /// In the list: where its cursor was when it last told the window, or followed it. Only
    /// the cursor moving from there is news; the window showing something the list doesn't
    /// have, like a file its filter hides, isn't.
    pub(crate) previewer_cursor: Option<PathBuf>,
    pub(crate) previewer_gen: u64,
    /// The file-type database, for saying what any file is.
    pub kinds: Arc<preview::Kinds>,
    /// The fonts text and Markdown are set in, once the preview has shown some.
    pub doc_fonts: Option<crate::docview::Fonts>,
    /// A dialog's title: the bold of the interface's font, bigger. Made when the first dialog is
    /// drawn. See [`App::title_text`].
    pub title_text: Option<Text>,
    /// The bold fontconfig named while this window is open, for titles made from now on, and
    /// whether it's been asked: once a window, when the first title is made.
    title_bold: Option<(PathBuf, u32)>,
    title_bold_asked: bool,
    /// Where other programs keep thumbnails.
    pub cache_home: Option<PathBuf>,
    pub slow_preview: Option<Duration>,
    /// The preview window's pictures either side of the one showing.
    pub ahead: crate::preview::ReadAhead,
    /// The preview pane beside the list.
    pub pane: crate::preview::pane::PaneView,
    pub(crate) key_is_repeat: bool,
    /// Set when this window is an Open or Save dialog for another program.
    pub chooser: Option<crate::chooser::Chooser>,
    /// The thumbnails shown in place of pictures' and videos' icons. `None` in the preview
    /// window, which has no list to show them in.
    pub thumbs: Option<crate::thumbs::Thumbs>,
}

struct Cached {
    listing: Arc<Listing>,
    sorted: Arc<Vec<u32>>,
    sort: SortSpec,
    /// Whether hidden files showed when it was sorted, which a sort by size goes by.
    hidden: bool,
}

/// The folder showing, gone: deleted, or moved away, perhaps to a Trash. The window stays on
/// it, saying so, with a way on. The load that found it gone watches `above` instead, and the
/// next load, here or anywhere else, replaces that watch.
pub struct Gone {
    pub dir: PathBuf,
    /// The nearest folder up the path that's still there, which Go to opens.
    pub above: PathBuf,
    /// Where it is in a Trash, which Restore moves it back from.
    pub trashed: Option<trash::Trashed>,
    /// Whether the Trash has answered yet. The message and Go to show, and are said, at once;
    /// the answer can change the message to the Trash's and add Restore, said again then.
    pub looked: bool,
    /// The button with the keyboard, if one has it.
    pub focus: Option<GoneButton>,
    /// The folder, still held open from when it showed, which says where it is now. None for one
    /// gone before it was gone back to, which is looked for in the Trash by where it was.
    folder: Option<Arc<std::fs::File>>,
    /// When it last showed, for one gone back to.
    since: Option<i64>,
    /// The job moving it back from the Trash, while there is one.
    restoring: Option<u64>,
    /// Which look in the Trash is the latest, so an older answer arriving late is dropped.
    looking: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoneButton {
    Restore,
    GoTo,
}

const FULL: Rect = Rect::new(0, 0, i32::MAX / 2, i32::MAX / 2);

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(hub: Hub, engine: Engine, trash_dir: PathBuf, colors: Colors, theme_source: Source, text: Text, places: Vec<Place>, dir: PathBuf, w: i32, h: i32, scale: f64) -> Self {
        Self {
            hub,
            colors,
            theme_source,
            text,
            icons: Icons::default(),
            w,
            h,
            scale,
            large_targets: false,
            dirty: FULL,
            list_dirty: false,
            list_drawn: None,
            cmds: Vec::new(),
            dir,
            listing: None,
            sorted: Arc::new(Vec::new()),
            rows: Vec::new(),
            sort: SortSpec::default(),
            folder_sorts: FolderSorts::in_memory(),
            show_hidden: false,
            filter: String::new(),
            search_below: false,
            loading: false,
            load_error: None,
            gone: None,
            gone_said: (0, String::new()),
            shown_before: None,
            seen: Vec::new(),
            gone_looks: 0,
            checking: Arc::new(AtomicBool::new(false)),
            load: None,
            load_gen: 0,
            derive_gen: 0,
            derive_cancel: Arc::new(AtomicBool::new(false)),
            req_hidden: false,
            req_filter: String::new(),
            req_search: None,
            stater: None,
            stats_range: (0, 0),
            pending_cursor: None,
            hold_paint: None,
            reload_at: None,
            load_started: Instant::now(),
            last_load_cost: Duration::ZERO,
            cursor: 0,
            cursor_shown: false,
            side_cursor: None,
            anchor: 0,
            selected: Vec::new(),
            sel_count: 0,
            scroll: 0.0,
            side_scroll: 0.0,
            side_scroll_at: None,
            history: History::default(),
            tabs: Default::default(),
            tab_view: None,
            cache: Vec::new(),
            standard_places: places.iter().filter(|p| !matches!(p.kind, PlaceKind::Disk | PlaceKind::Network | PlaceKind::Connect)).cloned().collect(),
            places,
            system_bus: None,
            session_bus: None,
            can_set_background: false,
            terminal: None,
            volumes: Vec::new(),
            drive_menu: None,
            shares: Vec::new(),
            share_menu: None,
            shares_busy: Vec::new(),
            network_bus: None,
            servers_file: None,
            recent_servers: Vec::new(),
            suggest: None,
            suggest_scroll: 0,
            path_folders: None,
            path_wanted: None,
            path_listing: false,
            suggest_closed: None,
            tab_pending: None,
            connecting: None,
            next_connect: 1,
            connect_cancelled: None,
            connect_note: None,
            asked_password: None,
            gvfs_root: None,
            bookmarks: None,
            pins: Vec::new(),
            pin_menu: None,
            pin_drag: None,
            eject_pressed: None,
            drives_busy: Vec::new(),
            pending_format: None,
            opening: None,
            edit: Edit::None,
            menu: None,
            notices: Vec::new(),
            info_notices: Vec::new(),
            notices_posted: 0,
            name_refused: (0, String::new()),
            jobs_ended: Vec::new(),
            engine,
            recent_file: trash_dir.parent().and_then(Path::parent).map_or_else(PathBuf::new, |d| d.join(gannet_core::recent::FILE)),
            trash_dir,
            jobs: Vec::new(),
            dialog: None,
            pending_questions: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            pending_select: Vec::new(),
            removing: None,
            landing: None,
            selection_epoch: 0,
            change_epoch: 0,
            edit_gen: 0,
            composing: None,
            settled: 0,
            typing_drawn: None,
            typing_drawn_id: None,
            caret_drawn: None,
            paste_in_flight: false,
            dialog_guard: None,
            cut_paths: Arc::default(),
            quit_when_idle: false,
            type_ahead: String::new(),
            type_ahead_at: Instant::now(),
            pointer: (-1, -1),
            hover: Hit::None,
            tips: Default::default(),
            last_click: None,
            drag_scroll: None,
            file_drag: None,
            incoming: None,
            drop_job: None,
            pointer_cursor: Cursor::Default,
            next_drag: 0,
            mods_now: Mods::default(),
            has_keyboard: false,
            watch: None,
            counts: None,
            recount_at: None,
            recount_due: HashMap::new(),
            recounted: HashMap::new(),
            resort_pending: false,
            sorted_hidden: false,
            rename_room: None,
            reload_after_load: false,
            stater_gen: 0,
            first_load: true,
            slow_read: None,
            trash_mounts: None,
            preview: None,
            pane: Default::default(),
            preview_gen: 0,
            viewer: false,
            fixed_sort: false,
            previewer: None,
            previewer_cursor: None,
            previewer_gen: 0,
            kinds: Arc::new(preview::Kinds::default()),
            doc_fonts: None,
            title_text: None,
            title_bold: None,
            title_bold_asked: false,
            cache_home: None,
            slow_preview: None,
            ahead: Default::default(),
            key_is_repeat: false,
            chooser: None,
            thumbs: None,
        }
    }

    /// `v` logical pixels in device pixels. Takes the design tokens' `f32`s as they are.
    pub fn px(&self, v: impl Into<f64>) -> i32 {
        (v.into() * self.scale).round() as i32
    }

    /// The size of something pressed, `v` unscaled pixels as `px` gives it, or at least
    /// [`TARGET`] with larger targets on. Only targets use this: text and icons keep their size,
    /// and sit in the middle of the room they get.
    pub fn target(&self, v: impl Into<f64>) -> i32 {
        let v = v.into();
        self.px(if self.large_targets { v.max(TARGET.into()) } else { v })
    }

    /// Turns larger targets on or off, as the settings file says. The rows grow or shrink
    /// around the one at the top, which stays there.
    pub fn set_large_targets(&mut self, on: bool) {
        if on == self.large_targets {
            return;
        }
        let (row, place) = (self.layout().row_h.max(1) as f64, self.place_h().max(1) as f64);
        self.large_targets = on;
        self.scroll *= self.layout().row_h as f64 / row;
        self.side_scroll *= self.place_h() as f64 / place;
        self.clamp_scroll();
        self.clamp_side_scroll();
        // More or fewer rows show, so the sizes and dates wanted are different.
        self.stats_range = (0, 0);
        self.request_stats();
        let (x, y) = self.pointer;
        if x >= 0 && self.file_drag.is_none() && self.pin_drag.is_none() {
            let h = self.hit(x, y);
            self.set_hover(h);
        }
        self.invalidate_all();
    }

    /// This is the preview window, showing something.
    pub(crate) fn viewing(&self) -> bool {
        self.viewer && self.preview.is_some()
    }

    /// What a row's Size column says: nothing while the pane has taken that column's place
    /// (`cols.sizes`).
    pub(crate) fn size_text(&self, cols: &crate::paint::NameColumns, l: &Listing, id: u32) -> String {
        if cols.sizes { crate::format::size_cell(l, id, self.show_hidden) } else { String::new() }
    }

    pub fn invalidate(&mut self, r: Rect) {
        self.dirty = self.dirty.union(r);
    }

    pub fn invalidate_all(&mut self) {
        self.dirty = FULL;
    }

    pub fn resized(&mut self, w: i32, h: i32, scale: f64) {
        let rescale = (scale - self.scale).abs() > f64::EPSILON;
        self.hide_tip();
        self.w = w;
        self.h = h;
        if rescale && self.scale > 0.0 {
            self.scroll *= scale / self.scale;
            self.side_scroll *= scale / self.scale;
            let by = scale / self.scale;
            if let Some(m) = self.menu.as_mut() {
                m.scroll = (m.scroll as f64 * by).round() as i32;
            }
            self.suggest_scroll = (self.suggest_scroll as f64 * by).round() as i32;
            if let Some(Dialog::Format(a)) = self.dialog.as_mut() {
                a.scroll = (a.scroll as f64 * by).round() as i32;
            }
        }
        self.scale = scale;
        self.text.set_size(crate::text::UI_PX * scale as f32, crate::text::UI_HINTED && scale < 1.5);
        if let Some(fonts) = self.doc_fonts.as_mut() {
            fonts.set_scale(scale);
        }
        self.clamp_scroll();
        self.clamp_side_scroll();
        self.tab_reveal();
        // A menu or the suggestions keep the item picked in view, at the new size.
        self.menu_reveal();
        self.suggest_reveal();
        self.format_reveal();
        self.stats_range = (0, 0);
        self.request_stats();
        self.preview_rescale();
        self.invalidate_all();
    }

    pub fn layout(&self) -> Layout {
        let (w, h) = (self.w, self.h);
        let bar = self.px(size::TOOLBAR);
        // A chooser's bar holds a name field and buttons, with room around them.
        let status = if self.chooser.is_some() { self.px(size::CHOOSER_BAR) - self.px(size::BAR_CONTROL) + self.target(size::BUTTON_HEIGHT) } else { self.px(size::STATUS_BAR) };
        let side = self.px(size::SIDEBAR).min(w / 3);
        let header = self.target(size::HEADER);
        let notice_h = self.panel_row_h() * self.panel_rows() as i32;
        let pane = self.pane_width(w - side);
        let list_w = w - side - pane;
        let tab_bar = Rect::new(side, bar, w - side, self.tab_bar_h());
        let strip = if self.trash_bar_shows() { self.px(size::TRASH_BAR) } else { 0 };
        let trash_bar = Rect::new(side, tab_bar.bottom(), w - side, strip);
        let bar = trash_bar.bottom();
        let top = bar + header;
        let bottom = h - status - notice_h;
        Layout {
            toolbar: Rect::new(0, 0, w, tab_bar.y),
            tab_bar,
            trash_bar,
            sidebar: Rect::new(0, tab_bar.y, side, h - tab_bar.y - status),
            header: Rect::new(side, bar, list_w, header),
            list: Rect::new(side, top, list_w, (bottom - top).max(0)),
            notices: Rect::new(side, bottom, list_w, notice_h),
            status: Rect::new(0, h - status, w, status),
            pane: if pane > 0 { Rect::new(w - pane, bar, pane, (h - status - bar).max(0)) } else { Rect::default() },
            row_h: self.target(size::ROW),
            // The pane says both of these, so the list gives them up to it before its names.
            col_size: if pane > 0 && list_w < self.px(size::PANE_SIZE_FROM) { 0 } else { self.px(size::SIZE_COLUMN) },
            col_date: if pane > 0 && list_w < self.px(size::PANE_DATE_FROM) { 0 } else { self.px(size::DATE_COLUMN) },
        }
    }

    /// How many rows the panel above the status bar takes.
    pub fn panel_rows(&self) -> usize {
        self.visible_jobs().count().min(4) + self.notices.len().min(4)
    }

    /// Quick operations never show, so the layout doesn't flicker.
    pub fn visible_jobs(&self) -> impl Iterator<Item = &JobView> {
        self.jobs.iter().filter(|j| j.started.elapsed() >= JOB_SHOW_AFTER)
    }

    /// How tall a row of the panel above the status bar is: a job under way, or a notice.
    pub fn panel_row_h(&self) -> i32 {
        self.target(size::PANEL_ROW)
    }

    /// The button at the right of the panel's row `k`, Stop on a job or Close on a notice:
    /// [`TARGET`] wide and the row's height, with its icon drawn at the right.
    pub fn panel_close_rect(&self, k: usize) -> Rect {
        let (n, row, w) = (self.layout().notices, self.panel_row_h(), self.px(TARGET));
        Rect::new(n.right() - w, n.y + k as i32 * row, w, row)
    }

    /// A copy's progress bar, in row `k` of the panel: it ends short of the Stop button, so no
    /// click on the bar stops the copy.
    pub fn job_bar_rect(&self, k: usize) -> Rect {
        let (stop, h) = (self.panel_close_rect(k), self.px(size::PROGRESS_HEIGHT));
        let w = self.px(size::PROGRESS_WIDTH);
        Rect::new(stop.x - self.px(spacing::SPACE_4) - w, stop.y + (stop.h - h) / 2, w, h)
    }

    // ---- Loading ----

    fn row_capacity(&self) -> usize {
        let l = self.layout();
        (l.list.h / l.row_h.max(1)).max(1) as usize + 2
    }

    /// Goes to a folder as a new step in history.
    pub fn navigate(&mut self, dir: PathBuf, cursor_name: Option<Vec<u8>>) {
        let from = self.current_stop();
        self.history.visit(from);
        self.go(Stop { dir, cursor_name, search: None });
    }

    pub(crate) fn current_stop(&self) -> Stop {
        // With no cursor showing there's nothing to come back to.
        let cursor_name = if self.cursor_shown { self.listing.as_ref().and_then(|l| self.rows.get(self.cursor).map(|&i| l.key(i).into_owned())) } else { None };
        Stop { dir: self.dir.clone(), cursor_name, search: self.search_query() }
    }

    /// Shows a folder now if it's cached, and reads it either way.
    pub fn go(&mut self, stop: Stop) {
        self.show_stop(stop, String::new(), None);
    }

    /// The same, filtered by `filter` unless it's a search, and with what a tab had selected and
    /// in view put back.
    pub(crate) fn show_stop(&mut self, stop: Stop, filter: String, view: Option<crate::tabs::View>) {
        self.rows_changing();
        self.dir = stop.dir;
        // A preview window opened by the list is told the list's order instead.
        if !self.fixed_sort {
            self.sort = self.folder_sorts.for_dir(&self.dir);
        }
        self.pending_cursor = stop.cursor_name;
        // Back to a search searches again.
        self.search_below = stop.search.is_some();
        self.filter = stop.search.unwrap_or(filter);
        self.tab_view = view;
        self.edit = Edit::None;
        self.suggest = None;
        self.forget_path_folders();
        self.edit_gen += 1;
        self.pending_select.clear();
        self.removing = None;
        self.landing = None;
        self.menu = None;
        self.load_error = None;
        self.gone = None;
        self.shown_before = None;
        self.clear_selection();
        self.cursor = 0;
        self.anchor = 0;
        self.cursor_shown = false;
        self.scroll = 0.0;
        self.reload_at = None;
        self.reload_after_load = false;
        self.resort_pending = false;
        self.derive_cancel.store(true, Ordering::Relaxed);
        self.derive_gen += 1;
        // A chooser keeps the title it was asked for.
        if self.chooser.is_none() {
            self.cmds.push(Cmd::Title(self.crumb_label(&self.dir)));
        }
        self.show_folder();
    }

    /// Shows the folder now if it's cached and there's no search, and reads or searches it
    /// either way.
    fn show_folder(&mut self) {
        // The full path picking a search's match put in a Save dialog's name would still save
        // over that file once the folder showing is another: only the name stays. A path the
        // user typed is left alone.
        if let Some(c) = self.chooser.as_mut()
            && let Some(path) = c.match_path.take()
            && c.name.text == path
            && let Some(name) = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned())
        {
            c.name = Field::new(&name);
        }
        match self.cache.iter().position(|c| c.listing.dir == self.dir).filter(|_| self.search_query().is_none()) {
            Some(i) => {
                let c = self.cache.remove(i);
                self.show_cached(c);
            }
            None => {
                self.listing = None;
                self.sorted = Arc::new(Vec::new());
                self.rows.clear();
                self.stater = None;
                self.hold_paint = Some(Instant::now() + HOLD_FOR_LOAD);
            }
        }
        self.start_load();
        self.invalidate_all();
    }

    fn show_cached(&mut self, c: Cached) {
        // Folders sorted by size go by the items that show, so hidden files shown or hidden
        // since it was sorted sort it again.
        let same_sort = c.sort == self.view_sort() && (c.sort.key != SortKey::Size || c.hidden == self.show_hidden);
        self.sorted_hidden = c.hidden;
        self.listing = Some(c.listing.clone());
        self.sorted = c.sorted;
        self.rows = self.choosable(&c.listing, visible_rows(&c.listing, &self.sorted, self.show_hidden, &self.filter));
        self.selected = vec![0; c.listing.len().div_ceil(64)];
        // Its folders weren't watched while it was away: each on screen is watched again, and
        // read again if it changed.
        c.listing.forget_watches();
        self.new_stater(c.listing);
        self.place_pending_cursor(true, false);
        self.restore_tab_view();
        self.request_stats();
        if !same_sort {
            self.rederive(true);
        }
    }

    #[cfg(feature = "bench")]
    pub fn load_elapsed(&self) -> Duration {
        self.load_started.elapsed()
    }

    /// How many times a folder has been read, for the benchmarks.
    #[cfg_attr(not(feature = "bench"), allow(dead_code))]
    pub fn loads(&self) -> u64 {
        self.load_gen
    }

    pub fn reload(&mut self) {
        self.start_load();
        self.invalidate(self.layout().status);
    }

    fn start_load(&mut self) {
        if let Some(h) = self.load.take() {
            h.cancel();
        }
        self.load_gen += 1;
        self.loading = true;
        self.load_started = Instant::now();
        self.req_hidden = self.show_hidden;
        self.req_filter = self.filter.clone();
        self.req_search = self.search_query();
        let row_h = self.layout().row_h.max(1);
        let req = LoadRequest {
            dir: self.dir.clone(),
            generation: self.load_gen,
            sort: self.view_sort(),
            show_hidden: self.show_hidden,
            filter: self.filter.clone(),
            first_row: (self.scroll / row_h as f64) as usize,
            row_count: self.row_capacity(),
            slow_read: self.slow_read,
            slow_stat: None,
            trash: self.is_trash_view().then(|| TrashSpec { home_trash: self.home_trash(), uid: rustix::process::geteuid().as_raw(), mounts: self.trash_mounts.clone(), disks_give_up: DISKS_GIVE_UP }),
            recent: self.is_recent_view(),
            search: self.req_search.clone(),
            // Reading the folder again starts from the counts it has, so only folders that
            // changed are read again.
            prior: self.listing.clone().filter(|l| l.dir == self.dir && l.search().is_none() && self.req_search.is_none()).map(gannet_core::listing::Prior),
            search_skips_trash: Some((self.home_trash(), rustix::process::geteuid().as_raw())),
        };
        let hub = self.hub.clone();
        self.load = Some(spawn_load_watching(req, self.watch.clone(), move |e| hub.send(Msg::Load(e))));
    }

    /// A change on disk: reload soon, but less often when reloading is expensive.
    pub fn folder_changed(&mut self) {
        if self.loading {
            self.reload_after_load = true;
        } else if self.reload_at.is_none() {
            let wait = (self.last_load_cost * 5).clamp(Duration::from_millis(50), Duration::from_secs(5));
            self.reload_at = Some(Instant::now() + wait);
        }
    }

    pub fn on_timer(&mut self, now: Instant) {
        if self.reload_at.is_some_and(|t| t <= now) {
            self.reload_at = None;
            self.reload();
        }
        if self.hold_paint.is_some_and(|t| t <= now) {
            self.hold_paint = None;
        }
        if self.recount_at.is_some_and(|t| t <= now) {
            let due: Vec<u32> = self.recount_due.iter().filter(|&(_, &t)| t <= now).map(|(&row, _)| row).collect();
            self.recount_due.retain(|_, t| *t > now);
            self.recount_at = self.recount_due.values().min().copied();
            if let Some(l) = &self.listing {
                l.recount(Some(&due));
            }
            self.stats_range = (0, 0);
            self.request_stats();
        }
        self.band_on_timer(now);
        self.side_scroll_on_timer(now);
        self.preview_on_timer(now);
        self.tip_on_timer(now);
        self.tip_follow();
        if self.jobs.iter().any(|j| {
            let due = j.started + JOB_SHOW_AFTER;
            due <= now && due + Duration::from_millis(50) > now
        }) {
            self.clamp_scroll();
            self.invalidate_all();
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        // A running job that hasn't shown yet needs one wake-up, when it's due to.
        let job = self.jobs.iter().map(|j| j.started + JOB_SHOW_AFTER).filter(|&t| t > Instant::now()).min();
        let band = if let Some(FileDrag::Band(b)) = &self.file_drag { b.scroll_at } else { None };
        // A clash takes answers once it has been up a moment. Its buttons look and read the
        // same meanwhile, so the wake-up only ends the guard on time.
        let guard = self.dialog_guard.map(|t| t + DIALOG_GUARD).filter(|&t| t > Instant::now() && self.dialog.is_some());
        [self.reload_at, self.hold_paint, self.recount_at, job, self.preview_deadline(), band, self.side_scroll_at, guard, self.tip_due()].into_iter().flatten().min()
    }

    fn on_loaded(&mut self, l: Loaded) {
        if l.generation != self.load_gen {
            return;
        }
        // A search's results aren't the folder: it could still be gone.
        if l.listing.search().is_none() {
            self.gone = None;
        }
        if l.settled && !l.listing.is_trash() && !l.listing.is_recent() && l.listing.search().is_none() {
            self.seen.retain(|(d, _)| *d != l.listing.dir);
            if self.seen.len() >= 256 {
                self.seen.remove(0);
            }
            self.seen.push((l.listing.dir.clone(), gannet_core::time::now()));
        }
        self.hold_paint = None;
        self.first_load = false;
        // A search of a folder is another view of it, and so is a search for something else.
        let same_dir = self.listing.as_ref().is_some_and(|o| o.dir == l.listing.dir && o.search_query() == l.listing.search_query());
        let old = self.listing.clone();
        // A partial reload of a folder we can already show would make rows and the
        // selection vanish for a moment. The complete listing stays up until the new one is.
        if same_dir && !l.settled && old.as_ref().is_some_and(|o| o.complete) {
            return;
        }
        // Whatever a finished operation wants selected, now that it's in the listing.
        let select = if l.settled { std::mem::take(&mut self.pending_select) } else { Vec::new() };
        if l.settled {
            self.loading = false;
            self.last_load_cost = self.load_started.elapsed();
            if std::mem::take(&mut self.reload_after_load) {
                self.folder_changed();
            }
        }
        self.load_error = l.listing.read_error.clone();
        let name_at = |row: usize, rows: &[u32]| old.as_ref().filter(|_| same_dir).and_then(|o| rows.get(row).map(|&i| o.key(i).into_owned()));
        let picks: Vec<Vec<u8>> = match &old {
            Some(o) if same_dir && self.sel_count > 0 => self.rows.iter().filter(|&&i| self.is_selected(i)).map(|&i| o.key(i).into_owned()).collect(),
            _ => Vec::new(),
        };
        self.rows_changing();
        let was_empty = self.rows.is_empty();
        let (keep_cursor, keep_anchor) = (name_at(self.cursor, &self.rows), name_at(self.anchor, &self.rows));
        self.listing = Some(l.listing.clone());
        self.sorted = Arc::new(l.sorted);
        self.sorted_hidden = self.req_hidden;
        self.rows = self.choosable(&l.listing, l.rows);
        self.selected = vec![0; l.listing.len().div_ceil(64)];
        self.sel_count = 0;
        if !picks.is_empty() {
            let lookup: std::collections::HashMap<std::borrow::Cow<[u8]>, u32> = (0..l.listing.len() as u32).map(|i| (l.listing.key(i), i)).collect();
            for p in &picks {
                if let Some(&i) = lookup.get(p.as_slice()) {
                    self.set_selected(i, true);
                }
            }
        }
        self.new_stater(l.listing.clone());
        // Same folder: everything stays where it was, by name. A cursor that wasn't
        // showing stays hidden, and the view doesn't jump.
        let row_of = |name: &Option<Vec<u8>>, rows: &[u32]| name.as_ref().and_then(|n| rows.iter().position(|&i| *l.listing.key(i) == *n.as_slice()));
        if same_dir {
            let last = self.rows.len().saturating_sub(1);
            self.cursor = row_of(&keep_cursor, &self.rows).unwrap_or(self.cursor.min(last));
            self.anchor = row_of(&keep_anchor, &self.rows).unwrap_or(self.anchor.min(last));
        }
        // A folder that was empty gets the room above its first row for the new folder's name
        // being typed, and the field stays at the top.
        if matches!(self.edit, Edit::NewFolder(_)) && was_empty && !self.rows.is_empty() {
            self.scroll = self.min_scroll_in(Pane::List);
        }
        // A new folder in the list takes its place, and its row above the first file goes.
        // Or once its job is over and the folder's read again, if a filter hides it.
        let landed = |(name, job): &(String, u64)| self.rows.iter().any(|&i| *l.listing.key(i) == *name.as_bytes()) || (l.settled && !self.jobs.iter().any(|j| j.job.id == *job));
        if self.landing.as_ref().is_some_and(landed) {
            self.landing = None;
            self.clamp_scroll();
        }
        self.place_pending_cursor(true, l.settled);
        if l.settled {
            self.restore_tab_view();
        }
        if !select.is_empty() {
            self.clear_selection();
            let first = select.first().cloned();
            let lookup: std::collections::HashMap<std::borrow::Cow<[u8]>, u32> = (0..l.listing.len() as u32).map(|i| (l.listing.key(i), i)).collect();
            for name in &select {
                if let Some(&i) = lookup.get(name.as_slice()) {
                    self.set_selected(i, true);
                }
            }
            if let Some(row) = first.and_then(|n| self.rows.iter().position(|&i| *l.listing.key(i) == *n.as_slice())) {
                self.cursor = row;
                self.anchor = row;
                self.cursor_shown = true;
                self.ensure_visible();
            }
        }
        if self.removing.is_some() && l.settled {
            if same_dir {
                self.settle_removing();
            } else {
                self.removing = None;
            }
        }
        // The entry being renamed is gone, so there's nothing left to rename.
        // In a search it's known by its path, as another match can have its name.
        let renaming_gone = match &self.edit {
            Edit::Rename { path, .. } if l.listing.search().is_some() => !(0..l.listing.len() as u32).any(|i| l.listing.path(i) == *path),
            Edit::Rename { name, .. } => l.listing.find(name).is_none(),
            _ => false,
        };
        if l.settled && renaming_gone {
            self.set_edit(Edit::None);
        }
        // Settings changed while this was loading: it was built for the old ones.
        if l.sort != self.view_sort() {
            self.rederive(true);
        } else if self.req_hidden != self.show_hidden || self.req_filter != self.filter {
            // Folders sorted by size go by the items that show.
            self.rederive(self.req_hidden != self.show_hidden && self.view_sort().key == SortKey::Size);
        }
        self.clamp_scroll();
        if l.settled && l.listing.complete {
            self.remember(l.listing, l.sort);
        }
        self.stats_range = (0, 0);
        self.request_stats();
        self.invalidate_all();
        // The Trash's strip can come or go with a new listing, moving what's under the pointer.
        if self.pointer.0 >= 0 && self.menu.is_none() && self.dialog.is_none() {
            let h = self.hit(self.pointer.0, self.pointer.1);
            self.set_hover(h);
        }
    }

    fn remember(&mut self, listing: Arc<Listing>, sort: SortSpec) {
        // What a search found isn't what's in the folder.
        if !listing.complete || listing.search().is_some() {
            return;
        }
        self.cache.retain(|c| c.listing.dir != listing.dir);
        self.cache.push(Cached { listing, sorted: self.sorted.clone(), sort, hidden: self.sorted_hidden });
        while self.cache.len() > CACHE_ENTRIES || self.cache.iter().map(|c| c.listing.len()).sum::<usize>() > CACHE_TOTAL_ROWS {
            if self.cache.len() <= 1 {
                break;
            }
            self.cache.remove(0);
        }
    }

    fn new_stater(&mut self, listing: Arc<Listing>) {
        let hub = self.hub.clone();
        self.stater_gen += 1;
        let generation = self.stater_gen;
        // A new listing lets go of the last one's watches on counted folders.
        let watch = self.counts.as_ref().map(|w| (w.clone(), w.begin()));
        // Rows are numbered afresh in each listing.
        self.recount_due.clear();
        self.recounted.clear();
        self.recount_at = None;
        self.stater = Stater::counting(listing, watch, move || hub.send(Msg::Stats(generation)));
        self.stats_range = (0, 0);
    }

    /// Puts the cursor on the entry named when we arrived, if any.
    fn place_pending_cursor(&mut self, select: bool, settled: bool) {
        let Some(name) = self.pending_cursor.take() else { return };
        let Some(l) = self.listing.clone() else { return };
        if let Some(row) = self.rows.iter().position(|&i| *l.key(i) == *name.as_slice()) {
            self.cursor = row;
            self.anchor = row;
            self.cursor_shown = true;
            if select && self.sel_count == 0 {
                self.set_selected(self.rows[row], true);
            }
            self.ensure_visible();
        } else {
            let last = self.rows.len().saturating_sub(1);
            self.cursor = self.cursor.min(last);
            self.anchor = self.anchor.min(last);
            // It may just not have been read yet.
            if !settled {
                self.pending_cursor = Some(name);
            }
        }
    }

    /// Recomputes rows after the sort, hidden setting or filter changed. Big folders do
    /// it on a thread, and the old rows stay up until it's done.
    pub fn rederive(&mut self, resort: bool) {
        let Some(l) = self.listing.clone() else { return };
        self.derive_cancel.store(true, Ordering::Relaxed);
        self.derive_cancel = Arc::new(AtomicBool::new(false));
        self.derive_gen += 1;
        let resort = resort || self.resort_pending;
        self.resort_pending = resort;
        if !resort && self.sorted.len() < SYNC_DERIVE_LIMIT {
            let rows = self.choosable(&l, visible_rows(&l, &self.sorted, self.show_hidden, &self.filter));
            self.apply_rows(rows);
            return;
        }
        let (hub, generation, sort, hidden, filter, cancel, sorted) = (self.hub.clone(), self.derive_gen, self.view_sort(), self.show_hidden, self.filter.clone(), self.derive_cancel.clone(), self.sorted.clone());
        let choosing = self.chooser.as_ref().map(|c| c.rows.clone());
        let spawned = std::thread::Builder::new().name("gannet-derive".into()).spawn(move || {
            let sorted = if resort { Arc::new(sort_entries(&l, sort, hidden, &cancel)) } else { sorted };
            let rows = visible_rows(&l, &sorted, hidden, &filter);
            let rows = match &choosing {
                Some(only) => only.keep_rows(&l, rows),
                None => rows,
            };
            if !cancel.load(Ordering::Relaxed) {
                hub.send(Msg::Derived { generation, listing: l, sorted, rows, sort, sorted_hidden: resort.then_some(hidden) });
            }
        });
        if spawned.is_err() {
            self.notice("Couldn't start a thread to sort this folder".into());
            self.invalidate_all();
        }
    }

    fn apply_rows(&mut self, rows: Vec<u32>) {
        if rows != self.rows {
            self.rows_changing();
        }
        let at = self.rows.get(self.cursor).copied();
        self.rows = rows;
        self.cursor = at.and_then(|id| self.rows.iter().position(|&i| i == id)).unwrap_or(0);
        self.anchor = self.cursor;
        self.recount_selection();
        self.clamp_scroll();
        if self.cursor_shown {
            self.ensure_visible();
        }
        self.stats_range = (0, 0);
        self.request_stats();
        self.invalidate_all();
    }

    pub fn on_msg(&mut self, m: Msg) {
        self.handle_msg(m);
        self.preview_sync();
        self.preview_follow();
        self.pane_follow();
        // A reload can move the rows under a drag, and a disk can have just answered.
        self.refresh_file_drag();
        self.refresh_incoming();
        self.arm_side_scroll();
        self.tip_follow();
    }

    fn handle_msg(&mut self, m: Msg) {
        match m {
            Msg::Preview(e) => self.on_preview(e),
            Msg::KindsRead => self.pane_kinds_read(),
            Msg::PreviewStepped { generation, path } => self.on_preview_stepped(generation, path),
            Msg::PreviewEnded { generation, crashed } => self.on_preview_ended(generation, crashed),
            Msg::PreviewShow(path, sort) => self.on_preview_show(path, sort),
            Msg::ListGone => self.cmds.push(Cmd::Quit),
            Msg::Dropped(d) => self.on_dropped(d),
            Msg::PinDropped { folders, at, not_folders } => {
                if not_folders > 0 {
                    self.notice("Only folders can be pinned".into());
                }
                if !folders.is_empty() {
                    self.pin_folders(folders, at);
                }
            }
            Msg::DragSource { drag, facts } => {
                if let Some(FileDrag::Active(d)) = &mut self.file_drag
                    && d.id == drag
                {
                    d.source = facts;
                }
            }
            Msg::DragDevice { drag, path, device } => {
                if let Some(FileDrag::Active(d)) = &mut self.file_drag
                    && d.id == drag
                {
                    d.devices.insert(path, device);
                } else if let Some(i) = &mut self.incoming
                    && i.id == drag
                {
                    i.devices.insert(path, device);
                    self.refresh_incoming();
                }
            }
            Msg::Load(LoadEvent::Ready(l)) => self.on_loaded(l),
            Msg::NotTheSame(dir) => {
                if dir == self.dir {
                    self.folder_changed();
                }
            }
            Msg::PathFolders(folders) => self.path_folders_listed(folders),
            Msg::GoneLooked { dir, looking, trashed } => {
                if let Some(g) = self.gone.as_mut().filter(|g| g.dir == dir && g.looking == looking) {
                    let was = Self::gone_message(g);
                    g.trashed = trashed;
                    g.looked = true;
                    // Said once, and again only if what it says has changed.
                    if g.focus == Some(GoneButton::Restore) && g.trashed.is_none() {
                        g.focus = None;
                    }
                    if was != Self::gone_message(g) {
                        self.say_gone();
                    }
                    self.invalidate_all();
                }
            }
            Msg::Load(LoadEvent::Failed { generation, error, dir, gone }) => {
                if generation == self.load_gen {
                    // `gannet some/file`: show its folder with the file under the cursor.
                    if std::mem::take(&mut self.first_load) && error == "Not a directory" {
                        use std::os::unix::ffi::OsStrExt;
                        if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
                            return self.go(Stop { dir: parent.to_path_buf(), cursor_name: Some(name.as_bytes().to_vec()), search: None });
                        }
                    }
                    self.reload_after_load = false;
                    self.hold_paint = None;
                    self.loading = false;
                    self.load_error = Some(error);
                    match gone {
                        Some(above) => self.folder_gone(dir, above),
                        // Something else is wrong now, such as permission, which says so itself.
                        None => self.gone = None,
                    }
                    self.rows_changing();
                    self.listing = None;
                    self.rows.clear();
                    self.selected.clear();
                    self.sel_count = 0;
                    self.request_thumbnails();
                    self.invalidate_all();
                }
            }
            Msg::Stats(g) => {
                if g == self.stater_gen {
                    // They're read for rows past the edges too, and then nothing on screen changes.
                    if self.chooser.is_some() || self.list_drawn.is_none() || self.list_ink() != self.list_drawn {
                        self.invalidate_list();
                    }
                    // A row's time can show it's changed since its thumbnail was made.
                    self.request_thumbnails();
                }
            }
            Msg::Thumbnail(done) => {
                let path = done.path.clone();
                if self.thumbs.as_mut().is_some_and(|t| t.on_done(done)) {
                    self.invalidate_row_of(&path);
                }
                // One that was stopped may be back on screen.
                self.request_thumbnails();
            }
            Msg::Derived { generation, listing, sorted, rows, sort, sorted_hidden } => {
                let current = self.listing.as_ref().is_some_and(|l| Arc::ptr_eq(l, &listing));
                if generation == self.derive_gen && current {
                    self.resort_pending = false;
                    self.sorted = sorted;
                    if let Some(h) = sorted_hidden {
                        self.sorted_hidden = h;
                    }
                    self.remember(listing, sort);
                    self.apply_rows(rows);
                }
            }
            Msg::Font(path, index) => {
                let for_documents = self.doc_fonts.as_mut().is_some_and(|f| f.add_fallback(&path, index));
                let for_titles = self.title_text.as_mut().is_some_and(|t| t.add_font(&path, index));
                if self.text.add_font(&path, index) | for_documents | for_titles {
                    self.invalidate_all();
                }
            }
            Msg::Volumes(volumes) => self.set_volumes(volumes, true),
            Msg::NoUdisks => self.set_volumes(Vec::new(), false),
            Msg::A11y(act) => self.a11y_act(act),
            Msg::DiskDone { volume, doing, result } => self.drive_done(volume, doing, result),
            Msg::FormatLooked { volume, result } => self.format_looked(volume, result),
            Msg::FormatDone { job, target, kind, result } => self.format_done(job, target, kind, result),
            Msg::Shares(shares) => self.set_shares(shares),
            Msg::ShareDone { share, result } => self.share_done(share, result),
            Msg::ServerAsks(asked) => self.server_asks(asked),
            Msg::ServerAskGone { connect } => self.server_ask_gone(connect),
            Msg::Connected { connect, address, result } => self.connected(connect, address, result),
            Msg::DocFont(role, path, index) => {
                // Titles are made again on the next paint, in front of the body's fonts. With none
                // made yet, the next one starts from it, and there's nothing to redraw.
                let for_titles = role == crate::docview::Role::Bold && self.title_bold.as_ref() != Some(&(path.clone(), index)) && {
                    self.title_bold = Some((path.clone(), index));
                    self.title_text.take().is_some()
                };
                if self.doc_fonts.as_mut().is_some_and(|f| f.set_role(role, &path, index)) | for_titles {
                    self.invalidate_all();
                }
            }
            Msg::PrimaryFont(path, index) => {
                if self.text.set_primary(&path, index) {
                    // Titles are made again on the next paint, with the new font behind the bold,
                    // and the new font's bold is asked for: the one known is the old font's.
                    self.title_text = None;
                    self.title_bold = None;
                    self.title_bold_asked = false;
                    self.invalidate_all();
                }
            }
            Msg::DesktopDark(dark) => {
                if self.theme_source != Source::AliasOs {
                    self.set_colors(gannet_core::theme::builtin(dark), Source::Desktop);
                }
            }
            Msg::CanSetBackground(can) => self.can_set_background = can,
            Msg::Notice(text) => self.notice(text),
            Msg::Op(e) => self.on_op(e),
            Msg::Clipboard(data, mime, Paste::Files { dest }) => {
                self.paste_in_flight = false;
                match data {
                    Some(data) => self.paste_files(&mime, &data, dest),
                    None => self.notice("The clipboard holds too much to paste".into()),
                }
            }
            Msg::Clipboard(data, _, Paste::IntoField { edit }) => {
                let text = String::from_utf8_lossy(data.as_deref().unwrap_or_default()).into_owned();
                let line = text.lines().next().unwrap_or("").to_string();
                if edit != self.edit_gen {
                    return;
                }
                if let Some(f) = self.field_mut() {
                    f.insert(&line);
                    self.field_edited();
                }
            }
        }
    }

    /// A notice that only tells the user something, such as where a zip went.
    pub fn note(&mut self, text: String) {
        // Only those still showing are kept, so the list stays as short as the notices and none
        // that shows is forgotten.
        let notices = &self.notices;
        self.info_notices.retain(|t| notices.contains(t));
        self.info_notices.push(text.clone());
        self.notice(text);
    }

    pub fn notice(&mut self, text: String) {
        self.notices_posted += 1;
        self.notices.push(text);
        self.clamp_scroll();
        self.invalidate_all();
    }

    fn field_mut(&mut self) -> Option<&mut Field> {
        // A server's login dialog appears on its own, maybe over a field being typed in, like
        // the path bar opened again while it connects. It has the keyboard, so it has the field.
        if matches!(self.dialog, Some(Dialog::Server(_))) {
            return match &mut self.dialog {
                Some(Dialog::Server(a)) => a.focused_field(),
                _ => None,
            };
        }
        // The format dialog's name, while it has the keyboard.
        if matches!(self.dialog, Some(Dialog::Format(_))) {
            return match &mut self.dialog {
                Some(Dialog::Format(a)) if a.focus == FormatStop::Name => Some(&mut a.name),
                _ => None,
            };
        }
        match &mut self.edit {
            Edit::Path(f) | Edit::Filter(f) | Edit::NewFolder(f) | Edit::Rename { field: f, .. } => Some(f),
            // The rename dialog's field with the keyboard.
            Edit::None if matches!(self.dialog, Some(Dialog::RenameMany(_))) => match &mut self.dialog {
                Some(Dialog::RenameMany(d)) => d.field_mut(),
                _ => None,
            },
            // The passphrase, while it isn't being tried.
            Edit::None if matches!(self.dialog, Some(Dialog::Unlock { waiting: false, .. })) => match &mut self.dialog {
                Some(Dialog::Unlock { field, .. }) => Some(field),
                _ => None,
            },
            // A chooser's name field, when it has the keyboard.
            Edit::None => self.chooser.as_mut().filter(|c| c.name_focused).map(|c| &mut c.name),
        }
    }

    /// Where the field that keys are typed into is, if they're going to one, and whether it's for
    /// a password. Follows `key`, which sends them there.
    pub(crate) fn typing_in(&self) -> Option<(FieldIn, u8, bool)> {
        if self.dialog.is_some() && self.dialog_guarded() {
            return None;
        }
        self.typing_place()
    }

    /// The same, without waiting for a dialog that's just come up to take keys. It isn't drawn
    /// again when it starts to, so its caret has to be noted from the first frame.
    pub(crate) fn typing_place(&self) -> Option<(FieldIn, u8, bool)> {
        if let Some(d) = &self.dialog {
            return match d {
                Dialog::RenameMany(d) => match d.focus {
                    Focus::Find => Some((FieldIn::RenameMany, 0, false)),
                    Focus::Replace => Some((FieldIn::RenameMany, 1, false)),
                    Focus::Button(_) => None,
                },
                Dialog::Server(a) => a.field(a.focus).map(|_| (FieldIn::Server, match a.focus { ServerStop::User => 0, ServerStop::Domain => 1, _ => 2 }, a.focus == ServerStop::Password)),
                Dialog::Format(a) => (a.focus == FormatStop::Name).then_some((FieldIn::Format, 0, false)),
                Dialog::Unlock { waiting, .. } => (!waiting).then_some((FieldIn::Unlock, 0, true)),
                _ => None,
            };
        }
        if self.menu.is_some() || self.viewing() {
            return None;
        }
        match self.edit {
            Edit::None => (self.side_focus().is_none() && self.chooser.as_ref().is_some_and(|c| c.name_focused)).then_some((FieldIn::Chooser, 0, false)),
            _ => Some((FieldIn::Window, 0, false)),
        }
    }

    pub(crate) fn typing_id(&self) -> Option<FieldId> {
        self.typing_in().map(|place| self.field_id(place))
    }

    pub(crate) fn field_id(&self, (place, stop, _): (FieldIn, u8, bool)) -> FieldId {
        // Both counts only go up, so their sum is new whenever either changes.
        (place as u8, stop, self.edit_gen + self.settled)
    }

    fn typing_field(&self) -> Option<&Field> {
        match (self.typing_in()?.0, &self.dialog) {
            (FieldIn::Window, _) => match &self.edit {
                Edit::Path(f) | Edit::Filter(f) | Edit::NewFolder(f) | Edit::Rename { field: f, .. } => Some(f),
                Edit::None => None,
            },
            (FieldIn::Chooser, _) => self.chooser.as_ref().map(|c| &c.name),
            (FieldIn::RenameMany, Some(Dialog::RenameMany(d))) => match d.focus {
                Focus::Find => Some(&d.find),
                _ => Some(&d.replace),
            },
            (FieldIn::Server, Some(Dialog::Server(a))) => a.field(a.focus),
            (FieldIn::Format, Some(Dialog::Format(a))) => Some(&a.name),
            (FieldIn::Unlock, Some(Dialog::Unlock { field, .. })) => Some(field),
            _ => None,
        }
    }

    fn typing_field_mut(&mut self) -> Option<&mut Field> {
        match (self.typing_in()?.0, &mut self.dialog) {
            (FieldIn::Window, _) => match &mut self.edit {
                Edit::Path(f) | Edit::Filter(f) | Edit::NewFolder(f) | Edit::Rename { field: f, .. } => Some(f),
                Edit::None => None,
            },
            (FieldIn::Chooser, _) => self.chooser.as_mut().map(|c| &mut c.name),
            (FieldIn::RenameMany, Some(Dialog::RenameMany(d))) => d.field_mut(),
            (FieldIn::Server, Some(Dialog::Server(a))) => a.focused_field(),
            (FieldIn::Format, Some(Dialog::Format(a))) => Some(&mut a.name),
            (FieldIn::Unlock, Some(Dialog::Unlock { field, .. })) => Some(field),
            _ => None,
        }
    }

    /// The field with the keyboard, for the input method.
    pub fn typing(&self) -> Option<Typing<'_>> {
        let (id, (_, _, secret)) = (self.typing_id()?, self.typing_in()?);
        let logical = |r: Rect| {
            let at = |v: i32| (v as f64 / self.scale).round() as i32;
            Rect::new(at(r.x), at(r.y), at(r.w).max(1), at(r.h).max(1))
        };
        Some(Typing { id, field: self.typing_field()?, secret, caret: self.caret_drawn.filter(|(of, _)| *of == id).map(|(_, r)| logical(r)) })
    }

    /// A step from the input method for the field `id`: what it takes out and puts in, and what
    /// it's composing now. Dropped if the keyboard has gone to another field since, such as a
    /// password prompt that came up by itself.
    fn input_method(&mut self, id: FieldId, s: Step) {
        if self.typing_id() != Some(id) {
            return;
        }
        let had = self.composing.take().is_some();
        let Some(f) = self.typing_field_mut() else { return };
        let changed = s.apply(f);
        // Committing can't move to another field, so it's still this one's.
        self.composing = s.composing.map(|c| (c, id));
        if changed {
            self.field_edited();
        } else if had || self.composing.is_some() {
            self.invalidate_all();
        }
    }

    /// What was being composed goes once its field loses the keyboard, as the input method
    /// drops it then too. If the field gets the keyboard back, it starts with nothing.
    pub fn drop_left_composing(&mut self) {
        if self.composing.as_ref().is_some_and(|(_, id)| self.typing_id() != Some(*id)) {
            self.composing = None;
            self.invalidate_all();
        }
    }

    /// Makes what's being composed part of the field, as it shows, before a click moves the
    /// caret or leaves the field. Renaming then uses the name that was on screen.
    fn settle_composing(&mut self) {
        let Some((c, id)) = self.composing.take() else { return };
        if self.typing_id() != Some(id) {
            return;
        }
        if let Some(f) = self.typing_field_mut() {
            f.insert(&c.text);
            self.settled += 1;
            self.field_edited();
        }
    }

    pub fn set_colors(&mut self, c: Colors, source: Source) {
        self.theme_source = source;
        if c != self.colors {
            self.colors = c;
            self.text.set_contrast(c.dark);
            if let Some(fonts) = self.doc_fonts.as_mut() {
                fonts.set_contrast(c.dark);
            }
            if let Some(t) = self.title_text.as_mut() {
                t.set_contrast(c.dark);
            }
            self.invalidate_all();
        }
    }

    /// Whether a file is on a share GVfs connected, so reading it means fetching it.
    pub fn over_network(&self, path: &Path) -> bool {
        self.gvfs_root.as_ref().is_some_and(|g| path.starts_with(g))
    }

    /// The rows on screen that could have a thumbnail are asked for, and any others waiting for
    /// one are dropped. Not in the Trash, whose files have to be restored first.
    pub fn request_thumbnails(&mut self) {
        if self.thumbs.is_none() {
            return;
        }
        let side = self.px(THUMBNAIL_PX).max(1) as u32;
        let mut visible = Vec::new();
        if let Some(l) = self.listing.as_ref().filter(|l| !l.is_trash()) {
            let first = (self.scroll / self.layout().row_h.max(1) as f64) as usize;
            for &id in self.rows.iter().skip(first).take(self.row_capacity()) {
                let kind = l.kind(id);
                let Some(media) = crate::thumbs::media(kind, l.name(id)) else { continue };
                // Making one would fetch the whole file over the network.
                let path = l.path(id);
                if self.over_network(&path) {
                    continue;
                }
                // A link's own time isn't its file's.
                let mtime = match l.stat(id) {
                    Stat::Known { mtime, .. } if kind == Kind::File => Some(mtime),
                    _ => None,
                };
                visible.push((path, media, mtime));
            }
        }
        if let Some(t) = self.thumbs.as_mut() {
            t.want(&visible, side);
        }
    }

    /// Draws again the row for this file, if it's on screen.
    fn invalidate_row_of(&mut self, path: &Path) {
        let Some(l) = self.listing.clone() else { return };
        let first = (self.scroll / self.layout().row_h.max(1) as f64) as usize;
        let found = self.rows.iter().enumerate().skip(first).take(self.row_capacity()).find(|&(_, &id)| l.path(id) == path).map(|(row, _)| row);
        if let Some(row) = found {
            self.invalidate_row(row);
        }
    }

    /// The picture drawn for a row, if it has one.
    pub fn thumbnail(&self, l: &Listing, id: u32) -> Option<&Arc<crate::thumbs::Pic>> {
        crate::thumbs::media(l.kind(id), l.name(id))?;
        if l.is_trash() {
            return None;
        }
        self.thumbs.as_ref()?.picture(&l.path(id))
    }

    /// The rows on screen, and half a screenful each side, whose sizes, times and counts are
    /// wanted.
    fn stats_window(&self) -> (usize, usize) {
        let row_h = self.layout().row_h.max(1) as f64;
        let cap = self.row_capacity();
        let first = (self.scroll / row_h) as usize;
        (first.saturating_sub(cap / 2).min(self.rows.len()), (first + cap + cap / 2).min(self.rows.len()))
    }

    /// Folders whose items were counted changed: each is counted again shortly, showing what it
    /// had until then. One counted again less than `RECOUNT_QUIET` ago waits twice as long as
    /// it did last time, up to `RECOUNT_MAX_WAIT`, so a folder that never stops changing is
    /// counted at most that often.
    pub fn counts_changed(&mut self) {
        let Some(w) = self.counts.clone() else { return };
        let now = Instant::now();
        for row in w.drain() {
            let wait = match self.recounted.get(&row) {
                Some(&(last, wait)) if now.duration_since(last) < RECOUNT_QUIET => (wait * 2).min(RECOUNT_MAX_WAIT),
                _ => RECOUNT_AFTER,
            };
            if let std::collections::hash_map::Entry::Vacant(e) = self.recount_due.entry(row) {
                e.insert(now + wait);
                self.recounted.insert(row, (now + wait, wait));
            }
        }
        self.recount_at = self.recount_due.values().min().copied();
    }

    /// Asks for sizes and times of the rows on screen, and a screenful around them, and how
    /// many items each folder among them holds.
    pub fn request_stats(&mut self) {
        self.request_thumbnails();
        let (Some(l), Some(st)) = (self.listing.clone(), self.stater.as_ref()) else { return };
        let range = self.stats_window();
        if range == self.stats_range {
            return;
        }
        self.stats_range = range;
        let freed = self.counts.as_ref().map(|w| w.freed());
        let ids: Vec<u32> = self.rows[range.0..range.1].iter().copied().filter(|&i| l.stat(i) == Stat::Unknown || l.wants_count(i) || freed.is_some_and(|f| l.wants_watch(i, f))).collect();
        if !ids.is_empty() {
            st.request(ids);
        }
    }

    // ---- Selection and scrolling ----

    /// The selection, one bit for each listing entry.
    pub(crate) fn selected_bits(&self) -> &[u64] {
        &self.selected
    }

    /// Does what a screen reader asked. A request about a row in a folder the window has
    /// since left is dropped: the screen reader is about to hear of the new one.
    fn a11y_act(&mut self, act: crate::a11y::Act) {
        use crate::a11y::{Act, BACK, CHOOSER_SAVE_NAME, COLUMN_MODIFIED, COLUMN_NAME, COLUMN_SIZE, FILTER, NAME_FIELD, PATH_FIELD, STOP0};
        if matches!(act, Act::Wake) {
            return;
        }
        // As with the pointer and the keyboard, only a dialog or menu that's open can be used.
        // The screen reader was told the rest can't, and a request about it is dropped.
        if self.dialog.is_some() {
            return self.a11y_dialog_act(act);
        }
        // A recent server offered under the path bar, connected to as clicking it does.
        if let Act::Press(id) = act
            && let Some(i) = id.checked_sub(crate::a11y::SUGGESTION0).filter(|&i| i < SUGGESTIONS as u64)
        {
            return self.choose_suggestion(i as usize);
        }
        if self.menu.is_some() {
            return self.a11y_menu_act(act);
        }
        if self.a11y_chooser_act(&act) {
            return;
        }
        let row = |app: &Self, dir: &Path, key: &[u8]| {
            let l = app.listing.as_ref().filter(|_| app.dir == dir)?;
            app.rows.iter().position(|&e| *l.key(e) == *key)
        };
        // Pressing something, or moving to a row, ends an edit as clicking there would. A request
        // about a row of a folder the window has left is dropped, and leaves the edit alone.
        let clicks = match &act {
            Act::Press(_) | Act::OpenPlace(_) | Act::PlaceMenu(..) | Act::OpenCrumb(..) | Act::Eject(..) | Act::Dismiss(..) => true,
            Act::FocusRow(dir, key) | Act::SelectRow(dir, key, _) => row(self, dir, key).is_some(),
            _ => false,
        };
        if clicks {
            if !matches!(act, Act::Press(crate::a11y::GONE_RESTORE | crate::a11y::GONE_GO_TO)) {
                self.focus_gone(None);
            }
            self.leave_field();
            // A place's menu goes back to the sidebar, if that's where it was opened from.
            if !matches!(act, Act::PlaceMenu(..)) {
                self.leave_sidebar();
            }
        }
        match act {
            Act::Focus(FILTER) => {
                if !matches!(self.edit, Edit::Filter(_)) && self.filter_rect().is_some() {
                    self.leave_field();
                    self.leave_sidebar();
                    self.start_filter("");
                }
            }
            Act::Focus(id @ (crate::a11y::GONE_RESTORE | crate::a11y::GONE_GO_TO)) => {
                let b = if id == crate::a11y::GONE_RESTORE { GoneButton::Restore } else { GoneButton::GoTo };
                if self.gone_buttons().iter().any(|g| g.0 == b) {
                    self.leave_sidebar();
                    self.focus_gone(Some(b));
                }
            }
            Act::Focus(id @ (crate::a11y::PANE_LINE | crate::a11y::PREVIEW)) if !self.viewer => {
                self.leave_field();
                self.focus_pane(if id == crate::a11y::PREVIEW { PaneStop::Body } else { PaneStop::Line });
            }
            // The other fields show only while they have the keyboard.
            Act::Focus(_) => {}
            Act::EditText(id, edit_gen, op) => {
                // A request about a field since closed, or opened again, is dropped.
                if edit_gen != self.edit_gen {
                    return;
                }
                let ours = matches!((&self.edit, id), (Edit::Path(_), PATH_FIELD) | (Edit::Filter(_), FILTER) | (Edit::Rename { .. } | Edit::NewFolder(_), NAME_FIELD)) || (id == CHOOSER_SAVE_NAME && self.a11y_name_has_keyboard());
                let saving = self.chooser.as_ref().is_some_and(|c| c.spec.mode == crate::chooser::Mode::Save);
                // Changing the text of a field that shows but isn't typed in gives it the
                // keyboard first, as clicking it does: the filter box, or the Save dialog's name.
                if !ours && id == FILTER && matches!(self.edit, Edit::None) && self.filter_rect().is_some() {
                    self.leave_field();
                    self.start_filter("");
                } else if !ours && id == CHOOSER_SAVE_NAME && saving {
                    self.leave_field();
                    if let Some(c) = self.chooser.as_mut() {
                        c.name_focused = true;
                    }
                } else if !ours {
                    return;
                }
                self.leave_sidebar();
                self.a11y_edit(op);
            }
            Act::Press(BACK) if !self.viewer => self.go_back(),
            Act::Press(crate::a11y::FORWARD) if !self.viewer => self.go_forward(),
            Act::Press(crate::a11y::UP) if !self.viewer => self.go_up(),
            Act::Press(crate::a11y::NEW_TAB) if self.tabs.len() > 1 => self.new_tab(),
            // By the tab's own number, so one that's closed since presses nothing.
            Act::Press(id) if (crate::a11y::TAB0..crate::a11y::TAB0 * 4).contains(&id) => {
                let close = id >= crate::a11y::CLOSE_TAB0;
                if let Some(i) = self.tabs.find(id - if close { crate::a11y::CLOSE_TAB0 } else { crate::a11y::TAB0 }) {
                    if close { self.close_tab(i) } else { self.switch_tab(i) }
                }
            }
            Act::Press(crate::a11y::PREVIEW_PLAY) => self.toggle_pause(),
            Act::Press(crate::a11y::PREVIEW_MUTE) => self.toggle_mute(),
            Act::Press(crate::a11y::PANE_BUTTON) => self.toggle_pane(),
            Act::Value(crate::a11y::PANE_LINE, w) => self.pane_set_by_reader(w),
            Act::Value(..) => {}
            Act::Press(crate::a11y::EMPTY_TRASH) if !self.viewer => self.action(Action::EmptyTrash),
            Act::Press(crate::a11y::GONE_RESTORE) if !self.viewer => self.press_gone(GoneButton::Restore),
            Act::Press(crate::a11y::GONE_GO_TO) if !self.viewer => self.press_gone(GoneButton::GoTo),
            Act::Press(crate::a11y::PREVIEW_PREVIOUS) if self.viewer => self.preview_move(-1),
            Act::Press(crate::a11y::PREVIEW_NEXT) if self.viewer => self.preview_move(1),
            Act::Press(crate::a11y::PREVIEW_CLOSE) if self.viewer => self.close_preview(),
            // A column's heading sorts by it, as clicking it does, except in Recent.
            Act::Press(id @ (COLUMN_NAME | COLUMN_SIZE | COLUMN_MODIFIED)) if !self.is_recent_view() => {
                self.action(Action::SortBy(match id {
                    COLUMN_NAME => SortKey::Name,
                    COLUMN_SIZE => SortKey::Size,
                    _ => SortKey::Modified,
                }));
            }
            // Checked by what it says, as the notices may have moved since.
            Act::Dismiss(i, text) => {
                if self.notices.get(i) == Some(&text) {
                    self.notices.remove(i);
                    self.clamp_scroll();
                    self.invalidate_all();
                }
            }
            Act::Press(id) if id >= STOP0 => self.stop_job(id - STOP0),
            Act::Press(_) | Act::Choose(..) | Act::Wake => {}
            Act::OpenCrumb(dir, i) => {
                if *dir == self.dir
                    && let Some((_, path)) = self.crumb_parts().into_iter().nth(i)
                {
                    self.open_crumb(path);
                }
            }
            // The drive is checked by name, as the sidebar may have changed since.
            Act::Eject(i, name) => {
                if self.places.get(i).is_some_and(|p| p.label == name) {
                    self.eject_place(i);
                }
            }
            Act::OpenPlace(i) => {
                self.reveal_place(i);
                self.open_place(i);
            }
            // The place is checked by name, as the sidebar may have changed since.
            Act::PlaceMenu(i, name) => {
                if self.places.get(i).is_some_and(|p| p.label == name) {
                    self.keyboard_place_menu(i);
                }
            }
            Act::ShowPlace(i) => self.reveal_place(i),
            Act::FocusRow(dir, key) => {
                if let Some(at) = row(self, &dir, &key) {
                    self.move_cursor(at, Mods { ctrl: true, ..Mods::default() });
                }
            }
            Act::SelectRow(dir, key, on) => {
                if let Some(at) = row(self, &dir, &key) {
                    self.selection_epoch += 1;
                    self.set_selected(self.rows[at], on);
                    self.invalidate_list();
                }
            }
            Act::ShowRow(dir, key) => {
                if let Some(at) = row(self, &dir, &key) {
                    let l = self.layout();
                    let top = at as f64 * l.row_h as f64;
                    if top < self.scroll || top + l.row_h as f64 > self.scroll + l.list.h as f64 {
                        self.scroll_to(top);
                    }
                }
            }
        }
    }

    /// What a screen reader asked of the dialog that's open: a button pressed, which waits out a
    /// new clash as a key does, the box ticked, or the keyboard moved to a part.
    fn a11y_dialog_act(&mut self, act: crate::a11y::Act) {
        use crate::a11y::{Act, DIALOG_BUTTON0, DIALOG_CHECK, FORMAT_KIND0, FORMAT_NAME, PASSPHRASE, RENAME_FIND, RENAME_REPLACE, SERVER_DOMAIN, SERVER_USER};
        let guarded = self.dialog_guarded();
        let edit_gen = self.edit_gen;
        let Some(d) = self.dialog.as_mut() else { return };
        let button = |id: u64| id.checked_sub(DIALOG_BUTTON0).map(|i| i as usize);
        match act {
            Act::Choose(id, name) if !guarded => {
                let Some(i) = button(id).filter(|&i| Self::dialog_buttons(d).get(i).is_some_and(|b| b.label == name)) else { return };
                self.press_dialog_button(i);
            }
            // A format picked, as clicking it does.
            Act::Press(id) if (FORMAT_KIND0..FORMAT_KIND0 + FsKind::ALL.len() as u64).contains(&id) => {
                let Dialog::Format(a) = d else { return };
                a.pick(FsKind::ALL[(id - FORMAT_KIND0) as usize]);
                a.focus = FormatStop::Kind;
            }
            // Its name: given the keyboard, then changed as typing would, and checked.
            Act::EditText(FORMAT_NAME, asked, op) if asked == edit_gen => {
                let Dialog::Format(a) = d else { return };
                a.focus = FormatStop::Name;
                return self.a11y_edit(op);
            }
            Act::Press(DIALOG_CHECK) if !guarded => match d {
                Dialog::Conflict { apply_to_all, .. } => *apply_to_all = !*apply_to_all,
                Dialog::Server(a) => a.toggle_save(),
                _ => return,
            },
            // A server login's user name or domain: given the keyboard, then changed as typing
            // would.
            Act::EditText(id @ (SERVER_USER | SERVER_DOMAIN), asked, op) if asked == edit_gen && !guarded => {
                let Dialog::Server(a) = d else { return };
                let stop = if id == SERVER_USER { ServerStop::User } else { ServerStop::Domain };
                if a.field(stop).is_none() {
                    return;
                }
                a.focus = stop;
                return self.a11y_edit(op);
            }
            // Its password, as the passphrase is: never copied or cut out.
            Act::EditText(PASSPHRASE, asked, op) if asked == edit_gen && !guarded && matches!(d, Dialog::Server(_)) => {
                use crate::a11y::TextEdit;
                let Dialog::Server(a) = d else { return };
                a.focus = ServerStop::Password;
                let Some(field) = a.focused_field() else { return };
                match op {
                    TextEdit::Caret(at) => field.select_chars(at, at),
                    TextEdit::Select(from, to) => field.select_chars(from, to),
                    TextEdit::Replace(from, to, with) => field.replace_chars(from, to, &with),
                    TextEdit::Copy(..) | TextEdit::Cut(..) | TextEdit::Paste(_) => return,
                }
            }
            // A change to Find or Replace gives it the keyboard first, as clicking it does, then
            // is made as typing it would be. One about a field since closed is dropped.
            Act::EditText(id @ (RENAME_FIND | RENAME_REPLACE), asked, op) if asked == edit_gen => {
                let Dialog::RenameMany(rm) = d else { return };
                rm.focus = if id == RENAME_FIND { Focus::Find } else { Focus::Replace };
                return self.a11y_edit(op);
            }
            // The passphrase takes text as typing does, so dictation or a password filler that
            // works over AT-SPI can type it. Its dots have as many characters as it does, so the
            // offsets are the same. It's never copied or cut out, and it's left alone while it's
            // being tried. One about an earlier prompt, or asked before this one opened, is dropped:
            // each prompt opening or closing starts a new edit.
            Act::EditText(PASSPHRASE, asked, op) if asked == edit_gen && !guarded => {
                use crate::a11y::TextEdit;
                let Dialog::Unlock { field, waiting: false, .. } = d else { return };
                match op {
                    TextEdit::Caret(at) => field.select_chars(at, at),
                    TextEdit::Select(from, to) => field.select_chars(from, to),
                    TextEdit::Replace(from, to, with) => field.replace_chars(from, to, &with),
                    TextEdit::Copy(..) | TextEdit::Cut(..) | TextEdit::Paste(_) => return,
                }
            }
            Act::Focus(id) => {
                let n = Self::dialog_buttons(d).len();
                match (d, id) {
                    (Dialog::RenameMany(rm), RENAME_FIND) => rm.focus = Focus::Find,
                    (Dialog::RenameMany(rm), RENAME_REPLACE) => rm.focus = Focus::Replace,
                    (Dialog::RenameMany(rm), id) if button(id).is_some_and(|i| i < n) => rm.focus = Focus::Button(button(id).unwrap_or(0)),
                    (Dialog::Format(a), FORMAT_NAME) => a.focus = FormatStop::Name,
                    (Dialog::Format(a), id) if (FORMAT_KIND0..FORMAT_KIND0 + FsKind::ALL.len() as u64).contains(&id) => a.focus = FormatStop::Kind,
                    (Dialog::Format(a), id) if button(id).is_some_and(|i| i < n) => a.focus = FormatStop::Button(button(id).unwrap_or(0)),
                    (Dialog::Server(a), id) => {
                        let stop = match id {
                            SERVER_USER => ServerStop::User,
                            SERVER_DOMAIN => ServerStop::Domain,
                            PASSPHRASE => ServerStop::Password,
                            DIALOG_CHECK => ServerStop::Remember,
                            id if button(id).is_some_and(|i| i < n) => ServerStop::Button(button(id).unwrap_or(0)),
                            _ => return,
                        };
                        if !a.stops().contains(&stop) {
                            return;
                        }
                        a.focus = stop;
                    }
                    (Dialog::Conflict { at, .. } | Dialog::Expands { at, .. } | Dialog::ConfirmDelete { at, .. } | Dialog::ConfirmQuit { at } | Dialog::Unlock { at, .. } | Dialog::ConfirmReplace { at, .. }, id) if button(id).is_some_and(|i| i < n) => *at = button(id).unwrap_or(0),
                    _ => return,
                }
            }
            _ => return,
        }
        // A format picked, or the formats given the keyboard, shows the one picked.
        if matches!(&self.dialog, Some(Dialog::Format(a)) if a.focus == FormatStop::Kind) {
            self.format_reveal();
        }
        self.invalidate_all();
    }

    /// What a screen reader asked of the menu that's open: an item chosen, as clicking it does,
    /// or picked, as the pointer over it does. Choosing "Sort by" opens its submenu, with the
    /// sort in use picked, as Right does.
    fn a11y_menu_act(&mut self, act: crate::a11y::Act) {
        use crate::a11y::{Act, DIALOG_BUTTON0, MENU_ITEM0, SUBMENU_ITEM0};
        let Some(m) = self.menu.as_ref() else { return };
        let item = |id: u64| (MENU_ITEM0..DIALOG_BUTTON0).contains(&id).then(|| (id - MENU_ITEM0) as usize).filter(|&i| m.items.get(i).is_some_and(|i| i.enabled));
        let sub_item = |id: u64| id.checked_sub(SUBMENU_ITEM0).map(|i| i as usize).filter(|&i| m.sub.as_deref().is_some_and(|s| s.items.get(i).is_some_and(|i| i.enabled)));
        match act {
            Act::Choose(id, name) => {
                let chosen = if let Some(i) = sub_item(id) { m.sub.as_deref().map(|s| &s.items[i]) } else { item(id).map(|i| &m.items[i]) };
                let Some(a) = chosen.filter(|i| i.label == name).map(|i| i.action) else { return };
                if a == Action::SortMenu {
                    return self.open_submenu(true);
                }
                self.close_menu();
                self.action(a);
            }
            Act::Focus(id) => {
                let (i, s) = (item(id), sub_item(id));
                let Some(m) = self.menu.as_mut() else { return };
                if let Some(i) = s {
                    if let Some(s) = m.sub.as_deref_mut() {
                        s.at = i;
                    }
                } else if let Some(i) = i {
                    m.at = i;
                    // Another item closes the submenu, and "Sort by" takes the keyboard back
                    // from it, as the keys do.
                    if m.items[i].action == Action::SortMenu {
                        if let Some(s) = m.sub.as_deref_mut() {
                            s.at = usize::MAX;
                        }
                    } else {
                        m.sub = None;
                    }
                } else {
                    return;
                }
                // Scrolled to, as the keyboard would, so it's on screen where it's read.
                self.menu_reveal();
                self.invalidate_all();
            }
            _ => {}
        }
    }

    /// A screen reader's change to the field with the keyboard, made as the keys making it
    /// would be.
    fn a11y_edit(&mut self, op: crate::a11y::TextEdit) {
        use crate::a11y::TextEdit;
        let edit_gen = self.edit_gen;
        let Some(f) = self.field_mut() else { return };
        match op {
            TextEdit::Caret(at) => f.select_chars(at, at),
            TextEdit::Select(from, to) => f.select_chars(from, to),
            TextEdit::Replace(from, to, with) => f.replace_chars(from, to, &with),
            TextEdit::Copy(from, to) | TextEdit::Cut(from, to) => {
                let (a, b) = (f.byte_of(from.min(to)), f.byte_of(from.max(to)));
                let text = f.text[a..b].to_string();
                if matches!(op, TextEdit::Cut(..)) {
                    f.replace_chars(from, to, "");
                }
                if !text.is_empty() {
                    self.copy_text(text);
                }
                if matches!(op, TextEdit::Copy(..)) {
                    return;
                }
            }
            TextEdit::Paste(at) => {
                f.select_chars(at, at);
                self.cmds.push(Cmd::ReadClipboard(Paste::IntoField { edit: edit_gen }));
            }
        }
        self.field_edited();
    }

    /// Which field is open: each opened or closed, and each rename or new folder, is a new one.
    pub fn edit_gen(&self) -> u64 {
        self.edit_gen
    }

    pub fn is_selected(&self, id: u32) -> bool {
        self.selected.get(id as usize / 64).is_some_and(|w| w >> (id % 64) & 1 == 1)
    }

    pub(crate) fn set_selected(&mut self, id: u32, on: bool) {
        let Some(w) = self.selected.get_mut(id as usize / 64) else { return };
        let bit = 1u64 << (id % 64);
        if on && *w & bit == 0 {
            *w |= bit;
            self.sel_count += 1;
        } else if !on && *w & bit != 0 {
            *w &= !bit;
            self.sel_count -= 1;
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected.iter_mut().for_each(|w| *w = 0);
        self.sel_count = 0;
    }

    /// Only rows on show count: a hidden or filtered-out entry can't be acted on by accident.
    fn recount_selection(&mut self) {
        let mut keep = vec![0u64; self.selected.len()];
        let mut n = 0;
        for &i in &self.rows {
            if self.is_selected(i) {
                keep[i as usize / 64] |= 1 << (i % 64);
                n += 1;
            }
        }
        self.selected = keep;
        self.sel_count = n;
    }

    pub fn select_all(&mut self) {
        self.selection_epoch += 1;
        for i in self.rows.clone() {
            self.set_selected(i, true);
        }
        self.invalidate_list();
    }

    fn invalidate_list(&mut self) {
        self.list_dirty = true;
    }

    pub fn needs_paint(&self) -> bool {
        self.list_dirty || !self.dirty.is_empty()
    }

    /// The selected entries, in view order.
    pub fn selected_ids(&self) -> Vec<u32> {
        self.selected_in_order().collect()
    }

    /// The selected rows in the list's order, stopping at the last, for taking only the first few.
    pub fn selected_in_order(&self) -> impl Iterator<Item = u32> + '_ {
        self.rows.iter().copied().filter(|&i| self.is_selected(i)).take(self.sel_count)
    }

    fn content_height(&self) -> f64 {
        self.rows.len() as f64 * self.layout().row_h as f64
    }

    pub fn max_scroll(&self) -> f64 {
        self.max_scroll_in(Pane::List)
    }

    /// Where a pane is on screen.
    pub(crate) fn pane_rect(&self, pane: Pane) -> Rect {
        let l = self.layout();
        match pane {
            Pane::List => l.list,
            Pane::Sidebar => l.sidebar,
        }
    }

    /// How tall what's in a pane is, scrolled or not: for the list, with the room above its
    /// first row for a new folder's name.
    fn pane_content(&self, pane: Pane) -> f64 {
        match pane {
            Pane::List => self.content_height() + self.list_lead(),
            Pane::Sidebar => self.sidebar_height() as f64,
        }
    }

    pub fn pane_scroll(&self, pane: Pane) -> f64 {
        match pane {
            Pane::List => self.scroll,
            Pane::Sidebar => self.side_scroll,
        }
    }

    /// How far up a pane scrolls: below zero for the list while it has room above its first row.
    pub fn min_scroll_in(&self, pane: Pane) -> f64 {
        match pane {
            Pane::List => -self.list_lead(),
            Pane::Sidebar => 0.0,
        }
    }

    pub fn max_scroll_in(&self, pane: Pane) -> f64 {
        (self.pane_content(pane) - self.pane_rect(pane).h as f64).max(0.0) + self.min_scroll_in(pane)
    }

    fn scroll_pane_to(&mut self, pane: Pane, y: f64) {
        match pane {
            Pane::List => self.scroll_to(y),
            Pane::Sidebar => self.side_scroll_to(y),
        }
    }

    pub fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.clamp(self.min_scroll_in(Pane::List), self.max_scroll());
    }

    /// The room above the first row while a new folder's name is typed, so its field covers
    /// no file. The list scrolls up into it: a scroll below zero shows it.
    pub(crate) fn list_lead(&self) -> f64 {
        if (matches!(self.edit, Edit::NewFolder(_)) || self.landing.is_some()) && !self.rows.is_empty() { self.layout().row_h as f64 } else { 0.0 }
    }

    pub fn scroll_to(&mut self, y: f64) {
        let old = self.scroll;
        self.scroll = y;
        self.clamp_scroll();
        if self.scroll != old {
            self.request_stats();
            self.invalidate_list();
            // What's under the pointer just changed.
            if matches!(&self.file_drag, Some(FileDrag::Band(b)) if b.active) {
                self.band_update();
            } else if self.pointer.0 >= 0 {
                let h = self.hit(self.pointer.0, self.pointer.1);
                self.set_hover(h);
            }
        }
    }

    fn ensure_visible(&mut self) {
        let l = self.layout();
        let top = self.cursor as f64 * l.row_h as f64;
        if top < self.scroll {
            self.scroll_to(top);
        } else if top + l.row_h as f64 > self.scroll + l.list.h as f64 {
            self.scroll_to(top + l.row_h as f64 - l.list.h as f64);
        }
    }

    fn page_rows(&self) -> usize {
        let l = self.layout();
        (l.list.h / l.row_h.max(1)).max(1) as usize
    }

    /// Moves the cursor. Plain moves select the row they land on, as in most file managers.
    pub(crate) fn move_cursor(&mut self, to: usize, m: Mods) {
        if self.rows.is_empty() {
            return;
        }
        let to = to.min(self.rows.len() - 1);
        self.selection_epoch += 1;
        // The user has moved on from wherever an arrival wanted the cursor.
        self.pending_cursor = None;
        self.anchor = self.anchor.min(self.rows.len() - 1);
        if m.shift {
            self.clear_selection();
            let (a, b) = (self.anchor.min(to), self.anchor.max(to));
            for row in a..=b {
                self.set_selected(self.rows[row], true);
            }
        } else if !m.ctrl {
            self.clear_selection();
            self.set_selected(self.rows[to], true);
            self.anchor = to;
        }
        self.cursor = to;
        self.cursor_shown = true;
        self.ensure_visible();
        self.invalidate_list();
    }

    /// A cursor that isn't showing yet appears where it is before it moves.
    pub(crate) fn step(&mut self, delta: isize, m: Mods) {
        if !self.cursor_shown {
            self.move_cursor(self.cursor, m);
            return;
        }
        self.move_cursor(self.cursor.saturating_add_signed(delta), m);
    }

    // ---- Doing things ----

    pub fn action(&mut self, a: Action) {
        if self.chooser.is_some() && !self.chooser_allows(a) {
            return;
        }
        match a {
            Action::Open => self.open_selection(),
            Action::Preview => self.open_preview(),
            Action::ToggleHidden => {
                self.show_hidden = !self.show_hidden;
                // Folders sorted by size go by the items that show.
                self.rederive(self.view_sort().key == SortKey::Size);
                // Hidden folders are only searched when they show.
                if self.search_query().is_some() {
                    self.start_load();
                }
                self.invalidate_all();
            }
            // Recent is always newest first.
            Action::SortBy(_) if self.is_recent_view() => {}
            Action::SortBy(key) => {
                self.sort = if self.sort.key == key { SortSpec { key, descending: !self.sort.descending } } else { key.first_order() };
                // The preview window shows the list's order and keeps none of its own.
                if !self.viewer {
                    self.folder_sorts.set(&self.dir, self.sort);
                }
                // An open preview window on a file here walks the folder in the list's order.
                // One left on a file in another folder keeps that folder's order.
                // In a search, that's any file below.
                let here = |p: &Path| p.parent() == Some(self.dir.as_path()) || (self.search_query().is_some() && p.starts_with(&self.dir));
                if let Some(p) = self.previewer.clone().filter(|p| !self.viewer && here(p)) {
                    self.cmds.push(Cmd::PreviewShow(p, self.view_sort()));
                }
                self.rederive(true);
                self.invalidate(self.layout().header);
            }
            Action::Reload => self.reload(),
            Action::NewTab => self.new_tab(),
            Action::ReopenTab => self.reopen_tab(),
            Action::OpenInTab => self.open_rows_in_tabs(),
            Action::PlaceInTab => {
                let folder = self.tabs.place.take();
                self.open_in_tabs(folder.into_iter().collect());
            }
            Action::TabLeft | Action::TabRight | Action::CloseTab | Action::CloseOtherTabs => self.tab_action(a),
            Action::NewWindow => {
                let hub = self.hub.clone();
                if let Ok(me) = std::env::current_exe() {
                    gannet_core::open::spawn_detached(std::process::Command::new(me).arg(&self.dir), move |e| hub.send(Msg::Notice(format!("Couldn't open a new window: {e}"))));
                }
            }
            // Recent only lists files from elsewhere: changing them is done in their folders.
            Action::Cut | Action::Paste | Action::Rename | Action::NewFolder | Action::Trash | Action::DeleteForGood if self.is_recent_view() => self.recent_is_read_only(),
            // Search results come from many folders, so there's no one folder to add to.
            Action::Paste if self.search_query().is_some() => self.notice("Clear the search to paste into this folder".into()),
            Action::NewFolder if self.search_query().is_some() => self.notice("Clear the search to make a folder here".into()),
            // Its name field and the gone folder's buttons would both want the keyboard.
            Action::NewFolder if self.gone.is_some() => self.notice("This folder is gone, so nothing can be made in it".into()),
            Action::Cut if self.in_trash() => self.trash_is_read_only(),
            Action::Cut => self.put_on_clipboard(true),
            Action::Copy => self.put_on_clipboard(false),
            Action::Paste => {
                // A second press before the first answer would start the same move twice.
                if self.in_trash() {
                    self.trash_is_read_only();
                } else if !self.paste_in_flight {
                    self.paste_in_flight = true;
                    self.cmds.push(Cmd::ReadClipboard(Paste::Files { dest: self.dir.clone() }));
                }
            }
            Action::Rename | Action::NewFolder if self.in_trash() => self.trash_is_read_only(),
            Action::Rename => self.start_rename(),
            Action::Trash => self.trash_selection(),
            Action::DeleteForGood => self.ask_delete(),
            Action::NewFolder => self.start_new_folder(),
            Action::OpenPin | Action::Unpin => {
                let Some(path) = self.pin_menu.take() else { return };
                if a == Action::Unpin {
                    self.change_pins(|text| bookmarks::without(text, &path));
                } else {
                    self.navigate(path, None);
                }
            }
            Action::OpenShare | Action::Disconnect => {
                let Some(share) = self.share_menu.take() else { return };
                if a == Action::OpenShare {
                    self.navigate(share.start, None);
                } else {
                    self.share_act(share);
                }
            }
            Action::OpenDrive | Action::Unmount | Action::Eject | Action::FormatDrive => {
                let Some(v) = self.drive_menu.take() else { return };
                match a {
                    Action::OpenDrive => self.open_volume(v),
                    Action::FormatDrive => self.look_to_format(v),
                    Action::Unmount => {
                        self.drive_act(v, Doing::Unmount);
                    }
                    _ => {
                        self.drive_act(v, Doing::Eject);
                    }
                }
            }
            Action::Undo => {
                if let Some(u) = self.undo.pop() {
                    self.start_job(Request::Undo(u));
                }
            }
            Action::Redo => {
                if let Some(u) = self.redo.pop() {
                    self.start_job(Request::Redo(u));
                }
            }
            Action::Restore => self.restore_selection(),
            Action::ChooseFilter(i) => self.choose_filter(i),
            // Only in a menu, which handles them itself.
            Action::SortMenu | Action::Separator => {}
            Action::ShowInFolder => self.show_in_folder(),
            Action::SetBackground => self.set_background(),
            Action::OpenTerminal => self.open_terminal(),
            Action::Extract => {
                if let Some(archives) = self.selected_archives() {
                    self.extract(archives);
                }
            }
            Action::Compress => {
                if let Some(items) = self.compress_items() {
                    self.start_job(Request::Compress { items });
                    // Recent isn't a folder the zip can show in, so it says where the zip went.
                    let recent = self.is_recent_view();
                    if let Some(j) = self.jobs.last_mut() {
                        j.say_made = recent;
                    }
                }
            }
            Action::OpenWith => {
                if let Some(files) = self.open_with_files() {
                    self.cmds.push(Cmd::OpenWith(files));
                }
            }
            Action::EmptyTrash => self.ask_empty_trash(),
        }
    }

    /// Opens `dir` with these entries selected once it's read, and the cursor on the first.
    /// Hidden ones show, as they were asked for by name; that's decided before the read
    /// starts, so they're among the rows the cursor can land on.
    pub fn open_selecting(&mut self, dir: PathBuf, names: Vec<Vec<u8>>) {
        if names.iter().any(|n| n.first() == Some(&b'.')) {
            self.show_hidden = true;
        }
        self.go(Stop { dir, cursor_name: names.first().cloned(), search: None });
        self.pending_select = names;
    }

    /// The Trash itself, listing every Trash folder, rather than a folder inside one.
    pub fn is_trash_view(&self) -> bool {
        self.dir == self.trash_dir
    }

    /// The Recent view, listing recently used files from wherever they are.
    pub fn is_recent_view(&self) -> bool {
        self.is_recent_dir(&self.dir)
    }

    pub(crate) fn is_recent_dir(&self, dir: &Path) -> bool {
        dir == self.recent_file
    }

    /// The order rows are in: the one chosen, except in Recent, which is always newest first.
    pub fn view_sort(&self) -> SortSpec {
        if self.is_recent_view() { SortSpec { key: SortKey::Modified, descending: true } } else { self.sort }
    }

    fn home_trash(&self) -> PathBuf {
        self.trash_dir.parent().map_or_else(|| self.trash_dir.clone(), Path::to_path_buf)
    }

    fn restore_selection(&mut self) {
        let Some(l) = self.listing.clone().filter(|l| l.is_trash()) else { return };
        let mut items = Vec::new();
        for id in self.selected_ids() {
            match l.trashed(id) {
                Some(t) => items.push(t),
                None => self.notice(format!("“{}” can't be restored: the Trash has no record of where it came from", String::from_utf8_lossy(l.name(id)))),
            }
        }
        if !items.is_empty() {
            self.start_job(Request::Restore { items });
        }
        self.invalidate_all();
    }

    /// Emptying needs the whole list: while other disks are still being read, it waits.
    pub fn can_empty_trash(&self) -> bool {
        !self.loading && self.listing.as_ref().is_some_and(|l| l.is_trash() && !l.is_empty())
    }

    fn ask_empty_trash(&mut self) {
        if !self.can_empty_trash() {
            return;
        }
        let Some(l) = self.listing.clone() else { return };
        // Hidden items go too, as they would in any other file manager.
        let paths: Vec<PathBuf> = (0..l.len() as u32).map(|i| l.path(i)).collect();
        if !paths.is_empty() {
            self.dialog = Some(Dialog::ConfirmDelete { paths, at: 1, empty: true });
            self.invalidate_all();
        }
    }

    fn open_selection(&mut self) {
        let Some(l) = self.listing.clone() else { return };
        let mut ids = self.selected_ids();
        if ids.is_empty() && self.cursor_shown {
            ids.extend(self.rows.get(self.cursor));
        }
        if ids.is_empty() {
            return;
        }
        // A chooser picks files rather than opening them.
        if self.chooser.is_some() {
            return self.chooser_open(ids);
        }
        // Opening a pile of files by accident is hard to undo.
        const MANY: usize = 20;
        if ids.len() > MANY {
            self.notice(format!("Select {MANY} items or fewer to open them at once"));
            self.invalidate_all();
            return;
        }
        let first_dir = ids.iter().copied().find(|&i| l.kind(i).is_dirlike());
        // Archives are unpacked here rather than handed to whatever app claims them.
        let archives: Vec<PathBuf> = ids.iter().filter(|&&i| is_archive(&l, i)).map(|&i| l.path(i)).collect();
        if !archives.is_empty() {
            self.extract(archives);
        }
        for &i in ids.iter().filter(|&&i| !l.kind(i).is_dirlike() && !is_archive(&l, i)) {
            let hub = self.hub.clone();
            gannet_core::open::open_with_default(&l.path(i), move |p, why| {
                hub.send(Msg::Notice(format!("Couldn't open {}: {why}", p.file_name().map_or_else(String::new, |n| gannet_core::bidi::isolate(&n.to_string_lossy()).into_owned()))));
            });
        }
        if let Some(i) = first_dir {
            self.navigate(l.path(i), None);
        }
    }

    pub fn go_back(&mut self) {
        let here = self.current_stop();
        if let Some(s) = self.history.go_back(here) {
            self.go_again(s);
        }
    }

    pub fn go_forward(&mut self) {
        let here = self.current_stop();
        if let Some(s) = self.history.go_forward(here) {
            self.go_again(s);
        }
    }

    /// Back or Forward: a folder that showed before, if it was read, so one gone since says so.
    fn go_again(&mut self, s: Stop) {
        let seen = self.seen_before(&s.dir);
        self.go(s);
        self.shown_before = seen;
    }

    /// A folder and when it last showed, if it was read: a path typed that never was is in the
    /// history too.
    pub(crate) fn seen_before(&self, dir: &Path) -> Option<(PathBuf, i64)> {
        self.seen.iter().find(|(d, _)| d == dir).cloned()
    }

    pub fn go_up(&mut self) {
        if let Some(s) = self.up_target() {
            self.navigate(s.dir, s.cursor_name);
        }
    }

    /// Where Up goes. The Trash's own folders are kept out of the way: the Trash view has
    /// nothing above it, and a folder at the top of any Trash goes up to the Trash view.
    pub fn up_target(&self) -> Option<Stop> {
        if self.is_trash_view() || self.is_recent_view() {
            return None;
        }
        let parent = self.dir.parent()?;
        if self.trash_files_root(parent).is_some_and(|f| f == parent) {
            // The Trash view finds rows by their real path, which is where we are.
            return Some(Stop { dir: self.trash_dir.clone(), cursor_name: Some(self.dir.clone().into_os_string().into_vec()), search: None });
        }
        parent_stop(&self.dir)
    }

    /// The `files` folder of whichever of this user's Trash folders holds `path`, if any.
    pub fn trash_files_root(&self, path: &Path) -> Option<PathBuf> {
        let (home, uid) = (self.home_trash(), rustix::process::geteuid().as_raw());
        path.ancestors().filter(|a| a.file_name().is_some_and(|n| n == "files")).find(|a| trash::is_inside_trash(&home, uid, a) && !a.parent().is_some_and(|g| trash::is_inside_trash(&home, uid, g))).map(Path::to_path_buf)
    }

    /// The Trash's strip shows only while there's something in it: an empty Trash has nothing
    /// to empty, so it shows no button rather than a greyed one. A chooser can't empty it.
    pub fn trash_bar_shows(&self) -> bool {
        self.chooser.is_none() && self.listing.as_ref().is_some_and(|l| l.is_trash() && !l.is_empty())
    }

    /// Empty Trash, at the right of the Trash's strip.
    pub fn empty_trash_rect(&mut self) -> Option<Rect> {
        let b = self.layout().trash_bar;
        if b.h == 0 {
            return None;
        }
        let w = (self.text.measure("Empty Trash") as i32 + self.px(spacing::SPACE_14 * 2.0)).max(self.px(size::TARGET));
        // It takes clicks over a target's 44 px each way, the strip's full height, and is drawn
        // shorter inside that (paint_trash_bar).
        let h = self.px(size::TARGET).max(self.target(size::CONTROL_HEIGHT)).min(b.h);
        Some(Rect::new(b.right() - self.px(spacing::SPACE_12) - w, b.y + (b.h - h) / 2, w, h))
    }

    /// The folder showing has gone, or a folder above it has: deleted, moved away, or moved to a
    /// Trash. Only a folder that showed counts, here or before Back or Forward came to it: a
    /// path typed that was never there keeps the system's words for it. Each time it's found
    /// gone, as when the folder above it changes, the Trash is looked in again, on another
    /// thread, as a disk's Trash can be slow to read.
    fn folder_gone(&mut self, dir: PathBuf, above: PathBuf) {
        self.gone_looks += 1;
        let looking = self.gone_looks;
        match self.gone.as_mut().filter(|g| g.dir == dir) {
            Some(g) => {
                g.above = above.clone();
                g.looking = looking;
            }
            None => {
                let held = self.listing.as_ref().filter(|l| l.dir == dir && !l.is_trash() && !l.is_recent() && l.search().is_none()).and_then(|l| l.folder());
                let since = self.shown_before.as_ref().filter(|(d, _)| *d == dir).map(|(_, t)| *t);
                if held.is_none() && since.is_none() {
                    return;
                }
                // Said and shown at once; the Trash's answer changes it if it's there.
                self.gone = Some(Gone { dir: dir.clone(), above: above.clone(), trashed: None, looked: false, focus: None, folder: held, since, looking, restoring: None });
                self.say_gone();
            }
        }
        let Some(g) = &self.gone else { return };
        // Where the folder held open is now, from the kernel's record of it, read here, as it
        // touches no disk: the thread takes no hold on the folder.
        let now_at = g.folder.as_ref().and_then(|f| {
            use std::os::fd::AsRawFd;
            std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())).ok()
        });
        let (hub, home, uid, since) = (self.hub.clone(), self.home_trash(), rustix::process::geteuid().as_raw(), g.since);
        let _ = std::thread::Builder::new().name("gannet-gone".into()).spawn(move || {
            let trashed = look_for_gone(&home, uid, &dir, &above, now_at.as_deref(), since);
            hub.send(Msg::GoneLooked { dir, looking, trashed });
        });
    }

    /// On getting the keyboard back, looks once at whether the folder showing is still the one
    /// at its path, for what the watches can't see, such as its disk unmounted under it. One
    /// stat of each, on another thread, as a stat can hang on a disk that's stopped answering,
    /// and only one look at a time, so a hung one can't pile up threads. Not on a network share
    /// or a FUSE mount, where a folder's inode number can change from one look to the next.
    fn check_folder(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let Some(folder) = self.listing.as_ref().filter(|l| l.dir == self.dir && !l.is_trash() && !l.is_recent() && l.search().is_none()).and_then(|l| l.folder()) else { return };
        if self.loading || self.gone.is_some() || self.checking.load(Ordering::Acquire) {
            return;
        }
        // Where the folder held open really is, links resolved, and what's mounted there: both
        // from the kernel's memory, touching no disk, so nothing here can hang on a dead mount.
        let real = {
            use std::os::fd::AsRawFd;
            std::fs::read_link(format!("/proc/self/fd/{}", folder.as_raw_fd()))
        };
        let Ok(real) = real else { return };
        let mounts = gannet_core::mounts::read_mounts();
        let fs_type = mounts.iter().filter(|m| real.starts_with(&m.point)).max_by_key(|m| m.point.as_os_str().len()).map(|m| m.fs_type.clone());
        if fs_type.as_deref().is_none_or(gannet_core::mounts::inodes_may_change) {
            return;
        }
        self.checking.store(true, Ordering::Release);
        /// Says the look is over however the thread ends, a panic included.
        struct Done(Arc<AtomicBool>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let done = Done(self.checking.clone());
        let (hub, dir) = (self.hub.clone(), self.dir.clone());
        // Both stats can touch the disk, so they're here, each one call.
        let _ = std::thread::Builder::new().name("gannet-check".into()).spawn(move || {
            let _done = done;
            let id = |m: std::fs::Metadata| (m.dev(), m.ino());
            let held = folder.metadata().map(id);
            drop(folder);
            if held.is_ok() && std::fs::metadata(&dir).ok().map(id) != held.ok() {
                hub.send(Msg::NotTheSame(dir));
            }
        });
    }

    fn gone_message(g: &Gone) -> &'static str {
        if g.trashed.is_some() { "This folder was moved to the Trash" } else { "This folder was deleted or moved" }
    }

    /// Has a screen reader say the folder's gone, once.
    fn say_gone(&mut self) {
        if let Some(g) = &self.gone {
            self.gone_said = (self.gone_said.0 + 1, Self::gone_message(g).to_string());
        }
    }

    /// What's offered in place of a folder that's gone, under its message: Restore while it's
    /// in a Trash, outside a dialog for another program, and Go to the nearest folder above it. Each takes clicks across 44 px.
    pub fn gone_buttons(&mut self) -> Vec<(GoneButton, String, Rect)> {
        let Some(g) = self.gone.as_ref().filter(|_| self.listing.is_none()) else { return Vec::new() };
        // Go to first, where it shows at once; Restore, when the Trash answers, after it, so
        // Go to doesn't move from under the pointer. Tab goes the same way.
        let mut labels = vec![(GoneButton::GoTo, format!("Go to “{}”", self.crumb_label(&g.above)))];
        // A dialog for another program only picks, so it changes nothing on disk.
        if g.trashed.is_some() && self.chooser.is_none() {
            labels.push((GoneButton::Restore, "Restore".to_string()));
        }
        let area = self.layout().list;
        let (margin, gap) = (self.px(spacing::SPACE_12), self.px(spacing::SPACE_8));
        let (h, least) = (self.px(size::TARGET).max(self.target(size::CONTROL_HEIGHT)), self.px(size::TARGET));
        let room = (area.w - 2 * margin).max(least);
        let widths: Vec<i32> = labels.iter().map(|(_, t)| (self.text.measure(t).ceil() as i32 + self.px(spacing::SPACE_14 * 2.0)).clamp(least, room)).collect();
        // Go to is centred on its own. Restore goes beside it if that fits, or else under it,
        // each at least 44 px wide: a name too long for the window is cut short in its button.
        let go_x = area.x + ((area.w - widths[0]) / 2).max(margin);
        let beside = widths.get(1).is_none_or(|w| go_x + widths[0] + gap + w <= area.right() - margin);
        let rows = if beside { 1 } else { 2 };
        let block = rows * h + (rows - 1) * gap;
        // Under the message, which sits a third of the way down, and always inside the list.
        let y = (area.y + area.h / 3 + self.px(size::MESSAGE_LINE) + self.px(spacing::SPACE_12)).min(area.bottom() - block).max(area.y);
        let mut out = Vec::with_capacity(labels.len());
        for (i, ((b, t), w)) in labels.into_iter().zip(widths.iter().copied()).enumerate() {
            let r = match i {
                0 => Rect::new(go_x, y, w, h),
                _ if beside => Rect::new(go_x + widths[0] + gap, y, w, h),
                _ => Rect::new(area.x + ((area.w - w) / 2).max(margin), y + h + gap, w, h),
            };
            out.push((b, t, r));
        }
        out
    }

    fn press_gone(&mut self, b: GoneButton) {
        let Some(g) = &self.gone else { return };
        match b {
            GoneButton::Restore if self.chooser.is_some() => {}
            GoneButton::Restore => {
                // It comes back where it was, which the watch on the folder above notices. Once:
                // a second press while it's moving back would only fail.
                let busy = g.restoring.is_some_and(|id| self.jobs.iter().any(|j| j.job.id == id));
                if let Some(t) = g.trashed.clone().filter(|_| !busy) {
                    self.start_job(Request::Restore { items: vec![t] });
                    let id = self.jobs.last().map(|j| j.job.id);
                    if let Some(g) = self.gone.as_mut() {
                        g.restoring = id;
                    }
                }
            }
            GoneButton::GoTo => {
                let to = g.above.clone();
                self.navigate(to, None);
            }
        }
        self.invalidate_all();
    }

    fn focus_gone(&mut self, b: Option<GoneButton>) {
        if let Some(g) = self.gone.as_mut()
            && g.focus != b
        {
            g.focus = b;
            self.invalidate(self.layout().list);
        }
    }

    /// Keys while a folder's gone. Tab and Shift+Tab go from the list through its buttons; Left and
    /// Right go between the buttons; Enter or Space presses the one with the keyboard; Escape
    /// gives the keyboard back to the list. True if the key was used.
    fn gone_key(&mut self, sym: u32, m: Mods) -> bool {
        let buttons: Vec<GoneButton> = self.gone_buttons().into_iter().map(|b| b.0).collect();
        if buttons.is_empty() || m.ctrl || m.alt || m.logo {
            return false;
        }
        let at = self.gone.as_ref().and_then(|g| g.focus).and_then(|f| buttons.iter().position(|&b| b == f));
        let n = buttons.len();
        match sym {
            k::KEY_Tab | k::KEY_ISO_Left_Tab => {
                // The list is the stop before the first button and after the last.
                let back = m.shift || sym == k::KEY_ISO_Left_Tab;
                let next = match (at, back) {
                    (None, false) => Some(0),
                    (None, true) => Some(n - 1),
                    (Some(i), false) => (i + 1 < n).then_some(i + 1),
                    (Some(i), true) => i.checked_sub(1),
                };
                self.focus_gone(next.map(|i| buttons[i]));
                // Past the last, Tab goes on to whatever's next, as a Save dialog's name. Shift+Tab
                // from the first goes back to the list, as Tab from the list came to it.
                if next.is_none() && !back {
                    return false;
                }
            }
            k::KEY_Left | k::KEY_Right if at.is_some() => {
                let i = at.unwrap_or(0);
                let to = if sym == k::KEY_Right { (i + 1).min(n - 1) } else { i.saturating_sub(1) };
                self.focus_gone(Some(buttons[to]));
            }
            k::KEY_Return | k::KEY_KP_Enter | k::KEY_space if at.is_some() => {
                if !self.key_is_repeat {
                    self.press_gone(buttons[at.unwrap_or(0)]);
                }
            }
            k::KEY_Escape if at.is_some() => self.focus_gone(None),
            _ => return false,
        }
        true
    }

    fn set_edit(&mut self, e: Edit) {
        // Each field opened or closed is a new one, so a late paste or a screen reader's request
        // about the last can't land in it.
        if e != self.edit {
            self.edit_gen += 1;
            self.rename_room = None;
        }
        self.edit = e;
        if !matches!(self.edit, Edit::None) {
            self.focus_gone(None);
        }
        if !matches!(self.edit, Edit::Path(_)) {
            self.forget_path_folders();
            if self.suggest.take().is_some() {
                self.invalidate_all();
            }
        }
        self.invalidate(self.layout().toolbar);
        // A new folder's room above the rows goes with its field.
        self.scroll_to(self.scroll);
    }

    pub fn start_path_edit(&mut self) {
        let mut f = Field::new(&self.dir.to_string_lossy());
        f.select_all();
        self.set_edit(Edit::Path(f));
        self.read_recent_servers();
        self.update_suggestions();
    }

    fn start_filter(&mut self, initial: &str) {
        let mut f = Field::new(&self.filter);
        f.insert(initial);
        self.set_edit(Edit::Filter(f));
        self.apply_filter_field();
    }

    fn apply_filter_field(&mut self) {
        if let Edit::Filter(f) = &self.edit {
            let text = f.text.clone();
            if text != self.filter {
                self.filter = text;
                self.query_changed();
            }
        }
        self.invalidate(self.layout().toolbar);
        self.invalidate(self.layout().status);
    }

    /// Opens the filter on this folder only, as / does, even after a search.
    fn start_filter_here(&mut self) {
        self.start_filter("");
        self.set_search_below(false);
    }

    /// Opens the filter as a search of this folder and every folder below it, as Ctrl+F does,
    /// even after a filter. Where there's nothing below, as in the Trash, it only filters.
    fn start_search(&mut self) {
        self.start_filter("");
        self.set_search_below(true);
    }

    /// Makes the filter reach into the folders below, or only this one.
    fn set_search_below(&mut self, below: bool) {
        let below = below && self.can_search();
        if below != self.search_below {
            self.search_below = below;
            self.query_changed();
        }
    }

    /// The Trash and Recent views list what's in other folders, so they have nothing below.
    pub fn can_search(&self) -> bool {
        !self.is_trash_view() && !self.is_recent_view()
    }

    /// What the list is searching this folder and below for, if it's a search.
    pub fn search_query(&self) -> Option<String> {
        (self.search_below && !self.filter.is_empty() && self.can_search()).then(|| self.filter.clone())
    }

    /// The filter's text or reach has changed. What's showing narrows at once, and a search
    /// starts again from the top, stopping the one under way.
    fn query_changed(&mut self) {
        let was_search = self.req_search.is_some() || self.listing.as_ref().is_some_and(|l| l.search().is_some());
        if self.search_query().is_some() {
            self.rederive(false);
            self.start_load();
        } else if was_search {
            // Back to the folder's own rows, from the cache if they're there.
            self.rows_changing();
            self.clear_selection();
            self.cursor = 0;
            self.anchor = 0;
            self.cursor_shown = false;
            self.scroll = 0.0;
            self.show_folder();
        } else {
            self.rederive(false);
        }
        self.invalidate_all();
    }

    /// Empties the filter, ending a search.
    fn clear_filter(&mut self) {
        self.search_below = false;
        if !self.filter.is_empty() {
            self.filter.clear();
            self.query_changed();
        }
    }

    fn commit_path(&mut self, text: &str) {
        self.set_edit(Edit::None);
        // A server's address connects to it, and a file: URI is a path.
        match servers::parse(text) {
            Some(Ok(address)) => return self.connect_to(address),
            Some(Err(why)) => {
                self.notice(why);
                return self.invalidate_all();
            }
            None => {}
        }
        if let Some(p) = gannet_core::uri::from_file_uri(text.trim()) {
            return self.navigate(clean(&p), None);
        }
        let expanded = expand_home(text, self.places.first().map(|p| p.path.as_path()));
        if !expanded.is_absolute() {
            self.notice("Enter a full path, starting with / or ~".to_string());
            self.invalidate_all();
            return;
        }
        self.navigate(clean(&expanded), None);
    }

    fn type_ahead(&mut self, s: &str) {
        if self.type_ahead_at.elapsed() > TYPE_AHEAD_RESET {
            self.type_ahead.clear();
        }
        self.type_ahead_at = Instant::now();
        self.type_ahead.push_str(&s.to_lowercase());
        let Some(l) = self.listing.clone() else { return };
        let needle = self.type_ahead.clone();
        let n = self.rows.len();
        if n == 0 {
            return;
        }
        // Pressing one letter over and over walks through the names starting with it.
        let mut letters = needle.chars();
        let first = letters.next();
        let repeating = needle.chars().count() > 1 && letters.all(|c| Some(c) == first);
        let needle = if repeating { first.map_or(String::new(), String::from) } else { needle };
        // Otherwise the current row stays if it still matches. A first key looks past it,
        // unless no cursor is showing yet, when the top row counts too.
        let single = needle.chars().count() == 1;
        let start = if single && self.cursor_shown { self.cursor + 1 } else { self.cursor };
        let matches = |row: usize| String::from_utf8_lossy(l.name(self.rows[row])).to_lowercase().starts_with(&needle);
        if let Some(found) = (0..n).map(|d| (start + d) % n).find(|&r| matches(r)) {
            self.move_cursor(found, Mods::default());
        }
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        let Some(l) = &self.listing else { return Vec::new() };
        self.selected_ids().into_iter().map(|i| l.path(i)).collect()
    }

    /// The Trash's `files` and `info` folders have to stay paired, so items can only
    /// leave as copies, or be deleted for good.
    fn trash_is_read_only(&mut self) {
        self.notice("Items in the Trash can't be changed. Copy them out, or delete them for good".into());
    }

    fn start_job(&mut self, r: Request) {
        let kind = match r {
            Request::Undo(_) => JobKind::Undo,
            Request::Redo(_) => JobKind::Redo,
            Request::Delete { .. } | Request::Copy { .. } | Request::Link { .. } => JobKind::EndsUndo,
            _ => JobKind::Change,
        };
        if matches!(kind, JobKind::Change | JobKind::EndsUndo) {
            self.redo.clear();
            self.change_epoch += 1;
        }
        let job = self.engine.start(r);
        self.jobs.push(JobView { job, started: Instant::now(), kind, selection_epoch: self.selection_epoch, change_epoch: self.change_epoch, say_made: false });
    }

    /// Goes to the folder the row under the cursor is in, or the first one selected, with it
    /// selected there.
    fn show_in_folder(&mut self) {
        let Some(l) = self.listing.clone() else { return };
        let id = self.rows.get(self.cursor).copied().filter(|&i| self.cursor_shown && (self.sel_count == 0 || self.is_selected(i))).or_else(|| self.selected_ids().first().copied());
        let Some(path) = id.map(|i| l.path(i)) else { return };
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return };
        // Back comes back to Recent, on this file.
        let from = self.current_stop();
        self.history.visit(from);
        self.open_selecting(dir.to_path_buf(), vec![name.as_encoded_bytes().to_vec()]);
    }

    fn recent_is_read_only(&mut self) {
        self.notice("Recent only lists files. Use Show in folder to change one".into());
    }

    /// Whether what's dragged from here can only leave as copies: the Trash's items, whose two
    /// folders have to stay paired, and Recent's or a search's, which list files from elsewhere.
    fn copies_only(&self) -> bool {
        self.in_trash() || self.is_recent_view() || self.search_query().is_some()
    }

    /// Recent and search results list files from many folders, so there's nowhere in the list
    /// to drop onto.
    fn list_takes_no_drops(&self) -> bool {
        self.in_trash() || self.is_recent_view() || self.search_query().is_some()
    }

    pub(crate) fn in_trash(&self) -> bool {
        trash::is_inside_trash(&self.home_trash(), rustix::process::geteuid().as_raw(), &self.dir)
    }

    fn put_on_clipboard(&mut self, cut: bool) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        self.cmds.push(Cmd::SetClipboard(clipboard::encode(&paths, cut)));
        // A copy leaves an empty list as it was, so the screen reader's snapshot isn't redone.
        if cut {
            self.cut_paths = Arc::new(paths);
        } else if !self.cut_paths.is_empty() {
            self.cut_paths = Arc::default();
        }
        self.invalidate_list();
    }

    fn paste_files(&mut self, mime: &str, data: &[u8], dest: PathBuf) {
        let (paths, cut) = clipboard::parse(mime, data);
        if paths.is_empty() {
            self.notice("There are no files on the clipboard to paste".into());
            return;
        }
        if cut {
            // It only moves once: a second paste would look for files no longer there.
            if !self.cut_paths.is_empty() {
                self.cut_paths = Arc::default();
            }
            self.cmds.push(Cmd::ClearClipboard);
            self.invalidate_list();
            self.start_job(Request::Move { sources: paths, dest });
        } else {
            self.start_job(Request::Copy { sources: paths, dest });
        }
    }

    fn start_rename(&mut self) {
        let Some(l) = self.listing.clone() else { return };
        let ids = self.selected_ids();
        let [id] = ids.as_slice() else {
            // An Open or Save dialog renames one item at a time, as its menu says, and so does a
            // search: its matches come from many folders, and the names they'd clash with are in each.
            if ids.len() > 1 && (self.chooser.is_some() || self.search_query().is_some()) {
                self.notice("Select one item to rename it".into());
            } else if ids.len() > 1 {
                // In the order they're listed, which is the order a running number counts in.
                let items = ids.iter().map(|&i| (l.path(i), l.name(i).to_vec(), l.kind(i).is_dirlike())).collect();
                let taken = (0..l.len() as u32).map(|i| l.name(i).to_vec()).collect();
                self.set_edit(Edit::None);
                self.edit_gen += 1;
                self.dialog = Some(Dialog::RenameMany(Box::new(RenameMany::new(items, taken))));
                self.invalidate_all();
            }
            return;
        };
        let name = l.name(*id).to_vec();
        let mut field = Field::new(&String::from_utf8_lossy(&name));
        if l.kind(*id).is_dirlike() {
            field.select_all();
        } else {
            field.select_stem();
        }
        if let Some(row) = self.rows.iter().position(|i| i == id) {
            self.cursor = row;
            self.ensure_visible();
        }
        self.edit_gen += 1;
        self.edit = Edit::Rename { initial: field.text.clone(), name, path: l.path(*id), field };
        self.scroll_to(self.scroll);
        self.invalidate_all();
    }

    fn start_new_folder(&mut self) {
        let mut f = Field::new("New Folder");
        f.select_all();
        self.edit_gen += 1;
        self.edit = Edit::NewFolder(f);
        // Its row goes above the first, and the rows below move down to make room.
        self.scroll_to(f64::NEG_INFINITY);
        self.invalidate_all();
    }

    /// The selection is the one a trash or delete is already removing: it stays selected until
    /// the list is read again, and a second press would only find the files gone.
    fn already_removing(&self) -> bool {
        self.removing.as_ref().is_some_and(|r| r.selection_epoch == self.selection_epoch)
    }

    fn trash_selection(&mut self) {
        if self.already_removing() {
            return;
        }
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        // Items already in the Trash have nowhere further to go.
        if self.in_trash() {
            self.dialog = Some(Dialog::ConfirmDelete { paths, at: 1, empty: false });
            self.invalidate_all();
            return;
        }
        let n = paths.len();
        self.start_job(Request::Trash { paths });
        self.remember_removing(n);
    }

    /// Remembers the selection the job just started is trashing or deleting, `n` items, so the
    /// item that takes their place can be selected once they've left the list.
    fn remember_removing(&mut self, n: usize) {
        let (Some(l), Some(job)) = (self.listing.clone(), self.jobs.last().map(|j| j.job.id)) else { return };
        // A dialog is over the list while it asks, so the selection is the one it asked about.
        let Some(row) = self.rows.iter().position(|&i| self.is_selected(i)).filter(|_| self.sel_count == n) else { return };
        let ids: Vec<u32> = self.rows[row..].iter().copied().filter(|&i| self.is_selected(i)).collect();
        let keys = ids.iter().map(|&i| l.key(i).into_owned()).collect();
        let names = ids.iter().map(|&i| l.name(i).to_vec()).collect();
        self.removing = Some(Removing { job, keys, names, row, selection_epoch: self.selection_epoch, finished: false });
    }

    /// Once the items being trashed or deleted have left the list, selects the one that took
    /// the first one's place, or the new last one, if nothing else is selected. Called when a
    /// list has been read in full, and when the job finishes.
    fn settle_removing(&mut self) {
        let Some(r) = &self.removing else { return };
        // A selection the user made, or a file that couldn't go, stays as it is.
        let theirs = r.selection_epoch != self.selection_epoch || self.sel_count > 0;
        let gone = !theirs && self.listing.as_ref().is_some_and(|l| !(0..l.len() as u32).any(|i| r.names.contains(l.name(i)) && r.keys.contains(&*l.key(i))));
        if gone {
            let row = r.row.min(self.rows.len().saturating_sub(1));
            self.removing = None;
            if let Some(&id) = self.rows.get(row) {
                self.cursor = row;
                self.anchor = row;
                self.cursor_shown = true;
                self.set_selected(id, true);
                // A selection change like any other: a job that finishes later leaves it be.
                self.selection_epoch += 1;
                self.ensure_visible();
            }
        } else if r.selection_epoch != self.selection_epoch || (r.finished && !self.loading) {
            self.removing = None;
        }
    }

    fn ask_delete(&mut self) {
        if self.already_removing() {
            return;
        }
        let paths = self.selected_paths();
        if !paths.is_empty() {
            // Cancel has the focus: Enter shouldn't destroy anything by reflex.
            self.dialog = Some(Dialog::ConfirmDelete { paths, at: 1, empty: false });
            self.invalidate_all();
        }
    }

    fn on_op(&mut self, e: ops::Event) {
        match e {
            ops::Event::Progress(_) => self.invalidate(self.layout().notices),
            ops::Event::Conflict(c) => self.ask_or_queue(Asked::Conflict(c)),
            ops::Event::Expands(q) => self.ask_or_queue(Asked::Expands(q)),
            ops::Event::Error { path, message, .. } => {
                // A message about no one item comes without a path.
                if path.as_os_str().is_empty() {
                    self.notice(message);
                } else {
                    let name = path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
                    self.notice(format!("{}: {message}", gannet_core::bidi::isolate(&name)));
                }
            }
            ops::Event::Finished(o) => {
                self.answer_drop(&o);
                let view = self.jobs.iter().position(|j| j.job.id == o.job).map(|i| self.jobs.remove(i));
                if self.jobs_ended.len() >= 16 {
                    self.jobs_ended.remove(0);
                }
                self.jobs_ended.push((o.job, !o.cancelled && o.errors == 0));
                // A new folder that wasn't made has nothing to wait for.
                // Nor one made somewhere this folder isn't read again from, as by another path.
                if self.landing.as_ref().is_some_and(|l| l.1 == o.job) && (o.cancelled || o.errors > 0 || o.created.is_empty() || !o.touched.contains(&self.dir)) {
                    self.landing = None;
                }
                let selection_untouched = view.as_ref().is_some_and(|v| v.selection_epoch == self.selection_epoch);
                if o.cancelled
                    && let Some(v) = &view
                {
                    // The user asked for it, so it only tells. A move taken back says so.
                    self.note(o.stopped.clone().unwrap_or_else(|| format!("Stopped: {}", v.job.label)));
                }
                if let (Some(v), [made]) = (&view, o.created.as_slice())
                    && v.say_made
                    && !o.cancelled
                {
                    let file = made.file_name().unwrap_or_default().to_string_lossy();
                    let folder = made.parent().map_or_else(String::new, |d| d.file_name().map_or_else(|| d.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned()));
                    self.note(format!("Made “{file}” in {}", gannet_core::bidi::isolate(&folder)));
                }
                let kind = view.as_ref().map(|v| v.kind);
                let changed_since = view.as_ref().is_some_and(|v| v.change_epoch != self.change_epoch);
                if let (Some(k @ (JobKind::Undo | JobKind::Redo)), Some((done, total))) = (kind, o.reversed)
                    && done < total
                    && total > 1
                    && !o.cancelled
                {
                    let verb = if k == JobKind::Undo { "Undid" } else { "Redid" };
                    self.notice(format!("{verb} {done} of {total} changes. The others were left as they were"));
                }
                match (kind, o.undo) {
                    // Something new began while it ran, and that clears redo.
                    (Some(JobKind::Undo), Some(_)) if changed_since => {}
                    (Some(JobKind::Undo), Some(u)) => push_capped(&mut self.redo, u),
                    (_, Some(u)) => push_capped(&mut self.undo, u),
                    (Some(JobKind::EndsUndo), None) => {
                        self.undo.clear();
                        self.redo.clear();
                    }
                    _ => {}
                }
                // Another disk's Trash may not be watched, and the Trash view shows it too.
                let trash_touched = self.is_trash_view() && o.touched.iter().any(|t| self.trash_files_root(t).is_some());
                // A search shows what's in every folder below, which only this folder is watched for.
                let search_touched = self.search_query().is_some() && o.touched.iter().any(|t| t.starts_with(&self.dir));
                if o.touched.contains(&self.dir) || trash_touched || search_touched {
                    use std::os::unix::ffi::OsStrExt;
                    // A selection made since the job began is the user's, and stays.
                    // A search's rows are known by their paths, and can be anywhere below.
                    self.pending_select = if search_touched {
                        o.created.iter().filter(|_| selection_untouched).filter(|p| p.starts_with(&self.dir)).map(|p| p.as_os_str().as_bytes().to_vec()).collect()
                    } else {
                        o.created.iter().filter(|_| selection_untouched).filter(|p| p.parent() == Some(self.dir.as_path())).filter_map(|p| p.file_name()).map(|n| n.as_bytes().to_vec()).collect()
                    };
                    self.reload_at = None;
                    self.reload();
                }
                if let Some(r) = self.removing.as_mut().filter(|r| r.job == o.job) {
                    r.finished = true;
                    self.settle_removing();
                }
                self.clamp_scroll();
                self.invalidate_all();
                if self.quit_when_idle && self.jobs.is_empty() {
                    self.cmds.push(Cmd::Quit);
                }
            }
        }
    }

    pub fn dialog_buttons(d: &Dialog) -> Vec<DialogButton> {
        let b = |label: &'static str, key, danger| DialogButton { label: label.into(), key, danger };
        match d {
            Dialog::Conflict { conflict, .. } => {
                let mut v = Vec::new();
                if conflict.can_replace {
                    // No letter: this one sends the old item to the Trash, so it takes a deliberate choice.
                    v.push(b(if conflict.both_folders { "Merge" } else { "Replace" }, "", !conflict.both_folders));
                }
                v.push(b("Skip", "S", false));
                v.push(b("Keep both", "K", false));
                v.push(b("Cancel", "Esc", false));
                v
            }
            Dialog::Expands { .. } => vec![b("Keep going", "K", false), b("Stop", "Esc", false)],
            Dialog::ConfirmDelete { empty: true, .. } => vec![b("Empty Trash", "E", true), b("Cancel", "Esc", false)],
            Dialog::ConfirmDelete { .. } => vec![b("Delete", "D", true), b("Cancel", "Esc", false)],
            Dialog::ConfirmQuit { .. } => vec![b("Stop them and close", "S", true), b("Keep working", "Esc", false)],
            // No letter: replacing loses what's there, so it takes a deliberate choice.
            Dialog::ConfirmReplace { .. } => vec![b("Replace", "", true), b("Cancel", "Esc", false)],
            Dialog::Unlock { .. } => vec![b("Unlock", "", false), b("Cancel", "Esc", false)],
            Dialog::RenameMany(_) => vec![b("Rename", "", false), b("Cancel", "Esc", false)],
            // No letter, and Enter never presses it: erasing a drive takes a deliberate choice.
            Dialog::Format(_) => {
                let [erase, cancel] = FormatAsk::buttons();
                vec![DialogButton { label: erase, key: "", danger: true }, DialogButton { label: cancel, key: "Esc", danger: false }]
            }
            // Escape cancels, whatever the last button says.
            Dialog::Server(a) => {
                let labels = a.buttons();
                let n = labels.len();
                labels.into_iter().enumerate().map(|(i, label)| DialogButton { label, key: if i + 1 == n { "Esc" } else { "" }, danger: false }).collect()
            }
        }
    }

    /// The text a dialog's title is drawn in: the bold of the interface's font, as many times the
    /// body text's size as dialog-title is to body, so it follows the window's scale and larger
    /// text, with the body's fonts behind it for what the bold hasn't. Made the first time a
    /// dialog is laid out, so a window that never shows one never loads the bold, and again when the
    /// bold or the body's font changes. Until fontconfig has said which file the bold is, the one
    /// it said last time is used, or with none, the body's fonts alone.
    pub(crate) fn title_text(&mut self) -> &mut Text {
        use gannet_core::tokens::type_scale::ui;
        let px = self.text.px() * ui::DIALOG_TITLE / ui::BODY;
        let hinted = self.text.hinted();
        let t = self.title_text.get_or_insert_with(|| {
            const BOLD: crate::docview::Role = crate::docview::Role::Bold;
            let bold = self.title_bold.clone().or_else(|| self.cache_home.as_deref().and_then(|home| crate::text::cached_font(home, BOLD.cache_name())));
            // A bold that isn't the one remembered reaches `title_bold`, and the titles are made
            // again with it.
            if !std::mem::replace(&mut self.title_bold_asked, true) && let Some(home) = &self.cache_home {
                let hub = self.hub.clone();
                crate::docview::find_fonts(Some(home.clone()), &[BOLD], move |role, path, index| hub.send(Msg::DocFont(role, path, index)));
            }
            crate::text::title_text(px, hinted, self.colors.dark, bold, &self.text)
        });
        t.set_size(px, hinted);
        t
    }

    /// A dialog's title in the lines it's drawn in, `max` wide: one, or two for a long one.
    pub(crate) fn title_lines(&mut self, title: &str, max: f32) -> Vec<String> {
        let t = self.title_text();
        crate::text::title_lines(title, max, |s| t.measure(s))
    }

    /// A dialog's title in the lines it's drawn in: one, or two for a long one. "Rename 12
    /// items" is never long, so it keeps one line.
    pub(crate) fn dialog_title(&mut self, d: &Dialog) -> Vec<String> {
        match d {
            Dialog::Server(a) => self.server_layout(a).title,
            Dialog::Format(a) => self.format_layout(a).title,
            Dialog::RenameMany(rm) => vec![rm.title()],
            _ => {
                let (title, _) = self.dialog_text(d);
                let max = (self.px(size::DIALOG_WIDTH).min(self.w) - self.px(spacing::SPACE_16 * 2.0)) as f32;
                self.title_lines(&title, max)
            }
        }
    }

    /// How many lines a plain dialog's title takes.
    fn dialog_title_rows(&mut self, d: &Dialog) -> i32 {
        self.dialog_title(d).len() as i32
    }

    /// The message under a plain dialog's title, in the lines it's drawn in. In a short window,
    /// the lines that don't fit above the buttons go, the last one kept ending in "…". A screen
    /// reader still has them all.
    pub(crate) fn dialog_message(&mut self, d: &Dialog) -> Vec<String> {
        let (_, body) = self.dialog_text(d);
        let max = (self.px(size::DIALOG_WIDTH).min(self.w) - self.px(spacing::SPACE_16 * 2.0)) as f32;
        let text = &mut self.text;
        let mut lines = crate::connect::wrap(&body, max, |s| text.measure(s));
        let rows = self.dialog_title_rows(d);
        let room = (self.h - self.dialog_around_message(Self::dialog_has_line(d), rows)) / self.px(size::DIALOG_LINE).max(1);
        let text = &mut self.text;
        crate::connect::cut(&mut lines, room.max(0) as usize, max, |s| text.measure(s));
        lines
    }

    /// Whether a plain dialog has a line above its buttons: a checkbox or a passphrase.
    fn dialog_has_line(d: &Dialog) -> bool {
        matches!(d, Dialog::Conflict { .. } | Dialog::Unlock { .. })
    }

    /// How much of a plain dialog's height everything but its message takes.
    fn dialog_around_message(&self, line: bool, title_rows: i32) -> i32 {
        let line = if line { self.dialog_line_h() + self.px(spacing::SPACE_10) } else { 0 };
        self.px(spacing::SPACE_12) + title_rows * self.px(size::DIALOG_LINE) + self.px(spacing::SPACE_4) + line + self.dialog_button_h() + self.px(spacing::SPACE_12)
    }

    /// What a dialog asks, and the line under it, as it's drawn and as a screen reader says it.
    /// A dialog with more to say has more lines under it, each after a newline.
    pub fn dialog_text(&self, d: &Dialog) -> (String, String) {
        let name = |p: &Path| p.file_name().map_or_else(|| p.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
        match d {
            Dialog::Conflict { conflict, .. } => {
                let t = if conflict.both_folders { format!("A folder named “{}” is already here", name(&conflict.target)) } else { format!("“{}” is already here", name(&conflict.target)) };
                let body = if conflict.both_folders {
                    "Merge puts the contents together and asks about any clashes."
                } else if conflict.can_replace {
                    "Replace trashes the old one. Keep both renames the new one."
                } else {
                    "One's a file and the other's a folder, so it can't be replaced."
                };
                (t, body.to_string())
            }
            // The question is too long for one line, so it takes two, and what it has unpacked a
            // third.
            Dialog::Expands { question, .. } => {
                let body = format!("Keep going or Stop?\n“{}” is {}, and has unpacked {} so far.", name(&question.archive), crate::format::size(question.size), crate::format::size(question.written));
                ("This archive unpacks to far more than its size.".to_string(), body)
            }
            Dialog::ConfirmDelete { paths, empty: true, .. } => {
                let t = match paths.len() {
                    1 => "Delete the one item in the Trash for good?".to_string(),
                    n => format!("Delete all {n} items in the Trash for good?"),
                };
                // A disk that didn't answer keeps its items, and the question shouldn't hide that.
                let more = if self.load_error.is_some() { " A disk that couldn't be read keeps its items." } else { "" };
                (t, format!("This can't be undone.{more}"))
            }
            Dialog::ConfirmDelete { paths, .. } => {
                let t = match paths.as_slice() {
                    [one] => format!("Delete “{}” for good?", name(one)),
                    many => format!("Delete {} for good?", crate::format::count(many.len(), "item", "items")),
                };
                (t, "This can't be undone.".to_string())
            }
            Dialog::ConfirmReplace { paths, existing, .. } => {
                let t = match existing.as_slice() {
                    [one] => format!("Replace “{}”?", crate::chooser::shown_name(one)),
                    many => format!("Replace {} of the {} files?", many.len(), paths.len()),
                };
                let folder = existing.first().and_then(|p| p.parent()).map_or_else(String::new, |d| self.crumb_label(d));
                let body = if existing.len() == 1 { format!("It's already in “{folder}”. Replacing it overwrites what's there.") } else { format!("They're already in “{folder}”. Replacing them overwrites what's there.") };
                (t, body)
            }
            Dialog::ConfirmQuit { .. } => ("Operations are still running".to_string(), "Closing stops them. Whatever's finished stays finished.".to_string()),
            Dialog::Unlock { volume, error, waiting, .. } => {
                let line = if *waiting { "Unlocking…".to_string() } else { error.clone().unwrap_or_else(|| "It's encrypted. Type its passphrase to open it.".to_string()) };
                (format!("Unlock “{}”", Self::drive_name(volume)), line)
            }
            Dialog::RenameMany(d) => (d.title(), d.summary().0),
            Dialog::Server(a) => (a.title(), a.body()),
            Dialog::Format(a) => (a.title(), a.warning()),
        }
    }

    /// The button Enter presses: the one picked, or in the rename dialog, Rename while a field
    /// has the keyboard.
    pub fn dialog_default(d: &Dialog) -> usize {
        match d {
            Dialog::Conflict { at, .. } | Dialog::Expands { at, .. } | Dialog::ConfirmDelete { at, .. } | Dialog::ConfirmQuit { at } | Dialog::Unlock { at, .. } | Dialog::ConfirmReplace { at, .. } => *at,
            Dialog::RenameMany(d) => if let Focus::Button(i) = d.focus { i } else { 0 },
            Dialog::Server(a) => a.default_button(),
            // Enter presses only Cancel, and only while it has the keyboard. No button is the
            // default otherwise.
            Dialog::Format(a) => if a.focus == FormatStop::Button(crate::format_drive::CANCEL) { crate::format_drive::CANCEL } else { usize::MAX },
        }
    }

    /// Conflicts appear on their own, so Enter means Skip and nothing is answered in the
    /// moment after one pops up.
    fn show_conflict(&mut self, conflict: Conflict) {
        let at = usize::from(conflict.can_replace);
        self.dialog = Some(Dialog::Conflict { conflict, apply_to_all: false, at });
        self.dialog_guard = Some(Instant::now());
    }

    /// A job's question: asked now, or once the dialog that's open is closed.
    fn ask_or_queue(&mut self, q: Asked) {
        if self.dialog.is_none() {
            self.show_asked(q);
            self.invalidate_all();
        } else {
            self.pending_questions.push(q);
        }
    }

    /// Asks a job's question. An archive unpacking to far more than its size appears on its
    /// own too, so it's guarded the same way, and Enter means Stop: an archive like that is
    /// most likely a zip bomb.
    fn show_asked(&mut self, q: Asked) {
        match q {
            Asked::Conflict(c) => self.show_conflict(c),
            Asked::Expands(question) => {
                self.dialog = Some(Dialog::Expands { question, at: 1 });
                self.dialog_guard = Some(Instant::now());
            }
            // It appears on its own, so typing meant for the window doesn't answer it, and a
            // paste asked for before mustn't land in it.
            Asked::Server(a) => {
                self.edit_gen += 1;
                self.dialog = Some(Dialog::Server(a));
                self.dialog_guard = Some(Instant::now());
            }
        }
    }

    /// Asks the next question a job is waiting on, if there is one.
    fn show_next_asked(&mut self) {
        if !self.pending_questions.is_empty() {
            let q = self.pending_questions.remove(0);
            self.show_asked(q);
        } else if self.dialog.is_none()
            && let Some(t) = self.pending_format.take()
            && self.volumes.iter().any(|v| v.drive == t.drive && v.identity == t.identity)
            && !self.drives_busy.contains(&t.drive)
        {
            self.open_format(t);
        }
    }

    pub(crate) fn dialog_guarded(&self) -> bool {
        self.dialog_guard.is_some_and(|t| t.elapsed() < DIALOG_GUARD)
    }

    /// When the last clash was asked.
    pub(crate) fn dialog_asked(&self) -> Option<Instant> {
        self.dialog_guard
    }

    fn press_dialog_button(&mut self, i: usize) {
        let Some(d) = self.dialog.take() else { return };
        let buttons = Self::dialog_buttons(&d);
        let Some(label) = buttons.get(i).map(|b| b.label.clone()) else {
            self.dialog = Some(d);
            return;
        };
        let label: &str = &label;
        match d {
            Dialog::Conflict { conflict, apply_to_all, .. } => {
                let choice = match label {
                    "Replace" | "Merge" => Choice::Replace,
                    "Skip" => Choice::Skip,
                    "Keep both" => Choice::KeepBoth,
                    _ => Choice::Cancel,
                };
                let _ = conflict.reply.send(Answer { choice, apply_to_all });
            }
            Dialog::Expands { question, .. } => {
                let _ = question.reply.send(label == "Keep going");
            }
            Dialog::ConfirmDelete { paths, empty, .. } => {
                if label == "Delete" || label == "Empty Trash" {
                    let n = paths.len();
                    self.start_job(Request::Delete { paths });
                    // Emptying the Trash leaves nothing to take their place.
                    if !empty {
                        self.remember_removing(n);
                    }
                }
            }
            Dialog::Unlock { volume, field, error, waiting: true, at } if label == "Unlock" => {
                // Already being tried: a second press waits with the first.
                self.dialog = Some(Dialog::Unlock { volume, field, at, error, waiting: true });
                return;
            }
            Dialog::Unlock { volume, field, error, .. } => {
                if label == "Unlock" {
                    // Kept open, waiting, until udisks2 says whether it worked.
                    let busy = self.drive_busy(&volume);
                    let waiting = !field.text.is_empty() && self.drive_act(volume.clone(), Doing::Unlock(field.text.clone()));
                    if waiting {
                        self.opening = Some((volume.block.clone(), self.dir.clone()));
                    }
                    let error = if busy { Some("Something's already under way on this drive. Try again in a moment.".to_string()) } else { error };
                    self.dialog = Some(Dialog::Unlock { volume, field, at: 0, error, waiting });
                    self.invalidate_all();
                    return;
                }
                // Cancelled: if it was already being tried, the window stays where it is.
                self.opening = None;
                // Nor in a field that has the keyboard after it.
                self.edit_gen += 1;
            }
            Dialog::ConfirmReplace { paths, .. } => {
                if label == "Replace" {
                    self.chooser_done(paths);
                }
            }
            Dialog::RenameMany(d) => {
                if label == "Rename" {
                    // The line under the names says what's stopping it.
                    if !d.can_rename() {
                        self.dialog = Some(Dialog::RenameMany(d));
                        self.invalidate_all();
                        return;
                    }
                    self.start_job(Request::RenameMany { renames: d.renames() });
                }
            }
            Dialog::Format(mut a) => {
                if i == crate::format_drive::ERASE {
                    match a.ready() {
                        Some((kind, label)) => self.start_format(*a, kind, label),
                        // What's stopping it is said where it is, and the keyboard goes there.
                        None => {
                            a.focus = if a.name.error.is_some() { FormatStop::Name } else { FormatStop::Kind };
                            self.edit_gen += 1;
                            self.dialog = Some(Dialog::Format(a));
                            self.invalidate_all();
                            return;
                        }
                    }
                }
                // A paste asked for in its name mustn't land in a field after it.
                self.edit_gen += 1;
            }
            Dialog::Server(a) => {
                let reply = a.answer_for(i);
                let connect = a.connect;
                if a.declines(i) {
                    self.connect_cancelled = Some(connect);
                }
                a.answer(reply);
                // A paste asked for in it mustn't land in a field after it.
                self.edit_gen += 1;
            }
            Dialog::ConfirmQuit { .. } => {
                if label != "Keep working" {
                    self.jobs.iter().for_each(|j| j.job.cancel());
                    self.quit_when_idle = true;
                    if self.jobs.is_empty() {
                        self.cmds.push(Cmd::Quit);
                    }
                }
            }
        }
        // Any other job's question is next.
        self.show_next_asked();
        self.invalidate_all();
    }

    /// Keys in the rename dialog. Typing goes to Find or Replace, whichever has the keyboard, and
    /// Enter renames from either. Tab goes round the fields and buttons, and Up, Down, Page Up and
    /// Page Down scroll the names.
    fn rename_dialog_key(&mut self, sym: u32, utf8: &str, m: Mods) {
        let shown = self.rename_rows_shown();
        let Some(Dialog::RenameMany(d)) = self.dialog.as_mut() else { return };
        let page = shown.saturating_sub(1).max(1);
        match sym {
            k::KEY_Escape => return self.press_dialog_button(1),
            k::KEY_Return | k::KEY_KP_Enter => {
                let i = if let Focus::Button(i) = d.focus { i } else { 0 };
                return self.press_dialog_button(i);
            }
            k::KEY_Tab | k::KEY_ISO_Left_Tab => d.tab(m.shift || sym == k::KEY_ISO_Left_Tab, 2),
            k::KEY_Up => d.scroll = d.scroll.saturating_sub(1),
            k::KEY_Down => d.scroll += 1,
            k::KEY_Page_Up => d.scroll = d.scroll.saturating_sub(page),
            k::KEY_Page_Down => d.scroll += page,
            k::KEY_Left | k::KEY_Right if matches!(d.focus, Focus::Button(_)) => d.focus = Focus::Button(usize::from(sym == k::KEY_Right)),
            k::KEY_v if m.ctrl && d.field_mut().is_some() => {
                self.cmds.push(Cmd::ReadClipboard(Paste::IntoField { edit: self.edit_gen }));
                return;
            }
            _ => {
                let Some(f) = d.field_mut() else { return };
                match sym {
                    k::KEY_Left => f.left(m.ctrl, m.shift),
                    k::KEY_Right => f.right(m.ctrl, m.shift),
                    k::KEY_Home => f.move_to(0, m.shift),
                    k::KEY_End => f.move_to(f.text.len(), m.shift),
                    k::KEY_BackSpace => f.backspace(m.ctrl),
                    k::KEY_Delete => f.delete(m.ctrl),
                    k::KEY_a if m.ctrl => f.select_all(),
                    _ if !m.ctrl && !m.alt && !m.logo && !utf8.is_empty() && !utf8.chars().any(char::is_control) => f.insert(utf8),
                    _ => return,
                }
                d.update();
            }
        }
        d.clamp_scroll(shown);
        self.invalidate_all();
    }

    fn dialog_key(&mut self, sym: u32, utf8: &str, m: Mods) {
        if self.dialog_guarded() {
            return;
        }
        if matches!(self.dialog, Some(Dialog::RenameMany(_))) {
            return self.rename_dialog_key(sym, utf8, m);
        }
        if matches!(self.dialog, Some(Dialog::Server(_))) {
            return self.server_dialog_key(sym, utf8, m);
        }
        if matches!(self.dialog, Some(Dialog::Format(_))) {
            return self.format_dialog_key(sym, utf8, m);
        }
        let Some(d) = self.dialog.as_mut() else { return };
        let buttons = Self::dialog_buttons(d);
        let n = buttons.len();
        if let Dialog::Unlock { field, waiting, .. } = d {
            // Typing goes to the passphrase, and it's left alone while it's being tried.
            let edited = !*waiting && match sym {
                k::KEY_BackSpace => {
                    field.backspace(false);
                    true
                }
                k::KEY_Delete => {
                    field.delete(false);
                    true
                }
                k::KEY_Left => {
                    field.left(false, false);
                    true
                }
                k::KEY_Right => {
                    field.right(false, false);
                    true
                }
                k::KEY_Home => {
                    field.move_to(0, false);
                    true
                }
                k::KEY_End => {
                    field.move_to(field.text.len(), false);
                    true
                }
                k::KEY_Return | k::KEY_KP_Enter | k::KEY_Escape | k::KEY_Tab => false,
                // A passphrase from a password manager is pasted, not retyped.
                k::KEY_v if m.ctrl => {
                    self.cmds.push(Cmd::ReadClipboard(Paste::IntoField { edit: self.edit_gen }));
                    false
                }
                _ if !utf8.is_empty() && !utf8.chars().any(char::is_control) => {
                    field.insert(utf8);
                    true
                }
                _ => false,
            };
            if edited || (*waiting && sym != k::KEY_Escape) {
                return self.invalidate_all();
            }
        }
        let at = match d {
            Dialog::Conflict { at, .. } | Dialog::Expands { at, .. } | Dialog::ConfirmDelete { at, .. } | Dialog::ConfirmQuit { at } | Dialog::Unlock { at, .. } | Dialog::ConfirmReplace { at, .. } => at,
            // Have their own keys, above.
            Dialog::RenameMany(_) | Dialog::Server(_) | Dialog::Format(_) => return,
        };
        match sym {
            k::KEY_Left => *at = (*at + n - 1) % n,
            k::KEY_Right | k::KEY_Tab => *at = (*at + 1) % n,
            k::KEY_Return | k::KEY_KP_Enter => {
                let i = *at;
                return self.press_dialog_button(i);
            }
            k::KEY_Escape => return self.press_dialog_button(n - 1),
            _ => {
                if let Dialog::Conflict { apply_to_all, .. } = d
                    && utf8.eq_ignore_ascii_case("a")
                {
                    *apply_to_all = !*apply_to_all;
                } else if let Some(i) = buttons.iter().position(|b| !utf8.is_empty() && b.key.eq_ignore_ascii_case(utf8)) {
                    return self.press_dialog_button(i);
                }
            }
        }
        self.invalidate_all();
    }

    /// The open dialog's box, or with none, a dialog's with a line above its buttons.
    #[cfg(any(test, feature = "bench"))]
    pub fn dialog_rect(&mut self) -> Rect {
        match self.dialog.take() {
            Some(d) => {
                let r = self.dialog_rect_for(&d);
                self.dialog = Some(d);
                r
            }
            None => self.dialog_rect_sized(true, 1),
        }
    }

    /// The size the tokens give, made taller by what the 44 px buttons have over control-height,
    /// what the line above them, when it has one, has over check-row, and a line for a title
    /// that takes two.
    fn dialog_rect_sized(&self, line: bool, title_rows: i32) -> Rect {
        let grow = self.dialog_button_h() - self.px(size::CONTROL_HEIGHT) + if line { self.dialog_line_h() - self.px(size::CHECK_ROW) } else { 0 } + (title_rows - 1).max(0) * self.px(size::DIALOG_LINE);
        let (w, h) = (self.px(size::DIALOG_WIDTH).min(self.w), (self.px(size::DIALOG_HEIGHT) + grow).min(self.h));
        Rect::new((self.w - w) / 2, (self.h - h) / 2, w, h)
    }

    /// Where a dialog goes. The rename dialog is bigger, to list the names.
    pub fn dialog_rect_for(&mut self, d: &Dialog) -> Rect {
        match d {
            Dialog::RenameMany(rm) => self.rename_rect(rm.names.len()),
            Dialog::Server(a) => self.server_layout(a).rect,
            Dialog::Format(a) => self.format_layout(a).rect,
            _ => {
                let line = Self::dialog_has_line(d);
                let rows = self.dialog_title_rows(d);
                let r = self.dialog_rect_sized(line, rows);
                // Two lines of message fit the usual height. A longer one makes it taller.
                let needs = self.dialog_around_message(line, rows) + self.dialog_message(d).len() as i32 * self.px(size::DIALOG_LINE);
                let h = r.h.max(needs.min(self.h));
                Rect::new(r.x, (self.h - h) / 2, r.w, h)
            }
        }
    }

    /// The rename dialog's size: tall enough for `rows` names, from four up to as many as fit.
    pub(crate) fn rename_rect(&self, rows: usize) -> Rect {
        // Everything but the names: title, fields, headings, the line under the names, buttons.
        let grow = 2 * (self.dialog_field_h() - self.px(size::CONTROL_HEIGHT)) + self.dialog_button_h() - self.px(size::CONTROL_HEIGHT);
        let fixed = self.px(size::RENAME_MANY_FIXED) + grow;
        let list = self.px(size::RENAME_ROW) * rows.clamp(4, 40) as i32;
        let (w, h) = (self.px(size::RENAME_MANY_WIDTH).min(self.w - self.px(spacing::DIALOG_MARGIN * 2.0)).max(1), (fixed + list).min(self.px(size::RENAME_MANY_MAX_HEIGHT)).min(self.h - self.px(spacing::DIALOG_MARGIN * 2.0)).max(1));
        Rect::new((self.w - w) / 2, (self.h - h) / 2, w, h)
    }

    /// How many names the open rename dialog has, or none.
    fn rename_count(&self) -> usize {
        match &self.dialog {
            Some(Dialog::RenameMany(d)) => d.names.len(),
            _ => 0,
        }
    }

    /// The rename dialog's parts, for `rows` names: the Find and Replace fields, the names'
    /// column headings, the list of names and the line under it. The fields leave room on the
    /// left for their labels.
    pub fn rename_layout(&self, rows: usize) -> RenameLayout {
        let r = self.rename_rect(rows);
        let pad = self.px(spacing::SPACE_16);
        let label = self.px(size::FORM_LABEL);
        let field_h = self.dialog_field_h();
        let top = r.y + self.px(spacing::SPACE_12) + self.px(size::DIALOG_LINE) + self.px(spacing::SPACE_8);
        let find = Rect::new(r.x + pad + label, top, r.w - 2 * pad - label, field_h);
        let replace = Rect::new(find.x, find.bottom() + self.px(spacing::SPACE_8), find.w, field_h);
        let headings = Rect::new(r.x + pad, replace.bottom() + self.px(spacing::SPACE_12), r.w - 2 * pad, self.px(size::RENAME_HEADINGS));
        let summary_h = self.px(size::DIALOG_LINE);
        let buttons_top = r.bottom() - self.px(spacing::SPACE_12) - self.dialog_button_h();
        let summary = Rect::new(r.x + pad, buttons_top - self.px(spacing::SPACE_8) - summary_h, r.w - 2 * pad, summary_h);
        let list = Rect::new(r.x + pad, headings.bottom(), r.w - 2 * pad, (summary.y - self.px(spacing::SPACE_4) - headings.bottom()).max(0));
        RenameLayout { find, replace, headings, list, summary, row_h: self.px(size::RENAME_ROW).max(1) }
    }

    /// How many names the open rename dialog's list has room for.
    pub fn rename_rows_shown(&self) -> usize {
        let l = self.rename_layout(self.rename_count());
        (l.list.h / l.row_h).max(1) as usize
    }

    /// The button rectangles, right-aligned along the dialog's bottom.
    pub fn dialog_button_rects(&mut self, d: &Dialog) -> Vec<Rect> {
        let r = self.dialog_rect_for(d);
        let buttons = Self::dialog_buttons(d);
        let h = self.dialog_button_h();
        let y = r.bottom() - h - self.px(spacing::SPACE_12);
        let mut x = r.right() - self.px(spacing::SPACE_12);
        let mut out = vec![Rect::default(); buttons.len()];
        for (i, b) in buttons.iter().enumerate().rev() {
            // A short label, like "No", makes a narrow button, so it's made a target's width.
            let w = (self.text.measure(&b.label) as i32 + self.px(spacing::SPACE_12 * 2.0)).max(self.px(TARGET));
            x -= w;
            out[i] = Rect::new(x, y, w, h);
            x -= self.px(spacing::SPACE_8);
        }
        out
    }

    /// How tall a dialog's buttons are: a 44 px target, with larger targets on or not.
    pub fn dialog_button_h(&self) -> i32 {
        self.target(size::BUTTON_HEIGHT)
    }

    /// How tall a dialog's text fields are: a 44 px target, with larger targets on or not.
    pub fn dialog_field_h(&self) -> i32 {
        self.target(size::FIELD_HEIGHT)
    }

    /// How tall the line above a dialog's buttons is: a checkbox row's 44 px target, which the
    /// passphrase field in its place is as tall as.
    fn dialog_line_h(&self) -> i32 {
        self.target(size::CHECK_TARGET).max(self.dialog_field_h())
    }

    /// The line above the open dialog's buttons: "Do the same for the rest", or the passphrase
    /// field. The whole row takes a click on the checkbox.
    #[cfg(any(test, feature = "bench"))]
    pub fn dialog_check_rect(&mut self) -> Rect {
        let r = self.dialog_rect();
        self.dialog_check_rect_in(r)
    }

    /// The line above the buttons of the dialog whose box is `r`.
    pub fn dialog_check_rect_in(&self, r: Rect) -> Rect {
        let h = self.dialog_line_h();
        let y = r.bottom() - self.px(spacing::SPACE_12) - self.dialog_button_h() - self.px(spacing::SPACE_10) - h;
        Rect::new(r.x + self.px(spacing::SPACE_16), y, r.w - self.px(spacing::SPACE_16 * 2.0), h)
    }

    /// Closing the window would stop what's running, so that gets asked first.
    pub(crate) fn request_close(&mut self) {
        // Closing a chooser is cancelling it. What it can start, a rename, a new folder or a
        // move to the Trash, is mostly quick, and one cut short leaves the originals in place.
        if self.chooser.is_some() {
            self.chooser_cancel();
        } else if self.jobs.is_empty() || self.viewer {
            self.cmds.push(Cmd::Quit);
        } else if self.dialog.is_none() {
            self.dialog = Some(Dialog::ConfirmQuit { at: 1 });
            self.invalidate_all();
        }
    }

    // ---- Drives ----

    /// Opens a place: a drive that isn't mounted is mounted first, and a locked one asks for
    /// its passphrase.
    fn open_place(&mut self, i: usize) {
        let Some(p) = self.places.get(i) else { return };
        match p.volume.clone() {
            Some(v) => self.open_volume(v),
            // The row for connecting opens the path bar for a server's address.
            None if p.kind == PlaceKind::Connect => self.start_connect_edit(),
            // A share opens at its default location, like the account's home on an SFTP server.
            None => match self.share_at(i) {
                Some(share) => self.navigate(share.start, None),
                None => {
                    let path = p.path.clone();
                    self.navigate(path, None);
                }
            },
        }
    }

    fn open_volume(&mut self, v: Volume) {
        if let Some(at) = v.mount.clone() {
            return self.navigate(at, None);
        }
        if v.locked {
            // Another question, like a copy's, comes first.
            if self.dialog.is_none() {
                // A paste asked for in an earlier prompt mustn't land in this one.
                self.edit_gen += 1;
                self.dialog = Some(Dialog::Unlock { volume: v, field: Field::new(""), at: 0, error: None, waiting: false });
                self.invalidate_all();
            }
        } else if self.drive_act(v.clone(), Doing::Mount) {
            self.opening = Some((v.block, self.dir.clone()));
        }
    }

    /// Starts something on a drive, unless something's already under way on it. Returns whether
    /// it started.
    fn drive_act(&mut self, v: Volume, doing: Doing) -> bool {
        let Some(address) = self.system_bus.clone() else {
            self.notice(format!("Couldn't {} “{}”: udisks2 isn't running", doing.verb(), Self::drive_name(&v)));
            return false;
        };
        // Nothing else is done to a drive while it's formatted.
        if self.drive_busy(&v) {
            return false;
        }
        self.drives_busy.push(v.block.clone());
        if matches!(doing, Doing::Unmount | Doing::Eject) {
            self.let_go_of_drive(&v, doing == Doing::Eject);
        }
        crate::drives::act(self.hub.clone(), address, v, doing);
        self.invalidate_all();
        true
    }

    /// Before a drive is unmounted, lets go of every folder the window holds open on it, as
    /// udisks2 can't unmount a folder that's open: the one showing (the window goes home), those
    /// kept for going back, and the preview window's. For an eject that's every volume on the
    /// drive.
    fn let_go_of_drive(&mut self, v: &Volume, whole_drive: bool) {
        let mounts: Vec<PathBuf> = if whole_drive { self.volumes.iter().filter(|o| o.drive == v.drive).filter_map(|o| o.mount.clone()).chain(v.mount.clone()).collect() } else { v.mount.iter().cloned().collect() };
        self.let_go_of(&mounts);
    }

    /// Lets go of every folder the window holds open under any of `mounts`, as
    /// `let_go_of_drive` says.
    fn let_go_of(&mut self, mounts: &[PathBuf]) {
        if mounts.is_empty() {
            return;
        }
        self.tabs_leave(mounts);
        let here = self.drop_held(mounts, true);
        // The preview window reads the folder of the file it shows, which can be on the drive
        // through a link from anywhere, and it can't be asked where that really is. It's quick to
        // open again.
        if self.previewer.is_some() {
            self.close_preview();
        }
        self.pane_let_go();
        if here && let Some(home) = self.standard_places.first().map(|p| p.path.clone()) {
            self.navigate(home, None);
        }
    }

    /// Drops the remembered folders held open under any of `mounts`, and says whether the
    /// window's own folder is held there, so it has to go. With `unread_counts`, a folder still
    /// being read counts as held, as where it really is isn't known yet.
    fn drop_held(&mut self, mounts: &[PathBuf], unread_counts: bool) -> bool {
        let on = |p: &Path| mounts.iter().any(|m| p.starts_with(m));
        // Each listing says which folders it holds, including those reached through a symlink
        // and the Trash view's Trash folders on other drives.
        let held_on = |l: &Listing| l.held_dirs().iter().any(|d| on(d));
        self.cache.retain(|c| !held_on(&c.listing));
        // Until the window's folder is read, where it really is isn't known, so before taking a
        // drive out it goes home anyway: once read, it would hold the folder open. A share that's
        // already gone can't be held by a folder read from now on.
        // A folder gone is still held open, for where it is now, which can be on the drive.
        let gone_on = self.gone.as_ref().and_then(|g| g.folder.as_ref()).is_some_and(|f| {
            use std::os::fd::AsRawFd;
            std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())).is_ok_and(|p| on(&p))
        });
        on(&self.dir) || gone_on || self.listing.as_ref().filter(|l| l.dir == self.dir).map_or(self.loading && unread_counts, |l| held_on(l))
    }

    /// Closes the dialog, and shows the next question a job is waiting on, if there is one.
    fn close_dialog(&mut self) {
        // A paste asked for in a passphrase prompt mustn't land in a field after it.
        if matches!(self.dialog, Some(Dialog::Unlock { .. } | Dialog::Server(_) | Dialog::Format(_))) {
            self.edit_gen += 1;
        }
        self.dialog = None;
        self.show_next_asked();
        self.invalidate_all();
    }

    /// Whether something's under way on a volume: on it, or on its whole drive, as a format is.
    pub fn drive_busy(&self, v: &Volume) -> bool {
        self.drives_busy.contains(&v.block) || self.drives_busy.contains(&v.drive)
    }

    fn open_drive_menu(&mut self, v: Volume, x: i32, y: i32) {
        // Nothing but opening while it's formatted.
        let formatting = self.drives_busy.contains(&v.drive);
        let items = vec![
            MenuItem { label: if v.locked { "Unlock" } else { "Open" }, keys: "", action: Action::OpenDrive, enabled: true },
            // Unmounting what's inside an encrypted volume locks it, and one that's unlocked but
            // not mounted can still be locked.
            MenuItem { label: if v.unlocked && v.mount.is_none() { "Lock" } else { "Unmount" }, keys: "", action: Action::Unmount, enabled: (v.mount.is_some() || v.unlocked) && !formatting },
            MenuItem { label: "Eject", keys: "", action: Action::Eject, enabled: v.removable && !formatting },
        ];
        // Only for a drive meant to come out, never the system's (`Snapshot::format_refusal`), and
        // not in a chooser, which another program is waiting on.
        let mut items = items;
        if v.formattable && self.chooser.is_none() {
            items.push(MenuItem { label: "Format…", keys: "", action: Action::FormatDrive, enabled: !formatting });
        }
        self.drive_menu = Some(v);
        self.menu = Some(Menu::new(items, x, y));
        self.invalidate_all();
    }

    /// What a drive's called in the sidebar and in messages.
    pub fn drive_name(v: &Volume) -> String {
        v.label.clone().unwrap_or_else(|| format!("{} Volume", crate::format::size(v.size)))
    }

    /// The drives udisks2 reports now. A folder on one that's gone, or no longer mounted, can't be
    /// shown, so the window goes home, when `leave` says the list is udisks2's word on it. A drive
    /// pulled out can still be in the mount table for a moment, so that isn't asked.
    fn set_volumes(&mut self, volumes: Vec<Volume>, leave: bool) {
        let mounts = gannet_core::mounts::read_mounts();
        let all_gone: Vec<PathBuf> = self.volumes.iter().filter_map(|v| v.mount.clone()).filter(|m| leave && !volumes.iter().any(|v| v.mount.as_ref() == Some(m))).collect();
        if !all_gone.is_empty() {
            self.tabs_leave(&all_gone);
        }
        let gone = all_gone.into_iter().find(|m| self.dir.starts_with(m));
        // The drive whose passphrase is being asked for has gone.
        if let Some(Dialog::Unlock { volume, waiting: false, .. }) = &self.dialog
            && !volumes.iter().any(|v| v.block == volume.block)
        {
            self.close_dialog();
        }
        // So has the drive about to be formatted, or another is in its place.
        if let Some(Dialog::Format(a)) = &self.dialog
            && !volumes.iter().any(|v| v.drive == a.target.drive && v.identity == a.target.identity)
            && leave
        {
            self.close_dialog();
        }
        let mut places = self.standard_places.clone();
        places.extend(self.pins.iter().cloned());
        places.extend(gannet_core::places::all_disk_places(&volumes, &mounts, Self::drive_name));
        places.extend(self.network_rows());
        // While udisks2 is away, what it last said is kept, so a drive pulled out meanwhile is
        // noticed when it's back.
        if leave {
            self.volumes = volumes;
        }
        if let Some(gone) = gone {
            self.places = places;
            self.clamp_side_scroll();
            return self.leave_drive(&gone);
        }
        // udisks2 says plenty that doesn't change the sidebar.
        if places != self.places {
            self.places = places;
            self.clamp_side_scroll();
            self.invalidate_all();
        }
    }

    /// The window was on a drive that's gone: it goes home.
    fn leave_drive(&mut self, mount: &Path) {
        self.tabs_leave(&[mount.to_path_buf()]);
        if !self.dir.starts_with(mount) {
            return;
        }
        if let Some(home) = self.standard_places.first().map(|p| p.path.clone()) {
            self.navigate(home, None);
        }
    }

    fn drive_done(&mut self, volume: Volume, doing: Doing, result: Result<Option<PathBuf>, DiskError>) {
        self.drives_busy.retain(|b| *b != volume.block);
        let name = Self::drive_name(&volume);
        let unlocking = matches!(&self.dialog, Some(Dialog::Unlock { volume: v, .. }) if v.block == volume.block);
        // Only what the user's still waiting for takes the window there.
        let wanted = self.opening.as_ref().is_some_and(|(block, dir)| *block == volume.block && *dir == self.dir);
        if matches!(doing, Doing::Mount | Doing::Unlock(_)) && self.opening.as_ref().is_some_and(|(block, _)| *block == volume.block) {
            self.opening = None;
        }
        let unlocking = unlocking && matches!(doing, Doing::Unlock(_));
        match (&doing, result) {
            (Doing::Unlock(_), Err(DiskError::WrongPassphrase)) if unlocking => {
                if let Some(Dialog::Unlock { field, error, waiting, .. }) = self.dialog.as_mut() {
                    *field = Field::new("");
                    *error = Some("That passphrase isn't right. Try again.".to_string());
                    *waiting = false;
                }
                // The field starts again, so an edit sent to the one that was tried is dropped.
                self.edit_gen += 1;
            }
            // Cancelled while it was tried: a wrong passphrase isn't news any more.
            (Doing::Unlock(_), Err(DiskError::WrongPassphrase)) => {}
            // The user said no to polkit, and knows.
            (_, Err(DiskError::Cancelled)) => {
                if unlocking {
                    self.close_dialog();
                }
            }
            (_, Err(e)) => {
                if unlocking {
                    self.close_dialog();
                }
                // Unmounting what's inside a locked-again volume that isn't mounted is locking it.
                let verb = if doing == Doing::Unmount && volume.unlocked && volume.mount.is_none() { "lock" } else { doing.verb() };
                self.notice(format!("Couldn't {verb} “{name}”: {e}"));
            }
            (Doing::Mount | Doing::Unlock(_), Ok(at)) => {
                if unlocking {
                    self.close_dialog();
                }
                if let Some(at) = at.filter(|_| wanted) {
                    self.navigate(at, None);
                }
            }
            (Doing::Unmount | Doing::Eject, Ok(_)) => {
                if let Some(m) = volume.mount.as_ref() {
                    self.leave_drive(m);
                }
            }
        }
        self.invalidate_all();
    }

    // ---- Formatting drives ----

    /// Starts looking at a volume's drive to format it. The dialog opens once what's on it and
    /// which formats can be made are known (`format_looked`).
    fn look_to_format(&mut self, v: Volume) {
        let Some(address) = self.system_bus.clone() else {
            self.notice(format!("Couldn't format “{}”: udisks2 isn't running", Self::drive_name(&v)));
            return;
        };
        if self.drives_busy.contains(&v.drive) {
            return;
        }
        crate::drives::look_to_format(self.hub.clone(), address, v);
    }

    /// Opens the format dialog, keyboard on Cancel, unless another question is open meanwhile.
    fn format_looked(&mut self, volume: Volume, result: Result<FormatTarget, DiskError>) {
        match result {
            Ok(target) if self.drives_busy.contains(&target.drive) => {}
            // Another question came first: this one waits for it.
            Ok(target) if self.dialog.is_some() => self.pending_format = Some(target),
            Ok(target) => self.open_format(target),
            Err(DiskError::Cancelled) => {}
            Err(e) => self.notice(format!("Couldn't format “{}”: {e}", Self::drive_name(&volume))),
        }
        self.invalidate_all();
    }

    fn open_format(&mut self, target: FormatTarget) {
        // A paste asked for before mustn't land in its name.
        self.edit_gen += 1;
        self.dialog = Some(Dialog::Format(Box::new(FormatAsk::new(target))));
        // Where exFAT can't be made, the format picked instead may start out of view.
        self.format_reveal();
    }

    /// Formats the drive, as a job: the window lets go of every folder on it first, and nothing
    /// else is done to it until it's finished.
    fn start_format(&mut self, a: FormatAsk, kind: FsKind, label: String) {
        let Some(address) = self.system_bus.clone() else {
            self.notice(format!("Couldn't format “{}”: udisks2 isn't running", a.drive_name()));
            return;
        };
        let drive = a.target.drive.clone();
        if self.drives_busy.iter().any(|b| *b == drive || self.volumes.iter().any(|v| v.drive == drive && v.block == *b)) {
            self.notice(format!("Couldn't format “{}”: something's already under way on it. Try again in a moment", a.drive_name()));
            return;
        }
        self.drives_busy.push(drive.clone());
        let mounts: Vec<PathBuf> = self.volumes.iter().filter(|v| v.drive == drive).filter_map(|v| v.mount.clone()).collect();
        self.let_go_of(&mounts);
        let job = self.engine.outside_job(format!("Formatting “{}” as {}", a.drive_name(), kind.name()));
        self.jobs.push(JobView { job: job.clone(), started: Instant::now(), kind: JobKind::Format, selection_epoch: self.selection_epoch, change_epoch: self.change_epoch, say_made: false });
        crate::drives::format(self.hub.clone(), address, a.target, kind, label, job);
        self.invalidate_all();
    }

    /// A format has finished. The drive shows under Devices by its new name as udisks2 says so.
    /// What's said depends on what it left (`Left`): nothing erased and all mounted again,
    /// nothing erased but some of it left unmounted (or locked), maybe erased, erased with no
    /// partition, or partitioned with no filesystem.
    fn format_done(&mut self, id: u64, target: FormatTarget, kind: FsKind, result: Result<Option<PathBuf>, FormatFailed>) {
        use gannet_core::disks::Left;
        self.drives_busy.retain(|b| *b != target.drive);
        let view = self.jobs.iter().position(|j| j.job.id == id).map(|i| self.jobs.remove(i));
        let stopped = view.as_ref().is_some_and(|v| v.job.is_cancelled());
        if self.jobs_ended.len() >= 16 {
            self.jobs_ended.remove(0);
        }
        self.jobs_ended.push((id, result.is_ok()));
        let name = FormatAsk::new(target).drive_name();
        match result {
            Ok(_) => self.note(format!("Formatted “{name}” as {}", kind.name())),
            Err(FormatFailed { error, left: Left::MaybeErased, .. }) => self.notice(format!("Formatting “{name}” stopped partway, and it may have been erased: {error}")),
            Err(FormatFailed { error, left: Left::Erased, .. }) => self.notice(format!("Couldn't format “{name}”: {error}. It was erased, and has no partition now")),
            Err(FormatFailed { error, left: Left::Unformatted, .. }) => self.notice(format!("“{name}” was erased and partitioned, but the new partition couldn't be formatted: {error}")),
            // Swapped or taken out: what was on it isn't this app's to mount again.
            Err(FormatFailed { error: DiskError::Changed, .. }) => self.notice(format!("Didn't format “{name}”: {}. Nothing was erased", DiskError::Changed)),
            // Stopped before anything was erased.
            Err(FormatFailed { error: DiskError::Cancelled, left_unmounted: false, .. }) if stopped => self.note(format!("Stopped formatting “{name}”. Nothing was erased")),
            // The user said no at polkit's prompt, knows, and it's as it was.
            Err(FormatFailed { error: DiskError::Cancelled, left_unmounted: false, .. }) => {}
            Err(FormatFailed { error: DiskError::Cancelled, .. }) => self.note(format!("Didn't format “{name}”. Nothing was erased, but it was left unmounted")),
            Err(FormatFailed { error, left_unmounted: false, .. }) => self.notice(format!("Couldn't format “{name}”: {error}. Nothing was erased")),
            Err(FormatFailed { error, .. }) => self.notice(format!("Couldn't format “{name}”: {error}. Nothing was erased, but it was left unmounted")),
        }
        self.clamp_scroll();
        self.invalidate_all();
        if self.quit_when_idle && self.jobs.is_empty() {
            self.cmds.push(Cmd::Quit);
        }
    }

    /// Keys in the format dialog. Tab goes round the name, the formats and the buttons; the
    /// arrows pick among the formats; Space presses the button with the keyboard. Enter presses
    /// Cancel when it has the keyboard, and nothing else: never Erase and Format. Escape cancels.
    fn format_dialog_key(&mut self, sym: u32, utf8: &str, m: Mods) {
        use crate::format_drive::CANCEL;
        let Some(Dialog::Format(a)) = self.dialog.as_mut() else { return };
        let focus = a.focus;
        match sym {
            k::KEY_Escape => return self.press_dialog_button(CANCEL),
            k::KEY_Return | k::KEY_KP_Enter => {
                if focus == FormatStop::Button(CANCEL) {
                    return self.press_dialog_button(CANCEL);
                }
                return;
            }
            k::KEY_Tab | k::KEY_ISO_Left_Tab => {
                a.tab(m.shift || sym == k::KEY_ISO_Left_Tab);
                self.edit_gen += 1;
            }
            k::KEY_Up | k::KEY_Left if focus == FormatStop::Kind => a.step_kind(-1),
            k::KEY_Down | k::KEY_Right if focus == FormatStop::Kind => a.step_kind(1),
            k::KEY_Left | k::KEY_Right if matches!(focus, FormatStop::Button(_)) => {
                let FormatStop::Button(i) = focus else { return };
                a.focus = FormatStop::Button(1 - i.min(1));
            }
            k::KEY_space if matches!(focus, FormatStop::Button(_)) => {
                let FormatStop::Button(i) = focus else { return };
                return self.press_dialog_button(i);
            }
            k::KEY_v if m.ctrl && focus == FormatStop::Name => {
                self.cmds.push(Cmd::ReadClipboard(Paste::IntoField { edit: self.edit_gen }));
                return;
            }
            _ if focus == FormatStop::Name => {
                let f = &mut a.name;
                match sym {
                    k::KEY_Left => f.left(m.ctrl, m.shift),
                    k::KEY_Right => f.right(m.ctrl, m.shift),
                    k::KEY_Home => f.move_to(0, m.shift),
                    k::KEY_End => f.move_to(f.text.len(), m.shift),
                    k::KEY_BackSpace => f.backspace(m.ctrl),
                    k::KEY_Delete => f.delete(m.ctrl),
                    k::KEY_a if m.ctrl => f.select_all(),
                    _ if !m.ctrl && !m.alt && !m.logo && !utf8.is_empty() && !utf8.chars().any(char::is_control) => f.insert(utf8),
                    _ => return,
                }
                a.check();
            }
            _ => return,
        }
        // Moving among the formats, or onto them, brings the one picked into view.
        if focus == FormatStop::Kind || matches!(&self.dialog, Some(Dialog::Format(a)) if a.focus == FormatStop::Kind) {
            self.format_reveal();
        }
        self.invalidate_all();
    }

    /// Where the format dialog's parts are: the warning's lines wrapped under the title, the
    /// name field with its label and the line under it, and each format's row, two lines tall.
    ///
    /// The dialog is as tall, and its buttons where they are, whichever format is picked and
    /// whatever the note says: it has room for the longest format's rule. The formats sit the
    /// usual gap under that room, and a shorter note leaves its spare lines blank above them, so
    /// picking another format moves nothing.
    ///
    /// In a window too short for it all, what gives first is how many formats show at once: they
    /// scroll, down to one showing. Then the warning's partitions go, leaving that the drive will
    /// be erased and that it can't be undone; then the space between the parts; then the note's
    /// lines, all of them if need be; and only then the rest of the warning, the last line kept
    /// ending in "…". A screen reader still has all of the warning and the note.
    pub fn format_layout(&mut self, a: &FormatAsk) -> FormatLayout {
        use gannet_core::disks::FsKind;
        let w = self.px(size::FORMAT_DIALOG_WIDTH).min(self.w - self.px(spacing::DIALOG_MARGIN * 2.0)).max(1);
        let pad = self.px(spacing::SPACE_16);
        let row = self.px(size::DIALOG_LINE);
        let max = (w - 2 * pad) as f32;
        let title = self.title_lines(&a.title(), max);
        let title_h = row * title.len() as i32;
        let text = &mut self.text;
        let full = crate::connect::wrap(&a.warning(), max, |s| text.measure(s));
        let field_h = self.dialog_field_h();
        let label = self.px(size::FORM_LABEL);
        let kind_h = self.target(size::FORMAT_OPTION_ROW);
        let n = FsKind::ALL.len() as i32;
        let gap = self.px(spacing::SPACE_8);
        let name_w = (w - 2 * pad - label).max(1);
        let text = &mut self.text;
        let mut name_lines = crate::connect::wrap(&a.name_line(), name_w as f32, |s| text.measure(s));
        // The note has room for the picked format's rule, which says more than any reason a name
        // can't be used (`a_names_errors_never_wrap_longer_than_its_formats_rule`), so typing
        // doesn't move the formats. The dialog has room for the longest rule.
        let rule_rows = |k: FsKind, text: &mut crate::text::Text| crate::connect::wrap(k.label_rule(), name_w as f32, |s| text.measure(s)).len() as i32;
        let note_rows = rule_rows(a.kind, text).max(name_lines.len() as i32);
        let tallest = FsKind::ALL.into_iter().map(|k| rule_rows(k, text)).max().unwrap_or(1).max(note_rows);
        let gaps = self.px(spacing::SPACE_12) + gap + gap + self.px(spacing::SPACE_10);
        // The title, the name field, the buttons and the padding under them.
        let fixed = title_h + field_h + self.dialog_button_h() + self.px(spacing::SPACE_12);
        let all_kinds = n * kind_h;
        let least = kind_h.min(all_kinds);
        let avail = self.h - self.px(spacing::DIALOG_MARGIN * 2.0);
        // The whole warning where it fits with the longest rule, one format and the space
        // between the parts, or else only what must be seen of it.
        let room = ((avail - gaps - fixed - row * tallest - least) / row.max(1)).max(0) as usize;
        let mut lines = if full.len() <= room {
            full
        } else {
            let text = &mut self.text;
            crate::connect::wrap(&a.warning_brief(), max, |s| text.measure(s))
        };
        let f = squeeze(gaps + fixed + row * (lines.len() as i32 + tallest) + least, avail, gaps);
        let g = |v: i32| kept_gap(v, f);
        let gaps = g(self.px(spacing::SPACE_12)) + g(gap) + g(gap) + g(self.px(spacing::SPACE_10));
        // The rows left for the warning and the note: the note gives them up before the warning.
        let rows = ((avail - gaps - fixed - least) / row.max(1)).max(1);
        if lines.len() as i32 > rows {
            let text = &mut self.text;
            crate::connect::cut(&mut lines, rows as usize, max, |s| text.measure(s));
        }
        // A name that can't be used always keeps a line to say why, even if the formats' view
        // has to give it up: Format stays off, and the reason must be on screen, not only read.
        let keep = i32::from(a.name.error.is_some());
        let note_room = (rows - lines.len() as i32).clamp(keep, tallest.max(keep));
        let shown = note_rows.min(note_room);
        if shown == 0 {
            name_lines.clear();
        } else if name_lines.len() as i32 > shown {
            let text = &mut self.text;
            crate::connect::cut(&mut name_lines, shown as usize, name_w as f32, |s| text.measure(s));
        }
        // The formats' view is as tall whichever is picked, so it's the same size under any note.
        let other = gaps + fixed + row * (lines.len() as i32 + note_room);
        let view_h = (avail - other).min(all_kinds).max(0);
        let h = (other + view_h).min(avail).max(1);
        let rect = Rect::new((self.w - w) / 2, (self.h - h) / 2, w, h);
        let top = rect.y + g(self.px(spacing::SPACE_12));
        let y = top + title_h + row * lines.len() as i32 + g(gap);
        let name = Rect::new(rect.x + pad + label, y, w - 2 * pad - label, field_h);
        let name_line = Rect::new(name.x, name.bottom(), name.w, row * shown);
        // The formats sit under the room for the longest note, not under the note as it is, so
        // picking another format, or a name that can't be used, moves nothing.
        let kinds_top = name.bottom() + row * note_room + g(gap);
        let kinds_view = Scroller::new(Rect::new(name.x, kinds_top, name.w, view_h), kind_h, n as usize, a.scroll, 0);
        let kinds: Vec<Rect> = (0..n as usize).map(|i| kinds_view.item(i)).collect();
        let kinds_label = Rect::new(rect.x + pad, kinds_top, label, kind_h);
        FormatLayout { rect, top, title, lines, name, name_line, name_lines, kinds_label, kinds_view, kinds }
    }

    /// Scrolls the formats so the one picked shows whole, and holds their scroll to what it
    /// can be, as after a resize.
    pub(crate) fn format_reveal(&mut self) {
        if !matches!(self.dialog, Some(Dialog::Format(_))) {
            return;
        }
        let Some(Dialog::Format(mut a)) = self.dialog.take() else { return };
        let l = self.format_layout(&a);
        let i = gannet_core::disks::FsKind::ALL.iter().position(|k| *k == a.kind).unwrap_or(0);
        a.scroll = l.kinds_view.reveal(i);
        self.dialog = Some(Dialog::Format(a));
    }

    // ---- Network shares ----

    /// The share at a place in the sidebar, if it's one.
    pub fn share_at(&self, i: usize) -> Option<Share> {
        let p = self.places.get(i).filter(|p| p.kind == PlaceKind::Network)?;
        self.shares.iter().find(|s| s.path == p.path).cloned()
    }

    /// What says which place an eject or disconnect button was pressed on, so the release only
    /// acts on the same one: a drive's block, or a share's folder.
    fn eject_key(&self, i: usize) -> Option<String> {
        self.eject_rect(i)?;
        let p = self.places.get(i)?;
        match &p.volume {
            Some(v) => Some(v.block.clone()),
            None => self.share_at(i).map(|s| format!("share:{}", s.path.display())),
        }
    }

    /// What a place's eject button does: ejects a drive, or disconnects a share.
    fn eject_place(&mut self, i: usize) {
        if self.eject_rect(i).is_none() {
            return;
        }
        if let Some(v) = self.places.get(i).and_then(|p| p.volume.clone()) {
            self.drive_act(v, Doing::Eject);
        } else if let Some(share) = self.share_at(i) {
            self.share_act(share);
        }
    }

    fn open_share_menu(&mut self, share: Share, x: i32, y: i32) {
        let busy = self.shares_busy.contains(&share.path);
        let items = vec![
            MenuItem { label: "Open", keys: "", action: Action::OpenShare, enabled: true },
            MenuItem { label: "Disconnect", keys: "", action: Action::Disconnect, enabled: !busy },
        ];
        self.share_menu = Some(share);
        self.menu = Some(Menu::new(items, x, y));
        self.invalidate_all();
    }

    /// Disconnects a share, unless that's already under way, letting go of every folder the
    /// window holds open on it first.
    fn share_act(&mut self, share: Share) {
        let Some(address) = self.network_bus.clone() else {
            self.notice(format!("Couldn't disconnect “{}”: there's no session bus", share.name));
            return;
        };
        if self.shares_busy.contains(&share.path) {
            return;
        }
        self.shares_busy.push(share.path.clone());
        self.let_go_of(std::slice::from_ref(&share.path));
        crate::network::disconnect(self.hub.clone(), address, share);
        self.invalidate_all();
    }

    /// The shares GVfs reports now. A folder on one that's gone can't be shown, so the window
    /// goes home, and lets go of the ones it remembers from there: GVfs's FUSE helper keeps
    /// each open while Gannet does.
    fn set_shares(&mut self, shares: Vec<Share>) {
        let gone: Vec<PathBuf> = self.shares.iter().map(|s| s.path.clone()).filter(|p| !shares.iter().any(|s| s.path == *p)).collect();
        self.shares_busy.retain(|p| shares.iter().any(|s| s.path == *p));
        self.shares = shares;
        let mut places: Vec<Place> = self.places.iter().filter(|p| !matches!(p.kind, PlaceKind::Network | PlaceKind::Connect)).cloned().collect();
        places.extend(self.network_rows());
        if places != self.places {
            self.places = places;
            self.clamp_side_scroll();
            self.invalidate_all();
        }
        if !gone.is_empty() {
            self.tabs_leave(&gone);
        }
        if !gone.is_empty() && self.drop_held(&gone, false) && let Some(home) = self.standard_places.first().map(|p| p.path.clone()) {
            self.navigate(home, None);
        }
    }

    fn share_done(&mut self, share: Share, result: Result<(), ShareError>) {
        self.shares_busy.retain(|p| *p != share.path);
        match result {
            // Already gone is what was wanted.
            Ok(()) | Err(ShareError::Gone) => self.leave_drive(&share.path),
            Err(e) => self.notice(format!("Couldn't disconnect “{}”: {e}", share.name)),
        }
        self.invalidate_all();
    }

    // ---- Connecting to servers ----

    /// The sidebar's Network rows: each share, then the row for connecting to a server, in a
    /// window that can, as it has GVfs's bus.
    fn network_rows(&self) -> Vec<Place> {
        let mut rows = gannet_core::places::network_places(&self.shares);
        rows.extend(self.network_bus.is_some().then(gannet_core::places::connect_place));
        rows
    }

    /// Opens the path bar for a server's address, with `sftp://` filled in and the recent
    /// servers offered under it.
    pub fn start_connect_edit(&mut self) {
        self.leave_sidebar();
        let f = Field::new("sftp://");
        self.set_edit(Edit::Path(f));
        self.read_recent_servers();
        self.update_suggestions();
    }

    fn read_recent_servers(&mut self) {
        self.recent_servers = self.servers_file.as_deref().map(servers::read).unwrap_or_default();
    }

    /// Offers what fits what's typed in the path bar: the folders in the parent of a path being
    /// typed at its end, or else the recent servers. Picking one with Up, Down or Tab puts it in
    /// the field, so what's offered stays as it was meanwhile.
    fn update_suggestions(&mut self) {
        let Edit::Path(f) = &self.edit else {
            self.suggest = None;
            return;
        };
        if self.suggest.as_ref().is_some_and(|s| s.at.is_some_and(|i| s.items.get(i) == Some(&f.text))) {
            return;
        }
        let text = f.text.clone();
        let at_end = !f.has_selection() && f.caret == f.text.len();
        if self.tab_pending.as_ref().is_some_and(|t| *t != text) {
            self.tab_pending = None;
        }
        let new = if self.suggest_closed.as_ref() == Some(&text) {
            None
        } else if let Some((parent, typed)) = complete::split(&text) {
            self.suggest_closed = None;
            if at_end { self.folder_suggestions(parent, typed) } else { None }
        } else {
            // Not a path: a parent being listed isn't wanted any more.
            self.suggest_closed = None;
            self.path_wanted = None;
            let items: Vec<String> = servers::suggestions(&self.recent_servers, &text).into_iter().take(SUGGESTIONS).map(|i| self.recent_servers[i].clone()).collect();
            (!items.is_empty()).then(|| Suggest { items, at: None, typed: text.clone(), folders: false, more: 0 })
        };
        if new != self.suggest {
            self.suggest = new;
            self.suggest_scroll = 0;
            self.invalidate_all();
        }
    }

    /// The folders in `parent`, as typed, that `typed` starts. The first time a parent's wanted
    /// it's listed off this thread, and nothing's offered until it has been.
    fn folder_suggestions(&mut self, parent: &str, typed: &str) -> Option<Suggest> {
        let dir = clean(&expand_home(parent, self.places.first().map(|p| p.path.as_path())));
        match &self.path_folders {
            Some(f) if f.parent == dir => {
                self.path_wanted = Some(dir.clone());
                let m = f.matches(typed, SUGGESTIONS);
                let items: Vec<String> = m.first.iter().map(|name| format!("{parent}{name}/")).collect();
                (!items.is_empty()).then(|| Suggest { more: m.count - items.len(), items, at: None, typed: format!("{parent}{typed}"), folders: true })
            }
            _ => {
                self.list_folders(dir);
                None
            }
        }
    }

    /// Lists the folders in `dir` for the path bar, on another thread, as a disk can be slow.
    fn list_folders(&mut self, dir: PathBuf) {
        if self.path_wanted.as_ref() == Some(&dir) && self.path_listing {
            return;
        }
        self.path_wanted = Some(dir.clone());
        if self.path_listing {
            return;
        }
        self.path_listing = true;
        /// Answers however the thread ends: with what was listed, or, after a panic, with none,
        /// so another listing can start.
        struct Answer {
            hub: Hub,
            dir: PathBuf,
            folders: Option<Folders>,
        }
        impl Drop for Answer {
            fn drop(&mut self) {
                let folders = self.folders.take().unwrap_or_else(|| Folders::none(std::mem::take(&mut self.dir)));
                self.hub.send(Msg::PathFolders(Box::new(folders)));
            }
        }
        let mut answer = Answer { hub: self.hub.clone(), dir, folders: None };
        let started = std::thread::Builder::new().name("gannet-complete".into()).spawn(move || {
            let mounts = gannet_core::mounts::read_mounts();
            let listed = Folders::list(&answer.dir, &mounts);
            answer.folders.replace(listed);
        });
        if started.is_err() {
            self.path_listing = false;
        }
    }

    /// A parent's folders have been listed: they're offered if the path bar still wants them,
    /// and the parent it wants now is listed if not.
    fn path_folders_listed(&mut self, folders: Box<Folders>) {
        self.path_listing = false;
        let Some(wanted) = self.path_wanted.clone().filter(|_| matches!(self.edit, Edit::Path(_))) else { return };
        if wanted == folders.parent {
            self.path_folders = Some(folders);
            self.update_suggestions();
            // A Tab pressed before they were listed completes now, if nothing's been typed since.
            let typed = match &self.edit {
                Edit::Path(f) => Some(f.text.clone()),
                _ => None,
            };
            if self.tab_pending.take().is_some_and(|t| Some(t) == typed)
                && let Some(text) = self.tab_fill()
            {
                if let Edit::Path(f) = &mut self.edit {
                    *f = Field::new(&text);
                }
                self.update_suggestions();
                self.invalidate_all();
            }
        } else if self.path_folders.as_ref().is_none_or(|f| f.parent != wanted) {
            self.list_folders(wanted);
        }
    }

    /// Nothing about the path bar's folders is kept once it's closed.
    fn forget_path_folders(&mut self) {
        self.path_folders = None;
        self.path_wanted = None;
        self.suggest_closed = None;
        self.tab_pending = None;
    }

    /// Keys for what's offered under the path bar. Up and Down pick one. Tab completes a folder's
    /// name as far as the folders that fit agree, with a `/` after the only one, and once
    /// there's nothing more to fill in, steps through them as Down does; Shift+Tab steps back.
    /// Shift+Delete forgets the recent server picked, and Escape closes the list. True if the key
    /// was for them.
    fn suggestion_key(&mut self, sym: u32, m: Mods) -> bool {
        // Tab before the folder typed has been listed waits for it.
        if self.suggest.is_none()
            && sym == k::KEY_Tab
            && !m.shift
            && !m.ctrl
            && !m.alt
            && let Edit::Path(f) = &self.edit
            && let Some((parent, _)) = complete::split(&f.text)
        {
            // Only while the folder typed is the one waiting to be listed.
            let dir = clean(&expand_home(parent, self.places.first().map(|p| p.path.as_path())));
            let waiting = self.path_wanted.as_ref() == Some(&dir) && self.path_folders.as_ref().is_none_or(|l| l.parent != dir);
            if waiting {
                self.tab_pending = Some(f.text.clone());
                return true;
            }
        }
        let Some(s) = self.suggest.as_mut() else { return false };
        match sym {
            k::KEY_Up | k::KEY_Down if !m.ctrl && !m.alt => {
                let text = s.step(if sym == k::KEY_Down { 1 } else { -1 });
                if let Edit::Path(f) = &mut self.edit {
                    *f = Field::new(&text);
                }
            }
            k::KEY_Tab | k::KEY_ISO_Left_Tab if !m.ctrl && !m.alt => {
                let back = m.shift || sym == k::KEY_ISO_Left_Tab;
                let filled = if s.folders && s.at.is_none() && !back { self.tab_fill() } else { None };
                if let Some(text) = filled {
                    if let Edit::Path(f) = &mut self.edit {
                        *f = Field::new(&text);
                    }
                    self.update_suggestions();
                } else {
                    let Some(s) = self.suggest.as_mut() else { return false };
                    let text = s.step(if back { -1 } else { 1 });
                    if let Edit::Path(f) = &mut self.edit {
                        *f = Field::new(&text);
                    }
                }
            }
            k::KEY_Escape => {
                self.suggest = None;
                if let Edit::Path(f) = &self.edit {
                    self.suggest_closed = Some(f.text.clone());
                }
            }
            k::KEY_Delete if m.shift && s.at.is_some() && !s.folders => {
                let Some(uri) = s.at.map(|i| s.items[i].clone()) else { return false };
                if let Some(file) = &self.servers_file {
                    let _ = servers::forget(file, &uri);
                }
                self.recent_servers.retain(|r| *r != uri);
                let typed = s.typed.clone();
                if let Edit::Path(f) = &mut self.edit {
                    *f = Field::new(&typed);
                }
                self.suggest = None;
                self.update_suggestions();
            }
            _ => return false,
        }
        self.suggest_reveal();
        self.invalidate_all();
        true
    }

    /// What Tab fills the path bar with, from the folders that fit what's typed, if that's more
    /// than is there.
    fn tab_fill(&self) -> Option<String> {
        let Edit::Path(f) = &self.edit else { return None };
        let (parent, typed) = complete::split(&f.text)?;
        let text = format!("{parent}{}", self.path_folders.as_ref()?.complete(typed)?);
        (text != f.text).then_some(text)
    }

    /// Picks what's offered under the path bar with the pointer: a recent server is connected to
    /// at once, and a folder gone to.
    pub(crate) fn choose_suggestion(&mut self, i: usize) {
        let Some(uri) = self.suggest.as_ref().and_then(|s| s.items.get(i)).cloned() else { return };
        if let Edit::Path(f) = &mut self.edit {
            *f = Field::new(&uri);
        }
        self.field_commit();
    }

    /// Connects to the server at `address`, through GVfs, and shows it when it's connected.
    fn connect_to(&mut self, address: Address) {
        let Some(bus) = self.network_bus.clone() else {
            self.notice(format!("Couldn't connect to “{}”: there's no session bus", address.uri));
            return;
        };
        if let Some((_, under_way)) = &self.connecting {
            self.notice(format!("Still connecting to “{}”. Try again when that's done", under_way.uri));
            return;
        }
        let connect = self.next_connect;
        self.next_connect += 1;
        let note = format!("Connecting to “{}”…", address.uri);
        self.note(note.clone());
        self.connect_note = Some(note);
        self.connecting = Some((connect, address.clone()));
        crate::network::connect(self.hub.clone(), bus, connect, address, self.servers_file.clone());
    }

    /// GVfs asks for a password, or a question, while it connects. One for a connection that's
    /// no longer under way is cancelled.
    fn server_asks(&mut self, asked: crate::network::Asked) {
        let Some((connect, address)) = self.connecting.as_ref().filter(|(c, _)| *c == asked.connect) else { return };
        // Asked the same again for the same connection: the last answer wasn't accepted. A
        // different ask, like a password after a key's passphrase, is a new one.
        let again = match &asked.ask {
            crate::network::Ask::Password { message, .. } => {
                let asked_before = self.asked_password.as_ref().is_some_and(|(c, m)| c == connect && m == message);
                self.asked_password = Some((*connect, message.clone()));
                asked_before
            }
            _ => false,
        };
        let a = ServerAsk::new(asked.connect, address.host.clone(), asked.ask, asked.reply, again);
        self.ask_or_queue(Asked::Server(Box::new(a)));
    }

    /// GVfs stopped waiting for an answer: its question goes.
    fn server_ask_gone(&mut self, connect: u64) {
        self.pending_questions.retain(|q| !matches!(q, Asked::Server(a) if a.connect == connect));
        if matches!(&self.dialog, Some(Dialog::Server(a)) if a.connect == connect) {
            self.close_dialog();
        }
    }

    fn connected(&mut self, connect: u64, address: Address, result: Result<crate::network::Arrived, ConnectError>) {
        if self.connecting.as_ref().is_some_and(|(c, _)| *c == connect) {
            self.connecting = None;
        }
        self.asked_password = None;
        // A question still open for it has nothing to answer.
        self.server_ask_gone(connect);
        if let Some(note) = self.connect_note.take() {
            self.notices.retain(|n| *n != note);
            self.clamp_scroll();
        }
        let cancelled = self.connect_cancelled.take() == Some(connect);
        match result {
            Ok((dir, cursor)) => self.navigate(dir, cursor),
            Err(_) if cancelled => {}
            Err(ConnectError::Cancelled) => {}
            Err(ConnectError::Unsupported) => self.notice(format!("Couldn't connect to “{}”: {}:// needs the {} package", address.uri, address.scheme, address.package())),
            Err(e) => self.notice(format!("Couldn't connect to “{}”: {e}", address.uri)),
        }
        self.invalidate_all();
    }

    /// Keys in a server's login or question dialog. Tab goes round its fields, its box and its
    /// buttons; typing goes to the field with the keyboard; Enter presses Connect from a field, or
    /// the button with the keyboard; Escape cancels.
    fn server_dialog_key(&mut self, sym: u32, utf8: &str, m: Mods) {
        let Some(Dialog::Server(a)) = self.dialog.as_mut() else { return };
        let n = a.buttons().len();
        let focus = a.focus;
        match sym {
            k::KEY_Escape => {
                let Some(Dialog::Server(a)) = self.dialog.take() else { return };
                self.connect_cancelled = Some(a.connect);
                a.answer(crate::network::Reply::Abort);
                self.edit_gen += 1;
                self.show_next_asked();
            }
            k::KEY_Return | k::KEY_KP_Enter => {
                let i = a.default_button();
                return self.press_dialog_button(i);
            }
            k::KEY_Tab | k::KEY_ISO_Left_Tab => {
                a.tab(m.shift || sym == k::KEY_ISO_Left_Tab);
                // A paste asked for in one field mustn't land in another.
                self.edit_gen += 1;
            }
            k::KEY_Left | k::KEY_Right if matches!(focus, ServerStop::Button(_)) => {
                let ServerStop::Button(i) = focus else { return };
                a.focus = ServerStop::Button(if sym == k::KEY_Right { (i + 1) % n } else { (i + n - 1) % n });
            }
            k::KEY_space if focus == ServerStop::Remember => a.toggle_save(),
            k::KEY_space if matches!(focus, ServerStop::Button(_)) => {
                let ServerStop::Button(i) = focus else { return };
                return self.press_dialog_button(i);
            }
            k::KEY_v if m.ctrl && a.focused_field().is_some() => {
                self.cmds.push(Cmd::ReadClipboard(Paste::IntoField { edit: self.edit_gen }));
                return;
            }
            _ => {
                let Some(f) = a.focused_field() else { return };
                match sym {
                    k::KEY_Left => f.left(m.ctrl, m.shift),
                    k::KEY_Right => f.right(m.ctrl, m.shift),
                    k::KEY_Home => f.move_to(0, m.shift),
                    k::KEY_End => f.move_to(f.text.len(), m.shift),
                    k::KEY_BackSpace => f.backspace(m.ctrl),
                    k::KEY_Delete => f.delete(m.ctrl),
                    k::KEY_a if m.ctrl => f.select_all(),
                    _ if !m.ctrl && !m.alt && !m.logo && !utf8.is_empty() && !utf8.chars().any(char::is_control) => f.insert(utf8),
                    _ => return,
                }
            }
        }
        self.invalidate_all();
    }

    /// Where a server dialog's parts are: its lines under the title, wrapped to fit, each field
    /// with its label, and the "Remember password" box.
    pub fn server_layout(&mut self, a: &ServerAsk) -> ServerLayout {
        let w = self.px(size::SERVER_DIALOG_WIDTH).min(self.w - self.px(spacing::DIALOG_MARGIN * 2.0)).max(1);
        let pad = self.px(spacing::SPACE_16);
        let row = self.px(size::DIALOG_LINE);
        let max = (w - 2 * pad) as f32;
        let title = self.title_lines(&a.title(), max);
        let title_h = row * title.len() as i32;
        let text = &mut self.text;
        let mut lines = crate::connect::wrap(&a.body(), max, |s| text.measure(s));
        let field_h = self.dialog_field_h();
        let label = self.px(size::FORM_LABEL);
        let fields = a.fields();
        let check = if a.can_save() { self.target(size::CHECK_TARGET) } else { 0 };
        let n = fields.len() as i32;
        // The space above the fields, after each field, and around the checkbox row: what a
        // short window takes from first, below.
        let (above, after, check_gap) = (if fields.is_empty() { 0 } else { self.px(spacing::SPACE_8) }, self.px(spacing::SPACE_8), if a.can_save() { self.px(spacing::SPACE_10) } else { 0 });
        let gaps = self.px(spacing::SPACE_12) + above + n * after + check_gap + self.px(spacing::SPACE_10);
        let rest = gaps + title_h + n * field_h + check + self.dialog_button_h() + self.px(spacing::SPACE_12);
        // In a short window, the lines that don't fit above the fields and buttons go, the last
        // one kept ending in "…". A screen reader still has them all.
        let avail = self.h - self.px(spacing::DIALOG_MARGIN * 2.0);
        let room = ((avail - rest) / row.max(1)).max(0) as usize;
        let text = &mut self.text;
        crate::connect::cut(&mut lines, room, max, |s| text.measure(s));
        let h = rest + row * lines.len() as i32;
        // Still too tall, the space between the parts shrinks, so the fields, the checkbox row
        // and the buttons keep their 44 px and don't overlap.
        let f = squeeze(h, avail, gaps);
        let g = |v: i32| kept_gap(v, f);
        let h = h.min(avail).max(1);
        let rect = Rect::new((self.w - w) / 2, (self.h - h) / 2, w, h);
        let top = rect.y + g(self.px(spacing::SPACE_12));
        let mut y = top + title_h + row * lines.len() as i32 + g(above);
        let fields = fields
            .into_iter()
            .map(|(stop, name)| {
                let r = Rect::new(rect.x + pad + label, y, w - 2 * pad - label, field_h);
                y += field_h + g(after);
                (stop, name, r)
            })
            .collect();
        let check = a.can_save().then(|| Rect::new(rect.x + pad, y + g(self.px(spacing::SPACE_2)), w - 2 * pad, check));
        ServerLayout { rect, top, title, lines, fields, check }
    }

    /// Where the recent servers or folders are offered, under the path bar, and how tall each
    /// row is. A last row says how many more there are, if any.
    pub fn suggestions_rect(&mut self) -> Option<(Rect, i32)> {
        let s = self.suggest.as_ref()?;
        let n = s.items.len() + usize::from(s.more > 0);
        let bar = self.path_box();
        let row = self.target(size::MENU_ROW);
        let top = self.layout().toolbar.bottom() + self.px(spacing::SPACE_2);
        // Taller than the room under the toolbar, it scrolls, and ends a little above the
        // window's bottom.
        let h = (row * n as i32 + self.px(spacing::SPACE_8)).min((self.h - top - self.px(spacing::SPACE_4)).max(0));
        Some((Rect::new(bar.x, top, bar.w.max(self.px(size::SUGGEST_MIN_WIDTH)).min(self.w - bar.x - self.px(spacing::SPACE_8)), h), row))
    }

    /// The suggestions' rows, the last saying how many more there are if any, in the box
    /// inside its padding.
    pub fn suggest_scroller(&mut self) -> Option<Scroller> {
        let (r, row) = self.suggestions_rect()?;
        let s = self.suggest.as_ref()?;
        let pad = self.px(spacing::SPACE_4);
        let view = Rect::new(r.x, r.y + pad, r.w, (r.h - 2 * pad).max(0));
        Some(Scroller::new(view, row, s.items.len() + usize::from(s.more > 0), self.suggest_scroll, self.px(size::MENU_SCROLL_CUE)))
    }

    /// The recent server or folder offered at a point, if any.
    pub fn suggestion_at(&mut self, x: i32, y: i32) -> Option<usize> {
        let i = self.suggest_scroller()?.at(x, y)?;
        (i < self.suggest.as_ref()?.items.len()).then_some(i)
    }

    /// Scrolls the suggestions so the one picked shows whole, and holds their scroll to what it
    /// can be, as after a resize.
    fn suggest_reveal(&mut self) {
        let Some(sc) = self.suggest_scroller() else { return };
        let at = self.suggest.as_ref().and_then(|s| s.at).unwrap_or(usize::MAX);
        self.suggest_scroll = sc.reveal(at);
    }

    /// The wheel over the suggestions scrolls them, if they're taller than the window.
    fn suggest_wheel(&mut self, lines: f64, pixels: f64) {
        let Some(sc) = self.suggest_scroller() else { return };
        let to = sc.wheel(lines, pixels, self.scale);
        if to != sc.scroll {
            self.suggest_scroll = to;
            let r = self.suggestions_rect().map(|(r, _)| r).unwrap_or_default();
            self.invalidate(r);
            // The rows moved under the pointer, so what it hovers changes with them. Inside the
            // box, the repaint above already covers both, so only the box is drawn again.
            if self.pointer.0 >= 0 {
                let h = self.hit(self.pointer.0, self.pointer.1);
                let in_box = |h: Hit| matches!(h, Hit::Suggestion(_) | Hit::Popup);
                if in_box(h) && (in_box(self.hover) || self.hover == Hit::None) {
                    self.hover = h;
                    self.set_cursor(cursor_for(h));
                } else {
                    self.set_hover(h);
                }
            }
        }
    }

    // ---- Pins ----

    /// Pins are kept in GTK's bookmarks file at `file`, which is read now and whenever
    /// `bookmarks_changed` says it changed.
    pub fn set_bookmarks(&mut self, file: PathBuf) {
        self.bookmarks = Some(file);
        self.bookmarks_changed();
    }

    /// Reads the pins again, as this window or another program has changed them.
    pub fn bookmarks_changed(&mut self) {
        let Some(file) = &self.bookmarks else { return };
        // A standard place pinned too, as some desktops do for GTK's dialogs, shows once.
        let mut pins = gannet_core::places::pinned_places(&bookmarks::read(file));
        pins.retain(|p| !self.standard_places.iter().any(|s| s.path == p.path));
        if pins == self.pins {
            return;
        }
        self.pins = pins;
        let mut places = self.standard_places.clone();
        places.extend(self.pins.iter().cloned());
        places.extend(self.places.iter().filter(|p| matches!(p.kind, PlaceKind::Disk | PlaceKind::Network | PlaceKind::Connect)).cloned());
        self.places = places;
        self.clamp_side_scroll();
        // A pin being carried that's gone has nothing left to move.
        // One that's still there is placed among the pins as they are now.
        match &self.pin_drag {
            Some(d) if self.pin_index(&d.path).is_none() => self.cancel_pin_drag(),
            Some(d) if d.active => {
                let (x, y) = self.pointer;
                self.pin_drag_moved(x, y);
            }
            // The row under the pointer can be another place now. A menu or dialog has its own
            // highlight, which follows the pointer only as it moves.
            _ if self.pointer.0 >= 0 && self.menu.is_none() && self.dialog.is_none() => {
                let (x, y) = self.pointer;
                let h = self.hit(x, y);
                self.set_hover(h);
            }
            _ => {}
        }
        self.invalidate_all();
    }

    /// Where the pins are in the sidebar: the first one's place, and how many there are. With
    /// none, where the first would go.
    pub fn pins_at(&self) -> (usize, usize) {
        let first = self.places.iter().position(|p| matches!(p.kind, PlaceKind::Pinned | PlaceKind::Disk | PlaceKind::Network | PlaceKind::Connect)).unwrap_or(self.places.len());
        (first, self.pins.len())
    }

    /// Whether a folder already has a row in the sidebar's top sections, pinned or standard.
    fn in_sidebar(&self, path: &Path) -> bool {
        self.pin_index(path).is_some() || self.standard_places.iter().any(|p| p.path == path)
    }

    fn pin_index(&self, path: &Path) -> Option<usize> {
        self.pins.iter().position(|p| p.path == path)
    }

    /// The pin that a pin put at `gap` goes in front of.
    fn spot(&self, gap: usize) -> Spot {
        self.pins.get(gap).map_or(Spot::End, |p| Spot::Before(p.path.clone()))
    }

    /// Changes the bookmarks file, reading it first so nothing another program wrote is lost,
    /// and shows the pins it ends up with.
    fn change_pins(&mut self, change: impl FnOnce(&[u8]) -> Option<Vec<u8>>) {
        let Some(file) = self.bookmarks.clone() else { return };
        if let Err(e) = bookmarks::edit(&file, change) {
            self.notice(format!("Couldn't save the pins in {}: {}", gannet_core::bidi::isolate_path(&file.to_string_lossy()), gannet_core::listing::describe(&e).to_lowercase()));
        }
        self.bookmarks_changed();
    }

    fn pin_folders(&mut self, mut paths: Vec<PathBuf>, at: Spot) {
        paths.retain(|p| !self.standard_places.iter().any(|s| s.path == *p));
        self.change_pins(|text| bookmarks::with_added(text, &paths, &at));
    }

    /// Where a drag of folders at `y` would pin them, if it's between places rather than on
    /// one: near the top or bottom edge of a pin, or of the place just above the pins, or in
    /// the space around the Pinned heading or below the last pin, before the next section.
    fn pin_gap_at(&self, x: i32, y: i32) -> Option<usize> {
        let l = self.layout();
        // A dialog, menu or preview has the pointer, and nothing underneath takes a drop.
        if self.bookmarks.is_none() || self.places.is_empty() || self.dialog.is_some() || self.menu.is_some() || self.viewing() || !l.sidebar.contains(x, y) || self.on_side_scrollbar(x) {
            return None;
        }
        let (first, n) = self.pins_at();
        let (row, edge) = (self.place_h(), self.px(PIN_EDGE));
        let above = if first > 0 { self.place_top(first - 1) + row - edge } else { l.sidebar.y };
        let below = if first + n < self.places.len() { self.place_top(first + n) } else { l.sidebar.bottom() };
        if n == 0 {
            return (above..below).contains(&y).then_some(0);
        }
        if (above..self.place_top(first)).contains(&y) {
            return Some(0);
        }
        for j in 0..n {
            let top = self.place_top(first + j);
            if (top..top + edge).contains(&y) {
                return Some(j);
            }
            if (top + row - edge..top + row).contains(&y) {
                return Some(j + 1);
            }
        }
        (self.place_top(first + n - 1) + row..below).contains(&y).then_some(n)
    }

    /// Where a pin carried to `y` would land among the pins: in front of the first whose middle
    /// is below it. It only moves among the pins, wherever the pointer goes.
    fn reorder_gap_at(&self, y: i32) -> usize {
        let (first, n) = self.pins_at();
        let half = self.place_h() / 2;
        (0..n).filter(|&j| y >= self.place_top(first + j) + half).count()
    }

    /// The height of the bar that marks where pins would land, `gap` pins down.
    pub fn pin_bar_y(&self, gap: usize) -> i32 {
        let (first, n) = self.pins_at();
        let row = self.place_h();
        match (n, gap) {
            (0, _) if first > 0 => self.place_top(first - 1) + row + self.px(SIDEBAR_GAP) / 2,
            (0, _) => self.layout().sidebar.y + self.px(spacing::SPACE_8) - self.side_scroll as i32,
            (_, g) if g < n => self.place_top(first + g),
            _ => self.place_top(first + n - 1) + row,
        }
    }

    /// Where the bar is drawn, if a drag of folders or a pin has a place to land among the pins.
    pub fn pin_bar(&self) -> Option<i32> {
        let gap = match (&self.pin_drag, &self.file_drag, &self.incoming) {
            (Some(d), _, _) => d.gap,
            (_, Some(FileDrag::Active(ActiveDrag { target: Some(t), .. })), _) | (_, _, Some(IncomingDrag { target: Some(t), .. })) => match t.hit {
                Hit::PinGap(g) => Some(g),
                _ => None,
            },
            _ => None,
        }?;
        Some(self.pin_bar_y(gap))
    }

    /// The pin being carried, which is drawn dimmed.
    pub fn carried_pin(&self) -> Option<&Path> {
        self.pin_drag.as_ref().filter(|d| d.active).map(|d| d.path.as_path())
    }

    fn press_pin(&mut self, i: usize, x: i32, y: i32) {
        if let Some(p) = self.places.get(i) {
            self.pin_drag = Some(PinDrag { at: (x, y), path: p.path.clone(), active: false, gap: None });
        }
    }

    /// Follows the pointer with a pin pressed or carried. Returns whether the move was its.
    fn pin_drag_moved(&mut self, x: i32, y: i32) -> bool {
        let reach = self.px(DRAG_START);
        let Some(d) = &self.pin_drag else { return false };
        let (at, from) = (d.at, self.pin_index(&d.path));
        let Some(from) = from else {
            self.cancel_pin_drag();
            return false;
        };
        if !d.active && (x - at.0).abs() < reach && (y - at.1).abs() < reach {
            return false;
        }
        let gap = Some(self.reorder_gap_at(y)).filter(|&g| g != from && g != from + 1);
        if let Some(d) = &mut self.pin_drag {
            if !d.active {
                // A drag wasn't a click, so the next press can't be the second half of a double-click.
                self.last_click = None;
            }
            d.active = true;
            d.gap = gap;
        }
        self.set_hover(Hit::None);
        self.set_cursor(Cursor::Move);
        self.invalidate(self.layout().sidebar);
        true
    }

    /// The button's up: a pin that wasn't carried opens, and one that was lands where its bar is.
    fn pin_released(&mut self) {
        let Some(d) = self.pin_drag.take() else { return };
        self.end_pin_drag();
        if !d.active {
            if self.pin_index(&d.path).is_some() {
                self.navigate(d.path, None);
            }
            return;
        }
        let Some(gap) = d.gap else { return };
        let at = self.spot(gap);
        self.change_pins(|text| bookmarks::with_moved(text, &d.path, &at));
    }

    fn end_pin_drag(&mut self) {
        self.invalidate(self.layout().sidebar);
        let (x, y) = self.pointer;
        let h = self.hit(x, y);
        self.set_hover(h);
        self.set_cursor(cursor_for(h));
    }

    fn open_pin_menu(&mut self, path: PathBuf, x: i32, y: i32) {
        let items = vec![MenuItem { label: "Open", keys: "", action: Action::OpenPin, enabled: true }, MenuItem { label: "Unpin", keys: "", action: Action::Unpin, enabled: true }];
        self.pin_menu = Some(path);
        self.menu = Some(Menu::new(items, x, y));
        self.invalidate_all();
    }

    /// The sidebar's sections, as the place each starts at and its heading: Places from the
    /// top, Pinned from the first pin, Devices from the first drive or mount, and Network from the
    /// first share, or the row for connecting to a server.
    pub fn sidebar_headings(&self) -> Vec<(usize, &'static str)> {
        if self.places.is_empty() {
            return Vec::new();
        }
        let mut out = vec![(0, "Places")];
        for (kind, heading) in [(PlaceKind::Pinned, "Pinned"), (PlaceKind::Disk, "Devices"), (PlaceKind::Network, "Network")] {
            let first = self.places.iter().position(|p| p.kind == kind || (kind == PlaceKind::Network && p.kind == PlaceKind::Connect));
            out.extend(first.filter(|&i| i > 0).map(|i| (i, heading)));
        }
        out
    }

    /// The top of a place's row on screen, in the sidebar as it's scrolled.
    pub fn place_top(&self, i: usize) -> i32 {
        self.layout().sidebar.y + self.place_offset(i) - self.side_scroll as i32
    }

    /// How far down the sidebar's places a place's row starts, below the headings of its
    /// section and the ones before it, each after the first with a gap above it.
    fn place_offset(&self, i: usize) -> i32 {
        let headings = self.sidebar_headings().iter().filter(|(h, _)| *h <= i).count() as i32;
        let above = headings * self.px(SIDEBAR_HEADING) + (headings - 1).max(0) * self.px(SIDEBAR_GAP);
        self.px(spacing::SPACE_8) + i as i32 * self.place_h() + above
    }

    /// How tall the sidebar's places are, with the same space below the last as above the first.
    fn sidebar_height(&self) -> i32 {
        match self.places.len() {
            0 => 0,
            n => self.place_offset(n - 1) + self.place_h() + self.px(spacing::SPACE_8),
        }
    }

    /// The room the sidebar's scroll bar takes at its right, when the places don't fit.
    pub fn side_bar_room(&self) -> i32 {
        if self.scrollbar_visible(Pane::Sidebar) { self.px(size::SIDEBAR_SCROLLBAR_ROOM) } else { 0 }
    }

    fn on_side_scrollbar(&self, x: i32) -> bool {
        self.scrollbar_visible(Pane::Sidebar) && x >= self.layout().sidebar.right() - self.px(size::SCROLLBAR_ROOM)
    }

    fn clamp_side_scroll(&mut self) {
        self.side_scroll = self.side_scroll.clamp(0.0, self.max_scroll_in(Pane::Sidebar));
    }

    fn side_scroll_to(&mut self, y: f64) {
        let old = self.side_scroll;
        self.side_scroll = y;
        self.clamp_side_scroll();
        if self.side_scroll == old {
            return;
        }
        self.invalidate(self.layout().sidebar);
        // Whatever's under the pointer just moved: a carried pin's spot, a drag's target, or
        // the place it hovers.
        let (x, y) = self.pointer;
        if self.pin_drag.as_ref().is_some_and(|d| d.active) {
            self.pin_drag_moved(x, y);
        } else if x >= 0 && self.menu.is_none() && self.dialog.is_none() && self.drag_scroll.is_none() && self.incoming.is_none() {
            // A thumb being dragged keeps its hover, wherever the pointer drifts. A drag from
            // elsewhere has the compositor's cursor, and shows only its target.
            let h = self.hit(x, y);
            self.set_hover(h);
        }
        self.refresh_file_drag();
        self.refresh_incoming();
    }

    /// Scrolls the sidebar just far enough to show a place's row, and its heading if it's the
    /// first in its section.
    pub fn reveal_place(&mut self, i: usize) {
        if i >= self.places.len() {
            return;
        }
        let side = self.layout().sidebar;
        let heading = if self.sidebar_headings().iter().any(|&(h, _)| h == i) { self.px(SIDEBAR_HEADING) } else { 0 };
        let (top, bottom) = (self.place_offset(i) - heading - self.px(spacing::SPACE_8), self.place_offset(i) + self.place_h() + self.px(spacing::SPACE_8));
        if (top as f64) < self.side_scroll {
            self.side_scroll_to(top as f64);
        } else if bottom as f64 > self.side_scroll + side.h as f64 {
            self.side_scroll_to((bottom - side.h) as f64);
        }
    }

    /// Which way a drag held near the sidebar's top or bottom edge scrolls it, and how far each
    /// step: none, when there's no drag there or nowhere further to go.
    fn side_drag_step(&self) -> f64 {
        // A drag from elsewhere, or one of this window's out and back, has a position only once
        // it's moved: Hyprland says the middle of the window when one arrives.
        let carrying_pin = self.pin_drag.as_ref().is_some_and(|d| d.active);
        let dragging = carrying_pin || matches!(&self.file_drag, Some(FileDrag::Active(d)) if !d.wayland || (d.inside && d.moved_inside)) || self.incoming.as_ref().is_some_and(|i| i.moved);
        if !dragging || self.dialog.is_some() || self.menu.is_some() || self.viewing() {
            return 0.0;
        }
        let side = self.layout().sidebar;
        let (x, y) = self.pointer;
        let edge = self.px(SIDE_SCROLL_EDGE);
        if x < side.x || x >= side.right() {
            return 0.0;
        }
        // A carried pin is the window's own pointer, which goes on past the sidebar's ends.
        let inside = carrying_pin || (side.y..side.bottom()).contains(&y);
        let depth = if y < side.y + edge && inside && self.side_scroll > 0.0 {
            y - (side.y + edge)
        } else if y >= side.bottom() - edge && inside && self.side_scroll < self.max_scroll_in(Pane::Sidebar) {
            y - (side.bottom() - edge) + 1
        } else {
            return 0.0;
        };
        // Faster nearer the edge, and faster still past it.
        let step = (depth.abs().min(edge * 2) as f64 / edge as f64 * self.px(8.0) as f64).max(self.px(2.0) as f64);
        step.copysign(depth as f64)
    }

    /// Starts or stops the sidebar's scrolling under a drag, as the pointer comes near its edge
    /// or leaves it.
    fn arm_side_scroll(&mut self) {
        self.side_scroll_at = if self.side_drag_step() != 0.0 { self.side_scroll_at.or_else(|| Some(Instant::now() + BAND_SCROLL_EVERY)) } else { None };
    }

    fn side_scroll_on_timer(&mut self, now: Instant) {
        if !self.side_scroll_at.is_some_and(|t| t <= now) {
            return;
        }
        let step = self.side_drag_step();
        self.side_scroll_at = (step != 0.0).then(|| now + BAND_SCROLL_EVERY);
        self.side_scroll_to(self.side_scroll + step);
    }

    /// The place whose row is at `y`, if any: the heading isn't one.
    fn place_at(&self, y: i32) -> Option<usize> {
        let row = self.place_h();
        (0..self.places.len()).find(|&i| (self.place_top(i)..self.place_top(i) + row).contains(&y))
    }

    /// A drive's eject button, at the right of its row, for one that can be taken out, and a
    /// network share's disconnect button, which looks the same.
    pub fn eject_rect(&self, i: usize) -> Option<Rect> {
        let p = self.places.get(i)?;
        if !p.volume.as_ref().is_some_and(|v| v.removable) && p.kind != PlaceKind::Network {
            return None;
        }
        let l = self.layout();
        let w = self.px(TARGET);
        Some(Rect::new(l.sidebar.right() - self.px(spacing::SPACE_7) - self.side_bar_room() - w, self.place_top(i), w, self.place_h()))
    }

    /// What a place's eject or disconnect button does, as its tooltip and a screen reader say it.
    pub fn eject_label(&self, i: usize) -> Option<String> {
        let p = self.places.get(i)?;
        Some(format!("{} {}", if p.kind == PlaceKind::Network { "Disconnect" } else { "Eject" }, gannet_core::bidi::isolate(&p.label)))
    }

    /// Where an eject button's icon is drawn: in the middle of the space that takes its clicks,
    /// so the hover highlight over that space sits evenly around it.
    pub fn eject_face(&self, e: Rect) -> Rect {
        let w = self.px(SMALL_BUTTON).min(e.w);
        Rect::new(e.x + (e.w - w) / 2, e.y, w, e.h)
    }

    /// How tall a place's row in the sidebar is.
    pub fn place_h(&self) -> i32 {
        self.target(size::PLACE_ROW)
    }

    /// The list's menu. With files selected, what can be done to them; with none, what can be
    /// done in the folder (ALI-3112). [`App::view_menu_items`] has which, and how they're grouped.
    fn context_items(&self) -> Vec<MenuItem> {
        self.view_menu_items()
    }

    /// The folder "Open in terminal" would open in: the one folder selected, or with nothing
    /// selected, the folder on screen. Only where `xdg-terminal-exec` is installed, and never
    /// in a chooser, the Trash or Recent, which aren't folders to work in.
    fn terminal_folder(&self) -> Option<PathBuf> {
        if self.terminal.is_none() || self.chooser.is_some() || self.viewer || self.is_recent_view() || self.in_trash() {
            return None;
        }
        let l = self.listing.as_ref()?;
        match self.selected_ids().as_slice() {
            [] => Some(self.dir.clone()),
            [one] if l.kind(*one).is_dirlike() => Some(l.path(*one)),
            _ => None,
        }
    }

    fn open_terminal(&mut self) {
        let (Some(dir), Some(terminal)) = (self.terminal_folder(), self.terminal.as_ref()) else { return };
        let name = dir.file_name().map_or_else(|| dir.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
        let hub = self.hub.clone();
        terminal.open(&dir, move |why| hub.send(Msg::Notice(format!("Couldn't open a terminal in “{name}”: {why}"))));
    }

    /// The picture "Set as background" would use: the one file selected, if it's a picture, in
    /// a folder or Recent, and only where the desktop portal can set the background. Never in a
    /// chooser, or the Trash, whose files have to be restored first.
    fn background_picture(&self) -> Option<PathBuf> {
        if !self.can_set_background || self.session_bus.is_none() || self.chooser.is_some() || self.sel_count != 1 || self.in_trash() {
            return None;
        }
        let l = self.listing.as_ref()?;
        let id = *self.selected_ids().first()?;
        let picture = matches!(l.kind(id), Kind::File | Kind::Link) && crate::icons::icon_for_name(l.name(id)) == crate::icons::Icon::Image && !is_raw_or_icon(l.name(id));
        picture.then(|| l.path(id))
    }

    /// The files "Open with…" opens: the selection, when it's only files, and not too many.
    /// Archives count, so another app can open one rather than Gannet extracting it. Never in
    /// a chooser, which only picks, or the Trash, whose files have to be restored first.
    pub(crate) fn open_with_files(&self) -> Option<Vec<PathBuf>> {
        if self.chooser.is_some() || self.sel_count == 0 || self.sel_count > crate::openwith::MANY || self.in_trash() {
            return None;
        }
        let l = self.listing.as_ref().filter(|l| !l.is_trash())?;
        let ids = self.selected_ids();
        ids.iter().all(|&i| matches!(l.kind(i), Kind::File | Kind::Link)).then(|| ids.iter().map(|&i| l.path(i)).collect())
    }

    /// The archives selected, when that's all that's selected. Never in a chooser, where
    /// opening one picks it, or the Trash, whose files have to be restored first.
    fn selected_archives(&self) -> Option<Vec<PathBuf>> {
        if self.chooser.is_some() || self.sel_count == 0 || self.in_trash() {
            return None;
        }
        let l = self.listing.as_ref()?;
        let ids = self.selected_ids();
        ids.iter().all(|&i| is_archive(l, i)).then(|| ids.iter().map(|&i| l.path(i)).collect())
    }

    /// What "Compress to ZIP" puts in the zip: the selection, in a folder, search results or
    /// Recent, which all list real files. Never in a chooser, which only picks, or the Trash,
    /// whose items have to be restored first.
    fn compress_items(&self) -> Option<Vec<PathBuf>> {
        if !self.can_compress() {
            return None;
        }
        let l = self.listing.as_ref()?;
        let items: Vec<PathBuf> = self.selected_ids().iter().map(|&i| l.path(i)).collect();
        (!items.is_empty()).then_some(items)
    }

    /// Whether "Compress to ZIP" is offered, without collecting every selected path for the menu.
    fn can_compress(&self) -> bool {
        self.chooser.is_none() && !self.viewer && self.sel_count > 0 && !self.in_trash() && self.listing.as_ref().is_some_and(|l| !l.is_trash())
    }

    /// Unpacks each archive into a new folder beside it, which is selected when it's done.
    fn extract(&mut self, archives: Vec<PathBuf>) {
        // A folder made in the Trash's files would have no info to go with it.
        if self.in_trash() {
            self.notice("Restore it from the Trash first, then extract it".into());
            return;
        }
        self.start_job(Request::Extract { archives });
    }

    fn set_background(&mut self) {
        let (Some(path), Some(address)) = (self.background_picture(), self.session_bus.clone()) else { return };
        crate::wallpaper::set(self.hub.clone(), address, path);
    }

    /// The list's menu, in groups with a separator between them, holding only what applies.
    ///
    /// With files selected (a right-click on one selects it): opening them, with Open with…,
    /// Extract, Compress to ZIP, Set as background and Open in terminal when they apply, and
    /// Show in folder in Recent and a search | Cut, Copy and Rename | Move to Trash and Delete for
    /// good. The Trash has Open, Preview and Copy | Restore and Delete for good, and Recent only
    /// Copy in the second group.
    ///
    /// With nothing selected: Paste and New folder (Empty Trash in the Trash) | Sort by ▸ and
    /// Show hidden files | Open in terminal, Reload (Search again in a search) and New window |
    /// Undo and Redo, each only when there's something to undo or redo. Recent, always newest
    /// first, has no Sort by, and nothing to paste or make.
    ///
    /// An Open or Save dialog's menu is this one, holding only what [`App::chooser_allows`]
    /// (ALI-3119): it renames one item at a time, and Open is "Open folder" where only folders
    /// are picked, left out when no folder is selected there.
    fn view_menu_items(&self) -> Vec<MenuItem> {
        let item = |label, keys, action| MenuItem { label, keys, action, enabled: true };
        let chooser = self.chooser.is_some();
        // Asked before what's costly to work out, so a chooser skips what it can't offer.
        let ok = |a: Action| !chooser || self.chooser_allows(a);
        let open_label = self.chooser_open_label();
        let (recent, search, trash) = (self.is_recent_view(), self.search_query().is_some(), self.listing.as_ref().is_some_and(|l| l.is_trash()));
        let mut groups: Vec<Vec<MenuItem>> = Vec::with_capacity(4);
        if self.sel_count > 0 {
            if trash {
                groups.push(vec![item(open_label, "Enter", Action::Open), item("Preview", "Space", Action::Preview), item("Copy", "Ctrl+C", Action::Copy)]);
                groups.push(vec![item("Restore", "", Action::Restore), item("Delete for good", "Delete", Action::DeleteForGood)]);
            } else {
                let mut open = vec![item(open_label, "Enter", Action::Open)];
                match self.rows_for_tabs().len() {
                    0 => {}
                    1 => open.push(item("Open in new tab", "Ctrl+Enter", Action::OpenInTab)),
                    _ => open.push(item("Open in new tabs", "Ctrl+Enter", Action::OpenInTab)),
                }
                if ok(Action::OpenWith) && self.open_with_files().is_some() {
                    open.push(item("Open with…", "", Action::OpenWith));
                }
                open.push(item("Preview", "Space", Action::Preview));
                if recent || search {
                    open.push(item("Show in folder", "Alt+Enter", Action::ShowInFolder));
                }
                if ok(Action::Extract) && self.selected_archives().is_some() {
                    open.push(item("Extract", "", Action::Extract));
                }
                if ok(Action::Compress) && self.can_compress() {
                    open.push(item("Compress to ZIP", "", Action::Compress));
                }
                if ok(Action::SetBackground) && self.background_picture().is_some() {
                    open.push(item("Set as background", "", Action::SetBackground));
                }
                if ok(Action::OpenTerminal) && self.terminal_folder().is_some() {
                    open.push(item("Open in terminal", "", Action::OpenTerminal));
                }
                groups.push(open);
                if recent {
                    groups.push(vec![item("Copy", "Ctrl+C", Action::Copy)]);
                } else {
                    // Matches come from many folders, so they're renamed one at a time, as they
                    // are in a chooser.
                    let rename = (!search && !chooser) || self.sel_count == 1;
                    groups.push([item("Cut", "Ctrl+X", Action::Cut), item("Copy", "Ctrl+C", Action::Copy)].into_iter().chain(rename.then(|| item("Rename", "F2", Action::Rename))).collect());
                    groups.push(vec![item("Move to Trash", "Delete", Action::Trash), item("Delete for good", "Shift+Delete", Action::DeleteForGood)]);
                }
            }
        } else {
            if trash {
                groups.push(vec![MenuItem { enabled: self.can_empty_trash(), ..item("Empty Trash", "", Action::EmptyTrash) }]);
            } else if !recent && !search {
                groups.push(vec![item("Paste", "Ctrl+V", Action::Paste), MenuItem { enabled: self.gone.is_none(), ..item("New folder", "Ctrl+Shift+N", Action::NewFolder) }]);
            }
            let hidden = item(if self.show_hidden { "Hide hidden files" } else { "Show hidden files" }, "Ctrl+H", Action::ToggleHidden);
            groups.push(if recent { vec![hidden] } else { vec![item("Sort by", "", Action::SortMenu), hidden] });
            let mut here: Vec<MenuItem> = ok(Action::OpenTerminal).then(|| self.terminal_folder()).flatten().map(|_| item("Open in terminal", "", Action::OpenTerminal)).into_iter().collect();
            here.push(item(if search { "Search again" } else { "Reload" }, "F5", Action::Reload));
            if !chooser {
                here.push(item("New tab", "Ctrl+T", Action::NewTab));
            }
            here.push(item("New window", "Ctrl+N", Action::NewWindow));
            groups.push(here);
            // Undo and Redo don't apply in Recent or the Trash, as their keys don't there.
            if !recent && !trash {
                let undo: Vec<MenuItem> = [(!self.undo.is_empty()).then(|| item("Undo", "Ctrl+Z", Action::Undo)), (!self.redo.is_empty()).then(|| item("Redo", "Ctrl+Shift+Z", Action::Redo))].into_iter().flatten().collect();
                if !undo.is_empty() {
                    groups.push(undo);
                }
            }
        }
        let mut items = Vec::with_capacity(groups.iter().map(|g| g.len() + 1).sum());
        for mut g in groups {
            // The backstop: items above are guarded only where that saves a costly check, and
            // this drops whatever else the chooser doesn't allow, such as Open on a file.
            if chooser {
                g.retain(|i| ok(i.action));
            }
            if g.is_empty() {
                continue;
            }
            if !items.is_empty() {
                items.push(MenuItem::SEPARATOR);
            }
            items.extend(g);
        }
        items
    }

    /// "Sort by"'s submenu: the keys the list can be sorted by, with the current one checked.
    /// The Trash's dates are when each item was deleted.
    pub(crate) fn sort_menu_items(&self) -> Vec<MenuItem> {
        let trash = self.listing.as_ref().is_some_and(|l| l.is_trash());
        [("Name", "Ctrl+1", SortKey::Name), ("Size", "Ctrl+2", SortKey::Size), (if trash { "Date deleted" } else { "Modified" }, "Ctrl+3", SortKey::Modified)]
            .into_iter()
            .map(|(label, keys, key)| MenuItem { label, keys, action: Action::SortBy(key), enabled: true })
            .collect()
    }

    fn open_menu(&mut self, x: i32, y: i32) {
        let items = self.context_items();
        let width = self.menu_fit(&items, size::MENU_WIDTH, false);
        self.menu = Some(Menu { width, ..Menu::new(items, x, y) });
        self.invalidate_all();
    }

    fn close_menu(&mut self) {
        self.menu = None;
        self.invalidate_all();
    }

    /// How tall a menu's items are: a 44 px target however long the menu, with larger targets
    /// on or not. A menu taller than the window scrolls instead.
    pub fn menu_row_h(&self) -> i32 {
        self.target(size::MENU_ROW)
    }

    /// How wide a menu of `items` is, as a size at scale 1: `base`, its token, or wider where a
    /// row's name, Delete for good's alert icon, a gap and its shortcut wouldn't fit side by side,
    /// as in a wider font. A submenu's names are after the room for a check mark.
    pub(crate) fn menu_fit(&mut self, items: &[MenuItem], base: f32, sub: bool) -> f32 {
        let (inset, gap, icon, cue) = (self.px(spacing::SPACE_12), self.px(spacing::SPACE_16), self.px(size::ICON), self.px(spacing::SPACE_8));
        let mut most = 0;
        for it in items.iter().filter(|i| !i.is_separator()) {
            let label = self.text.measure(it.label).ceil() as i32;
            let keys = if it.action == Action::SortMenu { icon } else { self.text.measure(it.keys).ceil() as i32 };
            let alert = if it.action == Action::DeleteForGood { cue + icon } else { 0 };
            let check = if sub { icon + cue } else { 0 };
            most = most.max(2 * inset + check + label + alert + gap + keys);
        }
        base.max((most as f64 / self.scale).ceil() as f32)
    }

    /// How tall a separator between two groups of a menu's items is.
    pub fn menu_separator_h(&self) -> i32 {
        self.px(size::MENU_SEPARATOR)
    }

    /// The menu, at most as tall as the window, and kept inside it.
    pub fn menu_rect(&self, m: &Menu) -> Rect {
        let (w, pad) = (self.px(m.width), self.px(spacing::SPACE_4));
        let rows = Scroller::grouped(Rect::default(), self.menu_row_h(), m.items.len(), 0, 0, m.separators(), self.menu_separator_h()).total();
        let h = (rows + 2 * pad).min(self.h).max(0);
        Rect::new(m.x.min(self.w - w).max(0), m.y.min(self.h - h).max(0), w, h)
    }

    /// A menu's items, in its view inside its padding.
    pub fn menu_scroller(&self, m: &Menu) -> Scroller {
        let (r, pad) = (self.menu_rect(m), self.px(spacing::SPACE_4));
        let view = Rect::new(r.x, r.y + pad, r.w, (r.h - 2 * pad).max(0));
        Scroller::grouped(view, self.menu_row_h(), m.items.len(), m.scroll, self.px(size::MENU_SCROLL_CUE), m.separators(), self.menu_separator_h())
    }

    /// Where a menu's items show: inside its padding.
    pub fn menu_view(&self, m: &Menu) -> Rect {
        self.menu_scroller(m).view
    }

    /// Where item `i` is, across the menu's width: above or below the view when it's scrolled
    /// out of it.
    pub fn menu_item_rect(&self, m: &Menu, i: usize) -> Rect {
        self.menu_scroller(m).item(i)
    }

    /// The item at a point, if one shows there and isn't under a cue or a separator.
    pub fn menu_item_at(&self, m: &Menu, x: i32, y: i32) -> Option<usize> {
        self.menu_scroller(m).at(x, y)
    }

    /// Scrolls the menu so the item picked shows whole, clear of the cues, and holds its scroll
    /// to what it can be, as after a resize. A submenu open moves with the item it's beside.
    pub(crate) fn menu_reveal(&mut self) {
        let Some(m) = self.menu.as_ref() else { return };
        let to = self.menu_scroller(m).reveal(m.at);
        let sub_to = m.sub.as_deref().map(|s| self.menu_scroller(s).reveal(s.at));
        if let Some(m) = self.menu.as_mut() {
            m.scroll = to;
            if let (Some(s), Some(to)) = (m.sub.as_deref_mut(), sub_to) {
                s.scroll = to;
            }
        }
        self.place_submenu();
    }

    /// Opens "Sort by"'s submenu beside its item, which is picked. From the keyboard or a
    /// screen reader, the current sort is picked in it; from the pointer, nothing is until the
    /// pointer goes over it.
    pub(crate) fn open_submenu(&mut self, pick: bool) {
        let items = self.sort_menu_items();
        let key = self.view_sort().key;
        let Some(m) = self.menu.as_mut() else { return };
        let Some(i) = m.items.iter().position(|it| it.action == Action::SortMenu && it.enabled) else { return };
        m.at = i;
        let width = self.menu_fit(&items, size::SUBMENU_WIDTH, true);
        let Some(m) = self.menu.as_mut() else { return };
        let mut sub = Menu { width, ..Menu::new(items, 0, 0) };
        if pick {
            sub.at = sub.items.iter().position(|it| it.action == Action::SortBy(key)).unwrap_or(0);
        }
        m.sub = Some(Box::new(sub));
        self.menu_reveal();
        self.invalidate_all();
    }

    /// Closes the submenu, leaving the keyboard on the item it opened from.
    pub(crate) fn close_submenu(&mut self) {
        if let Some(m) = self.menu.as_mut()
            && m.sub.take().is_some()
        {
            self.invalidate_all();
        }
    }

    /// Puts the submenu beside the item it opened from, its first item level with it: on the
    /// right, overlapping the menu's padding, or on the left where the right has no room. Where
    /// neither has, it's on the side with more, and held inside the window.
    pub(crate) fn place_submenu(&mut self) {
        let Some(m) = self.menu.as_ref() else { return };
        let (Some(sub), Some(i)) = (m.sub.as_deref(), m.items.iter().position(|it| it.action == Action::SortMenu)) else { return };
        let (r, item) = (self.menu_rect(m), self.menu_item_rect(m, i));
        let (w, over, pad) = (self.px(sub.width), self.px(spacing::SUBMENU_OVERLAP), self.px(spacing::SPACE_4));
        let (right, left) = (r.right() - over, r.x + over - w);
        let x = if right + w <= self.w || (left < 0 && self.w - right >= r.x + over) { right } else { left };
        let y = item.y - pad;
        if let Some(s) = self.menu.as_mut().and_then(|m| m.sub.as_deref_mut()) {
            (s.x, s.y) = (x, y);
        }
    }

    /// Whether the pointer moving from `from` to `to` is heading for the open submenu: `to` is
    /// inside the triangle from `from` to the submenu's near edge. Crossing the items between on
    /// the way there leaves it open, with no timer.
    fn toward_submenu(&self, from: (i32, i32), to: (i32, i32)) -> bool {
        let Some(m) = self.menu.as_ref() else { return false };
        let Some(sub) = m.sub.as_deref() else { return false };
        let (s, r) = (self.menu_rect(sub), self.menu_rect(m));
        let edge = if s.x >= r.x { s.x } else { s.right() };
        let (a, b, c) = ((from.0 as i64, from.1 as i64), (edge as i64, s.y as i64), (edge as i64, s.bottom() as i64));
        let p = (to.0 as i64, to.1 as i64);
        let side = |u: (i64, i64), v: (i64, i64)| (v.0 - u.0) * (p.1 - u.1) - (v.1 - u.1) * (p.0 - u.0);
        let (d1, d2, d3) = (side(a, b), side(b, c), side(c, a));
        from != to && ((d1 > 0 && d2 > 0 && d3 > 0) || (d1 < 0 && d2 < 0 && d3 < 0))
    }

    /// The pointer over item `i` of the menu, coming from `from`: it's picked, and "Sort by"
    /// opens its submenu, which any other item closes. Not while the pointer's heading for the
    /// submenu across them.
    fn menu_hover(&mut self, i: usize, from: (i32, i32)) {
        let Some(m) = self.menu.as_ref() else { return };
        let sort = m.items.get(i).is_some_and(|it| it.action == Action::SortMenu && it.enabled);
        if m.sub.is_some() && !sort && self.toward_submenu(from, self.pointer) {
            return;
        }
        if sort && m.sub.is_none() {
            return self.open_submenu(false);
        }
        let Some(m) = self.menu.as_mut() else { return };
        let closed = !sort && m.sub.take().is_some();
        // Back on "Sort by" from its submenu: nothing's picked in it.
        let left_sub = sort && m.sub.as_deref_mut().is_some_and(|s| std::mem::replace(&mut s.at, usize::MAX) != usize::MAX);
        if m.at != i || closed || left_sub {
            m.at = i;
            self.invalidate_all();
        }
    }

    /// The wheel over an open menu scrolls it, if it's taller than the window, and picks the
    /// item that comes under the pointer, as moving the pointer would. Any wheel over the menu
    /// closes a submenu, whether or not the menu scrolls, so the submenu is never left beside an
    /// item that's moved; over the submenu, the wheel does nothing.
    fn menu_wheel(&mut self, lines: f64, pixels: f64) {
        let Some(m) = self.menu.as_ref() else { return };
        if m.sub.as_deref().is_some_and(|s| self.menu_rect(s).contains(self.pointer.0, self.pointer.1)) {
            return;
        }
        self.close_submenu();
        let Some(m) = self.menu.as_ref() else { return };
        let sc = self.menu_scroller(m);
        let to = sc.wheel(lines, pixels, self.scale);
        if to == sc.scroll {
            return;
        }
        let (r, (px, py)) = (self.menu_rect(m), self.pointer);
        if let Some(m) = self.menu.as_mut() {
            m.scroll = to;
        }
        if let Some(i) = self.menu.as_ref().and_then(|m| self.menu_item_at(m, px, py))
            && let Some(m) = self.menu.as_mut()
        {
            m.at = i;
        }
        self.invalidate(r);
    }

    // ---- Input ----

    pub fn input(&mut self, i: Input) {
        // Keys held, focus and drags all change whether a drag can go to the Trash, which shows
        // dimmed when it can't, so it's repainted whenever that changes.
        let trash_off = self.trash_unavailable();
        // Before as well as after, as a question that came up by itself may be answered by this,
        // which gives the keyboard back to the same field.
        self.drop_left_composing();
        self.handle_input(i);
        self.drop_left_composing();
        if self.trash_unavailable() != trash_off {
            self.invalidate(self.layout().sidebar);
        }
        // Whatever just happened may have opened a menu or dialog, like a close request.
        self.refresh_file_drag();
        self.preview_follow();
        self.pane_follow();
        self.arm_side_scroll();
        self.tip_follow();
    }

    fn handle_input(&mut self, i: Input) {
        match i {
            Input::Mods(m) => {
                self.mods_now = m;
                self.refresh_file_drag();
                self.refresh_incoming();
            }
            // Another program has the clipboard now, so nothing's about to move.
            Input::ClipboardLost => {
                if !self.cut_paths.is_empty() {
                    self.cut_paths = Arc::default();
                    self.invalidate_list();
                }
            }
            Input::Key { keysym, utf8, mods, repeat } => {
                self.key_is_repeat = repeat;
                // A modifier on its own, perhaps for a screenshot, leaves a tooltip be.
                if matches!(keysym, k::KEY_Shift_L..=k::KEY_Hyper_R | k::KEY_ISO_Lock..=k::KEY_ISO_Level5_Lock | k::KEY_Mode_switch) {
                    return self.key(keysym, &utf8, mods);
                }
                if self.tip_key(keysym == k::KEY_Escape, repeat) {
                    return;
                }
                self.key(keysym, &utf8, mods);
                self.tip_after_key();
            }
            Input::Ime(id, step) => self.input_method(id, step),
            Input::Move { x, y } => {
                self.pointer_moved(x, y);
                self.tip_pointer_moved();
            }
            Input::Leave => {
                // The release may never come, or come somewhere else.
                self.eject_pressed = None;
                match &self.file_drag {
                    // The drag goes on, over whatever's outside. If the button has really been
                    // let go, the compositor refuses it and says so.
                    Some(FileDrag::Active(d)) if !d.wayland => self.start_wayland_drag(),
                    Some(FileDrag::Active(_)) => {}
                    _ => self.cancel_file_drag(),
                }
                self.set_hover(Hit::None);
                self.tip_pointer_left();
            }
            Input::Button { button, pressed } => {
                if pressed {
                    if self.tip_pressed() {
                        return;
                    }
                    self.settle_composing();
                }
                self.button(button, pressed);
            }
            Input::Scroll { lines, pixels } => {
                if let Some(Dialog::RenameMany(_)) = &self.dialog {
                    let shown = self.rename_rows_shown();
                    let row = self.rename_layout(self.rename_count()).row_h as f64;
                    let by = (lines * 3.0 + pixels * self.scale / row).round() as isize;
                    if let Some(Dialog::RenameMany(d)) = self.dialog.as_mut() {
                        d.scroll = d.scroll.saturating_add_signed(by);
                        d.clamp_scroll(shown);
                    }
                    self.invalidate_all();
                } else if matches!(self.dialog, Some(Dialog::Format(_))) {
                    // The formats, where they don't all show. Nothing under the dialog scrolls.
                    let Some(Dialog::Format(mut a)) = self.dialog.take() else { return };
                    a.scroll = self.format_layout(&a).kinds_view.wheel(lines, pixels, self.scale);
                    self.dialog = Some(Dialog::Format(a));
                    self.invalidate_all();
                } else if self.viewing() {
                    self.preview_scroll(lines, pixels);
                } else if self.menu.is_some() {
                    self.menu_wheel(lines, pixels);
                } else if self.layout().pane.contains(self.pointer.0, self.pointer.1) {
                    self.preview_scroll(lines, pixels);
                } else if self.suggest_scroller().is_some_and(|sc| sc.most() > 0) && self.suggestions_rect().is_some_and(|(r, _)| r.contains(self.pointer.0, self.pointer.1)) {
                    // Over suggestions taller than the window, the wheel scrolls them.
                    self.suggest_wheel(lines, pixels);
                } else if self.layout().sidebar.contains(self.pointer.0, self.pointer.1) && self.scrollbar_visible(Pane::Sidebar) {
                    // Over a sidebar that all fits, the wheel goes on scrolling the list.
                    let row = self.place_h() as f64;
                    self.side_scroll_to(self.side_scroll + lines * 3.0 * row + pixels * self.scale);
                } else if self.tab_wheel(lines, pixels) {
                } else if self.menu.is_none() {
                    let row = self.layout().row_h as f64;
                    self.scroll_to(self.scroll + lines * 3.0 * row + pixels * self.scale);
                    self.refresh_file_drag();
                }
                self.tip_scrolled();
            }
            Input::Close => self.request_close(),
            Input::Focus(true) => {
                self.has_keyboard = true;
                self.ask_desktop_theme();
                self.check_folder();
            }
            // The release can go to whichever window has the pointer now. A Wayland drag is the
            // compositor's, and many compositors take the keyboard away during one.
            Input::Focus(false) => {
                self.has_keyboard = false;
                self.hide_tip();
                // The release of a key held now won't reach this window.
                self.mods_now = Mods::default();
                self.refresh_incoming();
                if !matches!(&self.file_drag, Some(FileDrag::Active(d)) if d.wayland) {
                    self.cancel_file_drag();
                }
            }
            Input::DragEnter { x, y, files, picture, can_copy, can_move, marker } => self.drag_entered(x, y, files, picture, can_copy, can_move, marker),
            Input::DragMove { x, y } => {
                self.set_pointer(x, y);
                if let Some(FileDrag::Active(d)) = &mut self.file_drag
                    && d.wayland
                {
                    d.moved_inside = true;
                }
                self.refresh_file_drag();
                if let Some(i) = &mut self.incoming {
                    i.moved = true;
                }
                self.refresh_incoming();
            }
            Input::DragLeave => self.drag_left(),
            Input::DragDrop => self.drag_dropped(),
            // If it's over this window, the drop is landing here and is about to arrive.
            Input::OutDragDropped => {
                if matches!(&self.file_drag, Some(FileDrag::Active(d)) if d.wayland && !d.inside)
                    && let Some(FileDrag::Active(d)) = self.file_drag.take()
                {
                    self.end_active_drag(&d);
                }
            }
            Input::DragDropBusy => {
                self.cancel_file_drag();
                if let Some(i) = self.incoming.take() {
                    self.end_incoming(&i);
                }
                self.notice("Another drop is still being dealt with, so nothing moved".into());
            }
            Input::OutDragEnded => {
                if matches!(&self.file_drag, Some(FileDrag::Active(d)) if d.wayland)
                    && let Some(FileDrag::Active(d)) = self.file_drag.take()
                {
                    self.end_active_drag(&d);
                }
            }
            Input::Resized => {}
        }
    }

    /// Non-aliasOS desktops: `gsettings` may know better than the GTK file. It's a process,
    /// so it runs off to the side. aliasOS themes never need it.
    pub fn ask_desktop_theme(&self) {
        if self.theme_source == Source::AliasOs {
            return;
        }
        let hub = self.hub.clone();
        let _ = std::thread::Builder::new().name("gannet-gsettings".into()).spawn(move || {
            if let Some(dark) = gannet_core::theme::query_gsettings_dark() {
                hub.send(Msg::DesktopDark(dark));
            }
        });
    }

    fn key(&mut self, sym: u32, utf8: &str, m: Mods) {
        if let Some(d) = &self.pin_drag {
            let active = d.active;
            if sym == k::KEY_Escape {
                self.cancel_pin_drag();
            }
            if active || sym == k::KEY_Escape {
                return;
            }
        }
        if matches!(self.file_drag, Some(FileDrag::Band(_))) {
            if sym == k::KEY_Escape {
                self.band_put_back();
            }
            return;
        }
        if matches!(self.file_drag, Some(FileDrag::Active(_))) {
            if sym == k::KEY_Escape {
                self.cancel_file_drag();
            }
            return;
        }
        if self.dialog.is_some() {
            self.dialog_key(sym, utf8, m);
        } else if self.menu.is_some() {
            self.menu_key(sym);
        } else if self.viewing() {
            self.preview_key(sym, m);
        } else if self.tab_key(sym, m) {
        } else if !matches!(self.edit, Edit::None) {
            self.field_key(sym, utf8, m);
        } else if self.side_focus().is_some() {
            self.side_key(sym, utf8, m);
        } else if self.pane.focus.is_some() {
            self.pane_key(sym, utf8, m);
        } else {
            self.list_or_chooser_key(sym, utf8, m);
        }
    }

    /// The keys for tabs, which work in a field and the sidebar too. Whether it was one.
    fn tab_key(&mut self, sym: u32, m: Mods) -> bool {
        if !self.has_tabs() || !m.ctrl || m.alt || m.logo {
            return false;
        }
        match sym {
            k::KEY_Tab | k::KEY_ISO_Left_Tab => self.step_tab(m.shift || sym == k::KEY_ISO_Left_Tab),
            // Held, these would open or close one after another.
            k::KEY_t | k::KEY_T | k::KEY_w if self.key_is_repeat => {}
            k::KEY_t | k::KEY_T if m.shift => self.reopen_tab(),
            k::KEY_t => self.new_tab(),
            k::KEY_w if !m.shift => self.close_tab_or_window(),
            _ => return false,
        }
        true
    }

    pub(crate) fn list_or_chooser_key(&mut self, sym: u32, utf8: &str, m: Mods) {
        // A gone folder's buttons come before a chooser's bar, except while its name field has
        // the keyboard: Tab goes from the list to them, and on from the last.
        if !self.chooser.as_ref().is_some_and(|c| c.name_focused) && self.gone_key(sym, m) {
            return;
        }
        // A chooser's bar has first go at a key, and leaves the rest to the list.
        if !(self.chooser.is_some() && self.chooser_key(sym, utf8, m)) {
            self.list_key(sym, utf8, m);
        }
    }

    /// The place the keyboard is on, while the sidebar has it. It follows its place when the
    /// places above it change, and when its place has gone it's on the one that took its index.
    pub fn side_focus(&self) -> Option<usize> {
        let last = self.places.len().checked_sub(1)?;
        let (i, id) = self.side_cursor.as_ref()?;
        if self.places.get(*i).is_some_and(|p| Self::place_identity(p) == *id) {
            return Some(*i);
        }
        Some(self.places.iter().position(|p| Self::place_identity(p) == *id).unwrap_or((*i).min(last)))
    }

    /// What a place is, to find it again among the places: a drive by its block device, as one
    /// that isn't mounted has no folder, and the rest by their kind and folder, as a pin and a
    /// mount can be the same folder.
    fn place_identity(p: &Place) -> String {
        match &p.volume {
            Some(v) => format!("drive:{}", v.block),
            None => format!("{:?}:{}", p.kind, p.path.display()),
        }
    }

    fn set_side_cursor(&mut self, i: usize) {
        self.side_cursor = self.places.get(i).map(|p| (i, Self::place_identity(p)));
    }

    /// The folder a place opens, and what's dropped on it goes into: a network share's is where
    /// it opens, often a folder in it, such as an SFTP account's home, where the root may not be
    /// writable.
    pub fn place_folder(&self, p: &Place) -> PathBuf {
        match self.shares.iter().find(|s| p.kind == PlaceKind::Network && s.path == p.path) {
            Some(s) => s.start.clone(),
            None => p.path.clone(),
        }
    }

    /// Whether a place is the folder showing. A network share is also where it opens.
    pub fn is_here(&self, p: &Place) -> bool {
        p.path == self.dir || self.place_folder(p) == self.dir
    }

    /// Gives the sidebar the keyboard, on the place showing or else the first.
    fn focus_sidebar(&mut self) {
        if self.places.is_empty() {
            return self.focus_pane(PaneStop::Line);
        }
        self.leave_pane();
        self.focus_gone(None);
        let i = self.places.iter().position(|p| self.is_here(p)).unwrap_or(0);
        self.set_side_cursor(i);
        self.reveal_place(i);
        self.invalidate_all();
    }

    /// Gives the keyboard back to the list.
    pub(crate) fn leave_sidebar(&mut self) {
        if self.side_cursor.take().is_some() {
            self.invalidate_all();
        }
    }

    /// A key while the sidebar has the keyboard. Up and Down move between places, Enter opens
    /// one, the Menu key or Shift+F10 opens its menu, and Escape or F6 goes back to the list.
    /// A shortcut with Ctrl or Alt, or F5, goes back to the list and does what it does there.
    /// Other keys do nothing here, so one meant for the list, like Delete, can't reach files
    /// that aren't in view.
    fn side_key(&mut self, sym: u32, utf8: &str, m: Mods) {
        let Some(i) = self.side_focus() else { return };
        if m.ctrl || m.alt || m.logo || sym == k::KEY_F5 {
            self.leave_sidebar();
            return self.list_or_chooser_key(sym, utf8, m);
        }
        let last = self.places.len() - 1;
        let to = match sym {
            k::KEY_Up => i.saturating_sub(1),
            k::KEY_Down => (i + 1).min(last),
            k::KEY_Home => 0,
            k::KEY_End => last,
            k::KEY_Return | k::KEY_KP_Enter => {
                self.reveal_place(i);
                return self.open_place(i);
            }
            k::KEY_Menu | k::KEY_F10 => return self.keyboard_place_menu(i),
            // Holding Escape to close a menu doesn't go on to leave the sidebar.
            k::KEY_Escape | k::KEY_F6 if self.key_is_repeat => return,
            // F6 goes on to the preview pane, if it's showing.
            k::KEY_F6 if self.pane_shows() => return self.focus_pane(PaneStop::Line),
            k::KEY_Escape | k::KEY_F6 => return self.leave_sidebar(),
            // Tab goes on to do what it does in the list, as the Save dialog's name field is
            // reached with it.
            k::KEY_Tab | k::KEY_ISO_Left_Tab => {
                self.leave_sidebar();
                return self.list_or_chooser_key(sym, utf8, m);
            }
            _ => return,
        };
        if to != i {
            self.set_side_cursor(to);
            self.reveal_place(to);
            self.invalidate(self.layout().sidebar);
        }
    }

    /// Whether a place has a menu: a pin, a drive udisks2 knows, or a network share.
    pub fn place_has_menu(&self, i: usize) -> bool {
        self.places.get(i).is_some_and(|p| p.volume.is_some() || matches!(p.kind, PlaceKind::Pinned | PlaceKind::Network)) || self.place_tab_folder(i).is_some()
    }

    /// Opens a place's menu at a point, if it has one.
    fn open_place_menu(&mut self, i: usize, x: i32, y: i32) {
        let Some(p) = self.places.get(i) else { return };
        if let Some(v) = p.volume.clone() {
            self.open_drive_menu(v, x, y);
        } else if let Some(share) = self.share_at(i) {
            self.open_share_menu(share, x, y);
        } else if p.kind == PlaceKind::Pinned {
            self.open_pin_menu(p.path.clone(), x, y);
        } else if self.place_tab_folder(i).is_some() {
            // A standard place opens as a pin does. There's nothing to unpin.
            self.open_pin_menu(p.path.clone(), x, y);
            if let Some(m) = self.menu.as_mut() {
                m.items.retain(|i| i.action != Action::Unpin);
            }
        }
        self.tabs.place = self.place_tab_folder(i);
        if self.tabs.place.is_some()
            && let Some(m) = self.menu.as_mut()
        {
            m.items.insert(1, MenuItem { label: "Open in new tab", keys: "", action: Action::PlaceInTab, enabled: true });
        }
    }

    /// Opens a place's menu under it, with its first item picked, as the list's keyboard menu
    /// opens.
    fn keyboard_place_menu(&mut self, i: usize) {
        if !self.place_has_menu(i) {
            return;
        }
        self.reveal_place(i);
        let side = self.layout().sidebar;
        let y = (self.place_top(i) + self.place_h()).min(side.bottom()).max(side.y);
        self.open_place_menu(i, side.x + self.px(spacing::MENU_OFFSET), y);
        if let Some(m) = self.menu.as_mut() {
            m.at = next_enabled(&m.items, usize::MAX, 1);
        }
    }

    fn menu_key(&mut self, sym: u32) {
        let Some(m) = self.menu.as_ref() else { return };
        let page = (self.menu_view(m).h / self.menu_row_h().max(1)).max(1) as usize;
        // The submenu has the keyboard once something in it is picked: Right or Enter on "Sort
        // by" does that, as the pointer over it does.
        let in_sub = m.sub.as_deref().is_some_and(|s| s.at < s.items.len());
        let on_sort = m.items.get(m.at).is_some_and(|it| it.action == Action::SortMenu && it.enabled);
        match sym {
            k::KEY_Menu | k::KEY_F10 => return self.close_menu(),
            // Left or Escape closes only the submenu.
            k::KEY_Escape | k::KEY_Left if m.sub.is_some() => return self.close_submenu(),
            k::KEY_Escape => return self.close_menu(),
            k::KEY_Right | k::KEY_Return | k::KEY_KP_Enter if on_sort && !in_sub => return self.open_submenu(true),
            k::KEY_Return | k::KEY_KP_Enter => {
                let menu = if in_sub { m.sub.as_deref() } else { Some(m) };
                if let Some(a) = menu.and_then(|menu| menu.items.get(menu.at)).filter(|i| i.enabled).map(|i| i.action) {
                    self.close_menu();
                    self.action(a);
                }
                return;
            }
            _ => {}
        }
        let Some(m) = self.menu.as_mut() else { return };
        let moved = if in_sub { m.sub.as_deref_mut().is_some_and(|s| menu_step(s, sym, page)) } else { menu_step(m, sym, page) };
        if !moved {
            return;
        }
        // Moving off "Sort by" closes its submenu, as the pointer does.
        if !in_sub && m.items.get(m.at).is_none_or(|it| it.action != Action::SortMenu) {
            m.sub = None;
        }
        self.menu_reveal();
        self.invalidate_all();
    }

    pub(crate) fn field_key(&mut self, sym: u32, utf8: &str, m: Mods) {
        let is_filter = matches!(self.edit, Edit::Filter(_));
        let selected = self.field_mut().map(|f| {
            let (a, b) = f.selection();
            f.text[a..b].to_string()
        });
        if m.ctrl && matches!(sym, k::KEY_c | k::KEY_x) && selected.as_ref().is_some_and(|t| !t.is_empty()) {
            self.copy_text(selected.unwrap_or_default());
            if sym == k::KEY_x
                && let Some(f) = self.field_mut()
            {
                f.backspace(false);
                self.field_edited();
            }
            return;
        }
        if m.ctrl && sym == k::KEY_v {
            self.cmds.push(Cmd::ReadClipboard(Paste::IntoField { edit: self.edit_gen }));
            return;
        }
        // In the box, Ctrl+F turns a filter into a search and back, keeping the text. / can't,
        // as it's typed.
        if is_filter && m.ctrl && !m.shift && sym == k::KEY_f {
            self.set_search_below(!self.search_below);
            return;
        }
        if matches!(self.edit, Edit::Path(_)) && self.suggestion_key(sym, m) {
            return;
        }
        let Some(f) = self.field_mut() else { return };
        match sym {
            k::KEY_Left => f.left(m.ctrl, m.shift),
            k::KEY_Right => f.right(m.ctrl, m.shift),
            k::KEY_Home => f.move_to(0, m.shift),
            k::KEY_End => f.move_to(f.text.len(), m.shift),
            k::KEY_BackSpace => f.backspace(m.ctrl),
            k::KEY_Delete => f.delete(m.ctrl),
            k::KEY_a if m.ctrl => f.select_all(),
            k::KEY_Escape => return self.field_cancel(),
            k::KEY_Return | k::KEY_KP_Enter => return self.field_commit(),
            k::KEY_Down | k::KEY_Tab if is_filter => {
                self.set_edit(Edit::None);
                if !self.cursor_shown {
                    self.step(0, Mods::default());
                }
                return;
            }
            _ => {
                if !m.ctrl && !m.alt && !m.logo && !utf8.is_empty() && !utf8.chars().any(char::is_control) {
                    f.insert(utf8);
                } else {
                    return;
                }
            }
        }
        self.field_edited();
    }

    /// Puts a field's text on the clipboard, as Ctrl+C in one does.
    pub(crate) fn copy_text(&mut self, t: String) {
        let t = t.into_bytes();
        self.cmds.push(Cmd::SetClipboard(vec![(clipboard::TEXT, t.clone()), (clipboard::TEXT_PLAIN, t.clone()), (clipboard::UTF8_STRING, t)]));
    }

    /// Follows a change to the text, caret or selection of the field with the keyboard,
    /// whatever made it: the filter narrows the list, and the rename dialog shows the new names.
    fn field_edited(&mut self) {
        self.apply_filter_field();
        self.update_suggestions();
        // Once a name has been refused, it's checked again as it's typed, so the error goes as
        // soon as the name will do, and says what's wrong with it now.
        if self.name_field().is_some_and(|f| f.error.is_some()) {
            let now = self.name_problem();
            if let Some(f) = self.name_field_mut() {
                f.error = now;
            }
        }
        if let Some(Dialog::RenameMany(d)) = self.dialog.as_mut() {
            d.update();
        }
        if let Some(Dialog::Format(a)) = self.dialog.as_mut() {
            a.check();
        }
        self.invalidate_all();
    }

    /// Ends an edit as a click elsewhere does. That commits a rename or new folder, as other
    /// file managers do, or drops a name that can't be used and says why; it drops a typed
    /// path, and keeps what was typed for a filter.
    pub(crate) fn leave_field(&mut self) {
        match self.edit {
            Edit::None => {}
            Edit::Path(_) => self.field_cancel(),
            // A name that can't be used is dropped, as Escape drops it, and the notice says why.
            Edit::Rename { .. } | Edit::NewFolder(_) => match self.name_problem() {
                Some(why) => {
                    let said = match &self.edit {
                        Edit::Rename { name, .. } => format!("{why}, so “{}” wasn't renamed", String::from_utf8_lossy(name)),
                        _ => format!("{why}, so no folder was made"),
                    };
                    self.set_edit(Edit::None);
                    self.notice(said);
                }
                None => self.field_commit(),
            },
            Edit::Filter(_) => self.set_edit(Edit::None),
        }
    }

    /// The rename or new folder field, while one is open.
    pub(crate) fn name_field(&self) -> Option<&Field> {
        match &self.edit {
            Edit::Rename { field, .. } | Edit::NewFolder(field) => Some(field),
            _ => None,
        }
    }

    fn name_field_mut(&mut self) -> Option<&mut Field> {
        match &mut self.edit {
            Edit::Rename { field, .. } | Edit::NewFolder(field) => Some(field),
            _ => None,
        }
    }

    /// What's wrong with the name in the rename or new folder field, if anything: what
    /// `validate_name` says of it, or that something in the folder already has it. A rename
    /// left as it started isn't checked, as Enter on it changes nothing.
    pub(crate) fn name_problem(&self) -> Option<String> {
        let (folder, text, from) = match &self.edit {
            Edit::Rename { initial, path, field, .. } if field.text != *initial => (path.parent()?, &field.text, Some(path.as_path())),
            Edit::NewFolder(field) => (self.dir.as_path(), &field.text, None),
            _ => return None,
        };
        if let Err(why) = ops::validate_name(text) {
            return Some(why.to_string());
        }
        // Worded as the rename dialog words it.
        name_taken(folder, text, from).then(|| format!("“{text}” is already in this folder"))
    }

    fn field_cancel(&mut self) {
        let was_filter = matches!(self.edit, Edit::Filter(_));
        self.set_edit(Edit::None);
        if was_filter {
            self.clear_filter();
        }
        self.invalidate_all();
    }

    fn field_commit(&mut self) {
        // A name that can't be used keeps the field open, with what was typed and why under it.
        if let Some(why) = self.name_problem() {
            if let Some(f) = self.name_field_mut() {
                f.error = Some(why.clone());
            }
            self.name_refused = (self.name_refused.0 + 1, why);
            self.invalidate_all();
            return;
        }
        if let Edit::NewFolder(f) = &self.edit {
            // Its job's id, once it has one, is filled in below.
            self.landing = Some((f.text.clone(), u64::MAX));
        }
        let edit = std::mem::replace(&mut self.edit, Edit::None);
        // A new folder's room above the rows closes with its field.
        self.scroll_to(self.scroll);
        match edit {
            Edit::Path(f) => self.commit_path(&f.text),
            Edit::Filter(_) => {
                self.invalidate(self.layout().toolbar);
                if !self.cursor_shown {
                    self.step(0, Mods::default());
                }
            }
            Edit::Rename { initial, path, field, .. } => {
                self.invalidate_all();
                // Against what the field started with: a name that isn't valid UTF-8 shows
                // differently from its bytes, and pressing Enter on it must not rewrite it.
                if field.text != initial {
                    self.start_job(Request::Rename { from: path, to_name: field.text.into() });
                }
            }
            Edit::NewFolder(field) => {
                self.invalidate_all();
                let parent = self.dir.clone();
                self.start_job(Request::NewFolder { parent, name: field.text.into() });
                match self.jobs.last().map(|j| j.job.id) {
                    Some(id) => self.landing.as_mut().into_iter().for_each(|l| l.1 = id),
                    None => {
                        self.landing = None;
                        self.scroll_to(self.scroll);
                    }
                }
            }
            Edit::None => {}
        }
    }

    fn list_key(&mut self, sym: u32, utf8: &str, m: Mods) {
        let page = self.page_rows() as isize;
        match (sym, m.ctrl, m.alt) {
            (k::KEY_p | k::KEY_P, false, true) => {
                if !self.key_is_repeat {
                    self.toggle_pane();
                }
            }
            (k::KEY_Up, _, true) => self.go_up(),
            (k::KEY_Left, _, true) => self.go_back(),
            (k::KEY_Right, _, true) => self.go_forward(),
            (k::KEY_Home, _, true) => {
                if let Some(home) = self.places.first().map(|p| p.path.clone()) {
                    self.navigate(home, None);
                }
            }
            (k::KEY_Up, _, _) => self.step(-1, m),
            (k::KEY_Down, _, _) => self.step(1, m),
            (k::KEY_Page_Up, _, _) => self.step(-page, m),
            (k::KEY_Page_Down, _, _) => self.step(page, m),
            (k::KEY_Home, _, _) => self.move_cursor(0, m),
            (k::KEY_End, _, _) => self.move_cursor(usize::MAX, m),
            (k::KEY_BackSpace, _, _) => self.go_up(),
            // Alt+Enter goes to where a search's match or a recent file is.
            (k::KEY_Return | k::KEY_KP_Enter, _, true) if self.search_query().is_some() || self.is_recent_view() => self.action(Action::ShowInFolder),
            // Folders, in tabs. With none selected, it opens what is.
            (k::KEY_Return | k::KEY_KP_Enter, true, _) if !self.rows_for_tabs().is_empty() => {
                if !self.key_is_repeat {
                    self.action(Action::OpenInTab);
                }
            }
            (k::KEY_Left | k::KEY_Right, true, _) if m.shift && self.has_tabs() => self.shift_tab(sym == k::KEY_Left),
            (k::KEY_Return | k::KEY_KP_Enter, _, _) => self.action(Action::Open),
            // Holding either of these would flicker, and neither means anything repeated.
            (k::KEY_space, _, false) if self.key_is_repeat => {}
            (k::KEY_space, false, false) => self.toggle_preview(),
            (k::KEY_space, true, false) => {
                if let Some(&id) = self.rows.get(self.cursor) {
                    self.selection_epoch += 1;
                    self.cursor_shown = true;
                    self.set_selected(id, !self.is_selected(id));
                    self.anchor = self.cursor;
                    self.invalidate_list();
                }
            }
            // Each press undoes one thing, and holding it shouldn't run through them all.
            (k::KEY_Escape, _, _) if self.key_is_repeat => {}
            (k::KEY_Escape, _, _) => {
                if self.previewer.is_some() {
                    self.close_preview();
                } else if !self.filter.is_empty() {
                    self.clear_filter();
                    self.invalidate(self.layout().toolbar);
                } else if self.sel_count > 0 {
                    self.selection_epoch += 1;
                    self.clear_selection();
                    self.invalidate_list();
                } else if self.notices.pop().is_some() {
                    self.clamp_scroll();
                    self.invalidate_all();
                }
            }
            (k::KEY_F2, _, _) => self.action(Action::Rename),
            (k::KEY_Delete, _, _) if m.shift => self.action(Action::DeleteForGood),
            (k::KEY_Delete, _, _) => self.action(Action::Trash),
            (k::KEY_c | k::KEY_C, true, _) if m.shift => {
                let text = self.selected_paths().iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>().join("\n").into_bytes();
                if !text.is_empty() {
                    self.cmds.push(Cmd::SetClipboard(vec![(clipboard::TEXT, text.clone()), (clipboard::TEXT_PLAIN, text.clone()), (clipboard::UTF8_STRING, text)]));
                }
            }
            (k::KEY_c, true, _) => self.action(Action::Copy),
            (k::KEY_x, true, _) if !m.shift => self.action(Action::Cut),
            (k::KEY_v, true, _) if !m.shift => self.action(Action::Paste),
            (k::KEY_z, true, _) if !m.shift => self.action(Action::Undo),
            (k::KEY_z | k::KEY_Z, true, _) if m.shift => self.action(Action::Redo),
            (k::KEY_N, true, _) | (k::KEY_n, true, _) if m.shift => self.action(Action::NewFolder),
            (k::KEY_period, true, _) => self.stop_newest_job(),
            (k::KEY_F5, _, _) | (k::KEY_r, true, _) => self.action(Action::Reload),
            (k::KEY_F10, _, _) | (k::KEY_Menu, _, _) => self.keyboard_menu(),
            (k::KEY_F6, _, _) => self.focus_sidebar(),
            (k::KEY_h, true, _) => self.action(Action::ToggleHidden),
            (k::KEY_l, true, _) => self.start_path_edit(),
            (k::KEY_f, true, _) if !m.shift => self.start_search(),
            (k::KEY_a, true, _) => self.select_all(),
            (k::KEY_n, true, _) if !m.shift => self.action(Action::NewWindow),
            (k::KEY_q | k::KEY_w, true, _) => self.request_close(),
            (k::KEY_1, true, _) => self.action(Action::SortBy(SortKey::Name)),
            (k::KEY_2, true, _) => self.action(Action::SortBy(SortKey::Size)),
            (k::KEY_3, true, _) => self.action(Action::SortBy(SortKey::Modified)),
            (_, false, true) => {
                if let Some(d) = utf8.chars().next().and_then(|c| c.to_digit(10)).filter(|&d| d > 0) {
                    self.reveal_place(d as usize - 1);
                    self.open_place(d as usize - 1);
                }
            }
            (_, false, false) if !m.logo && utf8 == "/" => self.start_filter_here(),
            (_, false, false) if !m.logo && !utf8.is_empty() && !utf8.chars().any(char::is_control) => self.type_ahead(utf8),
            _ => {}
        }
    }

    pub(crate) fn stop_newest_job(&mut self) {
        if let Some(id) = self.jobs.last().map(|j| j.job.id) {
            self.stop_job(id);
        }
    }

    /// Stops a job, except a format that's begun erasing, which can't be stopped: that's said.
    fn stop_job(&mut self, id: u64) {
        let Some(j) = self.jobs.iter().find(|j| j.job.id == id) else { return };
        if j.kind == JobKind::Format && j.job.progress.done_items.load(Ordering::Relaxed) >= gannet_core::disks::FormatStep::Erasing as u64 {
            let note = "Formatting can't be stopped once the drive is being erased".to_string();
            if !self.notices.contains(&note) {
                self.note(note);
            }
            return;
        }
        j.job.cancel();
        self.invalidate(self.layout().notices);
    }

    fn keyboard_menu(&mut self) {
        let l = self.layout();
        let row_y = (l.list.y as f64 + self.cursor as f64 * l.row_h as f64 - self.scroll + l.row_h as f64) as i32;
        if !self.cursor_shown {
            self.step(0, Mods::default());
        }
        self.open_menu(l.list.x + self.px(spacing::MENU_OFFSET), row_y.min(l.list.bottom()).max(l.list.y));
        if let Some(m) = self.menu.as_mut() {
            m.at = next_enabled(&m.items, usize::MAX, 1);
        }
    }

    pub fn hit(&mut self, x: i32, y: i32) -> Hit {
        if let Some(d) = self.dialog.take() {
            let rects = self.dialog_button_rects(&d);
            let check = matches!(d, Dialog::Conflict { .. }) && {
                let r = self.dialog_rect_for(&d);
                self.dialog_check_rect_in(r).contains(x, y)
            };
            let renaming = matches!(d, Dialog::RenameMany(_));
            let server = match &d {
                Dialog::Server(a) => {
                    let l = self.server_layout(a);
                    l.fields.iter().find(|f| f.2.contains(x, y)).map(|f| f.0).or_else(|| l.check.filter(|c| c.contains(x, y)).map(|_| ServerStop::Remember))
                }
                _ => None,
            };
            let format = match &d {
                Dialog::Format(a) => {
                    let l = self.format_layout(a);
                    if l.name.contains(x, y) { Some(Hit::FormatName) } else { l.kinds_view.at(x, y).map(Hit::FormatKind) }
                }
                _ => None,
            };
            self.dialog = Some(d);
            if let Some(h) = format {
                return h;
            }
            if check {
                return Hit::DialogCheck;
            }
            if let Some(stop) = server {
                return Hit::ServerField(stop);
            }
            if renaming {
                let l = self.rename_layout(self.rename_count());
                if l.find.contains(x, y) {
                    return Hit::DialogField(Focus::Find);
                }
                if l.replace.contains(x, y) {
                    return Hit::DialogField(Focus::Replace);
                }
            }
            return rects.iter().position(|r| r.contains(x, y)).map_or(Hit::Outside, Hit::DialogButton);
        }
        if self.viewing() {
            return if self.preview_rect().contains(x, y) { Hit::PreviewBody } else { Hit::Outside };
        }
        // The recent servers offered under the path bar are over the list.
        if let Some(i) = self.suggestion_at(x, y) {
            return Hit::Suggestion(i);
        }
        if self.suggestions_rect().is_some_and(|(r, _)| r.contains(x, y)) {
            return Hit::Popup;
        }
        if let Some(m) = &self.menu {
            // The submenu is over the menu where they meet.
            if let Some(sub) = m.sub.as_deref() {
                if let Some(i) = self.menu_item_at(sub, x, y) {
                    return Hit::SubmenuItem(i);
                }
                if self.menu_rect(sub).contains(x, y) {
                    return Hit::Popup;
                }
            }
            if let Some(i) = self.menu_item_at(m, x, y) {
                return Hit::MenuItem(i);
            }
            return if self.menu_rect(m).contains(x, y) { Hit::Popup } else { Hit::Outside };
        }
        if let Some(h) = self.chooser_hit(x, y) {
            return h;
        }
        let l = self.layout();
        if l.tab_bar.contains(x, y) {
            return self.tab_hit(x, y);
        }
        if l.trash_bar.contains(x, y) {
            // The button takes the strip's full height, so it's a 44 px target. While other disks
            // are still being read, it waits, with nothing to press.
            let on = self.can_empty_trash() && self.empty_trash_rect().is_some_and(|r| (r.x..r.right()).contains(&x));
            return if on { Hit::EmptyTrash } else { Hit::None };
        }
        if l.toolbar.contains(x, y) {
            if self.pane_button().is_some_and(|r| r.contains(x, y)) {
                return Hit::PaneButton;
            }
            for (i, hit) in [Hit::Back, Hit::Forward, Hit::Up].into_iter().enumerate() {
                if self.nav_rect(i).contains(x, y) {
                    return hit;
                }
            }
            // The box takes clicks across the toolbar's height, as a crumb does, so it's 44 tall.
            if self.filter_rect().is_some_and(|r| (r.x..r.right()).contains(&x)) {
                return Hit::FilterBox;
            }
            if let Edit::Path(_) = self.edit {
                return Hit::PathBar;
            }
            if let Some(i) = self.crumb_at(x) {
                return Hit::Crumb(i);
            }
            return Hit::PathBar;
        }
        if l.sidebar.contains(x, y) {
            if self.on_side_scrollbar(x) {
                return Hit::Scrollbar(Pane::Sidebar);
            }
            if let Some(i) = self.place_at(y) {
                if self.eject_rect(i).is_some_and(|r| r.contains(x, y)) {
                    return Hit::Eject(i);
                }
                return Hit::Place(i);
            }
            return Hit::None;
        }
        if !l.notices.contains(x, y) && self.pane_grip().is_some_and(|r| r.contains(x, y)) {
            return Hit::PaneLine;
        }
        if l.pane.contains(x, y) {
            return Hit::PreviewBody;
        }
        if l.header.contains(x, y) {
            // Recent's order is fixed, so its headings aren't buttons.
            if self.is_recent_view() {
                return Hit::None;
            }
            let date_x = l.header.right() - self.px(spacing::SPACE_14) - l.col_date;
            let size_x = date_x - l.col_size;
            return Hit::Header(if x >= date_x && l.col_date > 0 {
                SortKey::Modified
            } else if x >= size_x && l.col_size > 0 {
                SortKey::Size
            } else {
                SortKey::Name
            });
        }
        if l.notices.contains(x, y) {
            let i = ((y - l.notices.y) / self.panel_row_h().max(1)) as usize;
            if self.panel_close_rect(i).contains(x, y) {
                let jobs = self.visible_jobs().count().min(4);
                return if i < jobs { Hit::JobCancel(i) } else { Hit::NoticeClose(i - jobs) };
            }
            return Hit::None;
        }
        if let Some((b, ..)) = self.gone_buttons().into_iter().find(|(.., r)| r.contains(x, y)) {
            return Hit::Gone(b);
        }
        if l.list.contains(x, y) {
            if self.scrollbar_visible(Pane::List) && x >= l.list.right() - self.px(size::SCROLLBAR_ROOM) {
                return Hit::Scrollbar(Pane::List);
            }
            // Floored: the room above the first row, scrolled into while a new folder's name is
            // typed, is no row, nor the list's empty space below its rows.
            let row = (((y - l.list.y) as f64 + self.scroll) / l.row_h.max(1) as f64).floor() as i64;
            if row < 0 {
                return Hit::None;
            }
            if (row as usize) < self.rows.len() {
                return Hit::Row(row as usize);
            }
            return Hit::ListEmpty;
        }
        Hit::None
    }

    pub fn scrollbar_visible(&self, pane: Pane) -> bool {
        self.max_scroll_in(pane) > self.min_scroll_in(pane)
    }

    /// The thumb's top and height, in the pane's coordinates.
    pub fn scrollbar_thumb(&self, pane: Pane) -> (i32, i32) {
        let view = self.pane_rect(pane).h;
        let content = self.pane_content(pane).max(1.0);
        let h = ((view as f64 / content * view as f64) as i32).max(self.px(size::SCROLL_THUMB_MIN)).min(view);
        let travel = (view - h) as f64;
        let (min, max) = (self.min_scroll_in(pane), self.max_scroll_in(pane));
        let y = if max > min { ((self.pane_scroll(pane) - min) / (max - min) * travel) as i32 } else { 0 };
        (y, h)
    }

    /// Back's, Forward's or Up's button, by its place in the toolbar: a [`TARGET`] square,
    /// pressed anywhere in it, however small its icon.
    pub fn nav_rect(&self, i: usize) -> Rect {
        let b = self.px(TARGET);
        Rect::new(self.px(spacing::SPACE_6) + i as i32 * b, 0, b, b)
    }

    /// Where the path starts, after Up.
    pub fn crumbs_start(&self) -> i32 {
        self.nav_rect(2).right() + self.px(spacing::SPACE_8)
    }

    pub fn filter_rect(&self) -> Option<Rect> {
        if !matches!(self.edit, Edit::Filter(_)) && self.filter.is_empty() {
            return None;
        }
        let w = self.px(size::FILTER_WIDTH);
        let l = self.layout();
        Some(Rect::new(self.toolbar_end() - w, self.px(spacing::SPACE_7), w, l.toolbar.h - self.px(spacing::SPACE_7 * 2.0)))
    }

    /// The path's clickable parts: (start x, width, folder), trimmed from the left to fit.
    pub fn crumbs(&mut self) -> Vec<(i32, i32, PathBuf)> {
        let start = self.crumbs_start();
        let end = self.filter_rect().map_or(self.toolbar_end(), |r| r.x - self.px(spacing::SPACE_8));
        let parts = self.crumb_parts();
        let gap = self.px(spacing::SPACE_14) as f32;
        // A short name, like "/", is a narrow target, so larger targets make it wider.
        let least = self.target(0.0) as f32;
        let widths: Vec<f32> = parts.iter().map(|(s, _)| (self.text.measure(crate::text::name(s)) + self.px(spacing::SPACE_12) as f32).max(least)).collect();
        let room = (end - start) as f32;
        let mut first = 0;
        let mut total: f32 = widths.iter().sum::<f32>() + gap * parts.len().saturating_sub(1) as f32;
        while total > room && first + 1 < parts.len() {
            total -= widths[first] + gap;
            first += 1;
        }
        let mut x = start as f32;
        let mut out = Vec::new();
        for (i, (_, path)) in parts.into_iter().enumerate().skip(first) {
            out.push((x as i32, widths[i] as i32, path));
            x += widths[i] + gap;
        }
        out
    }

    /// Every part of the path, from the top, as its label and folder, whether or not it fits.
    pub fn crumb_parts(&self) -> Vec<(String, PathBuf)> {
        let mut parts: Vec<(String, PathBuf)> = Vec::new();
        let mut acc = PathBuf::new();
        // Recent has no folders above it.
        let recent = self.is_recent_view();
        if recent {
            parts.push(("Recent".into(), self.dir.clone()));
        }
        // Inside any Trash, its real path is noise: it starts at "Trash".
        let mut components = self.dir.components();
        let files = self.trash_files_root(&self.dir);
        if let Some((f, rest)) = files.as_ref().and_then(|f| Some((f, self.dir.strip_prefix(f).ok()?))) {
            // "Trash" opens the Trash view, and what's below it is where it really is.
            parts.push(("Trash".into(), self.trash_dir.clone()));
            acc = f.clone();
            components = rest.components();
        }
        for c in components.filter(|_| !recent) {
            acc.push(c);
            let label = match c {
                std::path::Component::RootDir => "/".to_string(),
                other => other.as_os_str().to_string_lossy().into_owned(),
            };
            parts.push((label, acc.clone()));
        }
        parts
    }

    /// What a folder is called in the path bar and the window title.
    pub fn crumb_label(&self, path: &Path) -> String {
        if path == self.trash_dir {
            return "Trash".into();
        }
        if path == self.recent_file {
            return "Recent".into();
        }
        title_for(path)
    }

    /// Where a search's match is, starting from the folder searched: "Documents/photos" for one
    /// in ~/Documents/photos when ~/Documents was searched, and "Documents" for one in it.
    pub fn search_location(&self, folder: &Path) -> String {
        search_location(folder, &self.dir, &self.crumb_label(&self.dir))
    }

    /// What the list says in place of rows when it has none: why the folder can't be shown,
    /// that it's being searched, or that nothing's there. The second is whether it's an error.
    pub fn list_message(&self) -> Option<(String, bool)> {
        let searching = self.search_query().is_some();
        let Some(listing) = self.listing.as_deref() else {
            if let Some(g) = &self.gone {
                return Some((Self::gone_message(g).to_string(), false));
            }
            if let Some(e) = &self.load_error {
                return Some((format!("Can't open this folder: {e}"), true));
            }
            return (self.loading && self.hold_paint.is_none() && searching).then(|| ("Searching…".to_string(), false));
        };
        if !self.rows.is_empty() {
            return None;
        }
        if searching && self.loading {
            return Some(("Searching…".to_string(), false));
        }
        if self.loading {
            return None;
        }
        let msg = if searching {
            format!("Nothing found in {} or the folders in it", gannet_core::bidi::isolate(&self.crumb_label(&self.dir)))
        } else if !self.filter.is_empty() && self.can_search() {
            "Nothing here matches. Ctrl+F searches the folders inside too".to_string()
        } else if !self.filter.is_empty() {
            "Nothing matches the filter".to_string()
        } else if listing.is_trash() {
            "The Trash is empty".to_string()
        } else if listing.is_recent() {
            "No recent files".to_string()
        } else {
            "This folder is empty".to_string()
        };
        Some((msg, false))
    }

    /// Goes up the path to one of its folders, with the cursor on the folder come from.
    fn open_crumb(&mut self, path: PathBuf) {
        if path == self.dir {
            return;
        }
        let name = if path == self.trash_dir && let Some(files) = self.trash_files_root(&self.dir) {
            // The Trash view finds rows by their real path, not their name.
            self.dir.strip_prefix(&files).ok().and_then(|r| r.components().next()).map(|c| files.join(c).into_os_string().into_vec())
        } else {
            self.dir.strip_prefix(&path).ok().and_then(|r| r.components().next()).map(|c| std::os::unix::ffi::OsStrExt::as_bytes(c.as_os_str()).to_vec())
        };
        self.navigate(path, name);
    }

    fn crumb_at(&mut self, x: i32) -> Option<usize> {
        self.crumbs().iter().position(|(cx, w, _)| x >= *cx && x < cx + w)
    }

    pub(crate) fn set_hover(&mut self, h: Hit) {
        // A drag has its own cursor and highlight, and scrolling mustn't replace them.
        if h == self.hover || matches!(self.file_drag, Some(FileDrag::Active(_))) || matches!(&self.file_drag, Some(FileDrag::Band(b)) if b.active) {
            return;
        }
        let old = std::mem::replace(&mut self.hover, h);
        for hit in [old, h] {
            match hit {
                Hit::Row(r) => self.invalidate_row(r),
                Hit::None => {}
                Hit::Gone(_) => self.invalidate(self.layout().list),
                Hit::PaneLine => self.invalidate(self.layout().pane),
                // Nothing in it looks different under the pointer.
                Hit::PreviewBody => {}
                _ => self.invalidate_chrome(),
            }
        }
        self.set_cursor(cursor_for(h));
    }

    /// The only place the cursor is asked for. The pointer moves far more often than it changes.
    fn set_cursor(&mut self, c: Cursor) {
        if self.pointer_cursor != c {
            self.pointer_cursor = c;
            self.cmds.push(Cmd::Cursor(c));
        }
    }

    fn invalidate_chrome(&mut self) {
        if self.menu.is_some() || self.dialog.is_some() || self.suggest.is_some() {
            self.invalidate_all();
            return;
        }
        let l = self.layout();
        self.invalidate(l.toolbar);
        self.invalidate(l.tab_bar);
        self.invalidate(l.trash_bar);
        self.invalidate(l.sidebar);
        self.invalidate(l.header);
        self.invalidate(l.notices);
        if self.chooser.is_some() {
            self.invalidate(l.status);
        }
    }

    fn invalidate_row(&mut self, row: usize) {
        let l = self.layout();
        let y = l.list.y + (row as f64 * l.row_h as f64 - self.scroll) as i32;
        self.invalidate(Rect::new(l.list.x, y, l.list.w, l.row_h).intersect(l.list));
    }

    fn set_pointer(&mut self, x: f64, y: f64) {
        self.pointer = ((x * self.scale) as i32, (y * self.scale) as i32);
    }

    fn pointer_moved(&mut self, x: f64, y: f64) {
        let from = self.pointer;
        self.set_pointer(x, y);
        let (px, py) = self.pointer;
        if self.pane_dragged(px) || self.preview_drag(px, py) || self.pin_drag_moved(px, py) || self.tab_drag_moved(px) {
            return;
        }
        if let Some(FileDrag::Pressed { at, band, .. }) = &self.file_drag {
            let (at, beside_name) = (*at, band.is_some());
            let reach = self.px(DRAG_START);
            if (px - at.0).abs() >= reach || (py - at.1).abs() >= reach {
                if beside_name {
                    self.band_from_press();
                } else {
                    self.start_file_drag();
                }
            }
        }
        if let Some(FileDrag::Band(b)) = &self.file_drag {
            let (at, active) = (b.at, b.active);
            let reach = self.px(DRAG_START);
            if !active && ((px - at.0).abs() >= reach || (py - at.1).abs() >= reach) {
                self.band_activate();
            }
            if matches!(&self.file_drag, Some(FileDrag::Band(b)) if b.active) {
                return self.band_update();
            }
        }
        if matches!(&self.file_drag, Some(FileDrag::Active(d)) if !d.wayland) && (px < 0 || py < 0 || px >= self.w || py >= self.h) {
            self.start_wayland_drag();
            return;
        }
        // Pointer events stop during a compositor's drag, so these mean it refused this one.
        if matches!(&self.file_drag, Some(FileDrag::Active(d)) if d.wayland && d.handed_over.is_some_and(|t| t.elapsed() > WAYLAND_DRAG_GRACE)) {
            self.cancel_file_drag();
        }
        if matches!(&self.file_drag, Some(FileDrag::Active(d)) if d.wayland) {
            return;
        }
        if matches!(self.file_drag, Some(FileDrag::Active(_))) {
            self.refresh_file_drag();
            // The refresh can end it, and then this move belongs to whatever's on top now.
            if matches!(self.file_drag, Some(FileDrag::Active(_))) {
                return;
            }
        }
        if let Some((pane, grab)) = self.drag_scroll {
            let area = self.pane_rect(pane);
            let (_, h) = self.scrollbar_thumb(pane);
            let travel = (area.h - h).max(1) as f64;
            let top = (py - area.y - grab) as f64;
            let (min, max) = (self.min_scroll_in(pane), self.max_scroll_in(pane));
            self.scroll_pane_to(pane, min + top / travel * (max - min));
            return;
        }
        let h = self.hit(px, py);
        let h = if self.on_tip(px, py, h) { Hit::None } else { h };
        match h {
            Hit::MenuItem(i) => self.menu_hover(i, from),
            Hit::SubmenuItem(i) => {
                if let Some(s) = self.menu.as_mut().and_then(|m| m.sub.as_deref_mut())
                    && s.at != i
                {
                    s.at = i;
                    self.invalidate_all();
                }
            }
            _ => {}
        }
        self.set_hover(h);
        // A document's text can be selected, which the pointer shows over it, but not over the
        // preview's title or footer.
        if h == Hit::PreviewBody {
            self.set_cursor(if self.over_doc_text(px, py) { Cursor::Text } else { Cursor::Default });
        }
    }

    fn button(&mut self, button: u32, pressed: bool) {
        if !pressed {
            if button == BTN_LEFT {
                self.drag_scroll = None;
                self.preview_release();
                self.pane_released();
                self.pin_released();
                self.tab_released();
                self.finish_file_drag();
                if let Some(key) = self.eject_pressed.take()
                    && let Hit::Eject(i) = self.hit(self.pointer.0, self.pointer.1)
                    && self.eject_key(i).as_ref() == Some(&key)
                {
                    self.eject_place(i);
                }
            }
            return;
        }
        // A release that went missing, as when the compositor took the pointer away, ejects nothing.
        self.eject_pressed = None;
        // The release of a drag can go missing if the compositor takes the pointer away.
        self.cancel_file_drag();
        let (x, y) = self.pointer;
        let hit = self.hit(x, y);
        // Any button on a menu's or the suggestions' padding or cues does nothing: it doesn't
        // close them, leave the field or the sidebar, or open another menu.
        if hit == Hit::Popup {
            return;
        }
        // A click anywhere but a gone folder's buttons takes the keyboard from them, so Enter
        // can't press one that's no longer in mind, or no longer there.
        if !matches!(hit, Hit::Gone(_)) {
            self.focus_gone(None);
        }
        // Where the click is among the files, for telling which it's on. The pointer's own place,
        // `y`, is still where menus open and drags start from.
        let mut list_hit_y = y;
        if self.dialog.is_some() {
            if button == BTN_LEFT && !self.dialog_guarded() {
                match hit {
                    Hit::DialogButton(i) => self.press_dialog_button(i),
                    Hit::DialogCheck => {
                        if let Some(Dialog::Conflict { apply_to_all, .. }) = self.dialog.as_mut() {
                            *apply_to_all = !*apply_to_all;
                            self.invalidate_all();
                        }
                    }
                    Hit::DialogField(f) => {
                        if let Some(Dialog::RenameMany(d)) = self.dialog.as_mut() {
                            d.focus = f;
                            self.invalidate_all();
                        }
                    }
                    Hit::FormatName | Hit::FormatKind(_) => {
                        if let Some(Dialog::Format(a)) = self.dialog.as_mut() {
                            let to = if hit == Hit::FormatName { FormatStop::Name } else { FormatStop::Kind };
                            if let Hit::FormatKind(i) = hit {
                                a.pick(FsKind::ALL[i]);
                            }
                            if a.focus != to {
                                a.focus = to;
                                self.edit_gen += 1;
                            }
                            // One partly scrolled out of view comes into it whole.
                            if hit != Hit::FormatName {
                                self.format_reveal();
                            }
                            self.invalidate_all();
                        }
                    }
                    Hit::ServerField(stop) => {
                        if let Some(Dialog::Server(a)) = self.dialog.as_mut() {
                            if stop == ServerStop::Remember {
                                a.toggle_save();
                            }
                            if a.focus != stop {
                                a.focus = stop;
                                // A paste asked for in another field mustn't land in this one.
                                self.edit_gen += 1;
                            }
                            self.invalidate_all();
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
        if self.viewing() {
            return self.preview_button(button, hit);
        }
        // A click gives the keyboard back to the list, though not one on an item of a menu the
        // sidebar opened, which goes back to it.
        if !matches!(hit, Hit::MenuItem(_) | Hit::SubmenuItem(_)) {
            self.leave_sidebar();
            if !matches!(hit, Hit::PreviewBody | Hit::PaneLine) {
                self.leave_pane();
            }
        }
        match button {
            BTN_SIDE => return self.go_back(),
            BTN_EXTRA => return self.go_forward(),
            _ => {}
        }
        // A recent server under the path bar is connected to. The path bar stays open meanwhile.
        if let Hit::Suggestion(i) = hit {
            if button == BTN_LEFT {
                self.choose_suggestion(i);
            }
            return;
        }
        // A click on the rename or new folder field, or on the error under it, leaves it open,
        // with what's typed and why it can't be used.
        // A row scrolled out of view has its field outside the list, and that isn't the field.
        // The list's scroll bar is drawn over the error, and works there.
        if self.layout().list.contains(x, y) && !matches!(hit, Hit::Scrollbar(_)) && [self.name_field_rect(), self.name_error_cover()].into_iter().flatten().any(|r| r.contains(x, y)) {
            return;
        }
        // A click anywhere else ends an edit and keeps what was typed for a filter. Not one on
        // a scroll bar: scrolling to look, as the wheel does, keeps a name being typed.
        if !matches!(hit, Hit::PathBar | Hit::FilterBox | Hit::Scrollbar(_)) {
            let before = self.scroll;
            self.leave_field();
            // Leaving a new folder's field closes its room, and the files move up a row. The
            // click stays with the file it was on, wherever that is now.
            if matches!(hit, Hit::Row(_) | Hit::ListEmpty) {
                list_hit_y -= (self.scroll - before).round() as i32;
            }
        }
        if button == BTN_RIGHT {
            if self.menu.is_some() {
                self.close_menu();
            }
            if let Hit::Row(row) = self.hit(x, list_hit_y) {
                // The menu's about this row, selected or not, so the cursor comes here either way.
                let keep_selection = self.is_selected(self.rows[row]);
                self.move_cursor(row, Mods { ctrl: keep_selection, ..Mods::default() });
                self.open_menu(x, y);
            } else if matches!(self.hit(x, list_hit_y), Hit::ListEmpty) {
                self.clear_selection();
                self.invalidate_list();
                self.open_menu(x, y);
            } else if let Hit::Place(i) | Hit::Eject(i) = self.hit(x, y) {
                self.open_place_menu(i, x, y);
            } else if let Hit::Tab(i) | Hit::CloseTab(i) = self.hit(x, y) {
                self.open_tab_menu(i, x, y);
            }
            return;
        }
        // A middle click opens a folder in a tab behind this one, and closes a tab.
        if button == BTN_MIDDLE && self.menu.is_none() {
            match self.hit(x, list_hit_y) {
                Hit::Tab(i) | Hit::CloseTab(i) => self.close_tab(i),
                Hit::Place(i) => match self.place_tab_folder(i) {
                    Some(folder) => self.open_in_tabs(vec![folder]),
                    // A drive has to be mounted before it has a folder to open.
                    None if self.has_tabs() => self.open_place(i),
                    None => {}
                },
                Hit::Row(row) => {
                    let folder = self.listing.as_ref().and_then(|l| self.rows.get(row).filter(|&&i| l.kind(i).is_dirlike() && !l.is_trash()).map(|&i| l.path(i)));
                    self.open_in_tabs(folder.into_iter().collect());
                }
                _ => {}
            }
            return;
        }
        if button != BTN_LEFT {
            return;
        }
        match hit {
            Hit::PaneButton => self.toggle_pane(),
            Hit::PaneLine => self.pane_line_pressed(x),
            Hit::PreviewBody => self.pane_pressed(x, y),
            Hit::MenuItem(i) => {
                let item = self.menu.as_ref().and_then(|m| m.items.get(i)).filter(|i| i.enabled).map(|i| i.action);
                // "Sort by" opens its submenu, if the pointer coming over it hasn't already.
                if item == Some(Action::SortMenu) {
                    if self.menu.as_ref().is_some_and(|m| m.sub.is_none()) {
                        self.open_submenu(false);
                    }
                    return;
                }
                self.close_menu();
                if let Some(a) = item {
                    self.action(a);
                }
            }
            Hit::SubmenuItem(i) => {
                let item = self.menu.as_ref().and_then(|m| m.sub.as_deref()).and_then(|s| s.items.get(i)).filter(|i| i.enabled).map(|i| i.action);
                self.close_menu();
                if let Some(a) = item {
                    self.action(a);
                }
            }
            Hit::Outside => self.close_menu(),
            Hit::Back => self.go_back(),
            Hit::Forward => self.go_forward(),
            Hit::Up => self.go_up(),
            Hit::Tab(i) => self.press_tab(i, x),
            Hit::CloseTab(i) => self.close_tab(i),
            Hit::NewTab => self.new_tab(),
            Hit::EarlierTabs | Hit::LaterTabs => {
                self.tab_arrow(hit == Hit::EarlierTabs);
                let h = self.hit(x, y);
                self.set_hover(h);
            }
            Hit::EmptyTrash => self.action(Action::EmptyTrash),
            Hit::Gone(b) => self.press_gone(b),
            Hit::Crumb(i) => {
                if let Some((_, _, path)) = self.crumbs().into_iter().nth(i) {
                    self.open_crumb(path);
                }
            }
            Hit::PathBar => {
                if matches!(self.edit, Edit::Path(_)) {
                    self.click_in_field(x);
                } else {
                    self.start_path_edit();
                }
            }
            Hit::FilterBox => {
                if matches!(self.edit, Edit::Filter(_)) {
                    self.click_in_field(x);
                } else {
                    self.start_filter("");
                }
            }
            // A pin opens on the release, as the press can turn into carrying it elsewhere.
            Hit::Place(i) if self.places.get(i).is_some_and(|p| p.kind == PlaceKind::Pinned) => self.press_pin(i, x, y),
            Hit::Place(i) => self.open_place(i),
            Hit::Eject(i) => self.eject_pressed = self.eject_key(i),
            Hit::Header(key) => self.action(Action::SortBy(key)),
            Hit::Scrollbar(pane) => {
                let area = self.pane_rect(pane);
                let (top, h) = self.scrollbar_thumb(pane);
                let inside = y - area.y - top;
                if inside >= 0 && inside < h {
                    self.drag_scroll = Some((pane, inside));
                } else {
                    // A click on the track jumps there, and the thumb follows the pointer.
                    self.drag_scroll = Some((pane, h / 2));
                    self.pointer_moved(x as f64 / self.scale, y as f64 / self.scale);
                }
            }
            Hit::NoticeClose(i) => {
                if i < self.notices.len() {
                    self.notices.remove(i);
                    self.clamp_scroll();
                    self.invalidate_all();
                }
            }
            Hit::JobCancel(i) => {
                let id = self.visible_jobs().nth(i).map(|j| j.job.id);
                if let Some(id) = id {
                    self.stop_job(id);
                }
            }
            Hit::DialogButton(_) | Hit::DialogCheck | Hit::DialogField(_) | Hit::ServerField(_) | Hit::FormatName | Hit::FormatKind(_) | Hit::Suggestion(_) | Hit::Popup | Hit::PinGap(_) => {}
            Hit::ChooserName | Hit::ChooserFilter | Hit::ChooserAccept | Hit::ChooserCancel => self.chooser_click(hit, x),
            Hit::Row(row) => {
                self.chooser_clicked_list(Some(row));
                // Read first: a press that opens the row changes what's listed.
                let name = self.listing.as_ref().map_or_else(Vec::new, |l| l.key(self.rows[row]).into_owned());
                let band = (!self.on_row_name(row, x)).then(|| (self.save_selection(), self.list_y(list_hit_y)));
                if let Some(narrow) = self.click_row(row) {
                    self.file_drag = Some(FileDrag::Pressed { at: (x, y), row, dir: self.dir.clone(), name, narrow, band });
                }
            }
            Hit::ListEmpty => {
                self.chooser_clicked_list(None);
                let saved = self.save_selection();
                if !saved.add {
                    self.selection_epoch += 1;
                    self.clear_selection();
                    self.cursor_shown = false;
                    self.invalidate_list();
                }
                let start_y = self.list_y(list_hit_y);
                self.file_drag = Some(FileDrag::Band(Band { at: (x, y), active: false, start_y, saved, range: None, rect: Rect::default(), scroll_at: None }));
            }
            Hit::None => {}
        }
    }

    /// The box the path or filter field draws in, for placing the caret from a click.
    pub fn path_box(&mut self) -> Rect {
        let l = self.layout();
        let start = self.crumbs_start();
        let end = self.filter_rect().map_or(self.toolbar_end(), |r| r.x - self.px(spacing::SPACE_8));
        Rect::new(start, self.px(spacing::SPACE_7), end - start, l.toolbar.h - self.px(spacing::SPACE_7 * 2.0))
    }

    fn click_in_field(&mut self, x: i32) {
        let r = if matches!(self.edit, Edit::Filter(_)) { self.filter_rect().unwrap_or_default() } else { self.path_box() };
        let Some(f) = self.field_mut().map(|f| f.clone()) else { return };
        // The same scroll the painter applies when the text is longer than the box.
        let x0 = self.field_text_x(r, &f);
        let at = self.text.offset_at(&f.text, x as f32 - x0);
        if let Some(f) = self.field_mut() {
            f.move_to(at, false);
        }
        self.invalidate(self.layout().toolbar);
    }

    /// Returns whether a release should narrow the selection to this row, or `None` if the
    /// press opened it and there's nothing to drag.
    fn click_row(&mut self, row: usize) -> Option<bool> {
        let now = Instant::now();
        // Compared by key: a reload between the clicks can move rows.
        let name = self.listing.as_ref().map_or_else(Vec::new, |l| l.key(self.rows[row]).into_owned());
        let double = self.last_click.as_ref().is_some_and(|(t, n)| *n == name && now.duration_since(*t) < DOUBLE_CLICK);
        let (ctrl, shift) = (self.mods_now.ctrl, self.mods_now.shift);
        if double && !ctrl && !shift {
            self.last_click = None;
            self.move_cursor(row, Mods::default());
            self.action(Action::Open);
            return None;
        }
        self.last_click = Some((now, name));
        // Pressing one row of a selection might be the start of dragging all of it.
        if !ctrl && !shift && self.sel_count > 1 && self.is_selected(self.rows[row]) {
            return Some(true);
        }
        if ctrl {
            self.selection_epoch += 1;
            let id = self.rows[row];
            self.set_selected(id, !self.is_selected(id));
            self.cursor = row;
            self.anchor = row;
            self.cursor_shown = true;
            self.invalidate_list();
        } else {
            self.move_cursor(row, Mods { shift, ..Mods::default() });
        }
        Some(false)
    }

    // ---- Selecting with a box ----

    /// Whether a position is on a row's icon or name, which is where a file drag starts.
    fn on_row_name(&mut self, row: usize, x: i32) -> bool {
        let Some(name) = self.listing.as_ref().zip(self.rows.get(row)).map(|(l, &id)| String::from_utf8_lossy(l.name(id)).into_owned()) else { return false };
        let l = self.layout();
        let name_x = l.list.x + self.px(size::NAME_INSET);
        let name_max = l.list.right() - self.px(spacing::SPACE_14) - l.col_date - l.col_size - self.px(spacing::SPACE_10) - name_x;
        let width = (self.text.measure(crate::text::name(&name)).ceil() as i32).min(name_max);
        x >= l.list.x + self.px(spacing::SPACE_10) && x < name_x + width + self.px(spacing::SPACE_6)
    }

    fn save_selection(&self) -> SavedSelection {
        SavedSelection { selected: self.selected.clone(), count: self.sel_count, cursor: self.cursor, anchor: self.anchor, shown: self.cursor_shown, add: self.mods_now.ctrl || self.mods_now.shift }
    }

    /// The rows are about to change. A box, or a press that could become one, holds row numbers
    /// and a selection that only mean anything for the rows as they are. What a box selected
    /// so far is kept like any other selection.
    fn rows_changing(&mut self) {
        match &self.file_drag {
            Some(FileDrag::Band(_)) => self.cancel_file_drag(),
            Some(FileDrag::Pressed { band: Some(_), .. }) => self.file_drag = None,
            _ => {}
        }
    }

    /// A height on screen, measured from the top of the whole list.
    fn list_y(&self, y: i32) -> f64 {
        (y - self.layout().list.y) as f64 + self.scroll
    }

    fn band_from_press(&mut self) {
        let Some(FileDrag::Pressed { at, row, dir, name, band: Some((saved, start_y)), .. }) = self.file_drag.take() else { return };
        if self.pressed_row_is_current(row, &dir, &name) {
            self.file_drag = Some(FileDrag::Band(Band { at, active: false, start_y, saved, range: None, rect: Rect::default(), scroll_at: None }));
            self.band_activate();
        }
    }

    fn band_activate(&mut self) {
        // Before it counts as active, which keeps the hover as it is.
        self.set_hover(Hit::None);
        let Some(FileDrag::Band(b)) = &mut self.file_drag else { return };
        b.active = true;
        let (add, count) = (b.saved.add, b.saved.count);
        if add {
            self.selected.clone_from(&b.saved.selected);
            self.sel_count = count;
        } else {
            self.clear_selection();
        }
        self.selection_epoch += 1;
        // A drag wasn't a click, so the next press can't be the second half of a double-click.
        self.last_click = None;
        self.invalidate_list();
    }

    /// Brings the box and the selection up to date with the pointer and the scroll.
    fn band_update(&mut self) {
        let Some(FileDrag::Band(mut b)) = self.file_drag.take() else { return };
        let l = self.layout();
        let (px, py) = self.pointer;
        let row_h = l.row_h.max(1) as f64;
        let start = (b.start_y / row_h) as usize;
        let end = (self.list_y(py).max(0.0) / row_h) as usize;
        let last = self.rows.len().saturating_sub(1);
        // A box that's entirely below the last row touches nothing.
        let range = (start.min(end) < self.rows.len()).then(|| (start.min(end), start.max(end).min(last)));
        if range != b.range {
            let leaving = rows_outside(b.range, range);
            let joining = rows_outside(range, b.range);
            let changed = leaving.iter().chain(&joining).map(ExactSizeIterator::len).sum::<usize>();
            for r in leaving.iter().cloned().flatten() {
                let id = self.rows[r];
                let was = b.saved.add && b.saved.selected.get(id as usize / 64).is_some_and(|w| w >> (id % 64) & 1 == 1);
                self.set_selected(id, was);
            }
            for r in joining.iter().cloned().flatten() {
                self.set_selected(self.rows[r], true);
            }
            if changed > 0 {
                self.selection_epoch += 1;
            }
            let old_cursor = self.cursor;
            if range.is_some() {
                self.anchor = start.min(last);
                self.cursor = end.min(last);
                self.cursor_shown = true;
            } else {
                // Touching nothing, so nothing's under the cursor because of this box.
                self.anchor = b.saved.anchor;
                self.cursor = b.saved.cursor;
                self.cursor_shown = b.saved.add && b.saved.shown;
            }
            // Past a screenful, it's all of what shows.
            if changed > (l.list.h / l.row_h.max(1)) as usize {
                self.invalidate(l.list);
            } else {
                for r in leaving.iter().chain(&joining).cloned().flatten() {
                    self.invalidate_row(r);
                }
                self.invalidate_row(old_cursor);
                self.invalidate_row(self.cursor);
            }
            self.invalidate(l.status);
            b.range = range;
        }
        let top = (b.start_y - self.scroll) as i32 + l.list.y;
        let rect = Rect::new(b.at.0.min(px), top.min(py), (b.at.0 - px).abs() + 1, (top - py).abs() + 1).intersect(l.list);
        self.invalidate(b.rect);
        self.invalidate(rect);
        b.rect = rect;
        let can_scroll = (py < l.list.y && self.scroll > self.min_scroll_in(Pane::List)) || (py >= l.list.bottom() && self.scroll < self.max_scroll());
        b.scroll_at = if can_scroll { b.scroll_at.or_else(|| Some(Instant::now() + BAND_SCROLL_EVERY)) } else { None };
        self.file_drag = Some(FileDrag::Band(b));
    }

    fn band_on_timer(&mut self, now: Instant) {
        let Some(FileDrag::Band(b)) = &mut self.file_drag else { return };
        if !b.scroll_at.is_some_and(|t| t <= now) {
            return;
        }
        b.scroll_at = Some(now + BAND_SCROLL_EVERY);
        let l = self.layout();
        let y = self.pointer.1;
        // Faster the further past the end it is, up to a few rows at a time.
        let past = if y < l.list.y { y - l.list.y } else { y - l.list.bottom() + 1 };
        let step = (past as f64 / 4.0).abs().clamp(2.0, l.row_h as f64 * 3.0).copysign(past as f64);
        let old = self.scroll;
        self.scroll_to(old + step);
        // Nowhere further to go, so the scroll didn't update it, and this stops the timer.
        if self.scroll == old {
            self.band_update();
        }
    }

    /// Ends a box, keeping what it selected.
    fn band_ended(&mut self, b: &Band) {
        self.invalidate(b.rect);
        let (x, y) = self.pointer;
        let h = self.hit(x, y);
        self.set_hover(h);
    }

    /// Cancels a box, and the selection goes back to what it was before the press.
    fn band_put_back(&mut self) {
        let Some(FileDrag::Band(b)) = self.file_drag.take() else { return };
        self.selected = b.saved.selected.clone();
        self.sel_count = b.saved.count;
        self.cursor = b.saved.cursor;
        self.anchor = b.saved.anchor;
        self.cursor_shown = b.saved.shown;
        self.selection_epoch += 1;
        self.invalidate_list();
        self.band_ended(&b);
    }

    // ---- Dragging files ----

    /// Whether a pressed row is still what's at that position in the same folder.
    fn pressed_row_is_current(&self, row: usize, dir: &Path, name: &[u8]) -> bool {
        self.dir == dir && self.rows.get(row).zip(self.listing.as_ref()).is_some_and(|(&id, l)| *l.key(id) == *name)
    }

    fn start_file_drag(&mut self) {
        let Some(FileDrag::Pressed { row, dir, name, .. }) = self.file_drag.take() else { return };
        // Ctrl can have just unselected the pressed row, and then there's nothing to carry.
        if !self.pressed_row_is_current(row, &dir, &name) || !self.is_selected(self.rows[row]) {
            return;
        }
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let kind = self.listing.as_ref().map_or(Kind::File, |l| l.kind(self.rows[row]));
        let ghost = DragGhost { name, kind, count: paths.len() };
        let folders = !self.in_trash() && self.listing.as_ref().is_some_and(|l| self.selected_ids().iter().all(|&i| l.kind(i).is_dirlike()));
        // A drag wasn't a click, so the next press can't be the second half of a double-click.
        self.last_click = None;
        self.set_hover(Hit::None);
        self.next_drag += 1;
        let id = self.next_drag;
        let (probe, asked) = std::sync::mpsc::channel::<PathBuf>();
        let hub = self.hub.clone();
        let from = dir.clone();
        // It ends with the drag, when the sender goes, unless a disk has it stuck.
        let _ = std::thread::Builder::new().name("gannet-drag".into()).spawn(move || {
            hub.send(Msg::DragSource { drag: id, facts: source_facts(&dir) });
            for path in asked {
                let device = std::fs::metadata(&path).ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m));
                hub.send(Msg::DragDevice { drag: id, path, device });
            }
        });
        self.file_drag = Some(FileDrag::Active(ActiveDrag { paths, dir: from, probe, id, source: None, devices: HashMap::new(), target: None, label: Rect::default(), ghost, ghost_at: Rect::default(), wayland: false, handed_over: None, inside: false, moved_inside: false, accepting: false, folders }));
    }

    /// The folder a drop here would land in. Dropping on what's being dragged, on the folder
    /// it's already in, or inside itself isn't a target.
    fn drop_target_at(&mut self, d: &ActiveDrag, x: i32, y: i32) -> Option<DropTarget> {
        // A chooser doesn't move files about, by drag any more than by cut and paste.
        if self.chooser.is_some() {
            return None;
        }
        // Between places, folders are pinned. Ones pinned already stay where they are, so there's
        // nothing to do with only those.
        // Folders that are in the sidebar already, as a pin or a standard place, fall through to
        // whatever's under them.
        if d.folders
            && !d.paths.iter().all(|p| self.in_sidebar(p))
            && let Some(gap) = self.pin_gap_at(x, y)
        {
            return Some(DropTarget { hit: Hit::PinGap(gap), dest: PathBuf::new(), trash: false, pin: Some(self.spot(gap)) });
        }
        let hit = self.hit(x, y);
        match hit {
            Hit::Row(row) => {
                let l = self.listing.as_ref()?;
                let id = *self.rows.get(row)?;
                if self.list_takes_no_drops() || !l.kind(id).is_dirlike() || self.is_selected(id) {
                    return None;
                }
                Some(DropTarget { hit, dest: l.path(id), trash: false, pin: None })
            }
            Hit::Place(i) => {
                let place = self.places.get(i)?;
                // A drive that isn't mounted has no folder to drop into yet, and Recent isn't a folder.
                if place.path.as_os_str().is_empty() || place.kind == PlaceKind::Recent {
                    return None;
                }
                let trash = place.kind == PlaceKind::Trash;
                let folder = self.place_folder(place);
                // Ctrl asks for a copy, and trashing the originals would be the opposite.
                if folder == self.dir || (trash && (self.copies_only() || self.mods_now.ctrl)) {
                    return None;
                }
                let inside_itself = folder.strip_prefix(&self.dir).ok().and_then(|rest| rest.components().next()).is_some_and(|first| d.paths.iter().any(|p| p.file_name() == Some(first.as_os_str())));
                if inside_itself {
                    return None;
                }
                Some(DropTarget { hit, dest: folder, trash, pin: None })
            }
            Hit::Tab(i) | Hit::CloseTab(i) => self.tab_drop(i, Some(&d.paths), !self.copies_only() && !self.mods_now.ctrl),
            _ => None,
        }
    }

    pub(crate) fn drop_action(&self, d: &ActiveDrag, t: &DropTarget) -> DropAction {
        use gannet_core::ops::{DropVerb, drop_verb};
        if t.trash {
            return DropAction::Trash;
        }
        if t.pin.is_some() {
            return DropAction::Pin;
        }
        // The Trash's items can only leave as copies, as with cut and paste, and so can Recent's.
        if self.copies_only() {
            return DropAction::Copy;
        }
        let (device, can_delete) = d.source.unzip();
        let same_disk = device.zip(d.devices.get(&t.dest).copied().flatten()).map(|(a, b)| a == b);
        match drop_verb(self.mods_now.ctrl, self.mods_now.shift, same_disk, can_delete.unwrap_or(false)) {
            DropVerb::Move => DropAction::Move,
            DropVerb::Copy => DropAction::Copy,
            DropVerb::Link => DropAction::Link,
        }
    }

    /// What the drag is carrying, and what dropping it now would do.
    pub(crate) fn drag_label(&self, d: &ActiveDrag) -> String {
        let what = match d.paths.as_slice() {
            [one] => format!("“{}”", one.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())),
            many => format!("{} items", many.len()),
        };
        let Some(t) = &d.target else { return what };
        if t.pin.is_some() {
            return if d.paths.len() == 1 { format!("Pin {what}") } else { format!("Pin {} folders", d.paths.len()) };
        }
        let folder = t.dest.file_name().map_or_else(|| t.dest.to_string_lossy(), |n| n.to_string_lossy());
        let folder = gannet_core::bidi::isolate(&folder);
        match self.drop_action(d, t) {
            DropAction::Move => format!("Move {what} to {folder}"),
            DropAction::Copy => format!("Copy {what} to {folder}"),
            DropAction::Link => format!("Link {what} in {folder}"),
            DropAction::Trash => format!("Move {what} to Trash"),
            DropAction::Pin => format!("Pin {what}"),
        }
    }

    /// A label for a compositor's drag, which has a picture hanging below the pointer. It goes
    /// under the picture, or above the pointer if there's no room left there.
    fn drag_label_rect(&mut self, label: &str, picture: f32) -> Rect {
        let (x, y) = self.pointer;
        let (x, below) = (x + self.px(spacing::SPACE_14), y + self.px(picture));
        if below + self.px(size::DRAG_LABEL) <= self.h {
            self.label_rect_at(label, x, below)
        } else {
            self.label_rect_at(label, x, y - self.px(size::DRAG_LABEL + spacing::SPACE_8))
        }
    }

    fn label_rect_at(&mut self, label: &str, x: i32, y: i32) -> Rect {
        let w = (self.text.measure(label).ceil() as i32 + self.px(spacing::SPACE_16)).min(self.px(size::DRAG_LABEL_MAX)).min(self.w);
        let h = self.px(size::DRAG_LABEL);
        Rect::new(x.min(self.w - w).max(0), y.min(self.h - h).max(0), w, h)
    }

    /// The size of the row a drag carries, with room for the stack behind it if it's several.
    pub(crate) fn ghost_size(&mut self, g: &DragGhost) -> (i32, i32) {
        let name = String::from_utf8_lossy(&g.name);
        let badge = if g.count > 1 { self.text.measure(&g.count.to_string()).ceil() as i32 + self.px(spacing::SPACE_20) } else { 0 };
        let w = self.text.measure(crate::text::name(&name)).ceil() as i32 + self.px(size::GHOST_ROOM) + badge;
        let stack = if g.count > 1 { self.px(spacing::SPACE_4) } else { 0 };
        (w.clamp(self.px(size::GHOST_MIN_WIDTH), self.px(size::GHOST_MAX_WIDTH)).min(self.w.max(1)) + stack, self.px(size::DRAG_LABEL) + stack)
    }

    /// Draws what the pointer carries for a drag out of this window, for the compositor to show.
    fn render_drag_icon(&mut self, g: &DragGhost) -> Option<crate::wl::DragIcon> {
        let (w, h) = self.ghost_size(g);
        if w <= 0 || h <= 0 {
            return None;
        }
        let mut pixels = vec![self.colors.base; (w * h) as usize];
        let mut canvas = crate::canvas::Canvas::new(&mut pixels, w, h);
        canvas.set_clip(Rect::new(0, 0, w, h));
        self.paint_ghost(&mut canvas, g, Rect::new(0, 0, w, h));
        Some(crate::wl::DragIcon { w, h, pixels })
    }

    /// Brings the drag up to date with the pointer, the keys and whatever's under them now.
    fn refresh_file_drag(&mut self) {
        // A menu or dialog that opens takes over the pointer and the keys, and a press that
        // hasn't become a drag yet goes with it.
        if self.menu.is_some() || self.dialog.is_some() || self.viewing() {
            self.cancel_file_drag();
            return;
        }
        // Checked before taking it: a press that hasn't become a drag yet has to survive this.
        if !matches!(self.file_drag, Some(FileDrag::Active(_))) {
            return;
        }
        let Some(FileDrag::Active(mut d)) = self.file_drag.take() else { return };
        // The folder can go away under a drag, and what it carried isn't what's showing now.
        if d.dir != self.dir {
            // Out over other programs, the compositor still has it, and could still drop it.
            if d.wayland {
                self.cmds.push(Cmd::CancelDrag);
            }
            self.end_active_drag(&d);
            return;
        }
        // Out over other programs, there's nothing here to show.
        if d.wayland && !(d.inside && d.moved_inside) {
            self.file_drag = Some(FileDrag::Active(d));
            return;
        }
        let (x, y) = self.pointer;
        let target = self.drop_target_at(&d, x, y);
        if target.as_ref().map(|t| t.hit) != d.target.as_ref().map(|t| t.hit) {
            for t in [d.target.as_ref(), target.as_ref()].into_iter().flatten() {
                self.invalidate_drop_target(t.hit);
            }
        }
        d.target = target;
        if let Some(t) = &d.target
            && !t.trash
            && t.pin.is_none()
            && !d.devices.contains_key(&t.dest)
        {
            d.devices.insert(t.dest.clone(), None);
            let _ = d.probe.send(t.dest.clone());
        }
        let cursor = d.target.as_ref().map_or(Cursor::NoDrop, |t| match self.drop_action(&d, t) {
            DropAction::Move | DropAction::Trash => Cursor::Move,
            DropAction::Copy => Cursor::Copy,
            DropAction::Link | DropAction::Pin => Cursor::Alias,
        });
        if d.wayland {
            // The compositor draws the cursor during its drags, and it decides by this.
            if d.accepting != d.target.is_some() {
                d.accepting = d.target.is_some();
                self.cmds.push(Cmd::AcceptDrop(d.accepting));
            }
        } else {
            self.set_cursor(cursor);
        }
        self.invalidate(d.label);
        self.invalidate(d.ghost_at);
        // In the compositor's hands, it draws the picture. Here, it follows the pointer.
        let (px, py) = self.pointer;
        d.ghost_at = if d.wayland {
            Rect::default()
        } else {
            let (w, h) = self.ghost_size(&d.ghost);
            Rect::new((px + self.px(spacing::SPACE_14)).min(self.w - w).max(0), (py + self.px(spacing::SPACE_10)).min(self.h - h).max(0), w, h)
        };
        // Only what a drop would do needs saying: the row already shows what's being carried.
        d.label = if d.target.is_some() {
            let label = self.drag_label(&d);
            if d.wayland { self.drag_label_rect(&label, GANNET_PICTURE) } else { self.label_rect_at(&label, d.ghost_at.x, d.ghost_at.bottom() + self.px(spacing::SPACE_4)) }
        } else {
            Rect::default()
        };
        self.invalidate(d.label);
        self.invalidate(d.ghost_at);
        self.file_drag = Some(FileDrag::Active(d));
    }

    fn invalidate_drop_target(&mut self, hit: Hit) {
        match hit {
            Hit::Row(r) => self.invalidate_row(r),
            Hit::None => {}
            Hit::Tab(_) => self.invalidate(self.layout().tab_bar),
            _ => self.invalidate(self.layout().sidebar),
        }
    }

    fn end_active_drag(&mut self, d: &ActiveDrag) {
        self.invalidate(d.label);
        self.invalidate(d.ghost_at);
        if let Some(t) = &d.target {
            self.invalidate_drop_target(t.hit);
        }
        let (x, y) = self.pointer;
        let h = self.hit(x, y);
        self.set_hover(h);
        // The hover can be unchanged while the drag's cursor still has to go.
        self.set_cursor(cursor_for(h));
    }

    pub(crate) fn cancel_file_drag(&mut self) {
        self.cancel_pin_drag();
        match self.file_drag.take() {
            Some(FileDrag::Active(d)) => {
                if d.wayland {
                    self.cmds.push(Cmd::CancelDrag);
                }
                self.end_active_drag(&d);
            }
            Some(FileDrag::Band(b)) => self.band_ended(&b),
            _ => {}
        }
    }

    /// Puts a pin being carried back where it was, and forgets a press on one.
    fn cancel_pin_drag(&mut self) {
        if self.pin_drag.take().is_some() {
            self.end_pin_drag();
        }
    }

    /// The pointer has left the window with the button down, so other programs can have it.
    fn start_wayland_drag(&mut self) {
        let Some(FileDrag::Active(d)) = &mut self.file_drag else { return };
        d.wayland = true;
        d.handed_over = Some(Instant::now());
        // It's gone from this window, so nothing here is under it until it comes back.
        self.pointer = (-1, -1);
        let (old_target, old_label) = (d.target.take().map(|t| t.hit), std::mem::take(&mut d.label));
        let old_ghost = std::mem::take(&mut d.ghost_at);
        let formats = clipboard::drag_formats(&d.paths);
        let ghost = d.ghost.clone();
        let source = d.source;
        self.invalidate(old_label);
        self.invalidate(old_ghost);
        if let Some(hit) = old_target {
            self.invalidate_drop_target(hit);
        }
        // Other programs can only do what's offered. Plain copies, and Shift moves. Another
        // Gannet window has the marker, and uses the same rule as inside a window. The Trash's
        // items only leave as copies, because its two folders have to stay paired, so they get
        // no marker. Nor does a drag whose folder hasn't answered yet, which then just copies.
        let move_only = self.mods_now.shift && !self.mods_now.ctrl && !self.copies_only();
        let marker = source.filter(|_| !self.copies_only()).map(|(device, can_delete)| clipboard::DragMarker { device, can_delete, ctrl: self.mods_now.ctrl, shift: self.mods_now.shift });
        let icon = self.render_drag_icon(&ghost);
        self.cmds.push(Cmd::StartDrag { formats, marker, move_only, icon });
    }

    /// The position that comes with a drag's arrival can't be believed: Hyprland always says
    /// the middle of the window. So nothing under it lights up or gets a label, and the real
    /// position comes with the first motion, right behind it.
    #[allow(clippy::too_many_arguments)]
    fn drag_entered(&mut self, x: f64, y: f64, files: bool, picture: bool, can_copy: bool, can_move: bool, marker: Option<clipboard::DragMarker>) {
        // A drag arriving means the button came up without this window hearing about it.
        if matches!(self.file_drag, Some(FileDrag::Band(_) | FileDrag::Pressed { .. })) {
            self.cancel_file_drag();
        }
        self.cancel_pin_drag();
        if let Some(FileDrag::Active(d)) = &mut self.file_drag
            && d.wayland
        {
            // Back over its own window. It can be accepted from the first motion, when it's
            // known what's under it.
            d.inside = true;
            d.moved_inside = false;
            d.accepting = false;
            return;
        }
        self.set_pointer(x, y);
        self.next_drag += 1;
        let id = self.next_drag;
        let probe = marker.map(|_| {
            let (probe, asked) = std::sync::mpsc::channel::<PathBuf>();
            let hub = self.hub.clone();
            // It ends with the drag, when the sender goes, unless a disk has it stuck.
            let _ = std::thread::Builder::new().name("gannet-drag".into()).spawn(move || {
                for path in asked {
                    let device = std::fs::metadata(&path).ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m));
                    hub.send(Msg::DragDevice { drag: id, path, device });
                }
            });
            probe
        });
        self.incoming = Some(IncomingDrag { files, picture, can_copy, can_move, marker, probe, id, devices: HashMap::new(), moved: false, target: None, label: Rect::default(), accepting: false });
        self.refresh_incoming();
    }

    fn drag_left(&mut self) {
        if let Some(FileDrag::Active(d)) = &mut self.file_drag {
            d.inside = false;
            d.accepting = false;
            let (old_target, old_label) = (d.target.take().map(|t| t.hit), std::mem::take(&mut d.label));
            self.invalidate(old_label);
            if let Some(hit) = old_target {
                self.invalidate_drop_target(hit);
            }
        }
        if let Some(i) = self.incoming.take() {
            self.end_incoming(&i);
        }
    }

    /// Whether a drag from elsewhere is over the window that can't go to the Trash, which then
    /// shows dimmed.
    pub(crate) fn trash_unavailable(&self) -> bool {
        self.incoming.as_ref().is_some_and(|i| i.files && !self.incoming_can_trash(i))
    }

    fn end_incoming(&mut self, i: &IncomingDrag) {
        self.invalidate(i.label);
        if let Some(t) = &i.target {
            self.invalidate_drop_target(t.hit);
        }
    }

    /// Where a drop from elsewhere would land. With no motion yet, the pointer's position
    /// isn't known, so that's the folder showing, whatever row or place seems to be there.
    fn incoming_target(&mut self, i: &IncomingDrag) -> Option<DropTarget> {
        if !i.files || self.chooser.is_some() {
            return None;
        }
        if !i.moved {
            let refused = self.list_takes_no_drops() || self.dialog.is_some() || self.menu.is_some() || self.viewing();
            return (!refused).then(|| DropTarget { hit: Hit::None, dest: self.dir.clone(), trash: false, pin: None });
        }
        let (x, y) = self.pointer;
        self.incoming_target_at(self.incoming_can_trash(i), x, y)
    }

    /// Where a drop from elsewhere would land. A folder or place under the pointer, and
    /// otherwise the folder showing.
    fn incoming_target_at(&mut self, can_trash: bool, x: i32, y: i32) -> Option<DropTarget> {
        // Between places, it's pinned. Whether it's folders is only known once it's dropped.
        if let Some(gap) = self.pin_gap_at(x, y) {
            return Some(DropTarget { hit: Hit::PinGap(gap), dest: PathBuf::new(), trash: false, pin: Some(self.spot(gap)) });
        }
        let hit = self.hit(x, y);
        match hit {
            Hit::Row(_) | Hit::ListEmpty if self.list_takes_no_drops() => None,
            Hit::Row(row) => {
                let l = self.listing.as_ref()?;
                let id = *self.rows.get(row)?;
                if l.kind(id).is_dirlike() {
                    return Some(DropTarget { hit, dest: l.path(id), trash: false, pin: None });
                }
                Some(DropTarget { hit: Hit::ListEmpty, dest: self.dir.clone(), trash: false, pin: None })
            }
            Hit::ListEmpty => Some(DropTarget { hit, dest: self.dir.clone(), trash: false, pin: None }),
            Hit::Place(i) => {
                let place = self.places.get(i)?;
                // A drive that isn't mounted has no folder to drop into yet, and Recent isn't a folder.
                if place.path.as_os_str().is_empty() || place.kind == PlaceKind::Recent {
                    return None;
                }
                let trash = place.kind == PlaceKind::Trash;
                // Trashing takes the files away, so the other program has to allow that.
                if trash && !can_trash {
                    return None;
                }
                Some(DropTarget { hit, dest: self.place_folder(place), trash, pin: None })
            }
            Hit::Tab(i) | Hit::CloseTab(i) => self.tab_drop(i, None, can_trash),
            _ => None,
        }
    }

    /// The keys that count for a drag from another Gannet window: the ones held now if this
    /// window can see them, and otherwise the ones held when the drag left its window.
    fn marker_keys(&self, m: &clipboard::DragMarker) -> (bool, bool) {
        if self.has_keyboard { (self.mods_now.ctrl, self.mods_now.shift) } else { (m.ctrl, m.shift) }
    }

    /// Whether a drop here can go to the Trash. Ctrl asks for a copy, and trashing the
    /// originals would be the opposite.
    pub(crate) fn incoming_can_trash(&self, i: &IncomingDrag) -> bool {
        if i.picture {
            return false;
        }
        match &i.marker {
            Some(m) => !self.marker_keys(m).0,
            None => i.can_move,
        }
    }

    /// What dropping here does. The same rule as inside a window for another Gannet window,
    /// and whatever the other program asks for otherwise.
    pub(crate) fn incoming_action(&self, i: &IncomingDrag, t: &DropTarget) -> DropAction {
        use gannet_core::ops::{DropVerb, drop_verb};
        if t.trash {
            return DropAction::Trash;
        }
        if t.pin.is_some() {
            return DropAction::Pin;
        }
        let Some(m) = &i.marker else {
            return if verb_is_move(i.can_copy, i.can_move) { DropAction::Move } else { DropAction::Copy };
        };
        let (ctrl, shift) = self.marker_keys(m);
        let same_disk = i.devices.get(&t.dest).copied().flatten().map(|d| d == m.device);
        match drop_verb(ctrl, shift, same_disk, m.can_delete) {
            DropVerb::Move => DropAction::Move,
            DropVerb::Copy => DropAction::Copy,
            DropVerb::Link => DropAction::Link,
        }
    }

    pub(crate) fn incoming_label(&self, i: &IncomingDrag, t: &DropTarget) -> String {
        let folder = t.dest.file_name().map_or_else(|| t.dest.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
        let folder = gannet_core::bidi::isolate(&folder);
        match self.incoming_action(i, t) {
            DropAction::Trash => "Move to Trash".to_string(),
            DropAction::Pin => "Pin to the sidebar".to_string(),
            DropAction::Move => format!("Move to {folder}"),
            DropAction::Copy => format!("Copy to {folder}"),
            DropAction::Link => format!("Link in {folder}"),
        }
    }

    fn refresh_incoming(&mut self) {
        let Some(mut i) = self.incoming.take() else { return };
        let target = self.incoming_target(&i);
        if target.as_ref().map(|t| t.hit) != i.target.as_ref().map(|t| t.hit) {
            for t in [i.target.as_ref(), target.as_ref()].into_iter().flatten() {
                self.invalidate_drop_target(t.hit);
            }
        }
        i.target = target;
        if let (Some(probe), Some(t)) = (&i.probe, &i.target)
            && !t.trash
            && t.pin.is_none()
            && !i.devices.contains_key(&t.dest)
        {
            i.devices.insert(t.dest.clone(), None);
            let _ = probe.send(t.dest.clone());
        }
        if i.accepting != i.target.is_some() {
            i.accepting = i.target.is_some();
            self.cmds.push(Cmd::AcceptDrop(i.accepting));
        }
        self.invalidate(i.label);
        i.label = match &i.target {
            Some(t) if i.moved => {
                let label = self.incoming_label(&i, t);
                self.drag_label_rect(&label, if i.marker.is_some() { GANNET_PICTURE } else { OTHER_APP_PICTURE })
            }
            _ => Rect::default(),
        };
        self.invalidate(i.label);
        self.incoming = Some(i);
    }

    fn drag_dropped(&mut self) {
        if let Some(FileDrag::Active(d)) = &mut self.file_drag
            && d.wayland
        {
            // Landing with no motion, nothing says where. Its own folder isn't a target anyway.
            if !d.moved_inside {
                if let Some(FileDrag::Active(d)) = self.file_drag.take() {
                    self.end_active_drag(&d);
                }
                self.cmds.push(Cmd::AbandonDrop);
                return;
            }
            // It's come back and landed here, so it ends like any other drag in this window.
            d.wayland = false;
            self.finish_file_drag();
            self.cmds.push(Cmd::FinishDrop);
            return;
        }
        let Some(i) = self.incoming.take() else {
            self.cmds.push(Cmd::AbandonDrop);
            return;
        };
        self.end_incoming(&i);
        // Looked up again: a reload can have moved the rows.
        match self.incoming_target(&i) {
            Some(t) => {
                let decided = i.marker.is_some().then(|| self.incoming_action(&i, &t));
                self.cmds.push(Cmd::ReadDrop { dest: t.dest, trash: t.trash, decided, pin: t.pin });
            }
            None => self.cmds.push(Cmd::AbandonDrop),
        }
    }

    /// Acts on a dropped file list. This window does the work, so progress, conflicts and
    /// undo are the same as anywhere else. Another Gannet window said what it knows, so the
    /// rule inside a window applies. A drop from another program copies unless that program
    /// only offers a move, because its keys and disks can't be seen from here.
    fn on_dropped(&mut self, d: Dropped) {
        if let Some(at) = d.pin {
            // Pinning leaves everything where it was. Hearing the drop finished, a program that
            // only offered a move may delete its side, so only one that allows a copy, or another
            // Gannet window, hears that. It's answered first: asking whether each item is a folder
            // can hang on a disk that's stopped answering, and some compositors keep the pointer
            // from every window until a drop is answered.
            self.cmds.push(if d.can_copy || d.decided.is_some() { Cmd::FinishDrop } else { Cmd::AbandonDrop });
            if d.paths.is_empty() {
                self.notice("Couldn't get any folders from that drag".into());
                return;
            }
            let hub = self.hub.clone();
            let started = std::thread::Builder::new().name("gannet-pin".into()).spawn(move || {
                let total = d.paths.len();
                let folders: Vec<PathBuf> = d.paths.into_iter().filter(|p| p.is_dir()).collect();
                hub.send(Msg::PinDropped { not_folders: total - folders.len(), folders, at });
            });
            if let Err(e) = started {
                self.notice(format!("Couldn't pin those folders: {e}"));
            }
            return;
        }
        match d.saved {
            Some(Ok(path)) => {
                let name = path.file_name().map(|n| std::os::unix::ffi::OsStrExt::as_bytes(n).to_vec()).unwrap_or_default();
                if path.parent() == Some(self.dir.as_path()) {
                    self.pending_select = vec![name];
                    self.reload();
                }
                // Saved in a folder it was dropped on, it's there to see, as with a copy.
                // Hearing the drop finished, a program that only offered a move may delete its
                // side, so that's said only to one that allows a copy, which is what was made.
                self.cmds.push(if d.can_copy { Cmd::FinishDrop } else { Cmd::AbandonDrop });
                return;
            }
            Some(Err(why)) => {
                self.notice(format!("Couldn't save the picture: {why}"));
                self.cmds.push(Cmd::AbandonDrop);
                return;
            }
            None => {}
        }
        if d.paths.is_empty() && d.link {
            self.notice("That drag held a link, not a file".into());
            self.cmds.push(Cmd::AbandonDrop);
            return;
        }
        if d.paths.is_empty() {
            // No files on this computer, or the other program stalled or sent too much.
            self.notice("Couldn't get any files from that drag".into());
            self.cmds.push(Cmd::AbandonDrop);
            return;
        }
        let request = if d.trash {
            if !d.can_move && d.decided.is_none() {
                self.notice("The other app only lets these be copied, so they can't go to the Trash".into());
                self.cmds.push(Cmd::AbandonDrop);
                return;
            }
            Request::Trash { paths: d.paths }
        } else if d.paths.iter().all(|p| p.parent() == Some(d.dest.as_path())) {
            // They're already here. Saying that worked could make a source delete them.
            self.cmds.push(Cmd::AbandonDrop);
            return;
        } else {
            let (sources, dest) = (d.paths, d.dest);
            match d.decided {
                Some(DropAction::Move) => Request::Move { sources, dest },
                Some(DropAction::Link) => Request::Link { sources, dest },
                Some(_) => Request::Copy { sources, dest },
                None if verb_is_move(d.can_copy, d.can_move) => Request::Move { sources, dest },
                None => Request::Copy { sources, dest },
            }
        };
        self.start_job(request);
        // Some compositors, Hyprland among them, refuse the pointer to every window until a drop
        // is finished, so waiting here could leave a question that can't be clicked. This window
        // only agreed to a copy (see the data device's Enter), and apps have to cope with hearing
        // that early, since GTK says it as soon as it has the file list. Only a source that
        // offered nothing but a move waits, as it may delete its files on hearing it. Another
        // Gannet window deletes nothing, whatever was agreed.
        if d.decided.is_none() && verb_is_move(d.can_copy, d.can_move) {
            self.drop_job = self.jobs.last().map(|j| (j.job.id, d.all_local));
        } else {
            self.cmds.push(if d.all_local { Cmd::FinishDrop } else { Cmd::AbandonDrop });
        }
    }

    /// Answers a source that only offered a move, once the files have really arrived. It may
    /// delete its side on hearing that, so a job that failed or stopped doesn't say so.
    fn answer_drop(&mut self, o: &ops::Outcome) {
        if let Some((job, all_local)) = self.drop_job
            && job == o.job
        {
            self.drop_job = None;
            self.cmds.push(if all_local && !o.cancelled && o.errors == 0 && o.skipped == 0 { Cmd::FinishDrop } else { Cmd::AbandonDrop });
        }
    }

    fn finish_file_drag(&mut self) {
        match self.file_drag.take() {
            Some(FileDrag::Pressed { row, dir, name, narrow: true, .. }) if self.pressed_row_is_current(row, &dir, &name) => self.move_cursor(row, Mods::default()),
            Some(FileDrag::Band(b)) => self.band_ended(&b),
            // A release means the compositor never took this drag: it stops those events.
            Some(FileDrag::Active(d)) if d.wayland => {
                self.cmds.push(Cmd::CancelDrag);
                self.end_active_drag(&d);
            }
            Some(FileDrag::Active(d)) => {
                // Looked up again: a reload during the drag can have moved the rows.
                let (x, y) = self.pointer;
                let target = self.drop_target_at(&d, x, y);
                self.end_active_drag(&d);
                let Some(t) = target else { return };
                if let Some(at) = t.pin {
                    return self.pin_folders(d.paths, at);
                }
                let action = self.drop_action(&d, &t);
                let (sources, dest) = (d.paths, t.dest);
                self.start_job(match action {
                    DropAction::Move => Request::Move { sources, dest },
                    DropAction::Copy => Request::Copy { sources, dest },
                    DropAction::Link => Request::Link { sources, dest },
                    DropAction::Trash => Request::Trash { paths: sources },
                    // Handled above, as it isn't a job.
                    DropAction::Pin => return,
                });
            }
            _ => {}
        }
    }
}

/// How much of a dialog's `gaps` px of space between its parts to keep so its `h` px fit in
/// `avail`: all of it when they fit, less in a short window, none at the least. Its targets
/// keep their size; only the space around them gives. Each gap is rounded down
/// (`kept_gap`), so together they never take more than the room left for them.
fn squeeze(h: i32, avail: i32, gaps: i32) -> f64 {
    if h <= avail || gaps <= 0 {
        return 1.0;
    }
    ((gaps - (h - avail)) as f64 / gaps as f64).clamp(0.0, 1.0)
}

/// What's kept of a `v` px gap squeezed by `f`: rounded down, so the gaps' sum stays within
/// what [`squeeze`] left for them. 1.0 keeps it whole.
fn kept_gap(v: i32, f: f64) -> i32 {
    if f >= 1.0 { v } else { (v as f64 * f).floor() as i32 }
}

/// Whether something in `folder` already has `name`. Not when it's `from`, the item being
/// renamed: on a disk that ignores case, `A.txt` finds `a.txt`, and changing only the case is fine.
fn name_taken(folder: &Path, name: &str, from: Option<&Path>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(there) = std::fs::symlink_metadata(folder.join(name)) else { return false };
    let itself = from.and_then(|f| Some((std::fs::symlink_metadata(f).ok()?, f.file_name()?.to_string_lossy().to_lowercase()))).is_some_and(|(m, was)| m.dev() == there.dev() && m.ino() == there.ino() && was == name.to_lowercase());
    !itself
}

/// A folder's device, and whether its items can be deleted. In a sticky folder that isn't
/// ours, like `/tmp`, only some of them can, so it counts as no.
fn source_facts(dir: &Path) -> Option<(u64, bool)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(dir).ok()?;
    let writable = rustix::fs::access(dir, rustix::fs::Access::WRITE_OK).is_ok();
    let others_sticky = m.mode() & 0o1000 != 0 && m.uid() != rustix::process::geteuid().as_raw();
    Some((m.dev(), writable && !others_sticky))
}

/// The rows in `a` that aren't in `b`, as up to two runs.
fn rows_outside(a: Option<(usize, usize)>, b: Option<(usize, usize)>) -> [std::ops::Range<usize>; 2] {
    let Some((a0, a1)) = a else { return [0..0, 0..0] };
    let Some((b0, b1)) = b else { return [a0..a1 + 1, 0..0] };
    [a0..b0.min(a1 + 1), (b1 + 1).max(a0)..a1 + 1]
}

/// How far a drag's picture reaches below the pointer. Gannet draws a row. Other apps' pictures
/// can't be measured from here, and this clears Nautilus's 64 pixel stack of icons.
const GANNET_PICTURE: f32 = size::DRAG_PICTURE;
const OTHER_APP_PICTURE: f32 = size::OTHER_DRAG_PICTURE;

/// What a drop from another program does. A move only if that's explicitly all it offers.
fn verb_is_move(can_copy: bool, can_move: bool) -> bool {
    can_move && !can_copy
}

/// Where a folder that's gone is in a Trash, if it is, or the folder above it that is. One still
/// held open says where it is now, `now_at`. One that isn't is looked for by where it was, in
/// the home Trash and the Trash on the disk of the folder above it, among items trashed `since`
/// it last showed.
fn look_for_gone(home: &Path, uid: u32, dir: &Path, above: &Path, now_at: Option<&Path>, since: Option<i64>) -> Option<trash::Trashed> {
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    // A Trash records where something was with links resolved, which the path shown may not
    // have been.
    let real = above.canonicalize().ok().zip(dir.strip_prefix(above).ok()).map(|(a, rest)| a.join(rest));
    let was_there = |t: &trash::Trashed, rest: &Path| {
        let was = t.original.join(rest);
        was == dir || real.as_deref() == Some(was.as_path())
    };
    let found = match (now_at, since) {
        (Some(p), _) => trash::trashed_holding(&home, uid, p),
        (None, Some(since)) => {
            let mounts = gannet_core::mounts::read_mounts();
            let top = gannet_core::mounts::mount_point_of(&mounts, real.as_deref().unwrap_or(dir));
            trash::trashed_from(&home, uid, top.as_deref(), real.as_deref().unwrap_or(dir), since)
        }
        (None, None) => None,
    };
    found.filter(|(t, rest)| was_there(t, rest)).map(|(t, _)| t)
}

fn cursor_for(h: Hit) -> Cursor {
    match h {
        Hit::Header(_) | Hit::Crumb(_) | Hit::Back | Hit::Forward | Hit::Up | Hit::PaneButton | Hit::Tab(_) | Hit::CloseTab(_) | Hit::NewTab | Hit::EarlierTabs | Hit::LaterTabs | Hit::EmptyTrash | Hit::Gone(_) | Hit::Place(_) | Hit::Eject(_) | Hit::MenuItem(_) | Hit::SubmenuItem(_) | Hit::NoticeClose(_) | Hit::JobCancel(_) | Hit::DialogButton(_) | Hit::DialogCheck | Hit::FormatKind(_) | Hit::ChooserFilter | Hit::ChooserAccept | Hit::ChooserCancel => Cursor::Pointer,
        Hit::PathBar | Hit::FilterBox | Hit::ChooserName | Hit::DialogField(_) | Hit::FormatName => Cursor::Text,
        Hit::PaneLine => Cursor::Sideways,
        _ => Cursor::Default,
    }
}

/// Up, Down, Home, End, Page Up or Page Down in a menu: picks the next item that can be
/// pressed that way, passing over separators and items that can't. Whether it was one of them.
fn menu_step(menu: &mut Menu, sym: u32, page: usize) -> bool {
    let n = menu.items.len();
    if n == 0 {
        return false;
    }
    match sym {
        k::KEY_Down => menu.at = next_enabled(&menu.items, menu.at, 1),
        k::KEY_Up => menu.at = next_enabled(&menu.items, if menu.at == usize::MAX { n } else { menu.at }, n - 1),
        k::KEY_Home => menu.at = next_enabled(&menu.items, usize::MAX, 1),
        k::KEY_End => menu.at = next_enabled(&menu.items, n, n - 1),
        k::KEY_Page_Down | k::KEY_Page_Up => {
            // A page is as many items as show, and lands on the nearest one that can be
            // pressed, going on that way and then back. It stops at either end.
            let from = if menu.at >= n { 0 } else { menu.at };
            let down = sym == k::KEY_Page_Down;
            let to = if down { (from + page).min(n - 1) } else { from.saturating_sub(page) };
            let ahead = |i: &usize| menu.items[*i].enabled;
            let found = if down { (to..n).find(ahead).or_else(|| (0..to).rev().find(ahead)) } else { (0..=to).rev().find(ahead).or_else(|| (to + 1..n).find(ahead)) };
            if let Some(i) = found {
                menu.at = i;
            }
        }
        _ => return false,
    }
    true
}

fn next_enabled(items: &[MenuItem], from: usize, step: usize) -> usize {
    let n = items.len();
    let mut i = if from == usize::MAX { n - 1 } else { from.min(n - 1) };
    if from == n {
        i = 0;
    }
    for _ in 0..n {
        i = (i + step) % n;
        if items[i].enabled {
            return i;
        }
    }
    usize::MAX
}

/// Where a search found something, from the folder searched, which is called `top`.
pub fn search_location(folder: &Path, dir: &Path, top: &str) -> String {
    match folder.strip_prefix(dir) {
        Ok(rest) if rest.as_os_str().is_empty() => top.to_string(),
        Ok(rest) => format!("{}/{}", top.trim_end_matches('/'), rest.display()),
        Err(_) => folder.display().to_string(),
    }
}

/// The folder a row of Recent or the Trash is in, with the home folder as `~`.
pub fn home_location(folder: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| folder.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => folder.display().to_string(),
    }
}

fn title_for(dir: &Path) -> String {
    dir.file_name().map_or_else(|| "/".to_string(), |n| n.to_string_lossy().into_owned())
}

/// `~` and `~/x`, using the home the app was given rather than the environment.
pub fn expand_home(text: &str, home: Option<&Path>) -> PathBuf {
    let t = text.trim();
    match (t.strip_prefix('~'), home) {
        (Some(""), Some(h)) => h.to_path_buf(),
        (Some(rest), Some(h)) if rest.starts_with('/') => h.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(t),
    }
}

/// Resolves `.` and `..` by text, the way a typed path is read.
pub fn clean(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Whether row `i` is a file Gannet unpacks when it's opened.
fn is_archive(l: &Listing, i: u32) -> bool {
    matches!(l.kind(i), Kind::File | Kind::Link) && gannet_core::archive::is_archive(l.name(i))
}

/// Camera raw files and icons show as pictures, but desktops don't take them as a background.
fn is_raw_or_icon(name: &[u8]) -> bool {
    let ext = name.rsplit(|&b| b == b'.').next().unwrap_or_default().to_ascii_lowercase();
    matches!(&ext[..], b"raw" | b"cr2" | b"nef" | b"ico")
}

/// Kind and name to an icon.
pub fn icon_for(kind: Kind, name: &[u8]) -> crate::icons::Icon {
    use crate::icons::{Icon, icon_for_name};
    match kind {
        Kind::Dir => Icon::Folder,
        Kind::LinkDir => Icon::FolderLink,
        Kind::Link => Icon::FileLink,
        Kind::File | Kind::Other => icon_for_name(name),
    }
}

/// Adds to an undo or redo list, dropping the oldest past `UNDO_DEPTH`.
fn push_capped(list: &mut Vec<Undo>, u: Undo) {
    list.push(u);
    if list.len() > UNDO_DEPTH {
        list.remove(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_paths_expand_and_clean() {
        let h = Some(Path::new("/home/me"));
        assert_eq!(expand_home("~", h), Path::new("/home/me"));
        assert_eq!(expand_home("~/x", h), Path::new("/home/me/x"));
        assert_eq!(expand_home("~bob", h), Path::new("~bob"));
        assert_eq!(expand_home(" /a ", h), Path::new("/a"));
        assert_eq!(clean(Path::new("/a/./b/../c/")), Path::new("/a/c"));
        assert_eq!(clean(Path::new("/../..")), Path::new("/"));
    }

    // ---- The app itself, driven directly, on scratch folders ----

    use gannet_core::trash::TrashConfig;
    use rustix::event::{EventfdFlags, eventfd};
    use std::fs;
    use std::sync::mpsc::{Receiver, channel};

    struct Rig {
        app: App,
        rx: Receiver<Msg>,
        root: PathBuf,
    }

    impl Rig {
        /// An app on a fresh scratch folder, its Trash in there too.
        fn new(tag: &str) -> Self {
            assert!(std::env::var_os("GANNET_TEST_SANDBOX").is_some(), "run tests with scripts/test.sh");
            let root = std::env::temp_dir().join(format!("gannet-test-app-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("work")).unwrap();
            let (tx, rx) = channel();
            let hub = Hub { tx, wake: Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).unwrap()) };
            let op_hub = hub.clone();
            let mut trash = TrashConfig::new(&root.join("data"), 1000);
            trash.mount_of = Arc::new(|_| None);
            let engine = Engine::new(trash, Arc::new(move |e| op_hub.send(Msg::Op(e))));
            let mut app = App::new(hub, engine, root.join("data/Trash/files"), gannet_core::theme::builtin(false), Source::Default, Text::new(14.0, true), Vec::new(), root.join("work"), 1280, 800, 1.0);
            // Tests must never find a real disk's Trash.
            app.trash_mounts = Some(Vec::new());
            Self { app, rx, root }
        }

        fn work(&self) -> PathBuf {
            self.root.join("work")
        }

        fn pump_until(&mut self, what: &str, done: impl Fn(&App) -> bool) {
            let end = Instant::now() + Duration::from_secs(10);
            while !done(&self.app) {
                assert!(Instant::now() < end, "timed out: {what}");
                if let Ok(m) = self.rx.recv_timeout(Duration::from_millis(50)) {
                    self.app.on_msg(m);
                }
                self.app.on_timer(Instant::now());
            }
        }

        /// Opens `dir` and waits until it's fully read.
        fn open(&mut self, dir: PathBuf) {
            self.app.go(Stop { dir, cursor_name: None, search: None });
            self.pump_until("folder loaded", |a| !a.loading);
        }

        fn select(&mut self, name: &str) {
            let l = self.app.listing.clone().unwrap();
            let row = self.app.rows.iter().position(|&i| l.name(i) == name.as_bytes()).unwrap();
            self.app.move_cursor(row, Mods::default());
        }

        fn selected_names(&self) -> Vec<String> {
            let l = self.app.listing.clone().unwrap();
            self.app.selected_ids().into_iter().map(|i| String::from_utf8_lossy(l.name(i)).into_owned()).collect()
        }

        fn key(&mut self, sym: u32, utf8: &str) {
            self.app.key(sym, utf8, Mods::default());
        }

        fn ctrl(&mut self, sym: u32) {
            self.app.key(sym, "", Mods { ctrl: true, ..Mods::default() });
        }

        fn idle(&mut self) {
            self.pump_until("jobs done", |a| a.jobs.is_empty() && !a.loading);
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn uri(p: &Path) -> Vec<u8> {
        format!("copy\nfile://{}", p.display()).into_bytes()
    }

    // ---- Searching below ----

    const CTRL_SHIFT: Mods = Mods { ctrl: true, shift: true, alt: false, logo: false };

    impl Rig {
        /// Types into whatever field has the keyboard.
        fn type_text(&mut self, text: &str) {
            for c in text.chars() {
                self.app.key(0, &c.to_string(), Mods::default());
            }
        }

        /// Starts a search for `q` and waits for all of it.
        fn search(&mut self, q: &str) {
            self.ctrl(k::KEY_f);
            self.type_text(q);
            self.settle_search(q);
        }

        fn settle_search(&mut self, q: &str) {
            self.pump_until("search done", |a| !a.loading && a.listing.as_ref().is_some_and(|l| l.complete && l.search_query() == Some(q)));
        }

        /// Each row's name and where it is, as the Location column says.
        fn found(&self) -> Vec<(String, String)> {
            let l = self.app.listing.clone().unwrap();
            self.app.rows.iter().map(|&i| (String::from_utf8_lossy(l.name(i)).into_owned(), l.location(i).map(|f| self.app.search_location(f)).unwrap_or_default())).collect()
        }

        fn row_names(&self) -> Vec<String> {
            let l = self.app.listing.clone().unwrap();
            self.app.rows.iter().map(|&i| String::from_utf8_lossy(l.name(i)).into_owned()).collect()
        }
    }

    fn found(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    fn search_rig(tag: &str) -> Rig {
        let mut r = Rig::new(tag);
        for p in ["notes.txt", "other.txt", "a/b/notes-deep.md", "a/c/plain", ".hid/notes-hidden", "a/notes-dir/inside"] {
            let p = r.work().join(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        let w = r.work();
        r.open(w);
        r
    }

    #[test]
    fn ctrl_f_searches_every_folder_below_and_escape_comes_back() {
        let mut r = search_rig("search-basic");
        r.search("notes");
        assert!(matches!(r.app.edit, Edit::Filter(_)) && r.app.search_below);
        assert_eq!(r.found(), found(&[("notes-dir", "work/a"), ("notes-deep.md", "work/a/b"), ("notes.txt", "work")]), "folders first, each with where it is");
        assert!(r.app.status_text().starts_with("3 items found in work"), "{}", r.app.status_text());
        // Escape ends the search, and the folder is back as it was.
        r.key(k::KEY_Escape, "");
        assert!(!r.app.search_below && r.app.filter.is_empty());
        r.pump_until("the folder again", |a| !a.loading);
        assert_eq!(r.row_names(), ["a", "notes.txt", "other.txt"]);
        assert!(r.app.listing.as_ref().unwrap().search().is_none());
    }

    #[test]
    fn a_search_is_never_kept_as_what_the_folder_holds() {
        let mut r = search_rig("search-cache");
        r.search("notes");
        r.key(k::KEY_Escape, "");
        // The folder shows at once from what was read before the search.
        assert_eq!(r.row_names(), ["a", "notes.txt", "other.txt"]);
        assert!(r.app.cache.iter().all(|c| c.listing.search().is_none()));
    }

    #[test]
    fn typing_more_narrows_what_shows_at_once_and_searches_again() {
        let mut r = search_rig("search-narrow");
        r.search("notes");
        r.type_text("-d");
        // Before the new search answers, what's showing already fits it.
        assert_eq!(r.row_names(), ["notes-dir", "notes-deep.md"]);
        r.settle_search("notes-d");
        assert_eq!(r.row_names(), ["notes-dir", "notes-deep.md"]);
        // Fewer letters find more again.
        r.app.key(k::KEY_BackSpace, "", Mods::default());
        r.app.key(k::KEY_BackSpace, "", Mods::default());
        r.settle_search("notes");
        assert_eq!(r.row_names().len(), 3);
    }

    #[test]
    fn ctrl_f_in_the_box_turns_a_search_into_a_filter_and_back() {
        let mut r = search_rig("search-toggle");
        r.search("notes");
        r.ctrl(k::KEY_f);
        assert!(!r.app.search_below && r.app.filter == "notes");
        r.pump_until("the folder, filtered", |a| !a.loading && a.listing.as_ref().is_some_and(|l| l.search().is_none()));
        assert_eq!(r.row_names(), ["notes.txt"]);
        r.ctrl(k::KEY_f);
        r.settle_search("notes");
        assert_eq!(r.row_names().len(), 3);
        // Ctrl+Shift+F is nothing, in the box or out of it.
        r.app.key(k::KEY_F, "", CTRL_SHIFT);
        assert!(r.app.search_below && r.app.filter == "notes");
        r.key(k::KEY_Escape, "");
        r.app.key(k::KEY_F, "", CTRL_SHIFT);
        assert!(matches!(r.app.edit, Edit::None));
    }

    #[test]
    fn opening_a_folder_found_and_going_back_returns_to_the_search_on_it() {
        let mut r = search_rig("search-back");
        r.search("notes");
        r.key(k::KEY_Down, "");
        r.select("notes-dir");
        r.key(k::KEY_Return, "");
        r.pump_until("in the folder found", |a| !a.loading && a.dir.ends_with("a/notes-dir"));
        assert!(!r.app.search_below && r.app.filter.is_empty());
        assert_eq!(r.row_names(), ["inside"]);
        r.app.go_back();
        r.settle_search("notes");
        assert!(r.app.search_below && r.app.filter == "notes");
        assert_eq!(r.selected_names(), ["notes-dir"], "on the folder it left from");
        // And forward again.
        r.app.go_forward();
        r.pump_until("in it again", |a| !a.loading && a.dir.ends_with("a/notes-dir"));
    }

    #[test]
    fn alt_enter_shows_a_match_in_its_folder() {
        let mut r = search_rig("search-reveal");
        r.search("notes");
        r.key(k::KEY_Down, "");
        r.select("notes-deep.md");
        r.app.key(k::KEY_Return, "", Mods { alt: true, ..Mods::default() });
        r.pump_until("its folder", |a| !a.loading && a.dir.ends_with("a/b"));
        assert_eq!(r.selected_names(), ["notes-deep.md"]);
        r.app.go_back();
        r.settle_search("notes");
        assert_eq!(r.selected_names(), ["notes-deep.md"], "back on it in the search");
    }

    #[test]
    fn hidden_folders_are_searched_only_while_hidden_files_show() {
        let mut r = search_rig("search-hidden");
        r.search("notes");
        r.key(k::KEY_Down, "");
        assert!(!r.row_names().contains(&"notes-hidden".to_string()));
        r.ctrl(k::KEY_h);
        r.pump_until("searched again", |a| !a.loading && a.rows.len() == 4);
        assert!(r.found().contains(&("notes-hidden".to_string(), "work/.hid".to_string())));
        r.ctrl(k::KEY_h);
        r.pump_until("and again", |a| !a.loading && a.rows.len() == 3);
    }

    #[test]
    fn a_match_moved_to_the_trash_leaves_the_results() {
        let mut r = search_rig("search-trash");
        r.search("notes");
        r.key(k::KEY_Down, "");
        r.select("notes-deep.md");
        r.key(k::KEY_Delete, "");
        r.idle();
        r.pump_until("searched again", |a| !a.loading && a.rows.len() == 2);
        assert!(!r.work().join("a/b/notes-deep.md").exists());
        assert!(r.app.search_below && r.app.filter == "notes", "still searching");
        // Undo puts it back, and it's found again.
        r.ctrl(k::KEY_z);
        r.idle();
        r.pump_until("found again", |a| !a.loading && a.rows.len() == 3);
    }

    #[test]
    fn renaming_a_match_works_where_it_is() {
        let mut r = search_rig("search-rename");
        r.search("notes");
        r.key(k::KEY_Down, "");
        r.select("notes-deep.md");
        r.key(k::KEY_F2, "");
        assert!(matches!(&r.app.edit, Edit::Rename { path, .. } if path.ends_with("a/b/notes-deep.md")));
        r.ctrl(k::KEY_a);
        r.type_text("notes-renamed.md");
        r.key(k::KEY_Return, "");
        r.idle();
        r.pump_until("searched again", |a| !a.loading && a.listing.as_ref().is_some_and(|l| (0..l.len() as u32).any(|i| l.name(i) == b"notes-renamed.md")));
        assert!(r.work().join("a/b/notes-renamed.md").exists());
        assert_eq!(r.selected_names(), ["notes-renamed.md"], "the renamed match stays selected");
    }

    #[test]
    fn saving_over_a_match_in_a_save_dialog_saves_where_the_match_is() {
        let mut r = search_rig("search-save");
        let spec = crate::chooser::Spec { mode: crate::chooser::Mode::Save, ..crate::chooser::Spec::default() };
        r.app.chooser = Some(crate::chooser::Chooser::new(spec, &[], None));
        r.search("notes");
        let l = r.app.listing.clone().unwrap();
        let deep = (0..l.len() as u32).find(|&i| l.name(i) == b"notes-deep.md").unwrap();
        r.app.chooser_open(vec![deep]);
        let deep_path = r.work().join("a/b/notes-deep.md");
        assert!(matches!(&r.app.dialog, Some(Dialog::ConfirmReplace { existing, .. }) if *existing == [deep_path.clone()]), "asks about the match itself");
        assert!(!r.work().join("notes-deep.md").exists());
        // Leaving the search leaves just the name, to save in the folder showing.
        r.app.dialog = None;
        r.key(k::KEY_Escape, "");
        assert_eq!(r.app.chooser.as_ref().unwrap().name.text, "notes-deep.md");
        // A full path typed in stays as it is when the folder changes.
        let typed = r.work().join("a/b/typed.md").to_string_lossy().into_owned();
        r.app.chooser.as_mut().unwrap().name = Field::new(&typed);
        r.app.go_up();
        r.pump_until("the folder above", |a| !a.loading);
        assert_eq!(r.app.chooser.as_ref().unwrap().name.text, typed);
    }

    #[test]
    fn slash_filters_only_here_and_ctrl_f_searches_whatever_came_before() {
        let mut r = search_rig("search-then-filter");
        r.ctrl(k::KEY_f);
        // Enter on the empty search box, then a plain filter.
        r.key(k::KEY_Return, "");
        r.key(0, "/");
        r.type_text("notes");
        assert!(!r.app.search_below && r.app.search_query().is_none());
        r.pump_until("filtered", |a| !a.loading);
        assert_eq!(r.row_names(), ["notes.txt"]);
        // Out of the box, Ctrl+F searches for what the filter has.
        r.key(k::KEY_Return, "");
        r.ctrl(k::KEY_f);
        assert!(matches!(r.app.edit, Edit::Filter(_)));
        r.settle_search("notes");
        assert_eq!(r.row_names().len(), 3);
        // And / after a search filters the folder for it.
        r.key(k::KEY_Return, "");
        r.key(0, "/");
        assert!(matches!(r.app.edit, Edit::Filter(_)) && !r.app.search_below && r.app.filter == "notes");
        r.key(k::KEY_Escape, "");
        r.ctrl(k::KEY_f);
        assert!(matches!(r.app.edit, Edit::Filter(_)) && r.app.search_below);
    }

    #[test]
    fn the_preview_window_stepping_moves_the_cursor_through_matches() {
        let mut r = search_rig("search-preview");
        r.search("notes");
        r.key(k::KEY_Down, "");
        r.select("notes-dir");
        r.app.previewer = Some(r.work().join("a/notes-dir"));
        let generation = r.app.previewer_gen;
        r.app.on_preview_stepped(generation, r.work().join("a/b/notes-deep.md"));
        assert_eq!(r.selected_names(), ["notes-deep.md"]);
    }

    #[test]
    fn a_search_isnt_a_folder_to_paste_or_make_a_folder_in_or_drop_on() {
        let mut r = search_rig("search-readonly");
        r.search("notes");
        r.app.action(Action::NewFolder);
        r.app.action(Action::Paste);
        assert_eq!(r.app.notices, ["Clear the search to make a folder here", "Clear the search to paste into this folder"]);
        assert!(r.app.copies_only() && r.app.list_takes_no_drops());
        r.select("notes.txt");
        let labels: Vec<&str> = r.app.view_menu_items().iter().map(|m| m.label).collect();
        assert!(labels.contains(&"Show in folder") && !labels.contains(&"Paste") && !labels.contains(&"New folder"), "{labels:?}");
        r.app.clear_selection();
        let labels: Vec<&str> = r.app.view_menu_items().iter().map(|m| m.label).collect();
        assert!(!labels.contains(&"Paste") && !labels.contains(&"New folder"), "{labels:?}");
    }

    #[test]
    fn matches_from_several_folders_are_renamed_one_at_a_time() {
        let mut r = search_rig("search-rename-many");
        r.search("notes");
        r.app.select_all();
        r.app.action(Action::Rename);
        assert!(r.app.dialog.is_none(), "no rename-several dialog over matches from several folders");
        assert_eq!(r.app.notices, ["Select one item to rename it"]);
        assert!(!r.app.view_menu_items().iter().any(|m| m.action == Action::Rename), "not offered");
    }

    #[test]
    fn nothing_found_and_a_search_cut_short_say_so() {
        let mut r = search_rig("search-none");
        r.search("zzz");
        assert!(r.app.rows.is_empty());
        assert!(r.app.status_text().starts_with("0 items found"), "{}", r.app.status_text());
        r.key(k::KEY_Escape, "");
        r.pump_until("back", |a| !a.loading);
        for i in 0..gannet_core::search::LIMIT + 5 {
            fs::write(r.work().join(format!("many-{i}")), "").unwrap();
        }
        r.app.reload();
        r.pump_until("read", |a| !a.loading);
        r.search("many");
        assert_eq!(r.app.rows.len(), gannet_core::search::LIMIT);
        assert_eq!(r.app.status_text(), "The first 1,000 found. Type more to narrow it");
    }

    #[test]
    fn the_trash_and_recent_only_filter() {
        let mut r = Rig::new("search-trash-view");
        let t = r.app.trash_dir.clone();
        fs::create_dir_all(&t).unwrap();
        r.open(t);
        r.ctrl(k::KEY_f);
        assert!(matches!(r.app.edit, Edit::Filter(_)));
        assert!(!r.app.search_below, "the Trash has no folders below to search");
        r.ctrl(k::KEY_f);
        assert!(!r.app.search_below, "nor does Ctrl+F in the box turn it into one");
    }

    /// No column heading runs into the next, in the Trash, whose "Original location" is the
    /// longest, at any width down to the narrowest window, at 1x and 2x (ALI-3114). The space
    /// between the columns stays the header's own colour, and a heading too long for its column
    /// is cut at its end, so it still starts with its own words. A sorted heading's arrow stays in
    /// its column too, just after the heading, whole or cut, and goes when the heading does.
    #[test]
    fn the_trash_headings_stay_in_their_columns_when_narrow() {
        let Some((path, index)) = crate::text::fc_match("sans") else { return };
        let mut r = Rig::new("trash-headings");
        assert!(r.app.text.add_font(&path, index));
        let t = r.app.trash_dir.clone();
        fs::create_dir_all(&t).unwrap();
        r.open(t);
        assert!(r.app.listing.as_ref().is_some_and(|l| l.is_trash()));
        let mut narrowed = 0;
        let (mut cut, mut hidden) = (0, 0);
        // At 1x and 2x, and with text twice the size, where a sorted heading can be cut too.
        for (scale, big) in [(1, 1), (2, 1), (1, 2)] {
            // From wide to narrow, so each heading's whole-text gap to its arrow is known first,
            // and on a little past the narrowest window, where the names' column has no room left
            // for its heading and arrow.
            let mut whole_gap = [None; 3];
            for logical in (420..=1280).rev().step_by(4) {
                let (w, h) = (logical * scale, 400 * scale);
                r.app.resized(w, h, scale as f64);
                r.app.text.set_size(crate::text::UI_PX * (scale * big) as f32, false);
                let shot = |app: &mut App| {
                    app.invalidate_all();
                    let mut px = vec![0u32; (w * h) as usize];
                    let mut canvas = crate::canvas::Canvas::new(&mut px, w, h);
                    canvas.set_clip(Rect::new(0, 0, w, h));
                    app.paint(&mut canvas);
                    px
                };
                r.app.sort = SortSpec { key: SortKey::Name, descending: false };
                let px = shot(&mut r.app);
                let l = r.app.layout();
                let date_x = l.header.right() - r.app.px(spacing::SPACE_14) - l.col_date;
                let size_x = date_x - l.col_size;
                let origin = r.app.origin_column(l.header, size_x);
                let gap = r.app.px(spacing::SPACE_10);
                let name_end = origin.map_or(size_x, |(ox, _)| ox) - gap;
                // Between the names and the locations, the locations and the sizes, and the
                // sizes and the dates.
                let bg = px[(l.header.y * w + l.header.x + 1) as usize];
                let mut gaps = vec![(name_end, name_end + gap), (date_x - gap, date_x)];
                if let Some((ox, ow)) = origin {
                    gaps.push((ox + ow, size_x));
                    if r.app.text.measure("Original location") > ow as f32 {
                        narrowed += 1;
                        // Cut at its end, so it starts with its real text: the column looks just
                        // as the end-cut heading drawn there alone does.
                        let mut want = vec![bg; (w * h) as usize];
                        let mut alone = crate::canvas::Canvas::new(&mut want, w, h);
                        alone.set_clip(Rect::new(0, 0, w, h));
                        let by = r.app.baseline(l.header.y, l.header.h);
                        r.app.text.draw_fitted_end(&mut alone, "Original location", ox as f32, by, ow as f32, r.app.colors.muted);
                        for y in l.header.y..l.header.bottom() - HAIRLINE {
                            for x in ox..ox + ow {
                                let i = (y * w + x) as usize;
                                assert_eq!(px[i], want[i], "{logical} px at {scale}x, text {big}x: the heading isn't \"Original…\" at {x},{y}");
                            }
                        }
                    }
                }
                for (a, b) in gaps {
                    for y in l.header.y..l.header.bottom() - HAIRLINE {
                        for x in a.max(l.header.x)..b.min(l.header.right()) {
                            assert_eq!(px[(y * w + x) as usize], bg, "{logical} px at {scale}x, text {big}x: a heading is drawn at {x},{y}, between columns {a}..{b}");
                        }
                    }
                }
                // Sorted by each column in turn, its arrow stays in the column and sits just after
                // its heading, whole or cut; with no room for the heading, there's no arrow either.
                let room = r.app.px(spacing::SPACE_3) + r.app.px(size::SORT_ARROW);
                let right = l.header.right();
                let cols = [
                    (SortKey::Name, "Name", l.header.x + r.app.px(spacing::SPACE_14), name_end, origin.map_or(size_x, |(ox, _)| ox)),
                    (SortKey::Size, "Size", size_x, date_x - r.app.px(spacing::SPACE_16), date_x),
                    (SortKey::Modified, "Deleted", date_x, right - r.app.px(spacing::SPACE_14), right),
                ];
                for (i, (key, label, from, end, to)) in cols.into_iter().enumerate() {
                    let [up, down] = [false, true].map(|descending| {
                        r.app.sort = SortSpec { key, descending };
                        shot(&mut r.app)
                    });
                    let rows = l.header.y..l.header.bottom() - HAIRLINE;
                    let inked: Vec<i32> = (from..to).filter(|&x| rows.clone().any(|y| up[(y * w + x) as usize] != bg)).collect();
                    // Only the arrow differs between up and down.
                    let arrow: Vec<i32> = (from..to).filter(|&x| rows.clone().any(|y| up[(y * w + x) as usize] != down[(y * w + x) as usize])).collect();
                    let Some(&last) = inked.last() else {
                        hidden += 1;
                        continue;
                    };
                    assert!(last < end, "{logical} px at {scale}x, text {big}x, by {label}: drawn at {last}, past the column's end at {end}");
                    let Some(&arrow_x) = arrow.first() else { panic!("{logical} px at {scale}x, text {big}x, by {label}: a heading with no arrow") };
                    let Some(&text_end) = inked.iter().rev().find(|&&x| x < arrow_x) else {
                        panic!("{logical} px at {scale}x, text {big}x, by {label}: an arrow with no heading before it")
                    };
                    let gap = arrow_x - text_end;
                    if r.app.text.measure(label) <= (end - from - room) as f32 {
                        whole_gap[i].get_or_insert(gap);
                    } else {
                        cut += 1;
                        let whole = whole_gap[i].expect("the widest window has room for every whole heading");
                        assert!((gap - whole).abs() <= 2 * scale * big, "{logical} px at {scale}x, text {big}x, by {label}: the arrow is {gap} px after the cut heading, not about {whole}");
                    }
                }
            }
        }
        assert!(narrowed > 0, "some width is too narrow for the whole heading");
        assert!(cut > 0 && hidden > 0, "some width cuts a sorted heading ({cut}), and some has no room for one ({hidden})");
    }

    #[test]
    fn recent_lists_used_files_newest_first_and_only_shows_them() {
        let mut r = Rig::new("recent");
        for (d, n) in [("a", "old.txt"), ("b", "new.txt"), ("a", "middle.txt")] {
            fs::create_dir_all(r.work().join(d)).unwrap();
            fs::write(r.work().join(d).join(n), "x").unwrap();
        }
        let mark = |p: PathBuf, when: &str| format!("<bookmark href=\"{}\" visited=\"{when}\"/>", gannet_core::uri::to_file_uri(&p));
        let xbel = format!(
            "<xbel>{}{}{}{}</xbel>",
            mark(r.work().join("a/old.txt"), "2026-01-01T00:00:00Z"),
            mark(r.work().join("b/new.txt"), "2026-03-01T00:00:00Z"),
            mark(r.work().join("gone.txt"), "2026-04-01T00:00:00Z"),
            mark(r.work().join("a/middle.txt"), "2026-02-01T00:00:00Z"),
        );
        fs::create_dir_all(r.root.join("data")).unwrap();
        fs::write(r.root.join("data/recently-used.xbel"), xbel).unwrap();
        let recent = r.app.recent_file.clone();
        assert_eq!(recent, r.root.join("data/recently-used.xbel"));
        r.open(recent.clone());
        assert!(r.app.is_recent_view());
        let l = r.app.listing.clone().unwrap();
        let names: Vec<_> = r.app.rows.iter().map(|&i| String::from_utf8_lossy(l.name(i)).into_owned()).collect();
        assert_eq!(names, ["new.txt", "middle.txt", "old.txt"], "newest first, with the missing file left out");
        assert_eq!(r.app.crumb_label(&recent), "Recent");
        assert!(r.app.up_target().is_none(), "nothing is above Recent");
        // Its order is fixed: asking for another sort changes nothing.
        r.ctrl(k::KEY_1);
        r.pump_until("settled", |a| !a.loading);
        let names: Vec<_> = r.app.rows.iter().map(|&i| String::from_utf8_lossy(l.name(i)).into_owned()).collect();
        assert_eq!(names, ["new.txt", "middle.txt", "old.txt"]);
        // It only lists files: changing them is refused, and the files stay as they were.
        r.select("middle.txt");
        r.app.action(Action::Trash);
        r.app.action(Action::Rename);
        r.app.action(Action::NewFolder);
        assert!(r.app.jobs.is_empty() && r.app.edit == Edit::None, "nothing started");
        assert!(r.app.notices.iter().any(|n| n.contains("Recent only lists files")), "{:?}", r.app.notices);
        assert!(r.work().join("a/middle.txt").exists());
        // Show in folder goes to the file's folder, with it selected.
        r.app.action(Action::ShowInFolder);
        r.pump_until("its folder", |a| !a.loading && a.dir.ends_with("work/a"));
        assert_eq!(r.selected_names(), ["middle.txt"]);
        r.app.go_back();
        r.pump_until("back to Recent", |a| !a.loading && a.is_recent_view());
        let l = r.app.listing.clone().unwrap();
        assert_eq!(l.name(r.app.rows[r.app.cursor]), b"middle.txt", "on the file it left from");
    }

    #[test]
    fn files_dragged_out_of_recent_are_only_copied_and_never_trashed() {
        let mut r = Rig::new("recent-drag");
        fs::write(r.work().join("a"), "x").unwrap();
        let elsewhere = r.root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let trash = r.root.join("data/Trash/files");
        fs::create_dir_all(&trash).unwrap();
        fs::write(r.root.join("data/recently-used.xbel"), format!("<xbel><bookmark href=\"{}\" visited=\"2026-01-01T00:00:00Z\"/></xbel>", gannet_core::uri::to_file_uri(&r.work().join("a")))).unwrap();
        r.open(r.work());
        // The menu is Recent's from the moment it's shown, before its list arrives.
        r.app.go(Stop { dir: r.app.recent_file.clone(), cursor_name: None, search: None });
        assert!(!r.app.listing.as_ref().is_some_and(|l| l.is_recent()), "Recent's list isn't here yet");
        assert!(r.app.context_items().iter().all(|i| i.action != Action::Paste && i.action != Action::Trash));
        r.pump_until("Recent", |a| !a.loading);
        assert_eq!(r.app.rows.len(), 1);
        r.app.places = vec![
            Place { label: "Elsewhere".into(), path: elsewhere.clone(), kind: PlaceKind::Home, volume: None },
            Place { label: "Recent".into(), path: r.app.recent_file.clone(), kind: PlaceKind::Recent, volume: None },
            Place { label: "Trash".into(), path: trash, kind: PlaceKind::Trash, volume: None },
        ];
        press_on_row(&mut r, 0);
        r.app.input(Input::Move { x: 540.0, y: 300.0 });
        // What the drag's folder is like arrives from another thread.
        r.pump_until("the drag's source", |a| matches!(&a.file_drag, Some(FileDrag::Active(d)) if d.source.is_some()));
        let x = (r.app.layout().sidebar.x + r.app.px(40.0)) as f64;
        let over = |r: &mut Rig, i: usize| {
            r.app.input(Input::Move { x, y: (r.app.place_top(i) + r.app.px(15.0)) as f64 });
            r.pump_until("the drag over the place", |a| matches!(&a.file_drag, Some(FileDrag::Active(d)) if d.devices.values().any(Option::is_some) || i != 0));
            let Some(FileDrag::Active(d)) = &r.app.file_drag else { panic!("no drag") };
            d.target.as_ref().map(|t| r.app.drop_action(d, t))
        };
        assert!(matches!(over(&mut r, 0), Some(DropAction::Copy)), "a copy, even on the same disk");
        assert!(over(&mut r, 1).is_none(), "Recent isn't somewhere to drop");
        assert!(over(&mut r, 2).is_none(), "the Trash isn't a target");
    }

    #[test]
    fn a_slow_clipboard_pastes_where_it_was_asked_not_where_you_are_now() {
        let mut r = Rig::new("paste-dest");
        fs::write(r.work().join("a"), "x").unwrap();
        for d in ["there", "here"] {
            fs::create_dir(r.root.join(d)).unwrap();
        }
        let (there, here) = (r.root.join("there"), r.root.join("here"));
        r.open(there.clone());
        r.app.action(Action::Paste);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no read requested") };
        // The user moves on before the other program answers.
        r.open(here.clone());
        let src = r.work().join("a");
        r.app.on_msg(Msg::Clipboard(Some(uri(&src)), clipboard::GNOME.to_string(), asked));
        r.idle();
        assert!(there.join("a").exists());
        assert!(!here.join("a").exists());
    }

    #[test]
    fn a_late_clipboard_answer_doesnt_land_in_another_field() {
        let mut r = Rig::new("paste-field");
        fs::write(r.work().join("a"), "x").unwrap();
        r.open(r.work());
        r.select("a");
        r.ctrl(k::KEY_l);
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no read requested") };
        r.key(k::KEY_Escape, "");
        r.key(k::KEY_F2, "");
        assert!(matches!(r.app.edit, Edit::Rename { .. }));
        r.app.on_msg(Msg::Clipboard(Some(b"junk".to_vec()), clipboard::TEXT.to_string(), asked));
        let Edit::Rename { field, .. } = &r.app.edit else { panic!() };
        assert_eq!(field.text, "a");
    }

    // ---- Screen readers and text fields ----

    fn a11y_edit(r: &mut Rig, id: u64, op: crate::a11y::TextEdit) {
        let edit_gen = r.app.edit_gen;
        r.app.on_msg(Msg::A11y(crate::a11y::Act::EditText(id, edit_gen, op)));
    }

    fn field_text(r: &Rig) -> (String, usize, usize) {
        let f = match &r.app.edit {
            Edit::Path(f) | Edit::Filter(f) | Edit::NewFolder(f) | Edit::Rename { field: f, .. } => f,
            Edit::None => panic!("no field open"),
        };
        (f.text.clone(), f.anchor, f.caret)
    }

    #[test]
    fn a_screen_reader_edits_a_rename_as_typing_would() {
        use crate::a11y::{NAME_FIELD, TextEdit};
        let mut r = Rig::new("a11y-rename");
        fs::write(r.work().join("café.txt"), "x").unwrap();
        r.open(r.work());
        r.select("café.txt");
        r.key(k::KEY_F2, "");
        // Counted in characters: é is two bytes.
        assert_eq!(field_text(&r), ("café.txt".into(), 0, 5), "the stem selected, as for typing");
        a11y_edit(&mut r, NAME_FIELD, TextEdit::Replace(0, 4, "tea\n".into()));
        assert_eq!(field_text(&r), ("tea.txt".into(), 3, 3), "the stem replaced, and no line break in a name");
        a11y_edit(&mut r, NAME_FIELD, TextEdit::Select(4, 7));
        assert_eq!(field_text(&r), ("tea.txt".into(), 4, 7));
        a11y_edit(&mut r, NAME_FIELD, TextEdit::Copy(4, 7));
        assert!(matches!(r.app.cmds.last(), Some(Cmd::SetClipboard(offers)) if offers[0].1 == b"txt"), "copied as Ctrl+C copies");
        a11y_edit(&mut r, NAME_FIELD, TextEdit::Caret(99));
        assert_eq!(field_text(&r), ("tea.txt".into(), 7, 7), "a caret past the end stays at the end");
        // A request about an earlier rename is dropped.
        r.app.on_msg(Msg::A11y(crate::a11y::Act::EditText(NAME_FIELD, r.app.edit_gen - 1, TextEdit::Replace(0, 7, "no".into()))));
        assert_eq!(field_text(&r).0, "tea.txt");
        // A request about a row of another folder is dropped, and leaves the rename alone.
        r.app.on_msg(Msg::A11y(crate::a11y::Act::FocusRow(Arc::new(r.root.clone()), b"work".to_vec())));
        assert_eq!(field_text(&r).0, "tea.txt");
        // Moving to a row ends the rename as clicking there does: it's made.
        let key = r.app.listing.as_ref().unwrap().key(r.app.rows[0]).into_owned();
        r.app.on_msg(Msg::A11y(crate::a11y::Act::FocusRow(Arc::new(r.work()), key)));
        assert!(matches!(r.app.edit, Edit::None));
        r.idle();
        assert!(r.work().join("tea.txt").exists());
    }

    #[test]
    fn a_screen_reader_types_in_the_filter_box() {
        use crate::a11y::{FILTER, PATH_FIELD, TextEdit};
        let mut r = Rig::new("a11y-filter");
        for n in ["apple", "apricot", "banana"] {
            fs::write(r.work().join(n), "x").unwrap();
        }
        r.open(r.work());
        // No box showing: nothing to type in.
        a11y_edit(&mut r, FILTER, TextEdit::Replace(0, 0, "ap".into()));
        assert!(matches!(r.app.edit, Edit::None) && r.app.filter.is_empty());
        r.key(0, "/");
        a11y_edit(&mut r, FILTER, TextEdit::Replace(0, 0, "ap".into()));
        assert_eq!(r.row_names(), ["apple", "apricot"], "the list narrows as it does for typing");
        // Left showing with what it filters by, the box opens again when it's changed.
        r.key(k::KEY_Down, "");
        assert!(matches!(r.app.edit, Edit::None));
        a11y_edit(&mut r, FILTER, TextEdit::Replace(1, 2, "".into()));
        assert_eq!((field_text(&r).0.as_str(), r.row_names().len()), ("a", 3));
        // A path request goes nowhere while the path isn't being typed.
        a11y_edit(&mut r, PATH_FIELD, TextEdit::Replace(0, 1, "/".into()));
        assert_eq!(field_text(&r).0, "a");
        // Moving to the box opens it, as clicking it does.
        r.key(k::KEY_Tab, "");
        r.app.on_msg(Msg::A11y(crate::a11y::Act::Focus(FILTER)));
        assert!(matches!(r.app.edit, Edit::Filter(_)));
    }

    #[test]
    fn a_late_paste_or_request_doesnt_land_in_a_field_opened_since() {
        use crate::a11y::{FILTER, TextEdit};
        let mut r = Rig::new("a11y-late");
        fs::write(r.work().join("a"), "x").unwrap();
        r.open(r.work());
        r.key(0, "/");
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no read requested") };
        let stale = r.app.edit_gen;
        // The box closes and opens again before the answers come.
        r.key(k::KEY_Escape, "");
        r.key(0, "/");
        r.app.on_msg(Msg::Clipboard(Some(b"junk".to_vec()), clipboard::TEXT.to_string(), asked));
        r.app.on_msg(Msg::A11y(crate::a11y::Act::EditText(FILTER, stale, TextEdit::Replace(0, 0, "old".into()))));
        assert_eq!(field_text(&r).0, "");
        a11y_edit(&mut r, FILTER, TextEdit::Replace(0, 0, "new".into()));
        assert_eq!(field_text(&r).0, "new");
    }

    #[test]
    fn the_snapshot_has_the_fields_and_where_their_characters_are() {
        use crate::a11y::{FILTER, FRAME, Focus, Link, NAME_FIELD, PATH_FIELD, Role};
        let mut r = Rig::new("a11y-fields");
        fs::write(r.work().join("notes.txt"), "x").unwrap();
        r.open(r.work());
        let mut link = Link::new();
        let s = link.build(&mut r.app);
        assert!(s.get(PATH_FIELD).is_none() && s.get(FILTER).is_none() && s.get(NAME_FIELD).is_none());

        r.ctrl(k::KEY_f);
        let s = link.build(&mut r.app);
        let n = s.get(FILTER).expect("the search box");
        assert_eq!((n.role, n.name.as_str(), n.description.as_str()), (Role::Entry, "Search", "Search here and below"));
        assert_eq!(s.focus, Focus::Node(FILTER));
        r.ctrl(k::KEY_f);
        let s = link.build(&mut r.app);
        let n = s.get(FILTER).unwrap();
        assert_eq!((n.name.as_str(), n.description.as_str()), ("Filter", "Filter this folder"), "Ctrl+F in the box turns it to a filter");
        r.key(k::KEY_Escape, "");

        r.select("notes.txt");
        r.key(k::KEY_F2, "");
        let s = link.build(&mut r.app);
        let n = s.get(NAME_FIELD).expect("the rename field");
        assert_eq!((n.name.as_str(), n.field.as_ref().unwrap().text.as_str()), ("Rename notes.txt", "notes.txt"));
        assert_eq!(s.focus, Focus::Node(NAME_FIELD));
        assert_eq!(s.get(FRAME).unwrap().children.last(), Some(&NAME_FIELD));
        // Its characters are on its row. Tests have no fonts to measure them with: the e2e
        // check sees them left to right.
        let g = s.geometry(NAME_FIELD).unwrap();
        assert_eq!(g.edges.len(), "notes.txt".len() + 1);
        let row = r.app.layout().list;
        assert!(n.rect.y >= row.y && n.rect.bottom() <= row.y + r.app.layout().row_h + 1, "{:?}", n.rect);
        assert!(g.edges[0].0 >= n.rect.x && g.edges.last().unwrap().1 <= n.rect.right());
        r.key(k::KEY_Escape, "");

        r.ctrl(k::KEY_l);
        let s = link.build(&mut r.app);
        let n = s.get(PATH_FIELD).expect("the typed path");
        assert_eq!(n.field.as_ref().unwrap().text, r.work().to_string_lossy());
        assert_eq!(s.focus, Focus::Node(PATH_FIELD));
        assert_eq!(&s.get(FRAME).unwrap().children[..4], &[crate::a11y::BACK, crate::a11y::FORWARD, crate::a11y::UP, PATH_FIELD]);
    }

    fn type_in(r: &mut Rig, text: &str) {
        for c in text.chars() {
            r.key(0, &c.to_string());
        }
    }

    fn rename_dialog(r: &Rig) -> &RenameMany {
        match &r.app.dialog {
            Some(Dialog::RenameMany(d)) => d,
            _ => panic!("the rename dialog isn't open"),
        }
    }

    #[test]
    fn f2_on_several_items_renames_them_all_and_one_undo_puts_them_back() {
        let mut r = Rig::new("rename-many");
        for (n, body) in [("a.jpg", "1"), ("b.jpg", "2"), ("keep.txt", "3")] {
            fs::write(r.work().join(n), body).unwrap();
        }
        r.open(r.work());
        r.app.input(Input::Key { keysym: k::KEY_a, utf8: "a".into(), mods: Mods { ctrl: true, ..Mods::default() }, repeat: false });
        assert!(r.app.context_items().iter().any(|m| m.label == "Rename" && m.enabled), "offered for several items");
        r.key(k::KEY_F2, "");
        assert!(rename_dialog(&r).find.text.is_empty() && !rename_dialog(&r).can_rename(), "opens with nothing to do yet");
        type_in(&mut r, ".jpg");
        r.key(k::KEY_Tab, "");
        type_in(&mut r, ".jpeg");
        let d = rename_dialog(&r);
        assert_eq!(d.new, [b"a.jpeg".to_vec(), b"b.jpeg".to_vec(), b"keep.txt".to_vec()], "previewed beside the old names");
        assert!(d.summary().0.contains("2 items will be renamed, 1 unchanged"), "{:?}", d.summary());
        r.key(k::KEY_Return, "");
        assert!(r.app.dialog.is_none());
        r.idle();
        assert_eq!(fs::read_to_string(r.work().join("a.jpeg")).unwrap(), "1");
        assert_eq!(fs::read_to_string(r.work().join("b.jpeg")).unwrap(), "2");
        assert_eq!(r.selected_names(), ["a.jpeg", "b.jpeg"], "the renamed items are selected");
        assert_eq!(r.app.undo.len(), 1, "one undo for the lot");
        r.ctrl(k::KEY_z);
        r.idle();
        assert!(r.work().join("a.jpg").exists() && r.work().join("b.jpg").exists() && !r.work().join("a.jpeg").exists());
    }

    #[test]
    fn the_rename_dialog_wont_rename_onto_a_clash_and_says_which() {
        let mut r = Rig::new("rename-many-clash");
        for n in ["a.txt", "b.txt", "c.txt"] {
            fs::write(r.work().join(n), n).unwrap();
        }
        r.open(r.work());
        r.select("a.txt");
        r.app.move_cursor(1, Mods { shift: true, ..Mods::default() });
        r.key(k::KEY_F2, "");
        r.key(k::KEY_Tab, "");
        // Both would be "same.txt".
        type_in(&mut r, "same");
        let (line, problem) = rename_dialog(&r).summary();
        assert!(problem && line.contains("“a.txt” and “b.txt” would both be named “same.txt”"), "{line}");
        r.key(k::KEY_Return, "");
        assert!(r.app.dialog.is_some(), "Enter doesn't rename while names clash");
        // b.txt would take c.txt's name, which isn't being renamed.
        r.key(k::KEY_Tab, "");
        r.key(k::KEY_Tab, "");
        r.key(k::KEY_Tab, "");
        type_in(&mut r, "b");
        r.key(k::KEY_Tab, "");
        r.ctrl(k::KEY_a);
        type_in(&mut r, "c");
        let (line, problem) = rename_dialog(&r).summary();
        assert!(problem && line.contains("“c.txt” is already in this folder"), "{line}");
        // Swapping a and b is fine.
        r.key(k::KEY_Escape, "");
        assert!(r.app.dialog.is_none());
        r.app.start_job(Request::RenameMany { renames: vec![(r.work().join("a.txt"), "b.txt".into()), (r.work().join("b.txt"), "a.txt".into())] });
        r.idle();
        assert_eq!(fs::read_to_string(r.work().join("a.txt")).unwrap(), "b.txt");
        assert_eq!(fs::read_to_string(r.work().join("b.txt")).unwrap(), "a.txt");
        assert_eq!(fs::read_to_string(r.work().join("c.txt")).unwrap(), "c.txt");
    }

    #[test]
    fn pasting_into_the_rename_dialog_updates_the_names() {
        let mut r = Rig::new("rename-many-paste");
        for n in ["x1", "x2"] {
            fs::write(r.work().join(n), "").unwrap();
        }
        r.open(r.work());
        r.app.input(Input::Key { keysym: k::KEY_a, utf8: "a".into(), mods: Mods { ctrl: true, ..Mods::default() }, repeat: false });
        r.key(k::KEY_F2, "");
        r.key(k::KEY_Tab, "");
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no read requested") };
        r.app.on_msg(Msg::Clipboard(Some(b"Trip {n}\nsecond line".to_vec()), clipboard::TEXT.to_string(), asked));
        assert_eq!(rename_dialog(&r).replace.text, "Trip {n}");
        assert_eq!(rename_dialog(&r).new, [b"Trip 1".to_vec(), b"Trip 2".to_vec()]);
    }

    fn composing(r: &Rig, text: &str) -> Input {
        Input::Ime(r.app.typing_id().unwrap_or_default(), Step { composing: Composing::new(text.into(), text.len() as i32, text.len() as i32), ..Step::default() })
    }

    fn committing(r: &Rig, text: &str) -> Input {
        Input::Ime(r.app.typing_id().unwrap_or_default(), Step { commit: text.into(), ..Step::default() })
    }

    fn ime(r: &mut Rig, how: fn(&Rig, &str) -> Input, text: &str) {
        let i = how(r, text);
        r.app.input(i);
    }

    #[test]
    fn a_step_for_a_field_that_lost_the_keyboard_never_reaches_a_password() {
        let mut r = Rig::new("ime-late");
        fs::write(r.work().join("a.txt"), "x").unwrap();
        r.open(r.work());
        r.app.start_filter_here();
        ime(&mut r, composing, "に");
        // Sent while the filter had the keyboard, and read once the prompt has come up.
        let (late, gone) = (committing(&r, "日"), composing(&r, "日"));
        let volume = stick(&r, Some("Stick"), None, true);
        r.app.dialog = Some(Dialog::Unlock { volume, field: Field::new(""), at: 0, error: None, waiting: false });
        r.app.input(late);
        r.app.input(gone);
        assert!(matches!(&r.app.dialog, Some(Dialog::Unlock { field, .. }) if field.text.is_empty()));
        assert!(r.app.composing.is_none(), "what the filter was composing goes too");
        // Nor does a prompt still too new to take keys. Once it takes them, where its caret is
        // was noted when it was drawn.
        r.app.dialog_guard = Some(Instant::now());
        assert!(r.app.typing().is_none());
        r.app.caret_drawn = None;
        paint_all(&mut r);
        r.app.dialog_guard = None;
        assert!(r.app.typing().unwrap().caret.is_some());
    }

    #[test]
    fn a_question_that_comes_up_while_composing_ends_it_for_good() {
        let mut r = Rig::new("ime-question");
        fs::write(r.work().join("a.txt"), "x").unwrap();
        r.open(r.work());
        r.app.start_filter_here();
        ime(&mut r, composing, "に");
        let id = r.app.typing_id();
        let (reply, _answer) = std::sync::mpsc::sync_channel(1);
        r.app.show_conflict(gannet_core::ops::Conflict { job: 2, source: "/a/b.txt".into(), target: "/w/b.txt".into(), both_folders: false, can_replace: true, reply });
        r.app.dialog_guard = None;
        // One key answers it, and the same field has the keyboard again.
        r.app.input(Input::Key { keysym: k::KEY_Return, utf8: String::new(), mods: Mods::default(), repeat: false });
        assert!(r.app.dialog.is_none());
        assert_eq!(r.app.typing_id(), id);
        assert!(r.app.composing.is_none());
        r.app.settle_composing();
        assert!(matches!(&r.app.edit, Edit::Filter(f) if f.text.is_empty()));
    }

    #[test]
    fn every_field_takes_an_input_methods_text() {
        let mut r = Rig::new("ime-fields");
        fs::write(r.work().join("a.txt"), "x").unwrap();
        fs::write(r.work().join("b.txt"), "x").unwrap();
        r.open(r.work());
        let mut ids = Vec::new();
        let mut take = |r: &mut Rig, place: FieldIn| {
            assert_eq!(r.app.typing_in().map(|(p, ..)| p), Some(place));
            ids.push(r.app.typing_id().unwrap());
            ime(r, composing, "に");
            ime(r, committing, "日");
            assert!(r.app.typing_field().unwrap().text.contains('日'), "{place:?}: {:?}", r.app.typing_field());
        };
        r.ctrl(k::KEY_l);
        assert!(matches!(r.app.edit, Edit::Path(_)));
        take(&mut r, FieldIn::Window);
        r.app.field_cancel();
        r.app.action(Action::NewFolder);
        assert!(matches!(r.app.edit, Edit::NewFolder(_)));
        take(&mut r, FieldIn::Window);
        r.app.field_cancel();
        r.ctrl(k::KEY_a);
        r.app.action(Action::Rename);
        take(&mut r, FieldIn::RenameMany);
        r.key(k::KEY_Tab, "");
        take(&mut r, FieldIn::RenameMany);
        let Some(Dialog::RenameMany(d)) = &r.app.dialog else { panic!("still open") };
        assert_eq!((d.find.text.as_str(), d.replace.text.as_str()), ("日", "日"));
        let n = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), n, "each is a field of its own");
    }

    #[test]
    fn an_input_method_composes_beside_the_name_and_commits_into_it() {
        let mut r = Rig::new("ime-rename");
        fs::write(r.work().join("a.txt"), "x").unwrap();
        r.open(r.work());
        assert!(r.app.typing().is_none(), "keys go to the list");
        ime(&mut r, composing, "に");
        assert!(r.app.composing.is_none(), "nowhere to compose");
        r.app.move_cursor(0, Mods::default());
        r.app.action(Action::Rename);
        let id = r.app.typing().expect("the name has the keyboard").id;
        ime(&mut r, composing, "に");
        assert_eq!((r.app.name_field().unwrap().text.as_str(), r.app.composing.as_ref().unwrap().0.text.as_str()), ("a.txt", "に"));
        ime(&mut r, committing, "日");
        assert_eq!(r.app.name_field().unwrap().text, "日.txt", "typed over the stem, which was selected");
        assert!(r.app.composing.is_none());
        assert_eq!(r.app.typing().unwrap().id, id, "the same field, so the input method goes on");
        // Escape closes the field, and what was being composed goes with it.
        ime(&mut r, composing, "に");
        r.app.input(Input::Key { keysym: k::KEY_Escape, utf8: String::new(), mods: Mods::default(), repeat: false });
        assert!(r.app.composing.is_none() && r.app.typing().is_none());
    }

    #[test]
    fn a_click_keeps_what_was_being_composed_and_starts_the_input_method_afresh() {
        let mut r = Rig::new("ime-click");
        fs::write(r.work().join("a.txt"), "x").unwrap();
        r.open(r.work());
        r.app.start_filter_here();
        ime(&mut r, committing, "a");
        let id = r.app.typing().unwrap().id;
        ime(&mut r, composing, "にほん");
        let b = r.app.filter_rect().unwrap();
        r.app.input(Input::Move { x: (b.right() - 12) as f64, y: (b.y + b.h / 2) as f64 });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(r.app.filter, "aにほん");
        assert!(r.app.composing.is_none());
        assert_ne!(r.app.typing().unwrap().id, id);
    }

    #[test]
    fn an_input_method_hears_of_no_field_under_a_menu_or_a_dialog_without_one() {
        let mut r = Rig::new("ime-dialog");
        fs::write(r.work().join("a.txt"), "x").unwrap();
        r.open(r.work());
        r.app.start_filter_here();
        assert!(r.app.typing().is_some());
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 0 });
        assert!(r.app.typing().is_none());
        ime(&mut r, committing, "x");
        assert_eq!(r.app.filter, "", "the dialog has the keyboard");
        let volume = stick(&r, Some("Stick"), None, true);
        r.app.dialog = Some(Dialog::Unlock { volume, field: Field::new(""), at: 0, error: None, waiting: false });
        past_guard(&mut r);
        assert!(r.app.typing().unwrap().secret);
        ime(&mut r, committing, "pass");
        assert!(matches!(&r.app.dialog, Some(Dialog::Unlock { field, .. }) if field.text == "pass"));
        assert_eq!(r.app.filter, "", "and not to the field under it");
    }

    /// Starts a copy that will clash, and waits for its dialog.
    fn clash(r: &mut Rig, src_body: &str) -> (PathBuf, PathBuf) {
        let (src, dst) = (r.root.join("src-a"), r.work().join("src-a"));
        fs::write(&src, src_body).unwrap();
        fs::write(&dst, "old").unwrap();
        r.open(r.work());
        let dest = r.work();
        r.app.on_msg(Msg::Clipboard(Some(uri(&src)), clipboard::GNOME.to_string(), Paste::Files { dest }));
        r.pump_until("conflict shows", |a| a.dialog.is_some());
        (src, dst)
    }

    fn past_guard(r: &mut Rig) {
        r.app.dialog_guard = None;
    }

    #[test]
    fn enter_on_a_conflict_skips_rather_than_overwrites() {
        let mut r = Rig::new("conflict-enter");
        let (_, dst) = clash(&mut r, "new");
        past_guard(&mut r);
        r.key(k::KEY_Return, "\r");
        r.idle();
        assert_eq!(fs::read_to_string(dst).unwrap(), "old");
    }

    #[test]
    fn typing_doesnt_answer_a_conflict_that_just_appeared() {
        let mut r = Rig::new("conflict-guard");
        let (_, _) = clash(&mut r, "new");
        r.key(k::KEY_s, "s");
        assert!(r.app.dialog.is_some(), "a keystroke right as it appears must not answer it");
        past_guard(&mut r);
        r.key(k::KEY_s, "s");
        assert!(r.app.dialog.is_none());
    }

    #[test]
    fn no_letter_overwrites_on_a_conflict() {
        let mut r = Rig::new("conflict-letter");
        let (_, dst) = clash(&mut r, "new");
        past_guard(&mut r);
        r.key(k::KEY_r, "r");
        assert!(r.app.dialog.is_some(), "R must not replace");
        r.key(k::KEY_Left, "");
        r.key(k::KEY_Return, "\r");
        r.idle();
        assert_eq!(fs::read_to_string(dst).unwrap(), "new", "choosing Replace on purpose works");
    }

    /// An archive's question about unpacking far more than its size, as the job sends it.
    fn expands(r: &mut Rig) -> std::sync::mpsc::Receiver<bool> {
        let (reply, answers) = std::sync::mpsc::sync_channel(1);
        r.app.on_msg(Msg::Op(ops::Event::Expands(Expands { job: 1, archive: "/w/bomb.zip".into(), size: 42_000, written: 1_100_000_000, reply })));
        answers
    }

    #[test]
    fn an_archive_unpacking_far_more_than_its_size_asks_and_enter_stops() {
        let mut r = Rig::new("expands-enter");
        let answers = expands(&mut r);
        let d = r.app.dialog.as_ref().expect("asks");
        assert_eq!(App::dialog_buttons(d).iter().map(|b| b.label.clone()).collect::<Vec<_>>(), ["Keep going", "Stop"]);
        assert_eq!(r.app.dialog_text(d), ("This archive unpacks to far more than its size.".to_string(), "Keep going or Stop?\n“bomb.zip” is 42.0 kB, and has unpacked 1.1 GB so far.".to_string()));
        r.key(k::KEY_Return, "\r");
        assert!(r.app.dialog.is_some() && answers.try_recv().is_err(), "a keystroke right as it appears must not answer it");
        past_guard(&mut r);
        r.key(k::KEY_Return, "\r");
        assert_eq!(answers.try_recv(), Ok(false), "Enter stops");
        assert!(r.app.dialog.is_none());
        let answers = expands(&mut r);
        past_guard(&mut r);
        r.key(k::KEY_k, "k");
        assert_eq!(answers.try_recv(), Ok(true), "K keeps going");
        let answers = expands(&mut r);
        past_guard(&mut r);
        r.key(k::KEY_Escape, "");
        assert_eq!(answers.try_recv(), Ok(false), "Escape stops");
    }

    #[test]
    fn an_archives_question_waits_behind_another_and_a_screen_reader_hears_it() {
        use crate::a11y::{Act, DIALOG, DIALOG_BUTTON0, Role};
        let mut r = Rig::new("expands-queued");
        let (reply, clash_answers) = std::sync::mpsc::sync_channel(1);
        r.app.show_conflict(gannet_core::ops::Conflict { job: 2, source: "/a/b.txt".into(), target: "/w/b.txt".into(), both_folders: false, can_replace: true, reply });
        let answers = expands(&mut r);
        assert!(matches!(r.app.dialog, Some(Dialog::Conflict { .. })), "the clash stays until it's answered");
        past_guard(&mut r);
        r.key(k::KEY_s, "s");
        assert!(matches!(clash_answers.try_recv(), Ok(Answer { choice: Choice::Skip, .. })));
        assert!(matches!(r.app.dialog, Some(Dialog::Expands { .. })), "then the archive's question");
        let s = snapshot(&mut r);
        let d = s.get(DIALOG).unwrap();
        assert_eq!((d.role, d.name.as_str(), d.description.as_str()), (Role::Alert, "This archive unpacks to far more than its size.", "Keep going or Stop? “bomb.zip” is 42.0 kB, and has unpacked 1.1 GB so far."));
        assert!(s.modal.and_then(|m| m.asked).is_some(), "guarded as it appears, as a clash is");
        assert_eq!(s.get(DIALOG_BUTTON0).unwrap().name, "Keep going");
        assert_eq!(s.get(DIALOG_BUTTON0 + 1).unwrap().name, "Stop");
        past_guard(&mut r);
        r.app.on_msg(Msg::A11y(Act::Choose(DIALOG_BUTTON0, "Keep going".into())));
        assert_eq!(answers.try_recv(), Ok(true));
        assert!(r.app.dialog.is_none());
    }

    #[test]
    fn entering_an_untouched_rename_leaves_a_bad_name_alone() {
        use std::os::unix::ffi::OsStrExt;
        let mut r = Rig::new("rename-bad");
        let raw = r.work().join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt"));
        fs::write(&raw, "x").unwrap();
        r.open(r.work());
        r.app.move_cursor(0, Mods::default());
        r.key(k::KEY_F2, "");
        r.key(k::KEY_Return, "\r");
        r.idle();
        assert!(raw.exists(), "the original bytes must survive");
    }

    /// Every name `validate_name` refuses, typed or put in the field, with what it says of it,
    /// and a name already in the folder.
    fn refused_names() -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = ["", ".", "..", "a/b", "a\0b", &"x".repeat(256)].iter().map(|n| (n.to_string(), ops::validate_name(n).unwrap_err().to_string())).collect();
        v.push(("taken.txt".into(), "“taken.txt” is already in this folder".into()));
        v
    }

    /// Puts `text` in the rename or new folder field, as typing would.
    fn set_name(r: &mut Rig, text: &str) {
        r.ctrl(k::KEY_a);
        r.key(k::KEY_BackSpace, "");
        // A null can't be typed, so it goes in whole, as a screen reader can put it.
        let f = r.app.name_field_mut().unwrap();
        f.text = text.to_string();
        (f.caret, f.anchor) = (text.len(), text.len());
        r.app.field_edited();
    }

    fn name_rig(tag: &str) -> Rig {
        let mut r = Rig::new(tag);
        fs::write(r.work().join("a.txt"), "a").unwrap();
        fs::write(r.work().join("taken.txt"), "t").unwrap();
        let w = r.work();
        r.open(w);
        r
    }

    #[test]
    fn a_bad_rename_keeps_the_field_open_with_what_was_typed_and_why() {
        let mut r = name_rig("rename-refused");
        for (n, (typed, why)) in refused_names().into_iter().enumerate() {
            r.select("a.txt");
            r.key(k::KEY_F2, "");
            set_name(&mut r, &typed);
            r.key(k::KEY_Return, "\r");
            r.idle();
            let Edit::Rename { field, .. } = &r.app.edit else { panic!("{typed:?} closed the field") };
            assert_eq!((field.text.as_str(), field.error.as_deref()), (typed.as_str(), Some(why.as_str())), "{typed:?}");
            assert_eq!(r.app.name_refused, (n as u64 + 1, why.clone()));
            assert!(r.app.notices.is_empty() && r.app.jobs.is_empty(), "{typed:?} is said under the field, and nothing is started");
            assert_eq!(fs::read_to_string(r.work().join("a.txt")).unwrap(), "a");
            assert_eq!(fs::read_to_string(r.work().join("taken.txt")).unwrap(), "t");
            r.key(k::KEY_Escape, "");
            assert!(matches!(r.app.edit, Edit::None));
        }
    }

    #[test]
    fn a_new_folders_name_gets_a_row_of_its_own_above_the_files() {
        let mut r = name_rig("newfolder-room");
        let l = r.app.layout();
        let x = l.list.x + l.list.w / 2;
        let first = |r: &mut Rig, row: i32| r.app.hit(x, l.list.y + row * l.row_h + l.row_h / 2);
        for end in [k::KEY_Escape, k::KEY_Return] {
            assert_eq!(first(&mut r, 0), Hit::Row(0));
            r.app.action(Action::NewFolder);
            // The field takes the top row, and the first file shows whole below it.
            assert_eq!(r.app.name_field_rect().map(|f| f.y - 1), Some(l.list.y));
            assert_eq!(first(&mut r, 0), Hit::None, "beside the field is no row, and no empty space");
            assert_eq!(first(&mut r, 1), Hit::Row(0));
            let a11y_row = crate::a11y::Rows { area: l.list, row_h: l.row_h, scroll: r.app.scroll, ..Default::default() };
            assert_eq!(a11y_row.rect(0).y, l.list.y + l.row_h, "a screen reader finds the first file where it's drawn");
            set_name(&mut r, if end == k::KEY_Return { "Made" } else { "Dropped" });
            r.key(end, if end == k::KEY_Return { "\r" } else { "" });
            if end == k::KEY_Return {
                // Until the folder is in the list, its name holds the row, and the files stay put.
                assert_eq!(r.app.landing.as_ref().map(|l| l.0.as_str()), Some("Made"));
                assert_eq!(first(&mut r, 1), Hit::Row(0));
            }
            r.idle();
            assert_eq!(r.app.landing, None);
            // The room closes with the field.
            assert!(matches!(r.app.edit, Edit::None));
            assert_eq!(r.app.scroll, 0.0);
            assert_eq!(first(&mut r, 0), Hit::Row(0));
        }
        assert!(r.work().join("Made").is_dir());
    }

    #[test]
    fn a_new_folders_error_sits_over_the_first_file_and_moves_nothing() {
        let mut r = name_rig("newfolder-error-room");
        let l = r.app.layout();
        let x = l.list.x + l.list.w / 2;
        let at = |r: &mut Rig, row: i32| r.app.hit(x, l.list.y + row * l.row_h + l.row_h / 2);
        r.app.action(Action::NewFolder);
        set_name(&mut r, "a.txt");
        r.key(k::KEY_Return, "\r");
        // The field stays on top, and its error sits over the first file's row, as a rename's
        // does over the row below it. The files don't move.
        assert!(r.app.name_field().is_some_and(|f| f.error.is_some()));
        assert_eq!(r.app.name_field_rect().map(|f| f.y - 1), Some(l.list.y));
        assert_eq!(r.app.name_error_rect().map(|e| e.y), Some(l.list.y + l.row_h));
        assert_eq!(at(&mut r, 2), Hit::Row(1));
        // Nor once the name will do.
        r.key(0, "2");
        assert!(r.app.name_field().is_some_and(|f| f.error.is_none()));
        assert_eq!(r.app.name_field_rect().map(|f| f.y - 1), Some(l.list.y));
        assert_eq!(at(&mut r, 1), Hit::Row(0));
        // And Escape takes the room away.
        r.key(0, "/");
        r.key(k::KEY_Return, "\r");
        r.key(k::KEY_Escape, "");
        assert_eq!((r.app.scroll, at(&mut r, 0)), (0.0, Hit::Row(0)));
    }

    #[test]
    fn files_arriving_in_an_empty_folder_leave_the_new_folders_field_on_top() {
        let mut r = Rig::new("newfolder-empty");
        let w = r.work();
        r.open(w.clone());
        let l = r.app.layout();
        r.app.action(Action::NewFolder);
        assert_eq!(r.app.name_field_rect().map(|f| f.y - 1), Some(l.list.y));
        // More than fit, so the list can scroll either side of the field.
        for i in 0..60 {
            fs::write(w.join(format!("arrived {i:02}")), "").unwrap();
        }
        r.app.reload();
        r.pump_until("the files in the list", |a| !a.loading && a.rows.len() == 60);
        assert!(matches!(r.app.edit, Edit::NewFolder(_)));
        assert_eq!(r.app.name_field_rect().map(|f| f.y - 1), Some(l.list.y), "the field still shows, on top");
        let x = l.list.x + l.list.w / 2;
        assert_eq!(r.app.hit(x, l.list.y + l.row_h + l.row_h / 2), Hit::Row(0), "the first file below it");
    }

    #[test]
    fn the_scroll_bar_counts_a_new_folders_row_and_drags_back_to_it() {
        let mut r = Rig::new("newfolder-thumb");
        for i in 0..60 {
            fs::write(r.work().join(format!("f{i:02}")), "").unwrap();
        }
        let w = r.work();
        r.open(w);
        r.app.action(Action::NewFolder);
        let list = r.app.layout().list;
        let (top, h) = r.app.scrollbar_thumb(Pane::List);
        assert_eq!(top, 0, "at the top, with the room showing");
        // Dragging the thumb a little doesn't jump past the room, and back up returns to it.
        let x = (list.right() - r.app.px(4.0)) as f64;
        let y = (list.y + top + h / 2) as f64;
        r.app.input(Input::Move { x, y });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Move { x, y: y + 1.0 });
        assert!(r.app.scroll < 0.0, "a pixel's drag keeps most of the room: {}", r.app.scroll);
        r.app.input(Input::Move { x, y: y - 20.0 });
        assert_eq!(r.app.scroll, r.app.min_scroll_in(Pane::List));
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
    }

    #[test]
    fn a_right_click_that_drops_a_refused_new_folder_name_opens_the_menu_for_the_file_clicked() {
        let mut r = name_rig("newfolder-right-click");
        let l = r.app.layout();
        r.app.action(Action::NewFolder);
        set_name(&mut r, "a/b");
        r.key(k::KEY_Return, "\r");
        assert!(r.app.name_field().is_some_and(|f| f.error.is_some()));
        // The first file's date, beside the error's box, on the row under the field.
        let (x, y) = ((l.list.right() - r.app.px(40.0)) as f64, (l.list.y + l.row_h + l.row_h / 2) as f64);
        r.app.input(Input::Move { x, y });
        r.app.input(Input::Button { button: BTN_RIGHT, pressed: true });
        assert!(matches!(r.app.edit, Edit::None), "the refused name is dropped");
        assert!(r.app.menu.is_some());
        assert_eq!(r.selected_names(), ["a.txt"], "the menu is for the file clicked, though it moved up a row");
        // But it opens at the pointer, and a press there isn't a drag.
        assert_eq!(r.app.menu.as_ref().map(|m| m.y), Some(y as i32));
        r.key(k::KEY_Escape, "");
        r.app.action(Action::NewFolder);
        set_name(&mut r, "a/b");
        r.key(k::KEY_Return, "\r");
        r.app.input(Input::Move { x, y });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Move { x, y: y + 1.0 });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Pressed { .. }) | None), "a pixel's jitter isn't a drag");
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(r.selected_names(), ["a.txt"]);
    }

    #[test]
    fn a_bad_new_folder_name_keeps_the_field_open_with_what_was_typed_and_why() {
        let mut r = name_rig("newfolder-refused");
        for (typed, why) in refused_names() {
            r.app.action(Action::NewFolder);
            set_name(&mut r, &typed);
            r.key(k::KEY_Return, "\r");
            r.idle();
            let Edit::NewFolder(field) = &r.app.edit else { panic!("{typed:?} closed the field") };
            assert_eq!((field.text.as_str(), field.error.as_deref()), (typed.as_str(), Some(why.as_str())), "{typed:?}");
            assert!(r.app.notices.is_empty() && r.app.jobs.is_empty(), "{typed:?}");
            r.key(k::KEY_Escape, "");
        }
        assert_eq!(fs::read_dir(r.work()).unwrap().count(), 2, "nothing was made");
        // A folder's name is taken as a file's is.
        fs::create_dir(r.work().join("Made")).unwrap();
        r.app.action(Action::NewFolder);
        set_name(&mut r, "Made");
        r.key(k::KEY_Return, "\r");
        assert_eq!(r.app.name_field().and_then(|f| f.error.as_deref()), Some("“Made” is already in this folder"));
    }

    #[test]
    fn a_refused_name_is_checked_again_as_it_is_typed_and_goes_once_it_will_do() {
        let mut r = name_rig("rename-retyped");
        r.select("a.txt");
        r.key(k::KEY_F2, "");
        set_name(&mut r, "x/");
        // Not before Enter: a name half typed isn't wrong yet.
        assert_eq!(r.app.name_field().unwrap().error, None);
        r.key(k::KEY_Return, "\r");
        assert_eq!(r.app.name_field().unwrap().error.as_deref(), Some("A name can't contain “/”"));
        r.key(k::KEY_BackSpace, "");
        assert_eq!(r.app.name_field().unwrap().error, None, "fixed, the error goes");
        r.type_text("/y");
        assert_eq!(r.app.name_field().unwrap().error, None, "and doesn't come back until Enter");
        r.key(k::KEY_Return, "\r");
        set_name(&mut r, "taken.txt");
        assert_eq!(r.app.name_field().unwrap().error.as_deref(), Some("“taken.txt” is already in this folder"), "changed as it's typed");
        r.type_text("2");
        r.key(k::KEY_Return, "\r");
        r.idle();
        assert!(matches!(r.app.edit, Edit::None));
        assert_eq!(fs::read_to_string(r.work().join("taken.txt2")).unwrap(), "a");
        // Changing only the case isn't taken: it's the item itself.
        r.select("taken.txt2");
        r.key(k::KEY_F2, "");
        set_name(&mut r, "TAKEN.txt2");
        r.key(k::KEY_Return, "\r");
        r.idle();
        assert!(matches!(r.app.edit, Edit::None) && r.work().join("TAKEN.txt2").exists());
    }

    #[test]
    fn a_click_elsewhere_drops_a_bad_name_and_says_why_but_a_click_on_the_field_keeps_it() {
        let mut r = name_rig("rename-click-away");
        r.select("a.txt");
        r.key(k::KEY_F2, "");
        set_name(&mut r, "taken.txt");
        r.key(k::KEY_Return, "\r");
        // On the field, and on its error, nothing changes.
        for rect in [r.app.name_field_rect().unwrap(), r.app.name_error_rect().unwrap()] {
            r.app.input(Input::Move { x: (rect.x + rect.w / 2) as f64, y: (rect.y + rect.h / 2) as f64 });
            r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
            r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
            assert!(matches!(r.app.edit, Edit::Rename { .. }), "{rect:?}");
        }
        let l = r.app.layout();
        r.app.input(Input::Move { x: (l.list.x + 40) as f64, y: (l.list.bottom() - 10) as f64 });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        r.idle();
        assert!(matches!(r.app.edit, Edit::None));
        assert_eq!(r.app.notices, ["“taken.txt” is already in this folder, so “a.txt” wasn't renamed"]);
        assert_eq!(fs::read_to_string(r.work().join("taken.txt")).unwrap(), "t");
        // A new folder's name too.
        r.app.notices.clear();
        r.app.action(Action::NewFolder);
        set_name(&mut r, "a/b");
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        assert_eq!(r.app.notices, ["A name can't contain “/”, so no folder was made"]);
    }

    #[test]
    fn a_refused_name_is_the_fields_description_and_each_refusal_is_heard() {
        use crate::a11y::NAME_FIELD;
        let mut r = name_rig("rename-refused-a11y");
        r.select("a.txt");
        r.key(k::KEY_F2, "");
        let s = a11y_snapshot(&mut r.app);
        assert_eq!(s.get(NAME_FIELD).unwrap().description, "");
        set_name(&mut r, "a/b");
        r.key(k::KEY_Return, "\r");
        let t = a11y_snapshot(&mut r.app);
        let why = "A name can't contain “/”".to_string();
        assert_eq!(t.get(NAME_FIELD).unwrap().description, why);
        assert_eq!(t.get(NAME_FIELD).unwrap().field.as_ref().unwrap().error.as_ref(), Some(&why));
        assert_eq!(t.news_since(&s), [(why.clone(), true)]);
        // Enter again on the same name says it again.
        r.key(k::KEY_Return, "\r");
        let u = a11y_snapshot(&mut r.app);
        assert_eq!(u.news_since(&t), [(why, true)]);
        // Fixing it clears the description, and that isn't news.
        r.key(k::KEY_BackSpace, "");
        r.key(k::KEY_BackSpace, "");
        let v = a11y_snapshot(&mut r.app);
        assert_eq!(v.get(NAME_FIELD).unwrap().description, "");
        assert!(v.news_since(&u).is_empty());
    }

    #[test]
    fn a_refused_names_error_shows_under_the_field_or_above_it_on_the_last_row() {
        let mut r = Rig::new("rename-error-place");
        for i in 0..60 {
            fs::write(r.work().join(format!("f{i:02}")), "").unwrap();
        }
        let w = r.work();
        r.open(w);
        let list = r.app.layout().list;
        r.app.move_cursor(0, Mods::default());
        r.key(k::KEY_F2, "");
        assert_eq!(r.app.name_error_rect(), None, "no error, nothing shown");
        set_name(&mut r, "f01");
        r.key(k::KEY_Return, "\r");
        let (f, e) = (r.app.name_field_rect().unwrap(), r.app.name_error_rect().unwrap());
        assert!(e.y >= f.bottom() && e.y <= f.bottom() + 2 && (e.x, e.w, e.h) == (list.x, list.w, r.app.layout().row_h), "the row under the field: {f:?} {e:?}");
        // The scroll bar's thumb, drawn over the error's row, can still be taken.
        r.app.input(Input::Move { x: (list.right() - 3) as f64, y: (e.y + e.h / 2) as f64 });
        assert_eq!(r.app.hit(list.right() - 3, e.y + e.h / 2), Hit::Scrollbar(Pane::List), "precondition: the thumb is there");
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        assert!(r.app.drag_scroll.is_some(), "the thumb is taken");
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(matches!(&r.app.edit, Edit::Rename { field, .. } if field.text == "f01" && field.error.is_some()), "and the name being typed stays");
        r.key(k::KEY_Escape, "");
        // The last row that shows whole.
        let last = (list.h / r.app.layout().row_h - 1) as usize;
        r.app.move_cursor(last, Mods::default());
        r.key(k::KEY_F2, "");
        set_name(&mut r, "f01");
        r.key(k::KEY_Return, "\r");
        let (f, e) = (r.app.name_field_rect().unwrap(), r.app.name_error_rect().unwrap());
        assert!(e.bottom() <= f.y && e.bottom() >= f.y - 2 && e.y >= list.y, "the row above the field: {f:?} {e:?} in {list:?}");
    }

    #[test]
    fn a_field_scrolled_out_of_view_doesnt_swallow_clicks_where_it_would_be() {
        let mut r = Rig::new("rename-scrolled-away");
        for i in 0..60 {
            fs::write(r.work().join(format!("f{i:02}")), "").unwrap();
        }
        let w = r.work();
        r.open(w);
        r.app.move_cursor(0, Mods::default());
        r.key(k::KEY_F2, "");
        set_name(&mut r, "f01");
        r.key(k::KEY_Return, "\r");
        let row_h = r.app.layout().row_h;
        r.app.scroll_to(row_h as f64 * 1.5);
        let (f, list) = (r.app.name_field_rect().unwrap(), r.app.layout().list);
        assert!(f.y < list.y && f.bottom() > list.y - row_h, "precondition: the field is just above the list, over the column headings: {f:?} {list:?}");
        r.app.input(Input::Move { x: (f.x + 4) as f64, y: (list.y - 2) as f64 });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(matches!(r.app.edit, Edit::None), "the click reached what's there");
        assert_eq!(r.app.notices, ["“f01” is already in this folder, so “f00” wasn't renamed"]);
        // Scrolled just past the field, its error would show a sliver at the list's top: neither shows.
        r.app.scroll_to(0.0);
        r.app.move_cursor(0, Mods::default());
        r.key(k::KEY_F2, "");
        set_name(&mut r, "f01");
        r.key(k::KEY_Return, "\r");
        r.app.scroll_to(row_h as f64 + 4.0);
        let (f, list) = (r.app.name_field_rect().unwrap(), r.app.layout().list);
        assert!(f.bottom() <= list.y && f.y - 1 + 2 * row_h > list.y, "precondition: the row under the field is partly in view: {f:?} {list:?}");
        assert_eq!(r.app.name_error_rect(), None);
    }

    /// The error under the field is red text and a red icon on the window's colour: WCAG 2.2 AA
    /// asks 4.5:1 of the text, in the built-in themes and every aliasOS theme installed.
    #[test]
    fn a_refused_names_error_is_readable_in_every_theme() {
        use gannet_core::theme::{builtin, luminance, parse_colors};
        let ratio = |a: u32, b: u32| {
            let (x, y) = (luminance(a), luminance(b));
            (x.max(y) + 0.05) / (x.min(y) + 0.05)
        };
        let mut themes = vec![("built-in light".to_string(), builtin(false)), ("built-in dark".to_string(), builtin(true))];
        for e in fs::read_dir("/usr/share/aliasos/themes").into_iter().flatten().flatten() {
            if let Some(c) = fs::read_to_string(e.path().join("colors.toml")).ok().and_then(|t| parse_colors(&t)) {
                themes.push((e.file_name().to_string_lossy().into_owned(), c));
            }
        }
        for (name, c) in themes {
            assert!(ratio(c.danger, c.base) >= 4.5, "{name}: the error is {:.2}:1 on the window", ratio(c.danger, c.base));
        }
    }

    #[test]
    fn a_finishing_paste_selects_only_in_its_own_folder_and_respects_new_selections() {
        let mut r = Rig::new("select");
        fs::write(r.root.join("x"), "1").unwrap();
        fs::write(r.work().join("keep"), "").unwrap();
        let other = r.root.join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("x"), "same name, different file").unwrap();
        // Same folder: the user picks something while the paste runs.
        r.open(r.work());
        let dest = r.work();
        let src = r.root.join("x");
        r.app.on_msg(Msg::Clipboard(Some(uri(&src)), clipboard::GNOME.to_string(), Paste::Files { dest }));
        r.select("keep");
        r.idle();
        assert_eq!(r.selected_names(), ["keep"], "a selection made since must stay");
        // Another folder: a stale wish to select `x` must not apply there.
        r.app.pending_select = vec![b"x".to_vec()];
        r.open(other);
        assert!(r.selected_names().is_empty());
    }

    #[test]
    fn a_cut_only_moves_once() {
        let mut r = Rig::new("cut-once");
        fs::write(r.root.join("a"), "x").unwrap();
        r.open(r.work());
        let dest = r.work();
        let src = r.root.join("a");
        let data = format!("cut\nfile://{}", src.display()).into_bytes();
        r.app.on_msg(Msg::Clipboard(Some(data), clipboard::GNOME.to_string(), Paste::Files { dest }));
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::ClearClipboard)), "the clipboard must not still say cut");
        r.idle();
        assert!(r.work().join("a").exists());
    }

    #[test]
    fn two_quick_pastes_ask_only_once() {
        let mut r = Rig::new("paste-twice");
        r.open(r.work());
        r.ctrl(k::KEY_v);
        r.ctrl(k::KEY_v);
        assert_eq!(r.app.cmds.iter().filter(|c| matches!(c, Cmd::ReadClipboard(_))).count(), 1);
    }

    /// Puts the pointer on a row and presses, with `a` and `b` listed.
    fn press_on_row(r: &mut Rig, row: usize) {
        let l = r.app.layout();
        let y = l.list.y + row as i32 * l.row_h + l.row_h / 2;
        // On the row's icon, where a drag carries the file.
        r.app.input(Input::Move { x: (l.list.x + 20) as f64, y: y as f64 });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
    }

    fn drag_rig(tag: &str) -> Rig {
        let mut r = Rig::new(tag);
        fs::write(r.root.join("work/a"), b"1").unwrap();
        fs::write(r.root.join("work/b"), b"2").unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the files", |a| a.rows.len() == 2);
        r
    }

    #[test]
    fn a_press_survives_messages_and_keys_until_it_becomes_a_drag() {
        let mut r = drag_rig("drag-survive");
        press_on_row(&mut r, 0);
        r.app.input(Input::Mods(Mods { ctrl: true, ..Mods::default() }));
        r.app.input(Input::Mods(Mods::default()));
        r.app.on_msg(Msg::Notice("something finished".into()));
        assert!(matches!(r.app.file_drag, Some(FileDrag::Pressed { .. })));
        r.app.input(Input::Move { x: 540.0, y: 200.0 });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Active(_))));
    }

    #[test]
    fn a_drag_ending_under_a_menu_puts_the_cursor_back() {
        let mut r = drag_rig("drag-cursor");
        press_on_row(&mut r, 0);
        r.app.input(Input::Move { x: 540.0, y: 200.0 });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Active(_))));
        r.app.open_menu(800, 40);
        r.app.cmds.clear();
        r.app.input(Input::Key { keysym: k::KEY_Escape, utf8: String::new(), mods: Mods::default(), repeat: false });
        assert!(r.app.file_drag.is_none());
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::Cursor(Cursor::Default))), "the drag's cursor stayed");
    }

    fn dragging(tag: &str) -> Rig {
        let mut r = drag_rig(tag);
        press_on_row(&mut r, 0);
        r.app.input(Input::Move { x: 540.0, y: 500.0 });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Active(_))));
        r
    }

    fn cursors(r: &App) -> Vec<Cursor> {
        r.cmds.iter().filter_map(|c| if let Cmd::Cursor(c) = c { Some(*c) } else { None }).collect()
    }

    #[test]
    fn a_menu_opening_cancels_a_drag_and_hands_back_the_pointer() {
        let mut r = dragging("drag-menu");
        // Away from the pointer, so nothing's under it.
        r.app.open_menu(800, 40);
        r.app.cmds.clear();
        r.app.on_msg(Msg::Notice("anything".into()));
        assert!(r.app.file_drag.is_none(), "the drag ends as soon as the menu is up");
        assert_eq!(cursors(&r.app), [Cursor::Default]);
        // The menu responds to the pointer now.
        let at = r.app.menu.as_ref().unwrap().at;
        let m = r.app.menu.as_ref().unwrap();
        let rect = r.app.menu_rect(m);
        let target = if at == 1 { 0 } else { 1 };
        let y = rect.y + r.app.px(4.0) + target as i32 * r.app.px(44.0) + r.app.px(22.0);
        r.app.input(Input::Move { x: (rect.x + r.app.px(10.0)) as f64, y: y as f64 });
        assert_eq!(r.app.menu.as_ref().unwrap().at, target);
    }

    #[test]
    fn a_dialog_opening_cancels_a_drag() {
        let mut r = dragging("drag-dialog");
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 0 });
        r.app.on_msg(Msg::Notice("anything".into()));
        assert!(r.app.file_drag.is_none());
    }

    fn drags_started(a: &App) -> usize {
        a.cmds.iter().filter(|c| matches!(c, Cmd::StartDrag { .. })).count()
    }

    #[test]
    fn leaving_the_window_hands_the_drag_to_the_compositor() {
        let mut r = dragging("drag-leave");
        r.app.cmds.clear();
        r.app.input(Input::Leave);
        assert_eq!(drags_started(&r.app), 1);
        assert!(matches!(&r.app.file_drag, Some(FileDrag::Active(d)) if d.wayland));
        // The compositor takes the keyboard during its drags, and that doesn't end this one.
        r.app.input(Input::Focus(false));
        assert!(r.app.file_drag.is_some());
        // Nor does the leave that follows starting it, a second time.
        r.app.input(Input::Leave);
        assert_eq!(drags_started(&r.app), 1);
        r.app.cmds.clear();
        r.app.input(Input::OutDragEnded);
        assert!(r.app.file_drag.is_none());
        assert_eq!(cursors(&r.app), [Cursor::Default]);
        assert!(r.app.jobs.is_empty(), "the other program does the work");
    }

    #[test]
    fn moving_past_the_edge_hands_the_drag_over_once() {
        let mut r = dragging("drag-edge");
        r.app.cmds.clear();
        r.app.input(Input::Move { x: -5.0, y: 200.0 });
        assert_eq!(drags_started(&r.app), 1);
        let Cmd::StartDrag { formats, move_only, .. } = r.app.cmds.iter().find(|c| matches!(c, Cmd::StartDrag { .. })).unwrap() else { unreachable!() };
        assert!(!move_only, "a plain drag offers a copy");
        let list = &formats.iter().find(|(m, _)| *m == clipboard::URI_LIST).unwrap().1;
        assert!(String::from_utf8_lossy(list).contains("/work/a"));
        r.app.input(Input::Move { x: -9.0, y: 200.0 });
        assert_eq!(drags_started(&r.app), 1);
    }

    #[test]
    fn a_drag_out_stops_when_the_folder_changes() {
        let mut r = drag_rig("drag-out-folder");
        fs::create_dir(r.root.join("work/d")).unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the folder", |a| a.rows.len() == 3);
        press_on_row(&mut r, 1);
        r.app.input(Input::Move { x: -5.0, y: 200.0 });
        r.app.input(Input::Leave);
        assert!(matches!(&r.app.file_drag, Some(FileDrag::Active(d)) if d.wayland));
        r.app.cmds.clear();
        r.app.navigate(r.root.join("work/d"), None);
        r.app.input(Input::Mods(Mods::default()));
        assert!(r.app.file_drag.is_none());
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::CancelDrag)), "the compositor would still have it");
    }

    #[test]
    fn coming_back_in_a_wayland_drag_drops_like_any_other_drag() {
        let mut r = drag_rig("drag-back");
        fs::create_dir(r.root.join("work/d")).unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the folder", |a| a.rows.len() == 3);
        press_on_row(&mut r, 1);
        r.app.input(Input::Move { x: -5.0, y: 200.0 });
        r.app.input(Input::Leave);
        let l = r.app.layout();
        r.app.cmds.clear();
        let y = (l.list.y + l.row_h / 2) as f64;
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y, files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::DragMove { x: 540.0, y });
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::AcceptDrop(true))));
        // Until the disks have been looked at, a drop would copy.
        r.pump_until("the disk thread", |a| matches!(&a.file_drag, Some(FileDrag::Active(d)) if d.source.is_some() && d.devices.values().any(|v| v.is_some())));
        r.app.input(Input::DragDrop);
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::FinishDrop)));
        assert!(r.app.file_drag.is_none());
        r.pump_until("the move", |a| a.jobs.is_empty() && a.rows.len() == 2);
        assert!(r.root.join("work/d/a").exists() && !r.root.join("work/a").exists());
        assert!(r.app.incoming.is_none());
    }

    /// A folder of `n` files, which sort in row order.
    fn band_rig(tag: &str, n: usize) -> Rig {
        let mut r = Rig::new(tag);
        for i in 0..n {
            fs::write(r.root.join("work").join(format!("f{i:04}")), b"x").unwrap();
        }
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the rows", |a| a.rows.len() == n && !a.loading);
        r
    }

    fn band_y(r: &Rig, row: usize) -> f64 {
        let l = r.app.layout();
        (l.list.y + row as i32 * l.row_h + l.row_h / 2) as f64 - r.app.scroll
    }

    fn band_x(r: &Rig) -> f64 {
        (r.app.layout().list.right() - 100) as f64
    }

    /// Presses beside the name of a row, or below the rows if there's no such row.
    fn band_press(r: &mut Rig, row: usize) {
        let (x, y) = (band_x(r), band_y(r, row));
        r.app.input(Input::Move { x, y });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
    }

    fn band_to(r: &mut Rig, row: usize) {
        let (x, y) = (band_x(r) - 40.0, band_y(r, row));
        r.app.input(Input::Move { x, y });
    }

    fn selected_rows(a: &App) -> Vec<usize> {
        (0..a.rows.len()).filter(|&i| a.is_selected(a.rows[i])).collect()
    }

    #[test]
    fn a_box_selects_what_it_touches_and_lets_go_of_what_it_leaves() {
        let mut r = band_rig("band", 8);
        band_press(&mut r, 1);
        band_to(&mut r, 3);
        assert_eq!(selected_rows(&r.app), [1, 2, 3]);
        assert_eq!(r.app.sel_count, 3);
        assert!(!r.app.selected_paths().is_empty());
        band_to(&mut r, 2);
        assert_eq!(selected_rows(&r.app), [1, 2]);
        // Back across the start, it works upwards.
        band_to(&mut r, 0);
        assert_eq!(selected_rows(&r.app), [0, 1]);
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(r.app.file_drag.is_none());
        assert_eq!(selected_rows(&r.app), [0, 1]);
        assert_eq!(r.app.sel_count, 2);
    }

    #[test]
    fn a_box_replaces_the_selection_and_escape_puts_it_back() {
        let mut r = band_rig("band-esc", 8);
        r.app.input(Input::Key { keysym: k::KEY_a, utf8: "a".into(), mods: Mods { ctrl: true, ..Mods::default() }, repeat: false });
        assert_eq!(r.app.sel_count, 8);
        // The row pressed is in the selection, and a drag from beside its name still draws a box.
        band_press(&mut r, 2);
        band_to(&mut r, 3);
        assert_eq!(selected_rows(&r.app), [2, 3]);
        r.app.input(Input::Key { keysym: k::KEY_Escape, utf8: String::new(), mods: Mods::default(), repeat: false });
        assert!(r.app.file_drag.is_none());
        assert_eq!(r.app.sel_count, 8, "as it was before the press");
        // The rest of the drag does nothing.
        band_to(&mut r, 5);
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(r.app.sel_count, 8);
    }

    #[test]
    fn a_box_with_ctrl_adds_and_gives_back_rows_it_leaves() {
        let mut r = band_rig("band-ctrl", 8);
        r.app.input(Input::Mods(Mods { ctrl: true, ..Mods::default() }));
        for row in [1, 5] {
            band_press(&mut r, row);
            r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        }
        assert_eq!(selected_rows(&r.app), [1, 5]);
        std::thread::sleep(DOUBLE_CLICK);
        band_press(&mut r, 3);
        band_to(&mut r, 5);
        assert_eq!(selected_rows(&r.app), [1, 3, 4, 5]);
        band_to(&mut r, 4);
        assert_eq!(selected_rows(&r.app), [1, 3, 4, 5], "row 5 was selected before");
        band_to(&mut r, 3);
        assert_eq!(selected_rows(&r.app), [1, 3, 5]);
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(r.app.sel_count, 3);
    }

    #[test]
    fn a_box_from_below_the_rows_touches_nothing_until_it_reaches_one() {
        let mut r = band_rig("band-below", 3);
        r.app.input(Input::Key { keysym: k::KEY_a, utf8: "a".into(), mods: Mods { ctrl: true, ..Mods::default() }, repeat: false });
        band_press(&mut r, 6);
        assert_eq!(r.app.sel_count, 0, "a press there clears, as it always has");
        band_to(&mut r, 5);
        assert_eq!(r.app.sel_count, 0);
        band_to(&mut r, 2);
        assert_eq!(selected_rows(&r.app), [2]);
        band_to(&mut r, 9);
        assert_eq!(r.app.sel_count, 0);
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
    }

    #[test]
    fn a_press_beside_a_name_that_doesnt_move_is_a_click() {
        let mut r = band_rig("band-click", 8);
        r.app.input(Input::Key { keysym: k::KEY_a, utf8: "a".into(), mods: Mods { ctrl: true, ..Mods::default() }, repeat: false });
        band_press(&mut r, 2);
        assert_eq!(r.app.sel_count, 8, "not until the release, as it might have been a drag");
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(selected_rows(&r.app), [2]);
    }

    #[test]
    fn a_small_wobble_beside_a_name_isnt_a_box() {
        let mut r = band_rig("band-wobble", 8);
        band_press(&mut r, 2);
        let (x, y) = (band_x(&r) + 1.0, band_y(&r, 2) + 1.0);
        r.app.input(Input::Move { x, y });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Pressed { .. })));
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(selected_rows(&r.app), [2]);
    }

    #[test]
    fn a_press_on_the_icon_or_name_still_carries_the_file() {
        let mut r = band_rig("band-name", 8);
        press_on_row(&mut r, 2);
        let l = r.app.layout();
        r.app.input(Input::Move { x: (l.list.x + 60) as f64, y: band_y(&r, 4) });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Active(_))));
        r.app.input(Input::Key { keysym: k::KEY_Escape, utf8: String::new(), mods: Mods::default(), repeat: false });
    }

    #[test]
    fn a_box_scrolls_past_the_end_and_keeps_its_start() {
        let mut r = band_rig("band-scroll", 300);
        band_press(&mut r, 2);
        band_to(&mut r, 4);
        let l = r.app.layout();
        r.app.input(Input::Move { x: band_x(&r), y: (l.list.bottom() + 40) as f64 });
        assert!(r.app.next_deadline().is_some(), "it has further to go");
        for _ in 0..60 {
            let due = r.app.next_deadline().unwrap();
            r.app.on_timer(due);
        }
        assert!(r.app.scroll > 0.0);
        let rows = selected_rows(&r.app);
        assert_eq!(rows[0], 2, "the start scrolled off and still counts");
        assert_eq!(rows.len(), rows[rows.len() - 1] - 1, "with nothing skipped");
        assert!(rows.len() > 30);
        // Coming back into the list stops it, so an idle window doesn't keep waking.
        r.app.input(Input::Move { x: band_x(&r), y: (l.list.y + 100) as f64 });
        let (scroll, n) = (r.app.scroll, r.app.sel_count);
        r.app.on_timer(Instant::now() + Duration::from_secs(1));
        assert_eq!((r.app.scroll, r.app.sel_count), (scroll, n));
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(r.app.sel_count, n);
        // Upwards as far as it goes, where the waking stops too.
        std::thread::sleep(DOUBLE_CLICK);
        let row = (r.app.scroll / l.row_h as f64) as usize + 3;
        band_press(&mut r, row);
        band_to(&mut r, row - 1);
        r.app.input(Input::Move { x: band_x(&r), y: (l.list.y - 40) as f64 });
        let mut ticks = 0;
        while let Some(due) = r.app.next_deadline() {
            r.app.on_timer(due);
            ticks += 1;
            assert!(ticks < 2000, "it never stopped");
        }
        assert_eq!(r.app.scroll, 0.0);
        assert_eq!(selected_rows(&r.app)[0], 0);
    }

    #[test]
    fn a_wheel_during_a_box_keeps_the_selection_up_to_date() {
        let mut r = band_rig("band-wheel", 300);
        band_press(&mut r, 2);
        band_to(&mut r, 4);
        r.app.input(Input::Scroll { lines: 20.0, pixels: 0.0 });
        assert!(r.app.scroll > 0.0);
        let rows = selected_rows(&r.app);
        assert_eq!(rows[0], 2);
        assert!(rows.len() > 10, "{}", rows.len());
    }

    #[test]
    fn a_reload_or_a_dialog_ends_a_box_and_keeps_what_it_selected() {
        let mut r = band_rig("band-reload", 8);
        band_press(&mut r, 1);
        band_to(&mut r, 3);
        fs::write(r.root.join("work/new"), b"x").unwrap();
        r.app.reload();
        r.pump_until("the new row", |a| a.rows.len() == 9 && !a.loading);
        assert!(r.app.file_drag.is_none());
        assert_eq!(r.app.sel_count, 3);
        band_press(&mut r, 5);
        band_to(&mut r, 6);
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 0 });
        r.app.input(Input::Mods(Mods::default()));
        assert!(r.app.file_drag.is_none());
        assert_eq!(r.app.sel_count, 2);
    }

    #[test]
    fn new_rows_arriving_end_a_box_rather_than_leave_it_on_rows_that_have_gone() {
        let mut r = band_rig("band-derived", 8);
        band_press(&mut r, 3);
        band_to(&mut r, 7);
        let fewer: Vec<u32> = r.app.rows[..2].to_vec();
        r.app.apply_rows(fewer);
        assert!(r.app.file_drag.is_none());
        // It would have looked up rows 3 to 7, which aren't there now.
        band_to(&mut r, 1);
        assert!(r.app.file_drag.is_none());
    }

    #[test]
    fn the_same_rows_arriving_leave_a_box_alone() {
        let mut r = band_rig("band-same", 8);
        band_press(&mut r, 3);
        band_to(&mut r, 5);
        let same = r.app.rows.clone();
        r.app.apply_rows(same);
        band_to(&mut r, 6);
        assert_eq!(selected_rows(&r.app), [3, 4, 5, 6]);
    }

    #[test]
    fn a_folder_that_fails_to_load_ends_a_box() {
        let mut r = band_rig("band-failed", 8);
        band_press(&mut r, 3);
        band_to(&mut r, 7);
        let generation = r.app.load_gen;
        let dir = r.root.join("work");
        r.app.on_msg(Msg::Load(LoadEvent::Failed { generation, dir, error: "gone".into(), gone: None }));
        assert!(r.app.file_drag.is_none());
        assert!(r.app.rows.is_empty());
        band_to(&mut r, 1);
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
    }

    #[test]
    fn a_press_beside_a_name_doesnt_become_a_box_once_the_rows_change() {
        let mut r = band_rig("band-stale", 8);
        r.app.input(Input::Mods(Mods { ctrl: true, ..Mods::default() }));
        band_press(&mut r, 3);
        // Reordered, with the pressed row where it was, so it still looks current.
        let mut moved = r.app.rows.clone();
        moved.swap(0, 1);
        r.app.apply_rows(moved);
        assert!(r.app.file_drag.is_none());
        let n = r.app.sel_count;
        band_to(&mut r, 6);
        assert!(r.app.file_drag.is_none());
        assert_eq!(r.app.sel_count, n);
    }

    #[test]
    fn going_to_another_folder_ends_a_box() {
        let mut r = band_rig("band-go", 8);
        band_press(&mut r, 3);
        band_to(&mut r, 7);
        let dir = r.root.clone();
        r.app.navigate(dir, None);
        assert!(r.app.file_drag.is_none());
        band_to(&mut r, 1);
        assert!(r.app.file_drag.is_none());
    }

    #[test]
    fn a_box_starts_on_the_row_pressed_even_if_the_list_scrolled_before_it_moved() {
        let mut r = band_rig("band-wheel-first", 300);
        band_press(&mut r, 5);
        r.app.input(Input::Scroll { lines: 1.0, pixels: 0.0 });
        assert!(r.app.scroll > 0.0);
        band_to(&mut r, 10);
        assert_eq!(selected_rows(&r.app), [5, 6, 7, 8, 9, 10]);
    }

    #[test]
    fn a_box_touching_nothing_again_doesnt_leave_a_cursor_behind() {
        let mut r = band_rig("band-cursor", 3);
        band_press(&mut r, 6);
        band_to(&mut r, 2);
        assert_eq!(r.app.cursor, 2);
        assert!(r.app.cursor_shown);
        band_to(&mut r, 6);
        assert_eq!(r.app.sel_count, 0);
        assert!(!r.app.cursor_shown);
    }

    #[test]
    fn a_drag_arriving_ends_a_box_and_its_scrolling() {
        let mut r = band_rig("band-incoming", 300);
        band_press(&mut r, 2);
        band_to(&mut r, 4);
        let l = r.app.layout();
        r.app.input(Input::Move { x: band_x(&r), y: (l.list.bottom() + 40) as f64 });
        assert!(r.app.next_deadline().is_some());
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: 200.0, files: true, can_copy: true, can_move: true, marker: None });
        assert!(r.app.file_drag.is_none());
        assert_eq!(r.app.next_deadline(), None);
        r.app.input(Input::DragLeave);
        // The same goes for a press that hasn't become anything yet.
        band_press(&mut r, 2);
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: 200.0, files: true, can_copy: true, can_move: true, marker: None });
        assert!(r.app.file_drag.is_none());
    }

    #[test]
    fn a_box_paints_only_while_it_lasts() {
        let mut r = band_rig("band-rect", 8);
        band_press(&mut r, 1);
        band_to(&mut r, 3);
        let Some(FileDrag::Band(b)) = &r.app.file_drag else { panic!("no box") };
        let (rect, l) = (b.rect, r.app.layout());
        assert!(!rect.is_empty() && l.list.intersect(rect) == rect, "{rect:?}");
        // Past the end of the window, it stays in the list.
        r.app.input(Input::Move { x: -50.0, y: -50.0 });
        let Some(FileDrag::Band(b)) = &r.app.file_drag else { panic!("no box") };
        let last = b.rect;
        assert!(l.list.intersect(last) == last, "{last:?}");
        r.app.dirty = Rect::default();
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(r.app.dirty.intersects(last), "the box gets painted over");
    }

    fn dropped(r: &Rig, names: &[&str], can_copy: bool, can_move: bool) -> Dropped {
        Dropped { paths: names.iter().map(|n| r.root.join(n)).collect(), dest: r.root.join("work"), trash: false, can_copy, can_move, decided: None, all_local: true, saved: None, link: false, pin: None }
    }

    #[test]
    fn a_picture_from_a_browser_is_shown_saved_and_a_link_is_named() {
        let mut r = Rig::new("drop-picture");
        r.open(r.work());
        let saved = r.work().join("columns.png");
        fs::write(&saved, b"png").unwrap();
        let base = Dropped { paths: Vec::new(), dest: r.work(), trash: false, can_copy: true, can_move: false, decided: None, all_local: false, saved: Some(Ok(saved)), link: false, pin: None };
        r.app.cmds.clear();
        r.app.on_msg(Msg::Dropped(base.clone()));
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::FinishDrop)), "the browser hears it was taken");
        r.pump_until("the new file", |a| !a.loading);
        assert_eq!(r.selected_names(), ["columns.png"], "and it's selected");
        // A program that only offered a move isn't told the drop finished, so it keeps its side.
        r.app.cmds.clear();
        r.app.on_msg(Msg::Dropped(Dropped { can_copy: false, can_move: true, ..base.clone() }));
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::AbandonDrop)) && !r.app.cmds.iter().any(|c| matches!(c, Cmd::FinishDrop)), "abandoned, not finished");
        r.app.on_msg(Msg::Dropped(Dropped { saved: Some(Err("no space left on device".into())), ..base.clone() }));
        assert_eq!(r.app.notices.last().map(String::as_str), Some("Couldn't save the picture: no space left on device"));
        r.app.on_msg(Msg::Dropped(Dropped { saved: None, link: true, ..base.clone() }));
        assert_eq!(r.app.notices.last().map(String::as_str), Some("That drag held a link, not a file"));
        r.app.on_msg(Msg::Dropped(Dropped { saved: None, link: false, ..base }));
        assert_eq!(r.app.notices.last().map(String::as_str), Some("Couldn't get any files from that drag"));
    }

    fn outside_files(r: &Rig) {
        fs::create_dir_all(r.root.join("outside")).unwrap();
        fs::write(r.root.join("outside/x"), b"x").unwrap();
    }

    fn answered(a: &App) -> (bool, bool) {
        (a.cmds.iter().any(|c| matches!(c, Cmd::FinishDrop)), a.cmds.iter().any(|c| matches!(c, Cmd::AbandonDrop)))
    }

    /// Hovering a drag from another Gannet window, with the folder's device known.
    fn marked_drag(tag: &str, marker: clipboard::DragMarker, device: Option<u64>) -> Rig {
        let mut r = drag_rig(tag);
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: 500.0, files: true, can_copy: true, can_move: false, marker: Some(marker) });
        r.app.input(Input::DragMove { x: 540.0, y: 500.0 });
        let i = r.app.incoming.as_ref().unwrap();
        assert!(i.devices.contains_key(&r.root.join("work")), "it asked about this folder");
        let (drag, path) = (i.id, r.root.join("work"));
        r.app.on_msg(Msg::DragDevice { drag, path, device });
        r
    }

    #[test]
    fn the_trash_doesnt_light_up_for_a_picture_from_a_browser() {
        let mut r = Rig::new("drop-picture-trash");
        r.open(r.work());
        let trash = r.root.join("data/Trash/files");
        fs::create_dir_all(&trash).unwrap();
        r.app.places = vec![Place { label: "Home".into(), path: r.work(), kind: PlaceKind::Home, volume: None }, Place { label: "Trash".into(), path: trash, kind: PlaceKind::Trash, volume: None }];
        let (x, y) = ((r.app.layout().sidebar.x + r.app.px(40.0)) as f64, (r.app.place_top(1) + r.app.px(15.0)) as f64);
        let over_trash = |r: &mut Rig, picture: bool| {
            r.app.dirty = Rect::default();
            r.app.input(Input::DragEnter { picture, x, y, files: true, can_copy: true, can_move: true, marker: None });
            assert_eq!(r.app.trash_unavailable(), picture, "the Trash is dimmed only when it can't be used");
            assert_eq!(r.app.dirty.contains(r.app.layout().sidebar.x, r.app.place_top(1)), picture, "repainted when that changes");
            r.app.input(Input::DragMove { x, y });
            let target = r.app.incoming.as_ref().unwrap().target.as_ref().map(|t| t.trash);
            r.app.dirty = Rect::default();
            r.app.input(Input::DragLeave);
            assert!(!r.app.trash_unavailable(), "back to normal when it leaves");
            assert!(!picture || r.app.dirty.contains(r.app.layout().sidebar.x, r.app.place_top(1)), "and repainted, as it was dimmed");
            target
        };
        assert_eq!(over_trash(&mut r, false), Some(true), "files can go to the Trash");
        // From another Gannet window, Ctrl asks for a copy, which can't go to the Trash: holding
        // it dims the Trash at once, not only when the drag next comes or goes.
        r.app.has_keyboard = true;
        // Over the list, so the Trash's row isn't repainted for being under the pointer.
        let (lx, ly) = (540.0, 500.0);
        r.app.input(Input::DragEnter { picture: false, x: lx, y: ly, files: true, can_copy: true, can_move: true, marker: Some(marker(true, false, false)) });
        r.app.input(Input::DragMove { x: lx, y: ly });
        assert!(!r.app.trash_unavailable());
        r.app.dirty = Rect::default();
        r.app.input(Input::Mods(Mods { ctrl: true, ..Mods::default() }));
        assert!(r.app.trash_unavailable() && r.app.dirty.contains(r.app.layout().sidebar.x, r.app.place_top(1)), "dimmed and repainted for Ctrl");
        r.app.input(Input::Mods(Mods::default()));
        // Losing focus goes back to the keys the drag set out with, here Ctrl.
        let mut ctrl_marker = marker(true, true, false);
        ctrl_marker.device = 0;
        r.app.input(Input::DragLeave);
        r.app.input(Input::DragEnter { picture: false, x: lx, y: ly, files: true, can_copy: true, can_move: true, marker: Some(ctrl_marker) });
        r.app.input(Input::DragMove { x: lx, y: ly });
        assert!(!r.app.trash_unavailable(), "with the keyboard and no Ctrl held, it can");
        r.app.dirty = Rect::default();
        r.app.input(Input::Focus(false));
        assert!(r.app.trash_unavailable() && r.app.dirty.contains(r.app.layout().sidebar.x, r.app.place_top(1)), "dimmed and repainted when focus goes");
        r.app.input(Input::DragLeave);
        assert_eq!(over_trash(&mut r, true), None, "a picture can't, so nothing lights up");
    }

    fn incoming_verb(r: &Rig) -> DropAction {
        let i = r.app.incoming.as_ref().unwrap();
        r.app.incoming_action(i, i.target.as_ref().unwrap())
    }

    fn marker(can_delete: bool, ctrl: bool, shift: bool) -> clipboard::DragMarker {
        clipboard::DragMarker { device: 7, can_delete, ctrl, shift }
    }

    #[test]
    fn a_drag_from_another_gannet_window_follows_the_rule_inside_a_window() {
        for (tag, m, device, want) in [
            ("mark-same", marker(true, false, false), Some(7), DropAction::Move),
            ("mark-other", marker(true, false, false), Some(8), DropAction::Copy),
            ("mark-unknown", marker(true, false, false), None, DropAction::Copy),
            ("mark-undeletable", marker(false, false, false), Some(7), DropAction::Copy),
            ("mark-ctrl", marker(true, true, false), Some(7), DropAction::Copy),
            ("mark-shift", marker(true, false, true), Some(8), DropAction::Move),
            ("mark-both", marker(true, true, true), Some(7), DropAction::Link),
        ] {
            let r = marked_drag(tag, m, device);
            assert_eq!(incoming_verb(&r), want, "{tag}");
        }
    }

    /// A rig whose first row is a folder, and the middle of that row.
    fn rig_with_a_folder(tag: &str) -> (Rig, f64) {
        let mut r = drag_rig(tag);
        fs::create_dir(r.root.join("work/d")).unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the folder", |a| a.rows.len() == 3);
        let l = r.app.layout();
        (r, (l.list.y + l.row_h / 2) as f64)
    }

    #[test]
    fn a_drags_first_position_isnt_believed() {
        // Hyprland says the middle of the window, here a folder's row, before the real position.
        let (mut r, on_folder) = rig_with_a_folder("in-first-pos");
        r.app.cmds.clear();
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: on_folder, files: true, can_copy: true, can_move: true, marker: None });
        let i = r.app.incoming.as_ref().unwrap();
        assert!(i.label.is_empty(), "no label yet");
        assert_eq!(i.target.as_ref().unwrap().hit, Hit::None, "nothing lights up");
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::AcceptDrop(true))), "a drop right away still works");
        r.app.input(Input::DragMove { x: 540.0, y: 500.0 });
        let i = r.app.incoming.as_ref().unwrap();
        assert_eq!(i.target.as_ref().unwrap().hit, Hit::ListEmpty);
        assert!(!i.label.is_empty());
        assert!((i.label.y - 500).abs() < r.app.px(100.0), "the label is by the pointer: {:?}", i.label);
    }

    #[test]
    fn a_drop_before_any_motion_goes_to_the_folder_showing() {
        let (mut r, on_folder) = rig_with_a_folder("in-first-drop");
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: on_folder, files: true, can_copy: true, can_move: true, marker: None });
        r.app.cmds.clear();
        r.app.input(Input::DragDrop);
        let want = r.root.join("work");
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadDrop { dest, trash: false, .. } if *dest == want)));
    }

    #[test]
    fn a_drag_coming_back_waits_for_its_first_motion() {
        let (mut r, on_folder) = rig_with_a_folder("in-first-back");
        press_on_row(&mut r, 1);
        r.app.input(Input::Move { x: -5.0, y: 200.0 });
        r.app.input(Input::Leave);
        r.app.cmds.clear();
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: on_folder, files: true, can_copy: true, can_move: true, marker: None });
        let Some(FileDrag::Active(d)) = &r.app.file_drag else { panic!("no drag") };
        assert!(d.target.is_none() && d.label.is_empty(), "nothing lights up");
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::AcceptDrop(true))));
        r.app.input(Input::DragMove { x: 540.0, y: on_folder });
        let Some(FileDrag::Active(d)) = &r.app.file_drag else { panic!("no drag") };
        assert!(d.target.is_some() && !d.label.is_empty());
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::AcceptDrop(true))));
    }

    #[test]
    fn a_drag_landing_back_before_any_motion_does_nothing() {
        let (mut r, on_folder) = rig_with_a_folder("in-first-back-drop");
        press_on_row(&mut r, 1);
        r.app.input(Input::Move { x: -5.0, y: 200.0 });
        r.app.input(Input::Leave);
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: on_folder, files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::OutDragDropped);
        assert!(r.app.file_drag.is_some(), "the drop is on its way");
        r.app.cmds.clear();
        r.app.input(Input::DragDrop);
        assert!(r.app.file_drag.is_none() && r.app.jobs.is_empty());
        assert_eq!(answered(&r.app), (false, true));
        assert_eq!(r.app.hover, Hit::None, "nothing under that first position lights up");
        assert!(r.root.join("work/a").exists() && !r.root.join("work/d/a").exists());
    }

    #[test]
    fn leaving_and_coming_back_needs_a_new_motion() {
        let (mut r, on_folder) = rig_with_a_folder("in-first-back-again");
        press_on_row(&mut r, 1);
        r.app.input(Input::Move { x: -5.0, y: 200.0 });
        r.app.input(Input::Leave);
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: 500.0, files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::DragMove { x: 540.0, y: 500.0 });
        r.app.input(Input::DragLeave);
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: on_folder, files: true, can_copy: true, can_move: true, marker: None });
        let Some(FileDrag::Active(d)) = &r.app.file_drag else { panic!("no drag") };
        assert!(d.inside && !d.moved_inside && d.target.is_none() && d.label.is_empty());
    }

    #[test]
    fn a_marked_drag_uses_live_keys_only_with_the_keyboard() {
        let mut r = marked_drag("mark-keys", marker(true, true, false), Some(7));
        assert_eq!(incoming_verb(&r), DropAction::Copy, "without the keyboard, the keys at the lift count");
        r.app.input(Input::Focus(true));
        assert_eq!(incoming_verb(&r), DropAction::Move, "with it, what's held now counts: nothing");
        r.app.input(Input::Mods(Mods { ctrl: true, ..Mods::default() }));
        assert_eq!(incoming_verb(&r), DropAction::Copy);
        r.app.input(Input::Mods(Mods { ctrl: true, shift: true, ..Mods::default() }));
        assert_eq!(incoming_verb(&r), DropAction::Link);
        r.app.input(Input::Focus(false));
        assert_eq!(incoming_verb(&r), DropAction::Copy, "losing it goes back to the lift");
    }

    #[test]
    fn the_label_says_what_a_marked_drag_does() {
        let label = |r: &Rig| {
            let i = r.app.incoming.as_ref().unwrap();
            r.app.incoming_label(i, i.target.as_ref().unwrap())
        };
        assert_eq!(label(&marked_drag("mark-label-move", marker(true, false, false), Some(7))), "Move to work");
        assert_eq!(label(&marked_drag("mark-label-copy", marker(true, false, false), Some(8))), "Copy to work");
        assert_eq!(label(&marked_drag("mark-label-link", marker(true, true, true), Some(7))), "Link in work");
    }

    #[test]
    fn the_verb_of_a_marked_drag_reaches_the_drop() {
        let mut r = marked_drag("mark-drop", marker(true, false, false), Some(7));
        r.app.cmds.clear();
        r.app.input(Input::DragDrop);
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadDrop { decided: Some(DropAction::Move), .. })));
    }

    #[test]
    fn a_marked_move_moves_though_the_offer_only_says_copy() {
        let mut r = drag_rig("mark-move");
        outside_files(&r);
        let mut d = dropped(&r, &["outside/x"], true, false);
        d.decided = Some(DropAction::Move);
        r.app.on_msg(Msg::Dropped(d));
        r.pump_until("the move", |a| a.jobs.is_empty() && a.rows.len() == 3);
        assert!(r.root.join("work/x").exists() && !r.root.join("outside/x").exists());
        assert_eq!(answered(&r.app), (true, false));
    }

    #[test]
    fn a_marked_link_links() {
        let mut r = drag_rig("mark-link");
        outside_files(&r);
        let mut d = dropped(&r, &["outside/x"], true, false);
        d.decided = Some(DropAction::Link);
        r.app.on_msg(Msg::Dropped(d));
        r.pump_until("the link", |a| a.jobs.is_empty() && a.rows.len() == 3);
        assert!(fs::symlink_metadata(r.root.join("work/x")).unwrap().file_type().is_symlink());
        assert!(r.root.join("outside/x").exists());
    }

    #[test]
    fn another_app_cant_cause_a_move_by_allowing_both() {
        let mut r = drag_rig("mark-foreign");
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: 500.0, files: true, can_copy: true, can_move: true, marker: None });
        assert_eq!(incoming_verb(&r), DropAction::Copy);
        r.app.cmds.clear();
        r.app.input(Input::DragDrop);
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadDrop { decided: None, .. })));
    }

    #[test]
    fn a_drag_out_carries_the_marker_once_its_folder_has_answered() {
        let started = |tag: &str, facts: Option<(u64, bool)>, mods: Mods| {
            let mut r = dragging(tag);
            let Some(FileDrag::Active(d)) = &mut r.app.file_drag else { panic!("no drag") };
            d.source = facts;
            r.app.input(Input::Mods(mods));
            r.app.cmds.clear();
            r.app.input(Input::Leave);
            r.app.cmds.iter().find_map(|c| if let Cmd::StartDrag { marker, .. } = c { Some(*marker) } else { None }).unwrap()
        };
        assert_eq!(started("out-mark", Some((7, true)), Mods::default()), Some(marker(true, false, false)));
        assert_eq!(started("out-mark-keys", Some((7, false)), Mods { ctrl: true, shift: true, ..Mods::default() }), Some(marker(false, true, true)));
        assert_eq!(started("out-mark-none", None, Mods::default()), None, "it just copies");
    }

    #[test]
    fn a_drop_from_another_app_copies_when_it_allows_that() {
        let mut r = drag_rig("in-copy");
        outside_files(&r);
        r.app.on_msg(Msg::Dropped(dropped(&r, &["outside/x"], true, true)));
        assert_eq!(answered(&r.app), (true, false), "at once, as some compositors hold the pointer until then");
        r.pump_until("the copy", |a| a.jobs.is_empty() && a.rows.len() == 3);
        assert!(r.root.join("work/x").exists() && r.root.join("outside/x").exists(), "the original stays");
    }

    #[test]
    fn a_question_about_a_copied_drop_doesnt_hold_the_drop_open() {
        let mut r = drag_rig("in-question");
        outside_files(&r);
        fs::write(r.root.join("work/x"), b"already").unwrap();
        r.app.on_msg(Msg::Dropped(dropped(&r, &["outside/x"], true, true)));
        r.pump_until("the question", |a| a.dialog.is_some());
        assert_eq!(answered(&r.app), (true, false), "or the question couldn't be clicked");
    }

    #[test]
    fn a_marked_drop_doesnt_hold_the_drop_open_even_for_a_move() {
        let mut r = drag_rig("in-marked-question");
        outside_files(&r);
        fs::write(r.root.join("work/x"), b"already").unwrap();
        let mut d = dropped(&r, &["outside/x"], false, true);
        d.decided = Some(DropAction::Move);
        r.app.on_msg(Msg::Dropped(d));
        r.pump_until("the question", |a| a.dialog.is_some());
        assert_eq!(answered(&r.app), (true, false), "another Gannet window deletes nothing on hearing it");
    }

    #[test]
    fn a_move_only_source_waits_until_the_files_have_arrived() {
        let mut r = drag_rig("in-move-waits");
        outside_files(&r);
        r.app.on_msg(Msg::Dropped(dropped(&r, &["outside/x"], false, true)));
        assert_eq!(answered(&r.app), (false, false), "it may delete its files on hearing it");
        r.pump_until("the move", |a| a.jobs.is_empty());
        assert_eq!(answered(&r.app), (true, false));
    }

    #[test]
    fn another_apps_label_clears_its_picture() {
        let mut r = drag_rig("in-label");
        let l = r.app.layout();
        let y = l.list.y + l.row_h / 2;
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: y as f64, files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::DragMove { x: 540.0, y: y as f64 });
        let label = r.app.incoming.as_ref().unwrap().label;
        assert!(label.y >= y + 64, "Nautilus draws 64 pixels down from the pointer: {} from {y}", label.y);
        // With no room below, it goes above the pointer instead of being pushed under the picture.
        let y = r.app.h - 10;
        r.app.input(Input::DragMove { x: 540.0, y: y as f64 });
        let label = r.app.incoming.as_ref().unwrap().label;
        assert!(label.bottom() <= y, "{} from {y}", label.bottom());
    }

    #[test]
    fn an_app_that_only_offers_a_move_gets_a_move() {
        let mut r = drag_rig("in-move");
        outside_files(&r);
        r.app.on_msg(Msg::Dropped(dropped(&r, &["outside/x"], false, true)));
        r.pump_until("the move", |a| a.jobs.is_empty() && a.rows.len() == 3);
        assert!(r.root.join("work/x").exists() && !r.root.join("outside/x").exists());
        assert_eq!(answered(&r.app), (true, false));
    }

    #[test]
    fn a_failed_drop_doesnt_tell_the_other_app_it_worked() {
        let mut r = drag_rig("in-failed");
        r.app.on_msg(Msg::Dropped(dropped(&r, &["outside/missing"], false, true)));
        r.pump_until("the job", |a| a.jobs.is_empty());
        assert_eq!(answered(&r.app), (false, true), "so it keeps its files");
    }

    #[test]
    fn a_source_offering_neither_gets_a_copy_not_a_move() {
        let mut r = drag_rig("in-neither");
        outside_files(&r);
        r.app.on_msg(Msg::Dropped(dropped(&r, &["outside/x"], false, false)));
        r.pump_until("the copy", |a| a.jobs.is_empty() && a.rows.len() == 3);
        assert!(r.root.join("outside/x").exists());
    }

    #[test]
    fn a_skipped_item_isnt_reported_as_arrived() {
        let mut r = drag_rig("in-skip");
        outside_files(&r);
        fs::write(r.root.join("work/x"), b"already").unwrap();
        r.app.on_msg(Msg::Dropped(dropped(&r, &["outside/x"], false, true)));
        r.pump_until("the question", |a| a.dialog.is_some());
        std::thread::sleep(DIALOG_GUARD + Duration::from_millis(50));
        r.app.input(Input::Key { keysym: k::KEY_s, utf8: "s".into(), mods: Mods::default(), repeat: false });
        r.pump_until("the job", |a| a.jobs.is_empty());
        assert_eq!(answered(&r.app), (false, true), "so a move-only source keeps its file");
        assert!(r.root.join("outside/x").exists());
        assert_eq!(fs::read(r.root.join("work/x")).unwrap(), b"already");
    }

    #[test]
    fn a_partly_remote_list_isnt_reported_as_arrived() {
        let mut r = drag_rig("in-remote");
        outside_files(&r);
        for (can_copy, can_move) in [(false, true), (true, true)] {
            let mut d = dropped(&r, &["outside/x"], can_copy, can_move);
            d.all_local = false;
            r.app.cmds.clear();
            r.app.on_msg(Msg::Dropped(d));
            r.pump_until("the job", |a| a.jobs.is_empty());
            assert_eq!(answered(&r.app), (false, true), "so the source keeps the remote entry");
            let _ = fs::remove_file(r.root.join("work/x"));
            r.pump_until("the folder", |a| a.rows.len() == 2);
        }
    }

    #[test]
    fn a_drop_while_another_is_handled_is_refused() {
        let mut r = drag_rig("in-busy");
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: 500.0, files: true, can_copy: true, can_move: true, marker: None });
        assert!(r.app.incoming.is_some());
        r.app.input(Input::DragDropBusy);
        assert!(r.app.incoming.is_none() && r.app.jobs.is_empty());
        assert!(r.app.notices.iter().any(|n| n.contains("still being dealt")));
    }

    #[test]
    fn leaving_from_over_a_button_doesnt_leave_its_cursor_behind() {
        let mut r = drag_rig("out-header");
        press_on_row(&mut r, 0);
        let l = r.app.layout();
        r.app.input(Input::Move { x: 300.0, y: (l.header.y + l.header.h / 2) as f64 });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Active(_))));
        r.app.input(Input::Leave);
        r.app.cmds.clear();
        r.app.input(Input::OutDragEnded);
        assert_eq!(cursors(&r.app), [Cursor::Default]);
        assert_eq!(r.app.hover, Hit::None);
    }

    #[test]
    fn a_drop_landing_here_isnt_ended_by_the_sources_event() {
        let mut r = drag_rig("out-order");
        fs::create_dir(r.root.join("work/d")).unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the folder", |a| a.rows.len() == 3);
        press_on_row(&mut r, 1);
        r.app.input(Input::Move { x: -5.0, y: 200.0 });
        let l = r.app.layout();
        let y = (l.list.y + l.row_h / 2) as f64;
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y, files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::DragMove { x: 540.0, y });
        r.app.input(Input::OutDragDropped);
        assert!(r.app.file_drag.is_some(), "the drop is on its way");
        r.app.input(Input::DragDrop);
        assert!(r.app.file_drag.is_none());
        r.pump_until("the job", |a| a.jobs.is_empty());
        assert!(r.root.join("work/d/a").exists(), "it landed");
    }

    #[test]
    fn keys_left_over_when_focus_goes_dont_count() {
        let mut r = drag_rig("in-keys");
        r.app.input(Input::Mods(Mods { ctrl: true, ..Mods::default() }));
        r.app.input(Input::Focus(false));
        assert!(!r.app.mods_now.ctrl);
    }

    #[test]
    fn dropping_files_where_they_already_are_does_nothing() {
        let mut r = drag_rig("in-same");
        r.app.on_msg(Msg::Dropped(dropped(&r, &["work/a"], false, true)));
        assert!(r.app.jobs.is_empty() && r.app.dialog.is_none());
        assert!(r.root.join("work/a").exists());
        assert_eq!(answered(&r.app), (false, true), "saying it worked could make a source delete them");
    }

    #[test]
    fn a_drop_that_brings_no_files_says_so() {
        let mut r = drag_rig("in-none");
        r.app.on_msg(Msg::Dropped(dropped(&r, &[], true, true)));
        assert!(r.app.jobs.is_empty());
        assert!(r.app.notices.iter().any(|n| n.contains("Couldn't get any files")));
        assert_eq!(answered(&r.app), (false, true), "the other app still hears back");
    }

    #[test]
    fn trash_needs_the_other_app_to_allow_a_move() {
        let mut r = drag_rig("in-trash");
        outside_files(&r);
        let mut d = dropped(&r, &["outside/x"], true, false);
        d.trash = true;
        r.app.on_msg(Msg::Dropped(d));
        assert!(r.root.join("outside/x").exists());
        assert!(r.app.jobs.is_empty());
        let mut d = dropped(&r, &["outside/x"], true, true);
        d.trash = true;
        r.app.on_msg(Msg::Dropped(d));
        r.pump_until("the Trash", |a| a.jobs.is_empty());
        assert!(!r.root.join("outside/x").exists() && r.root.join("data/Trash/info/x.trashinfo").exists());
    }

    #[test]
    fn dragging_out_offers_what_the_keys_ask_for() {
        for (tag, mods, want) in [("out-plain", Mods::default(), false), ("out-shift", Mods { shift: true, ..Mods::default() }, true), ("out-ctrl", Mods { ctrl: true, ..Mods::default() }, false), ("out-both", Mods { ctrl: true, shift: true, ..Mods::default() }, false)] {
            let mut r = dragging(tag);
            r.app.input(Input::Mods(mods));
            r.app.cmds.clear();
            r.app.input(Input::Leave);
            assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::StartDrag { move_only, .. } if *move_only == want)), "{tag}");
        }
    }

    #[test]
    fn items_in_the_trash_only_leave_as_copies_even_with_shift() {
        let mut r = drag_rig("out-trash");
        fs::create_dir_all(r.root.join("data/Trash/files")).unwrap();
        fs::write(r.root.join("data/Trash/files/t"), b"t").unwrap();
        r.app.navigate(r.root.join("data/Trash/files"), None);
        r.pump_until("the Trash", |a| a.rows.len() == 1 && !a.loading);
        press_on_row(&mut r, 0);
        r.app.input(Input::Move { x: 540.0, y: 500.0 });
        r.app.input(Input::Mods(Mods { shift: true, ..Mods::default() }));
        r.app.cmds.clear();
        r.app.input(Input::Leave);
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::StartDrag { move_only: false, marker: None, .. })));
    }

    #[test]
    fn a_refused_drag_doesnt_stay_stuck() {
        // A release can't arrive during a compositor's drag.
        let mut r = dragging("out-refused-release");
        r.app.input(Input::Leave);
        r.app.cmds.clear();
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(r.app.file_drag.is_none());
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::CancelDrag)));
        assert!(r.app.jobs.is_empty());
        // Nor can pointer events, apart from ones already on their way.
        let mut r = dragging("out-refused-move");
        r.app.input(Input::Leave);
        r.app.input(Input::Move { x: 300.0, y: 300.0 });
        assert!(r.app.file_drag.is_some(), "too soon to tell");
        std::thread::sleep(WAYLAND_DRAG_GRACE + Duration::from_millis(50));
        r.app.input(Input::Move { x: 310.0, y: 300.0 });
        assert!(r.app.file_drag.is_none());
    }

    #[test]
    fn a_drop_elsewhere_ends_the_drag_but_keeps_the_source_for_the_reader() {
        let mut r = dragging("out-dropped");
        r.app.input(Input::Leave);
        r.app.cmds.clear();
        r.app.input(Input::OutDragDropped);
        assert!(r.app.file_drag.is_none());
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::CancelDrag)), "the other app is still reading");
    }

    #[test]
    fn a_stray_drop_is_let_go() {
        let mut r = drag_rig("in-stray");
        r.app.input(Input::DragDrop);
        assert_eq!(answered(&r.app), (false, true));
    }

    #[test]
    fn something_that_isnt_files_is_refused() {
        let mut r = drag_rig("in-text");
        r.app.cmds.clear();
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: 500.0, files: false, can_copy: true, can_move: true, marker: None });
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::AcceptDrop(true))));
        r.app.input(Input::DragDrop);
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadDrop { .. })));
        assert_eq!(answered(&r.app), (false, true));
    }

    #[test]
    fn incoming_drops_aim_at_folders_then_the_folder_showing() {
        let mut r = drag_rig("in-aim");
        fs::create_dir(r.root.join("work/d")).unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the folder", |a| a.rows.len() == 3);
        let l = r.app.layout();
        let row = |i: i32| (l.list.y + i * l.row_h + l.row_h / 2) as f64;
        let dest = |a: &App| a.incoming.as_ref().and_then(|i| i.target.as_ref()).map(|t| t.dest.clone());
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: row(0), files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::DragMove { x: 540.0, y: row(0) });
        assert_eq!(dest(&r.app), Some(r.root.join("work/d")));
        r.app.input(Input::DragMove { x: 540.0, y: row(1) });
        assert_eq!(dest(&r.app), Some(r.root.join("work")), "a file means the folder it's in");
        r.app.input(Input::DragMove { x: 540.0, y: row(9) });
        assert_eq!(dest(&r.app), Some(r.root.join("work")));
        r.app.input(Input::DragLeave);
        assert!(r.app.incoming.is_none());
    }

    #[test]
    fn a_modal_refuses_an_incoming_drop() {
        let mut r = drag_rig("in-modal");
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 0 });
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: 500.0, files: true, can_copy: true, can_move: true, marker: None });
        assert!(r.app.incoming.as_ref().is_some_and(|i| i.target.is_none()));
    }

    #[test]
    fn a_chooser_takes_no_drops_from_outside_or_from_its_own_list() {
        let mut r = drag_rig("chooser-drops");
        fs::create_dir(r.root.join("work/d")).unwrap();
        r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec::default(), &[], None));
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the folder", |a| a.rows.len() == 3);
        let l = r.app.layout();
        let on_folder = (l.list.y + l.row_h / 2) as f64;
        r.app.input(Input::DragEnter { picture: false, x: 540.0, y: on_folder, files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::DragMove { x: 540.0, y: on_folder });
        assert!(r.app.incoming.as_ref().is_some_and(|i| i.target.is_none()), "nothing from outside");
        r.app.input(Input::DragLeave);
        press_on_row(&mut r, 1);
        r.app.input(Input::Move { x: 540.0, y: on_folder });
        let Some(FileDrag::Active(d)) = &r.app.file_drag else { panic!("no drag") };
        assert!(d.target.is_none(), "nor from its own list onto a folder");
    }

    #[test]
    fn a_dialog_opening_after_a_press_keeps_the_selection() {
        let mut r = drag_rig("drag-dialog-press");
        r.app.input(Input::Key { keysym: k::KEY_a, utf8: "a".into(), mods: Mods { ctrl: true, ..Mods::default() }, repeat: false });
        assert_eq!(r.app.sel_count, 2);
        press_on_row(&mut r, 0);
        assert!(matches!(r.app.file_drag, Some(FileDrag::Pressed { .. })));
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 0 });
        r.app.input(Input::Resized);
        assert!(r.app.file_drag.is_none());
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(r.app.sel_count, 2, "nothing changes behind the dialog");
    }

    #[test]
    fn any_input_ends_a_drag_once_a_dialog_is_up() {
        let mut r = dragging("drag-dialog-input");
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 0 });
        r.app.input(Input::Resized);
        assert!(r.app.file_drag.is_none());
    }

    #[test]
    fn a_release_under_a_dialog_starts_nothing() {
        let mut r = drag_rig("drag-dialog-release");
        fs::create_dir(r.root.join("work/d")).unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the folder", |a| a.rows.len() == 3);
        // Folders sort first, so the folder is row 0 and the files follow.
        press_on_row(&mut r, 1);
        let l = r.app.layout();
        r.app.input(Input::Move { x: 540.0, y: (l.list.y + l.row_h / 2) as f64 });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Active(_))));
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 0 });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(r.app.jobs.is_empty(), "nothing moves under a dialog");
        assert!(r.root.join("work/a").exists());
        assert!(r.app.file_drag.is_none());
    }

    #[test]
    fn the_move_that_ends_a_drag_reaches_the_menu() {
        let mut r = dragging("drag-menu-move");
        r.app.open_menu(800, 40);
        let m = r.app.menu.as_ref().unwrap();
        let rect = r.app.menu_rect(m);
        let y = rect.y + r.app.px(4.0) + r.app.px(14.0);
        // Straight to the handler, so this move is what notices the menu.
        r.app.pointer_moved((rect.x + r.app.px(10.0)) as f64, y as f64);
        assert!(r.app.file_drag.is_none());
        assert_eq!(r.app.menu.as_ref().unwrap().at, 0);
    }

    #[test]
    fn the_same_cursor_isnt_asked_for_twice() {
        let mut r = dragging("drag-repeat");
        r.app.cmds.clear();
        r.app.input(Input::Move { x: 560.0, y: 520.0 });
        r.app.input(Input::Move { x: 580.0, y: 540.0 });
        assert!(cursors(&r.app).is_empty(), "{:?}", cursors(&r.app));
    }

    fn ghost_of(a: &App) -> (Vec<u8>, usize, Rect, Rect) {
        let Some(FileDrag::Active(d)) = &a.file_drag else { panic!("no drag") };
        (d.ghost.name.clone(), d.ghost.count, d.ghost_at, d.label)
    }

    #[test]
    fn a_drag_carries_a_row_and_only_labels_what_a_drop_would_do() {
        let mut r = drag_rig("ghost-row");
        fs::create_dir(r.root.join("work/d")).unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the folder", |a| a.rows.len() == 3);
        press_on_row(&mut r, 1);
        r.app.input(Input::Move { x: 540.0, y: 500.0 });
        let (name, count, at, label) = ghost_of(&r.app);
        assert_eq!((name.as_slice(), count), (&b"a"[..], 1));
        assert!(!at.is_empty() && label.is_empty(), "no target, so no label");
        let l = r.app.layout();
        r.app.input(Input::Move { x: 540.0, y: (l.list.y + l.row_h / 2) as f64 });
        let (_, _, at, label) = ghost_of(&r.app);
        assert!(!label.is_empty() && label.y >= at.bottom(), "the label sits under the row");
    }

    #[test]
    fn the_row_carried_is_the_one_pressed_with_a_count() {
        let mut r = drag_rig("ghost-count");
        r.app.input(Input::Key { keysym: k::KEY_a, utf8: "a".into(), mods: Mods { ctrl: true, ..Mods::default() }, repeat: false });
        press_on_row(&mut r, 1);
        r.app.input(Input::Move { x: 540.0, y: 500.0 });
        let (name, count, ..) = ghost_of(&r.app);
        assert_eq!((name.as_slice(), count), (&b"b"[..], 2));
    }

    #[test]
    fn a_drag_near_the_corner_stays_in_the_window() {
        let mut r = dragging("ghost-corner");
        let (w, h) = (r.app.w as f64, r.app.h as f64);
        r.app.input(Input::Move { x: w - 2.0, y: h - 2.0 });
        let (_, _, at, _) = ghost_of(&r.app);
        assert!(at.right() <= r.app.w && at.bottom() <= r.app.h, "{at:?}");
    }

    #[test]
    fn leaving_hands_the_compositor_a_picture_of_the_row() {
        let mut r = dragging("ghost-icon");
        r.app.cmds.clear();
        r.app.input(Input::Leave);
        let Some(Cmd::StartDrag { icon: Some(icon), .. }) = r.app.cmds.iter().find(|c| matches!(c, Cmd::StartDrag { .. })) else { panic!("no picture") };
        assert_eq!(icon.pixels.len(), (icon.w * icon.h) as usize);
        assert!(icon.pixels.iter().any(|&p| p != icon.pixels[0]), "something's drawn");
        assert!(ghost_of(&r.app).2.is_empty(), "the compositor draws it now");
    }

    #[test]
    fn a_drag_ending_where_the_hover_is_unchanged_still_resets_the_cursor() {
        let mut r = dragging("drag-same-hover");
        // The empty sidebar: no hit, the same as the hover a drag starts with.
        r.app.input(Input::Move { x: 50.0, y: 500.0 });
        assert_eq!(r.app.hover, Hit::None);
        r.app.cmds.clear();
        r.app.input(Input::Key { keysym: k::KEY_Escape, utf8: String::new(), mods: Mods::default(), repeat: false });
        assert!(r.app.file_drag.is_none());
        assert_eq!(cursors(&r.app), [Cursor::Default]);
    }

    #[test]
    fn hover_is_right_after_a_drag_ends_over_a_row() {
        let mut r = drag_rig("drag-hover");
        press_on_row(&mut r, 0);
        let l = r.app.layout();
        let y = l.list.y + l.row_h + l.row_h / 2;
        r.app.input(Input::Move { x: 540.0, y: y as f64 });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Active(_))));
        r.app.input(Input::Key { keysym: k::KEY_Escape, utf8: String::new(), mods: Mods::default(), repeat: false });
        assert_eq!(r.app.hover, Hit::Row(1));
    }

    #[test]
    fn a_new_folder_cancels_a_drag() {
        let mut r = drag_rig("drag-newdir");
        press_on_row(&mut r, 0);
        r.app.input(Input::Move { x: 540.0, y: 200.0 });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Active(_))));
        let elsewhere = r.root.clone();
        r.app.navigate(elsewhere, None);
        r.app.on_msg(Msg::Notice("anything".into()));
        assert!(r.app.file_drag.is_none());
    }

    #[test]
    fn losing_focus_cancels_a_drag() {
        let mut r = drag_rig("drag-focus");
        press_on_row(&mut r, 0);
        r.app.input(Input::Move { x: 540.0, y: 200.0 });
        assert!(matches!(r.app.file_drag, Some(FileDrag::Active(_))));
        r.app.input(Input::Focus(false));
        assert!(r.app.file_drag.is_none());
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(r.app.jobs.is_empty());
    }

    #[test]
    fn a_release_only_narrows_the_selection_if_the_row_is_still_there() {
        let mut r = drag_rig("drag-narrow");
        fs::write(r.root.join("work/c"), b"3").unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the third file", |a| a.rows.len() == 3);
        r.app.input(Input::Key { keysym: k::KEY_a, utf8: "a".into(), mods: Mods { ctrl: true, ..Mods::default() }, repeat: false });
        assert_eq!(r.app.sel_count, 3);
        press_on_row(&mut r, 1);
        assert_eq!(r.app.sel_count, 3, "the press keeps the selection");
        // The pressed row goes, so another file is at that position now.
        fs::remove_file(r.root.join("work/b")).unwrap();
        r.app.input(Input::Key { keysym: k::KEY_F5, utf8: String::new(), mods: Mods::default(), repeat: false });
        r.pump_until("the reload", |a| a.rows.len() == 2);
        assert_eq!(r.app.sel_count, 2);
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(r.app.sel_count, 2, "narrowing would have selected a file that wasn't pressed");
        assert!(r.app.file_drag.is_none());
    }

    #[test]
    fn the_trash_folder_is_read_only_apart_from_copying_out_and_deleting() {
        let mut r = Rig::new("trash-ro");
        let files = r.root.join("data/Trash/files");
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("t"), "x").unwrap();
        r.open(files.clone());
        r.select("t");
        for a in [Action::Rename, Action::Cut, Action::Paste, Action::NewFolder] {
            r.app.notices.clear();
            r.app.action(a);
            assert!(!r.app.notices.is_empty(), "{a:?} should be refused");
            assert_eq!(r.app.edit, Edit::None);
        }
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadClipboard(_) | Cmd::SetClipboard(_))));
        // Delete asks, because there's no further Trash to go to.
        r.key(k::KEY_Delete, "");
        assert!(matches!(r.app.dialog, Some(Dialog::ConfirmDelete { .. })));
    }

    #[test]
    fn a_chooser_doesnt_cut_paste_or_delete_for_good_by_key() {
        let mut r = Rig::new("chooser-keys");
        fs::write(r.work().join("a.txt"), "x").unwrap();
        fs::write(r.work().join("b.txt"), "y").unwrap();
        r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec::default(), &[], None));
        r.open(r.work());
        r.select("a.txt");
        r.ctrl(k::KEY_x);
        r.ctrl(k::KEY_c);
        r.ctrl(k::KEY_v);
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadClipboard(_) | Cmd::SetClipboard(_))), "no clipboard");
        r.app.key(k::KEY_Delete, "", Mods { shift: true, ..Mods::default() });
        assert!(r.app.dialog.is_none(), "Shift+Delete doesn't offer to delete for good");
        // Moving to the Trash is still there, by key and in the menu.
        assert!(r.app.context_items().iter().any(|i| i.action == Action::Trash && i.enabled));
        r.key(k::KEY_Delete, "");
        r.idle();
        assert!(!r.work().join("a.txt").exists() && r.root.join("data/Trash/files/a.txt").exists());
        // In the Trash, reached by a typed path, Delete would mean delete for good.
        r.open(r.root.join("data/Trash/files"));
        r.select("a.txt");
        r.key(k::KEY_Delete, "");
        assert!(r.app.dialog.is_none() && r.root.join("data/Trash/files/a.txt").exists());
        assert!(!r.app.context_items().iter().any(|i| i.action == Action::Trash && i.enabled));
    }

    #[test]
    fn a_chooser_can_undo_and_redo() {
        let mut r = Rig::new("chooser-redo");
        r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec::default(), &[], None));
        r.open(r.work());
        r.app.start_job(Request::NewFolder { parent: r.work(), name: "made".into() });
        r.idle();
        r.ctrl(k::KEY_z);
        r.idle();
        assert!(!r.work().join("made").exists());
        r.app.key(k::KEY_Z, "", Mods { ctrl: true, shift: true, ..Mods::default() });
        r.idle();
        assert!(r.work().join("made").is_dir());
    }

    #[test]
    fn saving_as_dot_dot_goes_up_a_folder_by_its_real_name() {
        let mut r = Rig::new("chooser-dotdot");
        fs::create_dir(r.work().join("sub")).unwrap();
        let spec = crate::chooser::Spec { mode: crate::chooser::Mode::Save, name: Some("x.txt".into()), ..crate::chooser::Spec::default() };
        r.app.chooser = Some(crate::chooser::Chooser::new(spec, &[], None));
        r.open(r.work().join("sub"));
        if let Some(c) = r.app.chooser.as_mut() {
            c.name = Field::new("..");
            c.name_focused = true;
        }
        r.key(k::KEY_Return, "");
        r.pump_until("the folder above", |a| !a.loading);
        assert_eq!(r.app.dir, r.work());
    }

    #[test]
    fn ctrl_shift_c_copies_the_path_and_ctrl_shift_z_doesnt_undo() {
        let mut r = Rig::new("shift-keys");
        fs::write(r.work().join("a"), "").unwrap();
        r.open(r.work());
        r.select("a");
        r.app.cmds.clear();
        let shift = Mods { ctrl: true, shift: true, ..Mods::default() };
        r.app.key(k::KEY_C, "", shift);
        let Some(Cmd::SetClipboard(offers)) = r.app.cmds.pop() else { panic!("nothing copied") };
        assert!(offers.iter().all(|(m, _)| *m != clipboard::GNOME), "text only, not a file copy");
        r.app.undo.push(Undo(Vec::new()));
        r.app.key(k::KEY_Z, "", shift);
        r.app.key(k::KEY_z, "", shift);
        assert_eq!(r.app.undo.len(), 1, "Ctrl+Shift+Z must not undo");
    }

    #[test]
    fn ctrl_shift_z_redoes_what_ctrl_z_undid_until_something_new_happens() {
        let mut r = Rig::new("redo");
        r.open(r.work());
        let shift = Mods { ctrl: true, shift: true, ..Mods::default() };
        r.app.start_job(Request::NewFolder { parent: r.work(), name: "made".into() });
        r.idle();
        assert_eq!((r.app.undo.len(), r.app.redo.len()), (1, 0));
        r.ctrl(k::KEY_z);
        r.idle();
        assert!(!r.work().join("made").exists());
        assert_eq!((r.app.undo.len(), r.app.redo.len()), (0, 1));
        r.app.key(k::KEY_Z, "", shift);
        r.idle();
        assert!(r.work().join("made").is_dir());
        assert_eq!((r.app.undo.len(), r.app.redo.len()), (1, 0), "a redo can be undone again");
        r.ctrl(k::KEY_z);
        r.idle();
        assert_eq!(r.app.redo.len(), 1);
        r.app.start_job(Request::NewFolder { parent: r.work(), name: "other".into() });
        r.idle();
        assert_eq!((r.app.undo.len(), r.app.redo.len()), (1, 0), "something new clears redo");
        r.app.clear_selection();
        assert!(!r.app.context_items().iter().any(|m| m.label == "Redo"), "offered only when there's something to redo");
        // An undo still running when something new starts doesn't offer a redo when it ends.
        r.ctrl(k::KEY_z);
        r.app.start_job(Request::NewFolder { parent: r.work(), name: "third".into() });
        r.idle();
        assert!(!r.work().join("other").exists() && r.work().join("third").is_dir());
        assert_eq!(r.app.redo.len(), 0, "something new started during the undo clears redo");
    }

    #[test]
    fn a_copy_or_link_with_no_undo_ends_the_older_undo() {
        let mut r = Rig::new("ends-undo");
        fs::write(r.work().join("a"), "").unwrap();
        fs::create_dir(r.work().join("sub")).unwrap();
        r.open(r.work());
        r.app.start_job(Request::Rename { from: r.work().join("a"), to_name: "b".into() });
        r.idle();
        assert_eq!(r.app.undo.len(), 1);
        // A copy that made nothing (here its source is gone) leaves no undo, so Ctrl+Z right
        // after mustn't rename b back. A merge is the same.
        r.app.start_job(Request::Copy { sources: vec![r.work().join("gone")], dest: r.work().join("sub") });
        r.idle();
        assert!(r.app.undo.is_empty(), "nothing older to undo after a change that can't be undone");
        // The same for a link.
        r.app.start_job(Request::Rename { from: r.work().join("b"), to_name: "c".into() });
        r.idle();
        assert_eq!(r.app.undo.len(), 1);
        r.app.start_job(Request::Link { sources: vec![r.work().join("c")], dest: r.work().join("no-such-folder") });
        r.idle();
        assert!(r.app.undo.is_empty(), "a link that made nothing ends undo too");
        // A copy that can be undone goes on the list as usual.
        r.app.start_job(Request::Copy { sources: vec![r.work().join("c")], dest: r.work().join("sub") });
        r.idle();
        assert_eq!(r.app.undo.len(), 1);
    }

    #[test]
    fn an_undo_that_stops_partway_says_how_far_it_got() {
        let mut r = Rig::new("undo-partway");
        fs::write(r.work().join("a"), "1").unwrap();
        fs::write(r.work().join("b"), "2").unwrap();
        r.open(r.work());
        r.app.start_job(Request::Trash { paths: vec![r.work().join("a"), r.work().join("b")] });
        r.idle();
        fs::write(r.work().join("b"), "took its name").unwrap();
        r.ctrl(k::KEY_z);
        r.idle();
        let notices = r.app.notices.clone();
        assert!(notices.iter().any(|n| n == "Undid 1 of 2 changes. The others were left as they were"), "{notices:?}");
        assert!(notices.iter().any(|n| n.starts_with("b: ") && n.contains("stayed in the Trash")), "{notices:?}");
        assert_eq!(r.app.redo.len(), 1, "the part that was undone can be redone");
    }

    // ---- After a delete, what takes its place is selected ----

    /// A folder of files `a` to `e`, open, with the cursor on `name`.
    fn removal_rig(tag: &str, name: &str) -> Rig {
        let mut r = Rig::new(tag);
        for n in ["a", "b", "c", "d", "e"] {
            fs::write(r.work().join(n), n).unwrap();
        }
        r.open(r.work());
        r.select(name);
        r
    }

    fn trashed(r: &Rig) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(r.root.join("data/Trash/files")).map(|d| d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        v.sort();
        v
    }

    #[test]
    fn trashing_a_file_selects_the_next_so_delete_works_again() {
        let mut r = removal_rig("removal-middle", "b");
        r.key(k::KEY_Delete, "");
        r.idle();
        assert_eq!(r.selected_names(), ["c"], "the file that took its place");
        assert_eq!(r.app.cursor, 1);
        assert!(r.app.cursor_shown);
        // A screen reader hears it as it would a click: the row is selected and has the keyboard.
        let s = snapshot(&mut r);
        let c = r.app.listing.as_ref().unwrap().find(b"c").unwrap();
        assert!(s.rows.is_selected(c) && s.focus == crate::a11y::Focus::Row(c));
        r.key(k::KEY_Delete, "");
        r.idle();
        assert_eq!(trashed(&r), ["b", "c"], "Delete again trashed the next one");
        assert_eq!(r.selected_names(), ["d"]);
        assert!(r.app.removing.is_none());
    }

    #[test]
    fn a_second_delete_before_the_list_is_read_again_does_nothing() {
        let mut r = removal_rig("removal-twice", "b");
        // Pressed twice before the first trash's result is in: b is still the selection.
        r.key(k::KEY_Delete, "");
        r.key(k::KEY_Delete, "");
        r.idle();
        assert_eq!(trashed(&r), ["b"]);
        assert!(r.app.notices.is_empty(), "no complaint that b is gone: {:?}", r.app.notices);
        assert_eq!(r.selected_names(), ["c"]);
    }

    #[test]
    fn trashing_the_last_file_selects_the_new_last() {
        let mut r = removal_rig("removal-last", "e");
        r.app.action(Action::Trash);
        r.idle();
        assert_eq!(r.selected_names(), ["d"]);
        assert_eq!(r.app.cursor, 3);
    }

    #[test]
    fn trashing_several_files_selects_what_took_the_first_ones_place() {
        let mut r = removal_rig("removal-several", "b");
        r.app.move_cursor(3, Mods { shift: true, ..Mods::default() });
        assert_eq!(r.selected_names(), ["b", "c", "d"]);
        r.key(k::KEY_Delete, "");
        r.idle();
        assert_eq!(r.selected_names(), ["e"]);
        assert_eq!(r.app.cursor, 1);
        // Files apart from each other: the first one's row is where the selection lands.
        r.select("a");
        r.app.move_cursor(1, Mods { ctrl: true, ..Mods::default() });
        r.app.key(k::KEY_space, " ", Mods { ctrl: true, ..Mods::default() });
        assert_eq!(r.selected_names(), ["a", "e"]);
        r.key(k::KEY_Delete, "");
        r.idle();
        assert!(r.app.rows.is_empty() && r.app.sel_count == 0, "nothing's left to select");
    }

    #[test]
    fn the_list_reloading_before_the_job_ends_still_selects_the_next() {
        let mut r = removal_rig("removal-watched", "b");
        r.watching();
        r.app.reload();
        r.idle();
        r.select("b");
        r.app.move_cursor(2, Mods { shift: true, ..Mods::default() });
        r.key(k::KEY_Delete, "");
        r.pump_watching("trashed and selected", |a| a.jobs.is_empty() && !a.loading && a.listing.as_ref().is_some_and(|l| l.len() == 3));
        assert_eq!(r.selected_names(), ["d"]);
        assert!(r.app.removing.is_none());
    }

    #[test]
    fn a_file_that_fails_to_trash_stays_selected() {
        use std::os::unix::fs::PermissionsExt;
        let mut r = removal_rig("removal-failed", "b");
        fs::set_permissions(r.work(), fs::Permissions::from_mode(0o555)).unwrap();
        r.key(k::KEY_Delete, "");
        r.idle();
        fs::set_permissions(r.work(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.work().join("b").exists(), "it couldn't go");
        assert!(!r.app.notices.is_empty(), "and that's said");
        assert_eq!(r.selected_names(), ["b"]);
        assert!(r.app.removing.is_none(), "nothing's waiting to be selected later");
        // So something else taking it away later selects nothing.
        r.app.clear_selection();
        fs::remove_file(r.work().join("b")).unwrap();
        r.app.reload();
        r.idle();
        assert!(r.selected_names().is_empty());
    }

    #[test]
    fn a_file_removed_by_another_program_selects_nothing() {
        let mut r = removal_rig("removal-outside", "b");
        r.watching();
        r.app.reload();
        r.idle();
        r.select("b");
        fs::remove_file(r.work().join("b")).unwrap();
        r.pump_watching("gone from the list", |a| !a.loading && a.listing.as_ref().is_some_and(|l| l.len() == 4));
        assert!(r.selected_names().is_empty(), "only a delete started here selects for you");
        assert_eq!(r.app.cursor, 1, "the cursor stays on its row");
    }

    #[test]
    fn deleting_for_good_in_the_trash_and_in_search_results_selects_the_next() {
        let mut r = Rig::new("removal-trash-view");
        let files = r.root.join("data/Trash/files");
        fs::create_dir_all(&files).unwrap();
        for n in ["a", "b", "c"] {
            fs::write(files.join(n), n).unwrap();
        }
        r.open(files.clone());
        r.select("b");
        r.key(k::KEY_Delete, "");
        assert!(matches!(r.app.dialog, Some(Dialog::ConfirmDelete { .. })));
        r.app.press_dialog_button(0);
        r.idle();
        assert!(!files.join("b").exists());
        assert_eq!(r.selected_names(), ["c"]);
        // And in search results.
        r.open(r.work());
        for p in ["x/one.md", "x/two.md", "y/three.md"] {
            fs::create_dir_all(r.work().join(p).parent().unwrap()).unwrap();
            fs::write(r.work().join(p), "x").unwrap();
        }
        r.search(".md");
        let names = r.row_names();
        assert_eq!(names.len(), 3, "{names:?}");
        let (first, second) = (names[0].clone(), names[1].clone());
        // From the menu: the keyboard is in the search field.
        r.select(&first);
        r.app.action(Action::DeleteForGood);
        assert!(matches!(r.app.dialog, Some(Dialog::ConfirmDelete { .. })));
        r.app.press_dialog_button(0);
        r.pump_until("deleted", |a| a.jobs.is_empty() && !a.loading && a.listing.as_ref().is_some_and(|l| l.len() == 2 && l.search().is_some()));
        assert_eq!(r.selected_names(), [second]);
        // Moving to the Trash from search results too.
        r.app.action(Action::Trash);
        r.pump_until("trashed", |a| a.jobs.is_empty() && !a.loading && a.listing.as_ref().is_some_and(|l| l.len() == 1 && l.search().is_some()));
        assert_eq!(r.selected_names().len(), 1);
    }

    #[test]
    fn losing_the_clipboard_undims_cut_rows() {
        let mut r = Rig::new("clip-lost");
        fs::write(r.work().join("a"), "").unwrap();
        r.open(r.work());
        r.select("a");
        r.ctrl(k::KEY_x);
        assert_eq!(r.app.cut_paths.len(), 1);
        r.app.input(Input::ClipboardLost);
        assert!(r.app.cut_paths.is_empty());
    }

    fn painted(app: &mut App) -> Vec<u32> {
        let mut px = vec![0u32; (app.w * app.h) as usize];
        app.paint(&mut crate::canvas::Canvas::new(&mut px, app.w, app.h));
        px
    }

    #[test]
    fn selected_rows_and_the_keyboards_place_show_by_more_than_colour() {
        let mut r = Rig::new("marks");
        for n in ["a", "b", "c"] {
            fs::write(r.work().join(n), "").unwrap();
        }
        r.open(r.work());
        r.select("a");
        // The keyboard on b, with only a selected.
        r.app.cursor = 1;
        r.app.cursor_shown = true;
        let (l, co, w) = (r.app.layout(), r.app.colors, r.app.w);
        let px = painted(&mut r.app);
        let at = |x: i32, y: i32| px[(y * w + x) as usize] & 0xffffff;
        let row = |i: i32| l.list.y + i * l.row_h;
        let mid = |i: i32| row(i) + l.row_h / 2;
        let right = l.list.right() - r.app.px(40.0);
        // A selected row has a bar down its left edge, in a colour with 3:1 against the selection.
        assert_eq!(at(l.list.x + 1, mid(0)), co.selection_mark & 0xffffff, "the selected row's bar");
        assert_eq!(at(right, row(0)), co.selection & 0xffffff, "no outline on a row the keyboard isn't on");
        assert!(gannet_core::theme::contrast(co.selection_mark, co.selection) >= 3.0);
        // The keyboard's place is an outline round the whole row, not a bar.
        assert_eq!(at(right, row(1)), co.accent_mark & 0xffffff, "the outline's top");
        assert_eq!(at(right, row(1) + l.row_h - 1), co.accent_mark & 0xffffff, "the outline's bottom");
        assert_eq!(at(l.list.right() - 1, mid(1)), co.accent_mark & 0xffffff, "the outline's right");
        assert_eq!(at(right, mid(2)), co.base & 0xffffff, "an unmarked row");
        assert_eq!(at(l.list.x + 1, mid(2)), co.base & 0xffffff, "no bar on an unselected row");
        // On a selected row, the outline takes the selection's mark.
        r.app.cursor = 0;
        let px = painted(&mut r.app);
        assert_eq!(px[(row(0) * w + right) as usize] & 0xffffff, co.selection_mark & 0xffffff);
    }

    #[test]
    fn a_cut_file_has_scissors_on_its_icon_and_says_cut() {
        let mut r = Rig::new("cut-badge");
        fs::write(r.work().join("a"), "").unwrap();
        fs::write(r.work().join("b"), "").unwrap();
        r.open(r.work());
        r.pump_until("sizes known", |a| a.listing.as_ref().is_some_and(|l| a.rows.iter().all(|&e| matches!(l.stat(e), Stat::Known { .. }))));
        r.select("b");
        let (l, w) = (r.app.layout(), r.app.w);
        let icon = r.app.px(16.0);
        // Where the badge goes: the icon's lower right, and a little past it.
        let corner = Rect::new(l.list.x + r.app.px(14.0) + icon / 2, l.list.y + (l.row_h - icon) / 2 + icon / 2, icon, icon / 2 + r.app.px(3.0));
        let region = |px: &[u32], row: i32| -> Vec<u32> {
            let mut out = Vec::new();
            for y in corner.y + row * l.row_h..corner.bottom() + row * l.row_h {
                out.extend_from_slice(&px[(y * w + corner.x) as usize..(y * w + corner.right()) as usize]);
            }
            out
        };
        let before = painted(&mut r.app);
        let s = a11y_snapshot(&mut r.app);
        let now = gannet_core::time::now();
        let (a, b) = (s.rows.entry(0).unwrap(), s.rows.entry(1).unwrap());
        assert!(!s.rows.summary(b, now).contains("cut"));
        r.ctrl(k::KEY_x);
        let after = painted(&mut r.app);
        assert_ne!(region(&before, 1), region(&after, 1), "the cut row's icon has a badge");
        assert_eq!(region(&before, 0), region(&after, 0), "a row that isn't cut has none");
        let s = a11y_snapshot(&mut r.app);
        assert!(s.rows.summary(b, now).starts_with("cut, "), "{}", s.rows.summary(b, now));
        assert!(!s.rows.summary(a, now).contains("cut"));
        // Once nothing's cut, the row says so no more.
        r.app.input(Input::ClipboardLost);
        let s = a11y_snapshot(&mut r.app);
        assert!(!s.rows.summary(b, now).contains("cut"));
    }

    /// A folder of plain files with the cursor on the first, ready to preview.
    fn preview_rig(tag: &str) -> Rig {
        let mut r = Rig::new(tag);
        for name in ["a", "b", "c"] {
            fs::write(r.work().join(name), "x").unwrap();
        }
        r.open(r.work());
        r
    }

    /// The name of the file the preview window is showing, as the list knows it.
    fn previewing(r: &Rig) -> Option<String> {
        r.app.previewer.as_ref().map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
    }

    fn with_mods(r: &mut Rig, sym: u32, utf8: &str, mods: Mods) {
        r.app.input(Input::Key { keysym: sym, utf8: utf8.into(), mods, repeat: false });
    }

    /// The names the list asked a preview window to open, or to show, since the last look.
    fn sent(r: &mut Rig) -> Vec<String> {
        let name = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
        r.app
            .cmds
            .drain(..)
            .filter_map(|c| match c {
                Cmd::OpenPreview { path, .. } => Some(format!("open {}", name(&path))),
                Cmd::PreviewShow(path, _) => Some(format!("show {}", name(&path))),
                Cmd::ClosePreview => Some("close".to_string()),
                Cmd::PreviewStepped(path) => Some(format!("stepped {}", name(&path))),
                Cmd::Quit => Some("quit".to_string()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn space_opens_the_preview_window_and_closes_it_and_leaves_the_selection_alone() {
        let mut r = preview_rig("space");
        r.app.cmds.clear();
        r.key(k::KEY_space, " ");
        assert_eq!(sent(&mut r), ["open a"]);
        assert_eq!(previewing(&r).as_deref(), Some("a"));
        assert_eq!(r.selected_names(), ["a"], "showing the first row selects it, as arrows do");
        r.key(k::KEY_space, " ");
        assert_eq!(sent(&mut r), ["close"]);
        assert_eq!(previewing(&r), None);
        assert_eq!(r.selected_names(), ["a"]);
        r.key(k::KEY_space, " ");
        r.key(k::KEY_Escape, "");
        assert_eq!(sent(&mut r), ["open a", "close"]);
        assert_eq!(r.selected_names(), ["a"], "Escape closes the preview first, and nothing else");
    }

    #[test]
    fn each_folder_opens_in_the_order_it_was_last_sorted() {
        let mut r = Rig::new("folder-sorts");
        r.app.folder_sorts = FolderSorts::new(r.root.join("state/gannet/sorts"), vec![r.work().join("dl")]);
        for d in ["a/inner", "b", "dl/inner"] {
            fs::create_dir_all(r.work().join(d)).unwrap();
        }
        let newest = SortSpec { key: SortKey::Modified, descending: true };
        let biggest = SortSpec { key: SortKey::Size, descending: true };
        r.open(r.work().join("a"));
        assert_eq!(r.app.sort, SortSpec::default());
        // The first press is newest first, the next reverses it, and the next newest first again.
        r.ctrl(k::KEY_3);
        assert_eq!(r.app.sort, newest);
        r.ctrl(k::KEY_3);
        assert_eq!(r.app.sort, SortSpec { key: SortKey::Modified, descending: false });
        r.ctrl(k::KEY_2);
        assert_eq!(r.app.sort, biggest);
        r.ctrl(k::KEY_1);
        r.ctrl(k::KEY_2);
        r.open(r.work().join("b"));
        assert_eq!(r.app.sort, SortSpec::default());
        r.open(r.work().join("a/inner"));
        assert_eq!(r.app.sort, biggest, "inherited from the folder above");
        r.open(r.work().join("dl/inner"));
        assert_eq!(r.app.sort, newest, "under Downloads");
        // The Recent view neither changes nor saves an order.
        let recent = r.app.recent_file.clone();
        r.open(recent);
        r.ctrl(k::KEY_1);
        assert_eq!(r.app.view_sort(), newest);
        r.open(r.work().join("a"));
        assert_eq!(r.app.sort, biggest);
    }

    #[test]
    fn the_window_opens_sorted_and_filtered_as_the_list_is() {
        let mut r = preview_rig("settings");
        r.app.show_hidden = true;
        r.app.sort = SortSpec { key: SortKey::Size, descending: true };
        r.app.cmds.clear();
        r.key(k::KEY_space, " ");
        let Some(Cmd::OpenPreview { hidden, sort, .. }) = r.app.cmds.pop() else { panic!("no window") };
        assert!(hidden);
        assert_eq!(sort, SortSpec { key: SortKey::Size, descending: true });
    }

    #[test]
    fn ctrl_space_toggles_selection_without_a_preview() {
        let mut r = preview_rig("ctrl-space");
        let ctrl = Mods { ctrl: true, ..Mods::default() };
        with_mods(&mut r, k::KEY_space, " ", ctrl);
        assert_eq!(previewing(&r), None);
        assert_eq!(r.selected_names(), ["a"]);
        with_mods(&mut r, k::KEY_Down, "", ctrl);
        with_mods(&mut r, k::KEY_space, " ", ctrl);
        assert_eq!(r.selected_names(), ["a", "b"]);
        with_mods(&mut r, k::KEY_space, " ", ctrl);
        assert_eq!(r.selected_names(), ["a"]);
        assert!(sent(&mut r).is_empty());
    }

    #[test]
    fn holding_space_doesnt_flicker() {
        let mut r = preview_rig("repeat");
        let space = |repeat| Input::Key { keysym: k::KEY_space, utf8: " ".into(), mods: Mods::default(), repeat };
        r.app.input(space(false));
        r.app.input(space(true));
        assert_eq!(previewing(&r).as_deref(), Some("a"), "a held key doesn't close it");
        r.app.input(space(false));
        assert_eq!(previewing(&r), None);
        r.app.input(space(true));
        assert_eq!(previewing(&r), None, "or open it again");
    }

    #[test]
    fn moving_in_the_list_tells_the_window_once() {
        let mut r = preview_rig("follow");
        r.key(k::KEY_space, " ");
        r.app.cmds.clear();
        for _ in 0..3 {
            with_mods(&mut r, k::KEY_Down, "", Mods::default());
        }
        assert_eq!(sent(&mut r), ["show b", "show c"], "the end stays put, and isn't sent again");
        // The list can do everything else while the window is up.
        r.key(k::KEY_F2, "");
        assert!(matches!(r.app.edit, Edit::Rename { .. }));
    }

    #[test]
    fn the_windows_steps_move_the_cursor() {
        let mut r = preview_rig("stepped");
        r.key(k::KEY_space, " ");
        let generation = r.app.previewer_gen;
        r.app.cmds.clear();
        r.app.on_msg(Msg::PreviewStepped { generation, path: r.work().join("c") });
        assert_eq!(r.app.cursor, 2);
        assert_eq!(r.selected_names(), ["c"], "the selection follows, so Enter opens what's showing");
        assert!(sent(&mut r).is_empty(), "and nothing is sent back");
        // From a window that's since been replaced, or a folder the list has left.
        r.app.on_msg(Msg::PreviewStepped { generation: generation - 1, path: r.work().join("a") });
        r.app.on_msg(Msg::PreviewStepped { generation, path: r.root.join("elsewhere/a") });
        assert_eq!(r.app.cursor, 2);
    }

    #[test]
    fn a_step_to_a_file_the_list_hides_isnt_undone() {
        let mut r = preview_rig("filtered");
        fs::write(r.work().join("ab"), "x").unwrap();
        r.app.reload();
        r.pump_until("the new file", |a| !a.loading && a.rows.len() == 4);
        r.app.filter = "a".into();
        r.app.rederive(false);
        r.pump_until("filtered", |a| a.rows.len() == 2);
        r.key(k::KEY_space, " ");
        let generation = r.app.previewer_gen;
        r.app.cmds.clear();
        // The window walks on to "b", which the filter hides from the list.
        r.app.on_msg(Msg::PreviewStepped { generation, path: r.work().join("b") });
        assert_eq!(r.app.cursor, 0, "the list's cursor stays");
        assert!(sent(&mut r).is_empty(), "and doesn't pull the window back");
        assert_eq!(previewing(&r).as_deref(), Some("b"));
        // Moving in the list is still news.
        with_mods(&mut r, k::KEY_Down, "", Mods::default());
        assert_eq!(sent(&mut r), ["show ab"]);
    }

    #[test]
    fn the_menus_preview_brings_the_window_back_to_the_cursor() {
        let mut r = preview_rig("menu-back");
        r.key(k::KEY_space, " ");
        let generation = r.app.previewer_gen;
        // The window walked off to something the list doesn't follow.
        r.app.on_msg(Msg::PreviewStepped { generation, path: r.root.join("elsewhere/x") });
        r.app.cmds.clear();
        r.app.action(Action::Preview);
        assert_eq!(sent(&mut r), ["show a"]);
        r.app.action(Action::Preview);
        assert!(sent(&mut r).is_empty(), "and only once");
    }

    #[test]
    fn stepping_doesnt_lose_a_selection_of_several() {
        let mut r = preview_rig("several");
        r.app.select_all();
        r.key(k::KEY_space, " ");
        let generation = r.app.previewer_gen;
        r.app.on_msg(Msg::PreviewStepped { generation, path: r.work().join("b") });
        assert_eq!(r.app.cursor, 1);
        assert_eq!(r.selected_names(), ["a", "b", "c"]);
    }

    #[test]
    fn a_window_that_ends_is_forgotten_and_a_crash_is_reported() {
        let mut r = preview_rig("ended");
        r.key(k::KEY_space, " ");
        let generation = r.app.previewer_gen;
        r.app.on_msg(Msg::PreviewEnded { generation: generation - 1, crashed: true });
        assert!(r.app.previewer.is_some(), "an older window's ending isn't this one's");
        r.app.on_msg(Msg::PreviewEnded { generation, crashed: false });
        assert!(r.app.previewer.is_none());
        assert!(r.app.notices.is_empty(), "closing it from the window is ordinary");
        r.key(k::KEY_space, " ");
        r.app.on_msg(Msg::PreviewEnded { generation: r.app.previewer_gen, crashed: true });
        assert!(r.app.previewer.is_none());
        assert!(r.app.notices.iter().any(|n| n.contains("stopped unexpectedly")), "{:?}", r.app.notices);
        r.app.cmds.clear();
        r.key(k::KEY_space, " ");
        assert_eq!(sent(&mut r), ["open a"], "and Space opens a new one");
    }

    #[test]
    fn nothing_to_preview_in_an_empty_folder() {
        let mut r = Rig::new("empty");
        r.open(r.work());
        r.app.cmds.clear();
        r.key(k::KEY_space, " ");
        assert_eq!(previewing(&r), None);
        assert!(sent(&mut r).is_empty());
    }

    #[test]
    fn holding_escape_after_closing_leaves_the_selection() {
        let mut r = preview_rig("held-escape");
        let escape = |repeat| Input::Key { keysym: k::KEY_Escape, utf8: String::new(), mods: Mods::default(), repeat };
        r.key(k::KEY_space, " ");
        r.app.input(escape(false));
        assert_eq!(previewing(&r), None);
        r.app.input(escape(true));
        assert_eq!(r.selected_names(), ["a"], "the repeats don't reach the list");
        r.app.input(escape(false));
        assert!(r.selected_names().is_empty(), "a new press does");
    }

    #[test]
    fn right_clicking_a_selected_row_previews_that_row() {
        let mut r = preview_rig("right-click");
        r.app.select_all();
        r.app.resized(1000, 700, 1.0);
        let l = r.app.layout();
        let (x, y) = (l.list.x + 50, l.list.y + l.row_h + l.row_h / 2);
        r.app.input(Input::Move { x: x as f64, y: y as f64 });
        r.app.input(Input::Button { button: BTN_RIGHT, pressed: true });
        assert!(r.app.menu.is_some());
        assert_eq!(r.selected_names(), ["a", "b", "c"], "the selection stays");
        r.app.close_menu();
        r.app.action(Action::Preview);
        assert_eq!(previewing(&r).as_deref(), Some("b"));
    }

    #[test]
    fn the_context_menu_previews_and_doesnt_close_an_open_window() {
        let mut r = preview_rig("menu");
        r.key(k::KEY_Down, "");
        r.app.action(Action::Preview);
        assert_eq!(previewing(&r).as_deref(), Some("a"));
        r.key(k::KEY_Down, "");
        r.app.cmds.clear();
        r.app.action(Action::Preview);
        assert_eq!(previewing(&r).as_deref(), Some("b"));
        assert!(!sent(&mut r).contains(&"close".to_string()));
    }

    // ---- The preview window itself ----

    /// The preview window on `name` in a folder of plain files, its listing read.
    fn viewer_rig(tag: &str, name: &str) -> Rig {
        let mut r = Rig::new(tag);
        for name in ["a", "b", "c"] {
            fs::write(r.work().join(name), "x").unwrap();
        }
        r.app.start_viewer(r.work().join(name));
        r.pump_until("folder loaded", |a| !a.loading);
        r
    }

    fn showing(r: &Rig) -> Option<String> {
        r.app.preview.as_ref().map(|p| p.path.file_name().unwrap().to_string_lossy().into_owned())
    }

    #[test]
    fn the_window_shows_its_file_at_once_then_walks_its_folder() {
        let mut r = Rig::new("viewer-start");
        for name in ["a", "b", "c"] {
            fs::write(r.work().join(name), "x").unwrap();
        }
        r.app.start_viewer(r.work().join("b"));
        assert_eq!(showing(&r).as_deref(), Some("b"), "before the folder is read");
        assert!(matches!(r.app.cmds.last(), Some(Cmd::Title(t)) if t == "b"), "named for the file");
        r.pump_until("folder loaded", |a| !a.loading);
        assert_eq!(showing(&r).as_deref(), Some("b"), "the cursor landed on it");
        r.app.cmds.clear();
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Right, "");
        assert_eq!(showing(&r).as_deref(), Some("c"));
        r.key(k::KEY_Up, "");
        r.key(k::KEY_Left, "");
        r.key(k::KEY_Left, "");
        assert_eq!(showing(&r).as_deref(), Some("a"));
        assert_eq!(sent(&mut r), ["stepped c", "stepped b", "stepped a"], "each step is told to the list, and the ends stay put");
    }

    fn row_names(r: &Rig) -> Vec<String> {
        let l = r.app.listing.as_ref().unwrap();
        r.app.rows.iter().map(|&i| String::from_utf8_lossy(l.name(i)).into_owned()).collect()
    }

    #[test]
    fn the_window_walks_in_the_lists_order() {
        let z_a = SortSpec { key: SortKey::Name, descending: true };
        let mut r = viewer_rig("viewer-order", "a");
        r.app.fixed_sort = true;
        // The list went to a folder sorted Z to A, on the same file.
        r.app.on_msg(Msg::PreviewShow(r.work().join("a"), z_a));
        r.pump_until("sorted again", |a| !a.loading && a.sort == z_a && a.rows.len() == 3);
        r.idle();
        assert_eq!(row_names(&r), ["c", "b", "a"]);
        assert_eq!(r.app.cursor, 2, "still on its file");
        // The list's order wins over anything saved for the folder.
        r.app.folder_sorts.set(&r.work(), SortSpec::default());
        r.app.on_msg(Msg::PreviewShow(r.work().join("b"), z_a));
        r.idle();
        assert_eq!(r.app.sort, z_a);
        assert_eq!(showing(&r).as_deref(), Some("b"));
    }

    #[test]
    fn a_window_on_its_own_takes_the_folders_saved_order() {
        let z_a = SortSpec { key: SortKey::Name, descending: true };
        let mut r = Rig::new("viewer-own-order");
        for name in ["a", "b", "c"] {
            fs::write(r.work().join(name), "x").unwrap();
        }
        r.app.folder_sorts.set(&r.work(), z_a);
        r.app.start_viewer(r.work().join("a"));
        r.pump_until("folder loaded", |a| !a.loading);
        r.idle();
        assert_eq!(r.app.sort, z_a);
        assert_eq!(row_names(&r), ["c", "b", "a"]);
    }

    #[test]
    fn sorting_the_list_tells_an_open_window() {
        let mut r = Rig::new("list-sort-tells");
        for name in ["a", "b"] {
            fs::write(r.work().join(name), "x").unwrap();
        }
        r.app.go(Stop { dir: r.work(), cursor_name: None, search: None });
        r.pump_until("loaded", |a| !a.loading);
        r.app.previewer = Some(r.work().join("a"));
        r.app.cmds.clear();
        r.app.action(Action::SortBy(SortKey::Modified));
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::PreviewShow(p, s) if p.ends_with("a") && *s == SortKey::Modified.first_order())));
    }

    #[test]
    fn sorting_the_list_leaves_a_window_on_another_folder_alone() {
        let mut r = Rig::new("list-sort-elsewhere");
        fs::create_dir(r.work().join("other")).unwrap();
        fs::write(r.work().join("other/a"), "x").unwrap();
        r.app.go(Stop { dir: r.work(), cursor_name: None, search: None });
        r.pump_until("loaded", |a| !a.loading);
        r.app.previewer = Some(r.work().join("other/a"));
        r.app.cmds.clear();
        r.app.action(Action::SortBy(SortKey::Size));
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::PreviewShow(..))), "the window's folder isn't the one sorted");
    }

    #[test]
    fn the_window_follows_the_list_without_echoing() {
        let mut r = viewer_rig("viewer-follow", "a");
        r.app.cmds.clear();
        r.app.on_msg(Msg::PreviewShow(r.work().join("c"), SortSpec::default()));
        assert_eq!(showing(&r).as_deref(), Some("c"));
        assert_eq!(r.app.cursor, 2, "its own cursor moves too, for the arrows to go on from");
        assert!(sent(&mut r).is_empty(), "the list already knows");
        // The list went to another folder.
        let other = r.root.join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("z"), "x").unwrap();
        r.app.on_msg(Msg::PreviewShow(other.join("z"), SortSpec::default()));
        assert_eq!(showing(&r).as_deref(), Some("z"));
        let generation = r.app.preview_gen;
        r.pump_until("the other folder", |a| !a.loading && a.dir == other);
        r.pump_until("its size", |a| a.listing.as_ref().is_some_and(|l| a.rows.first().is_some_and(|&i| matches!(l.stat(i), Stat::Known { .. }))));
        r.idle();
        assert_eq!(showing(&r).as_deref(), Some("z"));
        assert_eq!(r.app.preview_gen, generation, "the folder arriving doesn't make it read the file again");
        assert!(sent(&mut r).iter().all(|c| !c.starts_with("stepped")));
    }

    #[test]
    fn a_hidden_file_is_shown_and_walked_from() {
        let mut r = Rig::new("viewer-hidden");
        for name in [".h", "a"] {
            fs::write(r.work().join(name), "x").unwrap();
        }
        r.app.start_viewer(r.work().join(".h"));
        r.pump_until("folder loaded", |a| !a.loading);
        assert_eq!(showing(&r).as_deref(), Some(".h"), "the listing didn't move it to another file");
        r.key(k::KEY_Down, "");
        assert_eq!(showing(&r).as_deref(), Some("a"));
    }

    #[test]
    fn space_escape_and_the_list_going_all_close_the_window() {
        for (tag, how) in [("viewer-space", 0), ("viewer-escape", 1), ("viewer-gone", 2), ("viewer-ctrl-w", 3)] {
            let mut r = viewer_rig(tag, "a");
            r.app.cmds.clear();
            match how {
                0 => r.key(k::KEY_space, " "),
                1 => r.key(k::KEY_Escape, ""),
                2 => r.app.on_msg(Msg::ListGone),
                _ => with_mods(&mut r, k::KEY_w, "w", Mods { ctrl: true, ..Mods::default() }),
            }
            assert_eq!(sent(&mut r), ["quit"], "{tag}");
        }
    }

    #[test]
    fn other_keys_do_nothing_in_the_window() {
        let mut r = viewer_rig("viewer-keys", "a");
        r.key(k::KEY_c, "c");
        r.key(k::KEY_Delete, "");
        r.key(k::KEY_F2, "");
        assert_eq!(r.app.cursor, 0, "typing didn't jump");
        assert!(r.app.jobs.is_empty(), "Delete didn't trash");
        assert!(matches!(r.app.edit, Edit::None), "F2 didn't rename");
        assert!(r.work().join("a").exists());
    }

    #[test]
    fn a_file_removed_underneath_moves_on_and_an_empty_folder_closes() {
        let mut r = viewer_rig("removed", "a");
        fs::remove_file(r.work().join("a")).unwrap();
        r.app.reload();
        r.pump_until("the next file", |a| a.preview.as_ref().is_some_and(|p| p.path.ends_with("b")));
        for name in ["b", "c"] {
            fs::remove_file(r.work().join(name)).unwrap();
        }
        r.app.cmds.clear();
        r.app.reload();
        r.pump_until("the window to close", |a| a.cmds.iter().any(|c| matches!(c, Cmd::Quit)));
    }

    #[test]
    fn a_file_overwritten_while_showing_is_read_again() {
        let mut r = viewer_rig("overwritten", "a");
        r.pump_until("a size for the first row", |a| a.listing.as_ref().is_some_and(|l| matches!(l.stat(a.rows[0]), Stat::Known { .. })));
        let before = r.app.preview_gen;
        // Nothing changed: reloading leaves it alone, so a busy folder doesn't restart it.
        r.app.reload();
        r.pump_until("the reload", |a| !a.loading);
        r.pump_until("the new size", |a| a.listing.as_ref().is_some_and(|l| matches!(l.stat(a.rows[0]), Stat::Known { .. })));
        r.idle();
        assert_eq!(r.app.preview_gen, before, "the same file isn't read twice");
        fs::write(r.work().join("a"), "a good deal longer").unwrap();
        r.app.reload();
        r.pump_until("reading it again", |a| a.preview_gen > before);
        assert_eq!(showing(&r).as_deref(), Some("a"));
    }

    #[test]
    fn a_report_from_before_a_key_press_doesnt_undo_it() {
        use crate::media::{PlayState, parts_for_test};
        use crate::preview::{Content, Event, Found};
        let mut r = viewer_rig("stale-report", "a");
        let generation = r.app.preview_gen;
        let (remote, frames) = parts_for_test();
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::VideoStarted { remote, frames } }));
        let playing = PlayState { position: 1.0, duration: 9.0, paused: false, volume: 100.0, muted: false, ended: false };
        let report = |state| Msg::Preview(Event { generation, found: Found::VideoState(state) });
        let shown = |r: &Rig| match &r.app.preview.as_ref().unwrap().content {
            Content::Video(video) => video.state,
            _ => panic!("no video"),
        };
        r.app.on_msg(report(playing));
        r.key(k::KEY_p, "p");
        assert!(shown(&r).paused);
        // On its way before the press landed.
        r.app.on_msg(report(PlayState { position: 2.0, ..playing }));
        assert!(shown(&r).paused, "the press stands");
        assert_eq!(shown(&r).position, 2.0, "and the time still moves");
        r.key(k::KEY_p, "p");
        assert!(!shown(&r).paused, "the second press undoes the first, rather than repeating it");
        // Once things have settled, the player is right about itself.
        std::thread::sleep(Duration::from_millis(300));
        r.app.on_msg(report(PlayState { paused: true, ..playing }));
        assert!(shown(&r).paused);
    }

    #[test]
    fn a_report_held_back_by_a_key_press_is_shown_once_the_press_settles() {
        use crate::media::{PlayState, parts_for_test};
        use crate::preview::{Content, Event, Found};
        let mut r = viewer_rig("held-report", "a");
        let generation = r.app.preview_gen;
        let (remote, frames) = parts_for_test();
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::VideoStarted { remote, frames } }));
        let playing = PlayState { position: 1.0, duration: 9.0, paused: false, volume: 100.0, muted: false, ended: false };
        let report = |state| Msg::Preview(Event { generation, found: Found::VideoState(state) });
        let shown = |r: &Rig| match &r.app.preview.as_ref().unwrap().content {
            Content::Video(video) => video.state,
            _ => panic!("no video"),
        };
        r.app.on_msg(report(playing));
        r.key(k::KEY_p, "p");
        assert!(shown(&r).paused);
        // The player answers inside the press's window that it's still playing, and, as nothing
        // changes after that, never says so again.
        r.app.on_msg(report(playing));
        assert!(shown(&r).paused, "the press stands for now");
        // Each wake the app asks for, in turn: one of them is for when the press settles.
        let limit = Instant::now() + Duration::from_millis(300);
        while shown(&r).paused {
            let due = r.app.next_deadline().filter(|&t| t <= limit).expect("a wake for the held report, when the press settles");
            r.app.on_timer(due);
        }
        assert!(!shown(&r).paused, "then the player's last word is shown");
    }

    #[test]
    fn a_press_with_no_answer_wakes_once_when_it_settles_and_keeps_what_was_asked() {
        use crate::media::{PlayState, parts_for_test};
        use crate::preview::{Content, Event, Found};
        let mut r = viewer_rig("quiet-press", "a");
        let generation = r.app.preview_gen;
        let (remote, frames) = parts_for_test();
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::VideoStarted { remote, frames } }));
        let playing = PlayState { position: 1.0, duration: 9.0, paused: false, volume: 100.0, muted: false, ended: false };
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::VideoState(playing) }));
        let shown = |r: &Rig| match &r.app.preview.as_ref().unwrap().content {
            Content::Video(video) => video.state,
            _ => panic!("no video"),
        };
        // Nothing else is due: the wake below is the press's.
        let limit = Instant::now() + Duration::from_millis(300);
        while let Some(due) = r.app.next_deadline().filter(|&t| t <= limit) {
            r.app.on_timer(due.max(Instant::now()));
        }
        assert!(r.app.next_deadline().is_none_or(|t| t > Instant::now() + Duration::from_millis(300)), "settled before the press");
        r.key(k::KEY_p, "p");
        // No report comes. The app wakes when the press settles, says the pause again in case the
        // first was lost, and then has no reason to wake for it again.
        let limit = Instant::now() + Duration::from_millis(300);
        let mut wakes = 0;
        while let Some(due) = r.app.next_deadline().filter(|&t| t <= limit) {
            r.app.on_timer(due.max(Instant::now()));
            wakes += 1;
            assert!(wakes < 10, "the settle wake doesn't repeat");
        }
        assert_eq!(wakes, 1, "one wake, when the press settles");
        assert!(shown(&r).paused, "what was asked for still shows");
        // A report that comes after a press has settled ends its wait, with no wake for it.
        r.key(k::KEY_m, "m");
        std::thread::sleep(Duration::from_millis(300));
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::VideoState(PlayState { paused: true, muted: true, ..playing }) }));
        assert!(r.app.next_deadline().is_none_or(|t| t > Instant::now() + Duration::from_millis(300)), "no wake once the player has answered");
    }

    #[test]
    fn an_animation_steps_through_its_frames_in_time_and_round_again() {
        use crate::preview::{Content, Event, Found, ImageBuf};
        let mut r = viewer_rig("animation", "a");
        let generation = r.app.preview_gen;
        let image = Arc::new(ImageBuf::animation_for_test(&[100, 300]));
        let start = Instant::now();
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::Full { image, size: 1 } }));
        let frame = |r: &Rig| r.app.preview.as_ref().unwrap().frame;
        assert_eq!(frame(&r), 0);
        let due = r.app.next_deadline().unwrap();
        assert!(due >= start + Duration::from_millis(100) && due <= Instant::now() + Duration::from_millis(100), "the first frame's time");
        r.app.on_timer(due - Duration::from_millis(1));
        assert_eq!(frame(&r), 0, "not yet");
        r.app.on_timer(due);
        assert_eq!(frame(&r), 1);
        assert_eq!(r.app.next_deadline(), Some(due + Duration::from_millis(300)), "timed from when it was due, so it doesn't drift");
        r.app.on_timer(due + Duration::from_millis(300));
        assert_eq!(frame(&r), 0, "round again");
        // Asleep for a minute: it carries on from now, rather than racing to catch up.
        let late = due + Duration::from_secs(60);
        r.app.on_timer(late);
        assert_eq!(frame(&r), 1);
        assert_eq!(r.app.next_deadline(), Some(late + Duration::from_millis(300)));
        assert!(matches!(r.app.preview.as_ref().unwrap().content, Content::Image { .. }));
    }

    fn still_for_test() -> crate::preview::Found {
        crate::preview::Found::Full { image: Arc::new(crate::preview::ImageBuf::animation_for_test(&[100, 100])), size: 1 }
    }

    #[test]
    fn a_photo_that_shows_before_the_folder_still_gets_its_neighbours_read() {
        let mut r = viewer_rig("ahead-late", "a");
        fs::write(r.work().join("a.png"), b"not read here").unwrap();
        r.app.reload();
        assert!(r.app.loading);
        let generation = r.app.preview_gen;
        r.app.on_msg(Msg::Preview(crate::preview::Event { generation, found: still_for_test() }));
        assert!(r.app.ahead.started().is_empty(), "nothing's known about the folder yet");
        r.pump_until("the neighbour's read", |a| a.ahead.started() == ["a.png"]);
    }

    #[test]
    fn nothing_on_a_share_is_read_ahead() {
        let mut r = viewer_rig("ahead-share", "a");
        fs::write(r.work().join("a.png"), b"not read here").unwrap();
        r.app.gvfs_root = Some(r.root.clone());
        r.app.reload();
        r.pump_until("loaded", |a| !a.loading && a.rows.len() > 1);
        let generation = r.app.preview_gen;
        r.app.on_msg(Msg::Preview(crate::preview::Event { generation, found: still_for_test() }));
        assert!(r.app.ahead.started().is_empty());
        r.app.gvfs_root = None;
        r.app.ahead = Default::default();
        r.app.on_msg(Msg::Preview(crate::preview::Event { generation, found: still_for_test() }));
        assert_eq!(r.app.ahead.started(), ["a.png"], "as it is anywhere else");
    }

    /// A viewer showing `text` as plain text or Markdown, painted once so it's laid out. The
    /// rig's own text has no fonts, so the document gets real ones, or none if there are none.
    fn doc_rig(tag: &str, text: &str, markdown: bool) -> Option<Rig> {
        use crate::preview::{Event, Found, Info};
        let (path, index) = crate::text::fc_match("sans")?;
        let mut ui = Text::new(14.0, true);
        ui.add_font(&path, index);
        let mut r = viewer_rig(tag, "a");
        r.app.doc_fonts = Some(crate::docview::Fonts::new(&ui, 1.0, false, None));
        let generation = r.app.preview_gen;
        let info = Info { mime: "text/plain".into(), description: String::new(), icon: crate::icons::Icon::Document, size: None, modified: None, thumbnail: None, folder: None };
        let doc = if markdown { crate::doc::markdown(text, false) } else { crate::doc::plain(text.to_string(), false) };
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::Doc { doc, info } }));
        paint_all(&mut r);
        Some(r)
    }

    /// Paints only what's said to have changed, over what was there, and checks that comes to the
    /// same picture as painting it all. Returns how much of the window was painted.
    fn paint_changes(r: &mut Rig, px: &mut [u32], step: &str) -> f64 {
        let (w, h) = (r.app.w, r.app.h);
        let mut painted = 0;
        for &clip in r.app.take_damage(false).within(Rect::new(0, 0, w, h)).rects() {
            painted += clip.w * clip.h;
            let mut canvas = crate::canvas::Canvas::new(px, w, h);
            canvas.set_clip(clip);
            r.app.paint(&mut canvas);
        }
        let mut whole = vec![0u32; (w * h) as usize];
        r.app.paint(&mut crate::canvas::Canvas::new(&mut whole, w, h));
        if let Some(i) = (0..whole.len()).find(|&i| whole[i] != px[i]) {
            panic!("{step}: {} pixels left wrong, the first at {}, {}", whole.iter().zip(px.iter()).filter(|(a, b)| a != b).count(), i as i32 % w, i as i32 / w);
        }
        painted as f64 / (w * h) as f64
    }

    #[test]
    fn painting_only_what_changed_leaves_the_same_picture_as_painting_it_all() {
        walk_painting_changes("paint-changes", None);
    }

    /// Its bar says what's picked, which changes with the cursor.
    #[test]
    fn a_chooser_painting_only_what_changed_keeps_its_bar_right() {
        use crate::chooser::Mode;
        walk_painting_changes("paint-chooser-open", Some(Mode::Open));
        walk_painting_changes("paint-chooser-folder", Some(Mode::Folder));
    }

    fn walk_painting_changes(tag: &str, chooser: Option<crate::chooser::Mode>) {
        let Some((font, index)) = crate::text::fc_match("sans") else { return };
        let mut r = Rig::new(tag);
        let choosing = chooser.is_some();
        if let Some(mode) = chooser {
            let spec = crate::chooser::Spec { mode, ..crate::chooser::Spec::default() };
            r.app.chooser = Some(crate::chooser::Chooser::new(spec, &[], None));
            r.open(r.work());
        }
        for i in 0..300 {
            let name = format!("{}{i:03}.txt", ["a", "a longer name ", "W", "one with rather a lot to say for itself in its name "][i % 4]);
            // All one size in a chooser, so only its own words tell one pick from the next.
            fs::write(r.work().join(name), vec![b'x'; if choosing { 0 } else { i * 37 }]).unwrap();
            if i % 9 == 0 {
                fs::create_dir(r.work().join(format!("b{i:03}"))).unwrap();
            }
        }
        r.app.text.add_font(&font, index);
        r.app.resized(1600, 700, 1.0);
        r.app.reload();
        r.pump_until("loaded", |a| !a.loading && a.rows.len() > if choosing { 30 } else { 300 });
        let mut px = vec![0u32; 1600 * 700];
        r.app.invalidate_all();
        paint_changes(&mut r, &mut px, "at first");
        // The same walk every time: a small generator, so a failure can be run again.
        let mut seed = 7u32;
        let mut roll = |n: u32| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) % n
        };
        let l = r.app.layout();
        for i in 0..400 {
            let what = roll(13);
            match what {
                0 | 1 => r.key(k::KEY_Down, ""),
                2 => r.key(k::KEY_Up, ""),
                3 => r.key(k::KEY_Page_Down, ""),
                4 => r.key(k::KEY_Page_Up, ""),
                5 => r.app.step(1, Mods { shift: true, ..Mods::default() }),
                6 => r.app.scroll_to(roll(5000) as f64),
                7 => {
                    let at = r.app.scroll + roll(90) as f64 - 45.0;
                    r.app.scroll_to(at);
                }
                8 => {
                    r.app.pointer = (l.list.x + roll(l.list.w as u32) as i32, l.list.y + roll(l.list.h as u32) as i32);
                    let hit = r.app.hit(r.app.pointer.0, r.app.pointer.1);
                    r.app.set_hover(hit);
                }
                9 => r.key(if roll(2) == 0 { k::KEY_Home } else { k::KEY_End }, ""),
                10 => r.app.select_all(),
                11 => r.key(k::KEY_Tab, ""),
                _ => r.pump_until("sizes read", |_| true),
            }
            paint_changes(&mut r, &mut px, &format!("step {i}, a {what}"));
        }
        if choosing {
            return;
        }
        // A row's scroll paints the columns, not the blank between them.
        r.app.set_hover(Hit::None);
        r.app.pointer = (-1, -1);
        r.key(k::KEY_End, "");
        (0..60).for_each(|_| r.key(k::KEY_Up, ""));
        r.pump_until("sizes read", |_| true);
        paint_changes(&mut r, &mut px, "settled");
        r.key(k::KEY_Up, "");
        let part = paint_changes(&mut r, &mut px, "one more row");
        assert!(part > 0.0 && part < 0.5, "painted {part:.2} of the window");
    }

    fn paint_all(r: &mut Rig) {
        let (w, h) = (r.app.w, r.app.h);
        let mut pixels = vec![0u32; (w * h) as usize];
        let mut canvas = crate::canvas::Canvas::new(&mut pixels, w, h);
        canvas.set_clip(Rect::new(0, 0, w, h));
        r.app.paint(&mut canvas);
    }

    /// Where the `col`th character of the document's `line`th line is, in the window, from the
    /// left of a monospaced character.
    fn doc_point(r: &mut Rig, line: usize, col: f32) -> (f64, f64) {
        let area = r.app.doc_area();
        let p = r.app.preview.as_ref().unwrap();
        let l = &p.doc_layout.as_ref().unwrap().lines[line];
        let x = l.pieces[0].x;
        let (y, scroll) = (l.y + l.h / 2, p.scroll as i32);
        let advance = r.app.doc_fonts.as_mut().unwrap().get(crate::docview::Face::Mono).measure("0");
        ((area.x as f32 + x + advance * col + 1.0) as f64, (area.y + y - scroll) as f64)
    }

    fn copied(r: &mut Rig) -> Option<String> {
        r.app.cmds.clear();
        r.ctrl(k::KEY_c);
        r.app.cmds.iter().find_map(|c| match c {
            Cmd::SetClipboard(offers) => Some(String::from_utf8(offers[0].1.clone()).unwrap()),
            _ => None,
        })
    }

    fn click_at(r: &mut Rig, (x, y): (f64, f64)) {
        r.app.input(Input::Move { x, y });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
    }

    #[test]
    fn dragging_over_a_text_preview_selects_and_ctrl_c_copies_it() {
        let Some(mut r) = doc_rig("doc-select", "DB_HOST=localhost\nDB_PASS=hunter2\n\tand a tab\n", false) else { return };
        assert_eq!(copied(&mut r), None, "nothing selected, nothing copied");
        // From the start of the first line to the middle of the second.
        let (from, to) = (doc_point(&mut r, 0, 0.0), doc_point(&mut r, 1, 7.0));
        r.app.input(Input::Move { x: from.0, y: from.1 });
        assert_eq!(r.app.pointer_cursor, Cursor::Text, "the pointer shows the text can be selected");
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Move { x: to.0, y: to.1 });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(copied(&mut r).as_deref(), Some("DB_HOST=localhost\nDB_PASS"));
        // Shift+click carries it on to the end of the tab's line.
        r.app.input(Input::Mods(Mods { shift: true, ..Mods::default() }));
        let at = doc_point(&mut r, 2, 40.0);
        click_at(&mut r, at);
        r.app.input(Input::Mods(Mods::default()));
        assert_eq!(copied(&mut r).as_deref(), Some("DB_HOST=localhost\nDB_PASS=hunter2\n\tand a tab"), "the tab copies as a tab");
        // A double click takes a word, and a third the line.
        let on = doc_point(&mut r, 1, 10.0);
        click_at(&mut r, on);
        click_at(&mut r, on);
        assert_eq!(copied(&mut r).as_deref(), Some("hunter2"));
        click_at(&mut r, on);
        assert_eq!(copied(&mut r).as_deref(), Some("DB_PASS=hunter2"));
        // A single click elsewhere lets go of it.
        std::thread::sleep(Duration::from_millis(450));
        click_at(&mut r, on);
        assert_eq!(copied(&mut r), None);
        // Ctrl+A takes the lot.
        r.ctrl(k::KEY_a);
        assert_eq!(copied(&mut r).as_deref(), Some("DB_HOST=localhost\nDB_PASS=hunter2\n\tand a tab\n"));
        // Shift+click after it takes less: from the start to the click.
        r.app.input(Input::Mods(Mods { shift: true, ..Mods::default() }));
        let at = doc_point(&mut r, 1, 7.0);
        click_at(&mut r, at);
        r.app.input(Input::Mods(Mods::default()));
        assert_eq!(copied(&mut r).as_deref(), Some("DB_HOST=localhost\nDB_PASS"));
        // Over the title, the pointer is the usual one.
        r.app.input(Input::Move { x: 40.0, y: 4.0 });
        assert_eq!(r.app.pointer_cursor, Cursor::Default);
    }

    #[test]
    fn a_selection_is_kept_through_a_resize_and_dropped_for_a_new_file() {
        use crate::preview::{Event, Found, Info};
        let long = format!("{}\nnext\n", "word ".repeat(80));
        let Some(mut r) = doc_rig("doc-select-resize", &long, false) else { return };
        let at = doc_point(&mut r, 0, 0.0);
        click_at(&mut r, at);
        r.app.input(Input::Mods(Mods { shift: true, ..Mods::default() }));
        let lines = r.app.preview.as_ref().unwrap().doc_layout.as_ref().unwrap().lines.len();
        let at = doc_point(&mut r, lines - 1, 2.0);
        click_at(&mut r, at);
        r.app.input(Input::Mods(Mods::default()));
        let want = format!("{}\nne", "word ".repeat(80));
        assert_eq!(copied(&mut r).as_deref(), Some(want.as_str()), "a wrapped line copies as one");
        let (w, h) = (r.app.w, r.app.h);
        r.app.resized(w / 2, h, 1.0);
        paint_all(&mut r);
        assert_eq!(copied(&mut r).as_deref(), Some(want.as_str()), "the same text, laid out again");
        let generation = r.app.preview_gen;
        let info = Info { mime: "text/plain".into(), description: String::new(), icon: crate::icons::Icon::Document, size: None, modified: None, thumbnail: None, folder: None };
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::Doc { doc: crate::doc::plain("other".into(), false), info } }));
        assert_eq!(copied(&mut r), None, "what was selected isn't in what's showing now");
    }

    fn press(r: &mut Rig, sym: u32, ctrl: bool, shift: bool) {
        r.app.key(sym, "", Mods { ctrl, shift, ..Mods::default() });
    }

    fn caret_at(r: &Rig) -> Option<usize> {
        r.app.preview.as_ref().and_then(|p| p.caret).map(|c| c.caret.at)
    }

    #[test]
    fn caret_mode_selects_part_of_a_line_from_the_keyboard() {
        let Some(mut r) = doc_rig("caret-keys", "DB_HOST=localhost\nDB_PASS=hunter2\n", false) else { return };
        assert_eq!(caret_at(&r), None, "off until F7");
        press(&mut r, k::KEY_F7, false, false);
        assert_eq!(caret_at(&r), Some(0), "at the start of the visible text");
        press(&mut r, k::KEY_Right, true, false);
        assert_eq!(caret_at(&r), Some(7), "past DB_HOST");
        press(&mut r, k::KEY_End, false, true);
        assert_eq!(copied(&mut r).as_deref(), Some("=localhost"), "Shift+End selects to the line's end");
        // Down without Shift lets the selection go, and keeps to the column over a shorter line.
        press(&mut r, k::KEY_Down, false, false);
        assert_eq!(copied(&mut r), None);
        assert_eq!(caret_at(&r), Some(18 + 15), "the end of the shorter line");
        press(&mut r, k::KEY_Left, true, true);
        assert_eq!(copied(&mut r).as_deref(), Some("hunter2"), "Ctrl+Shift+Left takes the word before");
        press(&mut r, k::KEY_Left, false, true);
        assert_eq!(copied(&mut r).as_deref(), Some("=hunter2"), "and Shift+Left grows it from where it started");
        press(&mut r, k::KEY_Home, false, true);
        assert_eq!(copied(&mut r).as_deref(), Some("DB_PASS=hunter2"));
        press(&mut r, k::KEY_Up, false, true);
        assert_eq!(copied(&mut r).as_deref(), Some("DB_HOST=localhost\nDB_PASS=hunter2"), "a line up, from the same start");
        press(&mut r, k::KEY_End, true, false);
        assert_eq!(caret_at(&r), Some(34), "Ctrl+End: the end, past the last break");
        press(&mut r, k::KEY_Home, true, true);
        assert_eq!(copied(&mut r).as_deref(), Some("DB_HOST=localhost\nDB_PASS=hunter2\n"), "Ctrl+Shift+Home: all of it");
        // Escape turns caret mode off and leaves the window open; the next one closes it.
        r.app.cmds.clear();
        r.key(k::KEY_Escape, "");
        assert!(caret_at(&r).is_none() && !r.app.cmds.iter().any(|c| matches!(c, Cmd::Quit)));
        assert_eq!(copied(&mut r).as_deref(), Some("DB_HOST=localhost\nDB_PASS=hunter2\n"), "what's selected stays selected");
        press(&mut r, k::KEY_F7, false, false);
        press(&mut r, k::KEY_F7, false, false);
        assert!(caret_at(&r).is_none(), "F7 turns it off too");
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::Quit)));
        r.key(k::KEY_Escape, "");
        assert!(matches!(r.app.cmds.last(), Some(Cmd::Quit)), "closed");
    }

    #[test]
    fn caret_mode_repaints_only_the_caret_lines_and_only_on_a_change() {
        let text: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let Some(mut r) = doc_rig("caret-paint", &text, false) else { return };
        let area = r.app.doc_area();
        press(&mut r, k::KEY_F7, false, false);
        paint_all(&mut r);
        r.app.dirty = Rect::default();
        press(&mut r, k::KEY_Left, false, false);
        press(&mut r, k::KEY_Up, false, false);
        press(&mut r, k::KEY_Home, false, false);
        assert!(r.app.dirty.is_empty(), "nothing moved, nothing painted: {:?}", r.app.dirty);
        press(&mut r, k::KEY_Down, false, false);
        let h = r.app.preview.as_ref().unwrap().doc_layout.as_ref().unwrap().lines[0].h;
        assert!(!r.app.dirty.is_empty() && r.app.dirty.h <= h * 2, "the two lines: {:?}", r.app.dirty);
        // Off the bottom, the view scrolls to keep it in sight.
        press(&mut r, k::KEY_End, true, false);
        let p = r.app.preview.as_ref().unwrap();
        let (layout, line) = (p.doc_layout.as_ref().unwrap(), p.caret.unwrap().caret.line);
        let l = &layout.lines[line];
        assert!(p.scroll > 0.0 && l.y as f64 >= p.scroll && (l.y + l.h) as f64 <= p.scroll + area.h as f64, "in view: {} at {}", l.y, p.scroll);
        // Back to the top with Ctrl+Home.
        press(&mut r, k::KEY_Home, true, false);
        assert_eq!((caret_at(&r), r.app.preview.as_ref().unwrap().scroll), (Some(0), 0.0));
    }

    /// The colour painted at a point of the window.
    fn pixel_at(r: &mut Rig, x: i32, y: i32) -> u32 {
        let (w, h) = (r.app.w, r.app.h);
        let mut pixels = vec![0u32; (w * h) as usize];
        let mut canvas = crate::canvas::Canvas::new(&mut pixels, w, h);
        canvas.set_clip(Rect::new(0, 0, w, h));
        r.app.paint(&mut canvas);
        pixels[(y * w + x) as usize] & 0xffffff
    }

    #[test]
    fn the_caret_is_drawn_only_in_caret_mode_and_a_click_moves_it() {
        let Some(mut r) = doc_rig("caret-draw", "    spaced\nnext\n", false) else { return };
        let (x, y) = doc_point(&mut r, 0, 0.0);
        let (x, y) = (x as i32 - 1, y as i32);
        let (base, text) = (r.app.colors.base, r.app.colors.foreground);
        assert_eq!(pixel_at(&mut r, x, y), base, "no caret while it's off");
        press(&mut r, k::KEY_F7, false, false);
        assert_eq!(pixel_at(&mut r, x, y), text, "the caret, in the text's colour");
        // At the start of a selection, the half over it is in the selection's text colour.
        press(&mut r, k::KEY_Right, false, false);
        press(&mut r, k::KEY_Left, false, true);
        assert_eq!(caret_at(&r), Some(0));
        let (selection, on_selection) = (r.app.colors.selection, r.app.colors.on_selection);
        assert_eq!(pixel_at(&mut r, x, y), on_selection, "over the selection, in its text colour");
        assert_eq!(pixel_at(&mut r, x - 1, y), text, "beside it, in the text's colour");
        assert_eq!(pixel_at(&mut r, x + 3, y), selection);
        // A click puts the caret where it was.
        let at = doc_point(&mut r, 1, 2.0);
        click_at(&mut r, at);
        let p = r.app.preview.as_ref().unwrap();
        assert_eq!(p.caret.map(|c| (c.caret.at, c.caret.line)), Some((11 + 2, 1)));
        press(&mut r, k::KEY_End, false, true);
        assert_eq!(copied(&mut r).as_deref(), Some("xt"));
    }

    #[test]
    fn a_word_or_line_clicked_in_caret_mode_grows_from_its_start_with_shift() {
        let Some(mut r) = doc_rig("caret-click-word", "DB_PASS=hunter2 more\nnext line\n", false) else { return };
        press(&mut r, k::KEY_F7, false, false);
        // A double click in the middle of hunter2.
        let on = doc_point(&mut r, 0, 11.0);
        click_at(&mut r, on);
        click_at(&mut r, on);
        assert_eq!(copied(&mut r).as_deref(), Some("hunter2"));
        assert_eq!(caret_at(&r), Some(15), "the caret at the word's end");
        press(&mut r, k::KEY_Right, false, true);
        assert_eq!(copied(&mut r).as_deref(), Some("hunter2 "), "Shift+Right takes one more");
        let line = a11y_snapshot(&mut r.app).get(crate::a11y::PREVIEW_CARET_LINE).unwrap().field.clone().unwrap();
        assert_eq!((line.caret, line.anchor), (16, 8), "a screen reader has the same ends");
        // A third click takes the line, and Shift+Left gives back its last character.
        std::thread::sleep(Duration::from_millis(450));
        click_at(&mut r, on);
        click_at(&mut r, on);
        click_at(&mut r, on);
        assert_eq!(caret_at(&r), Some(20));
        press(&mut r, k::KEY_Left, false, true);
        assert_eq!(copied(&mut r).as_deref(), Some("DB_PASS=hunter2 mor"));
    }

    #[test]
    fn escape_held_in_caret_mode_leaves_it_without_closing_the_window() {
        let Some(mut r) = doc_rig("caret-escape-repeat", "some text\n", false) else { return };
        press(&mut r, k::KEY_F7, false, false);
        r.app.cmds.clear();
        r.key(k::KEY_Escape, "");
        assert_eq!(caret_at(&r), None);
        r.app.key_is_repeat = true;
        for _ in 0..5 {
            r.key(k::KEY_Escape, "");
        }
        r.app.key_is_repeat = false;
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::Quit)), "the repeats are swallowed");
        r.key(k::KEY_Escape, "");
        assert!(matches!(r.app.cmds.last(), Some(Cmd::Quit)), "a second press closes it");
        // Escape repeating without having just left caret mode still closes, as it did.
        let Some(mut r) = doc_rig("caret-escape-plain", "some text\n", false) else { return };
        r.app.key_is_repeat = true;
        r.key(k::KEY_Escape, "");
        assert!(matches!(r.app.cmds.last(), Some(Cmd::Quit)));
    }

    #[test]
    fn ctrl_a_in_caret_mode_puts_the_caret_at_the_end_to_grow_back_from() {
        let Some(mut r) = doc_rig("caret-ctrl-a", "one two\nthree\n", false) else { return };
        press(&mut r, k::KEY_F7, false, false);
        press(&mut r, k::KEY_Right, false, false);
        r.ctrl(k::KEY_a);
        assert_eq!(caret_at(&r), Some(14));
        assert_eq!(r.app.preview.as_ref().unwrap().scroll, 0.0);
        press(&mut r, k::KEY_Left, false, true);
        assert_eq!(copied(&mut r).as_deref(), Some("one two\nthree"), "Shift+Left gives back the last break");
    }

    #[test]
    fn ctrl_a_in_caret_mode_leaves_the_view_where_it_is() {
        let text: String = (0..300).map(|i| format!("line {i}\n")).collect();
        let Some(mut r) = doc_rig("caret-ctrl-a-view", &text, false) else { return };
        press(&mut r, k::KEY_F7, false, false);
        r.ctrl(k::KEY_a);
        let p = r.app.preview.as_ref().unwrap();
        assert_eq!((caret_at(&r), p.scroll), (Some(p.doc_layout.as_ref().unwrap().total), 0.0), "the caret at the end, the view at the top");
        press(&mut r, k::KEY_Left, false, true);
        assert!(r.app.preview.as_ref().unwrap().scroll > 0.0, "the next arrow goes to the caret");
    }

    #[test]
    fn a_resize_leaves_a_caret_scrolled_away_where_it_is() {
        let text: String = (0..300).map(|i| format!("line {i}\n")).collect();
        let Some(mut r) = doc_rig("caret-relayout-away", &text, false) else { return };
        press(&mut r, k::KEY_F7, false, false);
        // The wheel takes the view well past the caret, on the first line.
        r.app.preview_scroll(60.0, 0.0);
        let scrolled = r.app.preview.as_ref().unwrap().scroll;
        assert!(scrolled > 1000.0);
        let (w, h) = (r.app.w, r.app.h);
        r.app.resized(w - 40, h, 1.0);
        paint_all(&mut r);
        let p = r.app.preview.as_ref().unwrap();
        assert_eq!(p.caret.unwrap().caret.at, 0);
        assert!(p.scroll > 1000.0, "not snapped back to the caret: {}", p.scroll);
    }

    #[test]
    fn caret_mode_takes_the_arrows_and_escape_off_the_preview_buttons() {
        use crate::a11y::{PREVIEW_CLOSE, PREVIEW_NEXT, PREVIEW_PREVIOUS};
        let Some(mut r) = doc_rig("caret-hints", "text\n", false) else { return };
        let keys = |s: &crate::a11y::Snapshot| [PREVIEW_PREVIOUS, PREVIEW_NEXT, PREVIEW_CLOSE].map(|id| s.get(id).unwrap().action.unwrap().keys);
        assert_eq!(keys(&a11y_snapshot(&mut r.app)), ["Left", "Right", "Escape"]);
        press(&mut r, k::KEY_F7, false, false);
        assert_eq!(keys(&a11y_snapshot(&mut r.app)), ["", "", ""]);
    }

    #[test]
    fn a_resize_keeps_the_caret_at_a_wrapped_lines_end_in_view_and_tells_a_new_line() {
        let text = format!("{}\n{}", "word ".repeat(80), "line\n".repeat(300));
        let Some(mut r) = doc_rig("caret-relayout", &text, false) else { return };
        press(&mut r, k::KEY_F7, false, false);
        press(&mut r, k::KEY_End, false, false);
        let end = r.app.preview.as_ref().unwrap().caret.unwrap().caret;
        assert_eq!(end.line, 0, "the end of the first wrapped line");
        let before = a11y_snapshot(&mut r.app);
        let (w, h) = (r.app.w, r.app.h);
        // A pixel narrower: laid out again, with the same number of columns.
        r.app.resized(w - 1, h, 1.0);
        paint_all(&mut r);
        let p = r.app.preview.as_ref().unwrap();
        let (layout, c) = (p.doc_layout.as_ref().unwrap(), p.caret.unwrap().caret);
        let l = &layout.lines[c.line];
        assert_eq!(c.at, end.at, "the same place in the text");
        assert!(l.end == crate::docview::End::Wrap && l.at + l.len() == c.at, "still drawn at a line's end");
        // Down at the bottom, then a resize: still in view.
        press(&mut r, k::KEY_End, true, false);
        r.app.resized(w / 2, h, 1.0);
        paint_all(&mut r);
        let p = r.app.preview.as_ref().unwrap();
        let (layout, c) = (p.doc_layout.as_ref().unwrap(), p.caret.unwrap().caret);
        let l = &layout.lines[c.line];
        let area = r.app.doc_area();
        assert!(l.y as f64 >= p.scroll && (l.y + l.h) as f64 <= p.scroll + area.h as f64, "in view after the resize");
        assert_ne!(a11y_snapshot(&mut r.app).edit_gen, before.edit_gen);
        // The first: laid out again at the same index, still a new line to a screen reader.
        press(&mut r, k::KEY_Home, true, false);
        let s = a11y_snapshot(&mut r.app);
        r.app.resized(w, h, 1.0);
        paint_all(&mut r);
        assert_ne!(a11y_snapshot(&mut r.app).edit_gen, s.edit_gen, "laid out again, so not an edit");
    }

    #[test]
    fn a_screen_reader_hears_caret_mode_and_the_line_the_caret_is_on() {
        use crate::a11y::{Focus, PREVIEW, PREVIEW_CARET_LINE};
        let Some(mut r) = doc_rig("caret-a11y", "first line\n\n| A | B |\n|---|---|\n| x | y |\n", true) else { return };
        let off = a11y_snapshot(&mut r.app);
        assert!(off.get(PREVIEW_CARET_LINE).is_none() && off.focus == Focus::Node(PREVIEW));
        press(&mut r, k::KEY_F7, false, false);
        let on = a11y_snapshot(&mut r.app);
        let line = on.get(PREVIEW_CARET_LINE).expect("the caret's line");
        assert_eq!(on.focus, Focus::Node(PREVIEW_CARET_LINE), "it has the keyboard");
        assert_eq!((line.field.as_ref().unwrap().text.as_str(), line.field.as_ref().unwrap().caret), ("first line", 0));
        assert!(on.get(PREVIEW).unwrap().children.contains(&PREVIEW_CARET_LINE));
        assert_eq!(on.news_since(&off), [("Caret mode on".to_string(), false)]);
        // Down to the table's header, then Shift+Right: the line, its caret and selection.
        press(&mut r, k::KEY_Down, false, false);
        press(&mut r, k::KEY_Right, false, true);
        let moved = a11y_snapshot(&mut r.app);
        let f = moved.get(PREVIEW_CARET_LINE).unwrap().field.clone().unwrap();
        assert_eq!((f.text.as_str(), f.caret, f.anchor), ("A B", 1, 0));
        assert_ne!(moved.edit_gen, on.edit_gen, "another line, not an edit of the first");
        press(&mut r, k::KEY_F7, false, false);
        let back = a11y_snapshot(&mut r.app);
        assert!(back.get(PREVIEW_CARET_LINE).is_none() && back.focus == Focus::Node(PREVIEW));
        assert_eq!(back.news_since(&moved), [("Caret mode off".to_string(), false)]);
    }

    #[test]
    fn a_scroll_before_the_first_layout_isnt_lost() {
        use crate::preview::{Event, Found, Info};
        let mut r = viewer_rig("early-scroll", "a");
        let generation = r.app.preview_gen;
        let text = (0..2000).map(|i| format!("line {i}\n")).collect::<String>();
        let info = Info { mime: "text/plain".into(), description: String::new(), icon: crate::icons::Icon::Document, size: None, modified: None, thumbnail: None, folder: None };
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::Doc { doc: crate::doc::plain(text, false), info } }));
        r.key(k::KEY_End, "");
        let (w, h) = (r.app.w, r.app.h);
        let mut pixels = vec![0u32; (w * h) as usize];
        let mut canvas = crate::canvas::Canvas::new(&mut pixels, w, h);
        canvas.set_clip(Rect::new(0, 0, w, h));
        r.app.paint(&mut canvas);
        let p = r.app.preview.as_ref().unwrap();
        let height = p.doc_layout.as_ref().unwrap().height;
        assert!(height > h, "longer than the window");
        assert!(p.scroll > (height - h) as f64 - 1.0, "at the end: {} of {height}", p.scroll);
    }

    #[test]
    fn a_pdf_keeps_its_place_and_its_pages_through_a_resize() {
        use crate::preview::{Content, Event, Found, Info};
        use crate::tools::Page;
        let mut r = viewer_rig("pdf-resize", "a");
        let generation = r.app.preview_gen;
        let info = Info { mime: "application/pdf".into(), description: String::new(), icon: crate::icons::Icon::Document, size: None, modified: None, thumbnail: None, folder: None };
        let pages = vec![Page { w: 612.0, h: 792.0, turned: false }; 20];
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::Pdf { pages, info } }));
        let pdf = |r: &Rig| match &r.app.preview.as_ref().unwrap().content {
            Content::Pdf(pdf) => (pdf.drawing_page(), r.app.preview.as_ref().unwrap().scroll),
            _ => panic!("not a PDF"),
        };
        assert_eq!(pdf(&r).0, Some(0), "the first page is drawn first");
        r.key(k::KEY_End, "");
        let (drawing, at_end) = pdf(&r);
        assert_eq!(drawing, Some(19), "then the last, once it's scrolled to");
        // Half as wide: the pages are half as tall, so the old scroll is past the new end.
        let (w, h) = (r.app.w, r.app.h);
        r.app.resized(w / 2, h, 1.0);
        let (drawing, scroll) = pdf(&r);
        assert!(scroll < at_end * 0.6 && scroll > at_end * 0.4, "the same place, at the new size: {scroll} from {at_end}");
        assert_eq!(drawing, Some(19), "still drawing what's in view, at the new width");
    }

    #[test]
    fn scrolling_a_pdf_repaints_the_page_number_below_it() {
        use crate::preview::{Event, Found, Info};
        use crate::tools::Page;
        let mut r = viewer_rig("pdf-footer", "a");
        let generation = r.app.preview_gen;
        let info = Info { mime: "application/pdf".into(), description: String::new(), icon: crate::icons::Icon::Document, size: None, modified: None, thumbnail: None, folder: None };
        r.app.on_msg(Msg::Preview(Event { generation, found: Found::Pdf { pages: vec![Page { w: 612.0, h: 792.0, turned: false }; 10], info } }));
        // The footer is the whole width of the bottom of the window.
        let footer = |d: Rect, r: &Rig| d.bottom() >= r.app.h && d.x <= 0 && d.right() >= r.app.w;
        r.app.dirty = Rect::default();
        r.key(k::KEY_Page_Down, "");
        assert!(footer(r.app.dirty, &r), "by a key: {:?}", r.app.dirty);
        r.app.dirty = Rect::default();
        r.app.input(Input::Scroll { lines: 1.0, pixels: 0.0 });
        assert!(footer(r.app.dirty, &r), "and by the wheel: {:?}", r.app.dirty);
    }

    fn stick(r: &Rig, label: Option<&str>, mount: Option<&Path>, locked: bool) -> Volume {
        let _ = r;
        Volume { block: format!("/b/{}", label.unwrap_or("none")), drive: "/d/stick".into(), label: label.map(String::from), size: 8_000_000_000, mount: mount.map(Path::to_path_buf), locked, unlocked: false, removable: true, formattable: true, identity: gannet_core::disks::Identity { id: "stick".into(), size: 1, media_detected: 1 } }
    }

    fn drive_rig(tag: &str) -> Rig {
        let mut r = Rig::new(tag);
        let home = r.root.join("home");
        fs::create_dir_all(&home).unwrap();
        r.app.standard_places = vec![Place { label: "Home".into(), path: home, kind: PlaceKind::Home, volume: None }];
        r
    }

    fn share(name: &str, path: &Path) -> Share {
        Share { name: name.into(), label: name.into(), path: path.to_path_buf(), start: path.to_path_buf(), kind: "sftp".into(), backend: ":1.0".into(), object: "/org/gtk/vfs/mount/1".into() }
    }

    #[test]
    fn shares_show_under_network_after_the_drives_and_one_gone_sends_the_window_home() {
        let mut r = drive_rig("shares-sidebar");
        let photos_at = r.root.join("media/PHOTOS");
        fs::create_dir_all(&photos_at).unwrap();
        let nas = r.root.join("gvfs/smb-share:server=nas,share=photos");
        fs::create_dir_all(nas.join("2024")).unwrap();
        let box_ = r.root.join("gvfs/sftp:host=box");
        fs::create_dir_all(&box_).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&photos_at), false)]));
        r.app.on_msg(Msg::Shares(vec![share("box", &box_), share("photos on nas", &nas)]));
        let at = |r: &Rig, label: &str| r.app.places.iter().position(|p| p.label == label).unwrap();
        let (photos, first) = (at(&r, "PHOTOS"), at(&r, "box"));
        assert!(photos < first && first + 1 == at(&r, "photos on nas"), "the shares come last, in the order sent");
        assert_eq!(r.app.sidebar_headings().last(), Some(&(first, "Network")), "under a heading of their own");
        assert!(r.app.eject_rect(first).is_some() && r.app.place_has_menu(first), "each has a disconnect button and a menu");
        // Drives coming and going, and pins changing, leave the shares be.
        r.app.on_msg(Msg::Volumes(vec![]));
        assert_eq!(r.app.places.iter().filter(|p| p.kind == PlaceKind::Network).count(), 2);
        r.app.navigate(nas.join("2024"), None);
        r.pump_until("on the share", |a| !a.loading);
        r.app.on_msg(Msg::Shares(vec![share("box", &box_)]));
        assert_eq!(r.app.dir, r.root.join("home"), "a share that's gone takes the window home");
        r.app.on_msg(Msg::Shares(vec![]));
        assert!(r.app.sidebar_headings().iter().all(|(_, h)| *h != "Network"), "no shares, no heading");
    }

    #[test]
    fn a_share_gone_from_elsewhere_lets_go_of_its_folders_even_from_another() {
        let mut r = drive_rig("shares-gone-held");
        let nas = r.root.join("gvfs/sftp:host=nas");
        fs::create_dir_all(nas.join("docs")).unwrap();
        let box_ = r.root.join("gvfs/sftp:host=box");
        fs::create_dir_all(&box_).unwrap();
        r.app.on_msg(Msg::Volumes(vec![]));
        r.app.on_msg(Msg::Shares(vec![share("box", &box_), share("nas", &nas)]));
        for dir in [nas.clone(), nas.join("docs"), box_.clone(), r.root.join("home")] {
            r.app.navigate(dir, None);
            r.pump_until("read", |a| !a.loading);
        }
        let held = |a: &App, on: &Path| a.cache.iter().filter(|c| c.listing.dir.starts_with(on)).count();
        assert_eq!(held(&r.app, &nas), 2, "the share's folders are remembered");
        // Disconnected with gio, say, while the window is somewhere else.
        r.app.on_msg(Msg::Shares(vec![share("box", &box_)]));
        assert_eq!(held(&r.app, &nas), 0, "GVfs's helper would hold them open as long as Gannet does");
        assert_eq!(held(&r.app, &box_), 1, "another share's are kept");
        assert_eq!(r.app.dir, r.root.join("home"));
    }

    #[test]
    fn a_share_opened_at_its_home_is_the_place_showing() {
        let mut r = drive_rig("shares-here");
        let nas = r.root.join("gvfs/sftp:host=nas");
        let home = nas.join("home/mike");
        fs::create_dir_all(home.join("docs")).unwrap();
        r.app.on_msg(Msg::Volumes(vec![]));
        r.app.on_msg(Msg::Shares(vec![Share { start: home.clone(), ..share("nas", &nas) }]));
        let i = r.app.places.iter().position(|p| p.kind == PlaceKind::Network).unwrap();
        r.app.open_place(i);
        r.pump_until("opened", |a| !a.loading);
        assert_eq!(r.app.dir, home);
        assert!(r.app.is_here(&r.app.places[i]), "the share's row shows it's where the window is");
        r.key(k::KEY_F6, "");
        assert_eq!(r.app.side_focus(), Some(i), "and F6 starts on it");
        r.key(k::KEY_F6, "");
        r.app.navigate(home.join("docs"), None);
        r.pump_until("deeper", |a| !a.loading);
        assert!(!r.app.is_here(&r.app.places[i]), "a folder further in isn't the share, as with drives");
        // What's dropped on its row goes where it opens, not to the server's root.
        let (x, y) = (r.app.layout().sidebar.x + r.app.px(60.0), r.app.place_top(i) + r.app.px(15.0));
        assert_eq!(r.app.incoming_target_at(true, x, y).map(|t| t.dest), Some(home.clone()));
    }

    #[test]
    fn a_share_going_while_another_folder_loads_leaves_the_window_be() {
        let mut r = drive_rig("shares-gone-loading");
        let nas = r.root.join("gvfs/sftp:host=nas");
        fs::create_dir_all(&nas).unwrap();
        let other = r.root.join("other");
        fs::create_dir_all(&other).unwrap();
        r.app.on_msg(Msg::Volumes(vec![]));
        r.app.on_msg(Msg::Shares(vec![share("nas", &nas)]));
        r.app.navigate(other.clone(), None);
        assert!(r.app.loading, "still reading the folder");
        r.app.on_msg(Msg::Shares(vec![]));
        assert_eq!(r.app.dir, other, "a folder off the share stays");
    }

    #[test]
    fn disconnecting_lets_go_of_the_share_first_and_says_why_it_couldnt() {
        let mut r = drive_rig("shares-disconnect");
        let nas = r.root.join("gvfs/sftp:host=nas");
        fs::create_dir_all(nas.join("docs")).unwrap();
        r.app.network_bus = Some(format!("unix:path={}", r.root.join("no-bus").display()));
        r.app.on_msg(Msg::Volumes(vec![]));
        r.app.on_msg(Msg::Shares(vec![share("nas", &nas)]));
        let i = r.app.places.iter().position(|p| p.kind == PlaceKind::Network).unwrap();
        r.app.navigate(nas.join("docs"), None);
        r.pump_until("on the share", |a| !a.loading);
        r.app.on_msg(Msg::A11y(crate::a11y::Act::Eject(i, "nas".into())));
        assert_eq!(r.app.dir, r.root.join("home"), "the window leaves the share before it's disconnected");
        assert_eq!(r.app.shares_busy, std::slice::from_ref(&nas), "and it's busy while that's tried");
        r.app.open_place_menu(i, 10, 10);
        assert!(r.app.menu.as_ref().is_some_and(|m| m.items.iter().any(|it| it.action == Action::Disconnect && !it.enabled)), "Disconnect waits for the last try");
        r.app.close_menu();
        r.pump_until("the try ends", |a| a.shares_busy.is_empty());
        assert!(r.app.notices.iter().any(|n| n == "Couldn't disconnect “nas”: GVfs isn't running"), "{:?}", r.app.notices);
        // Already gone is what was asked for, so it says nothing.
        let before = r.app.notices.len();
        r.app.on_msg(Msg::ShareDone { share: share("nas", &nas), result: Err(ShareError::Gone) });
        assert_eq!(r.app.notices.len(), before);
    }

    #[test]
    fn files_on_a_share_get_no_thumbnails() {
        let mut r = drive_rig("shares-thumbs");
        r.app.gvfs_root = Some(r.root.join("gvfs"));
        let nas = r.root.join("gvfs/sftp:host=nas");
        fs::create_dir_all(&nas).unwrap();
        fs::write(nas.join("a.png"), b"x").unwrap();
        assert!(r.app.over_network(&nas.join("a.png")));
        assert!(!r.app.over_network(&r.root.join("home/a.png")));
    }

    #[test]
    fn drives_show_in_the_sidebar_and_one_taken_out_sends_the_window_home() {
        let mut r = drive_rig("drives-sidebar");
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(mount.join("inner")).unwrap();
        let photos = stick(&r, Some("PHOTOS"), Some(&mount), false);
        let unnamed = stick(&r, None, None, false);
        r.app.on_msg(Msg::Volumes(vec![photos.clone(), unnamed]));
        // Mounts udisks2 doesn't know about, like the sandbox's own, follow these.
        let labels: Vec<&str> = r.app.places.iter().take(3).map(|p| p.label.as_str()).collect();
        assert_eq!(labels, ["Home", "PHOTOS", "8.0 GB Volume"]);
        assert!(r.app.eject_rect(1).is_some() && r.app.eject_rect(0).is_none(), "drives that come out have an eject button");
        r.app.navigate(mount.join("inner"), None);
        r.pump_until("on the drive", |a| !a.loading);
        // It's still there after other changes.
        r.app.on_msg(Msg::Volumes(vec![photos.clone()]));
        assert_eq!(r.app.dir, mount.join("inner"));
        r.app.on_msg(Msg::Volumes(vec![]));
        assert_eq!(r.app.dir, r.root.join("home"), "gone, so home");
        assert!(r.app.places.iter().all(|p| p.volume.is_none()), "and out of the sidebar");
    }

    #[test]
    fn each_sidebar_section_has_a_heading_and_headings_arent_places() {
        let mut r = drive_rig("drives-heading");
        assert_eq!(r.app.sidebar_headings(), [], "no places, no headings");
        r.app.on_msg(Msg::Volumes(vec![]));
        assert_eq!(r.app.sidebar_headings().first(), Some(&(0, "Places")), "Places heads the top");
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&mount), false)]));
        assert_eq!(r.app.sidebar_headings(), [(0, "Places"), (1, "Devices")], "above the first drive");
        let (home, photos) = (r.app.place_top(0), r.app.place_top(1));
        let (row, heading, gap) = (r.app.px(30.0), r.app.px(SIDEBAR_HEADING), r.app.px(SIDEBAR_GAP));
        assert_eq!(home, r.app.layout().sidebar.y + r.app.px(8.0) + heading, "Home is below the Places heading");
        assert_eq!(photos, home + row + gap + heading, "the drive's row is below a gap and its heading");
        let x = r.app.layout().sidebar.x + r.app.px(40.0);
        assert_eq!(r.app.hit(x, home - heading / 2), Hit::None, "the Places heading isn't a place");
        assert_eq!(r.app.hit(x, home + row / 2), Hit::Place(0));
        assert_eq!(r.app.hit(x, photos - heading / 2), Hit::None, "nor is the Devices heading");
        assert_eq!(r.app.hit(x, photos + row / 2), Hit::Place(1));
        let e = r.app.eject_rect(1).unwrap();
        assert_eq!((e.y, r.app.hit(e.x + e.w / 2, e.y + e.h / 2)), (photos, Hit::Eject(1)), "the eject button is on the drive's row");
        r.app.on_msg(Msg::Volumes(vec![]));
        assert!(r.app.sidebar_headings().iter().all(|&(i, _)| r.app.places[i].volume.is_none()), "only mounts udisks2 doesn't know of are left under Devices, if any");
    }

    #[test]
    fn the_eject_button_is_drawn() {
        let mut r = drive_rig("drives-paint");
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&mount), false)]));
        let e = r.app.eject_rect(1).expect("a drive that comes out has one");
        let (w, h) = (r.app.w, r.app.h);
        let mut pixels = vec![0u32; (w * h) as usize];
        let mut canvas = crate::canvas::Canvas::new(&mut pixels, w, h);
        canvas.set_clip(Rect::new(0, 0, w, h));
        r.app.paint(&mut canvas);
        let surface = r.app.colors.surface;
        let inked = (e.y..e.bottom()).flat_map(|y| (e.x..e.right()).map(move |x| (x, y))).filter(|&(x, y)| pixels[(y * w + x) as usize] != surface).count();
        assert!(inked > 10, "something drawn in the button: {inked} pixels");
    }

    #[test]
    fn a_locked_drive_asks_for_its_passphrase_and_says_when_its_wrong() {
        let mut r = drive_rig("drives-unlock");
        let secret = stick(&r, Some("SECRETS"), None, true);
        r.app.on_msg(Msg::Volumes(vec![secret.clone()]));
        r.app.open_place(1);
        assert!(matches!(r.app.dialog, Some(Dialog::Unlock { .. })), "asked for the passphrase");
        for c in ["h", "u", "n", "t", "e", "r", "x"] {
            r.key(0, c);
        }
        r.key(k::KEY_BackSpace, "");
        let typed = |r: &Rig| match &r.app.dialog {
            Some(Dialog::Unlock { field, waiting, error, .. }) => (field.text.clone(), *waiting, error.clone()),
            _ => panic!("no dialog"),
        };
        assert_eq!(typed(&r).0, "hunter");
        // Somewhere for the work to go, which fails at once, as there's no bus there.
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        r.key(k::KEY_Return, "");
        assert!(typed(&r).1, "waiting for udisks2");
        r.key(0, "z");
        assert_eq!(typed(&r).0, "hunter", "typing waits too");
        // The answer: it was wrong.
        let tried = r.app.edit_gen;
        r.app.on_msg(Msg::DiskDone { volume: secret.clone(), doing: Doing::Unlock(String::new()), result: Err(DiskError::WrongPassphrase) });
        let (text, waiting, error) = typed(&r);
        assert!(text.is_empty() && !waiting && error.is_some(), "cleared, to try again: {error:?}");
        // A screen reader's edit sent to the passphrase that was tried doesn't land in the new one.
        r.app.on_msg(Msg::A11y(crate::a11y::Act::EditText(crate::a11y::PASSPHRASE, tried, crate::a11y::TextEdit::Replace(0, 0, "hun".into()))));
        assert!(typed(&r).0.is_empty(), "the tried one's edit dropped");
        // Typed again, and this time it works, and the window goes there.
        r.app.drives_busy.clear();
        r.key(0, "s");
        r.key(k::KEY_Return, "");
        assert!(typed(&r).1, "trying again");
        let inside = r.root.join("media/SECRETS");
        fs::create_dir_all(&inside).unwrap();
        r.app.on_msg(Msg::DiskDone { volume: secret, doing: Doing::Unlock(String::new()), result: Ok(Some(inside.clone())) });
        assert!(r.app.dialog.is_none());
        assert_eq!(r.app.dir, inside);
    }

    #[test]
    fn a_copys_question_waiting_behind_the_passphrase_is_asked_after_it() {
        let mut r = drive_rig("drives-conflict");
        let secret = stick(&r, Some("SECRETS"), None, true);
        r.app.on_msg(Msg::Volumes(vec![secret.clone()]));
        r.app.open_place(1);
        let (reply, _answers) = std::sync::mpsc::sync_channel(1);
        r.app.pending_questions.push(Asked::Conflict(gannet_core::ops::Conflict { job: 1, source: "/a".into(), target: "/b".into(), both_folders: false, can_replace: true, reply }));
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        r.app.on_msg(Msg::DiskDone { volume: secret, doing: Doing::Unlock(String::new()), result: Err(DiskError::NoService) });
        assert!(matches!(r.app.dialog, Some(Dialog::Conflict { .. })), "the copy's question is next, or the copy would wait for ever");
    }

    #[test]
    fn a_drive_opened_after_the_user_went_elsewhere_doesnt_pull_the_window_back() {
        let mut r = drive_rig("drives-moved-on");
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        let photos = stick(&r, Some("PHOTOS"), None, false);
        r.app.on_msg(Msg::Volumes(vec![photos.clone()]));
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        r.app.open_place(1);
        assert!(r.app.drives_busy.contains(&photos.block), "mounting");
        // Meanwhile, somewhere else.
        let elsewhere = r.root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        r.app.navigate(elsewhere.clone(), None);
        r.app.on_msg(Msg::DiskDone { volume: photos.clone(), doing: Doing::Mount, result: Ok(Some(mount.clone())) });
        assert_eq!(r.app.dir, elsewhere, "stays where the user went");
        // Opened and left alone, it goes there.
        r.app.open_place(1);
        r.app.on_msg(Msg::DiskDone { volume: photos, doing: Doing::Mount, result: Ok(Some(mount.clone())) });
        assert_eq!(r.app.dir, mount);
    }

    #[test]
    fn unlock_while_something_else_is_under_way_says_so_rather_than_waiting() {
        let mut r = drive_rig("drives-busy-unlock");
        let secret = stick(&r, Some("SECRETS"), None, true);
        r.app.on_msg(Msg::Volumes(vec![secret.clone()]));
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        r.app.drives_busy.push(secret.block.clone());
        r.app.open_place(1);
        r.key(0, "x");
        r.key(k::KEY_Return, "");
        match &r.app.dialog {
            Some(Dialog::Unlock { waiting, error, .. }) => assert!(!*waiting && error.is_some(), "not stuck waiting: {error:?}"),
            _ => panic!("no dialog"),
        }
        assert_eq!(format!("{:?}", Doing::Unlock("hunter2".into())), "Unlock(…)", "the passphrase never shows");
    }

    #[test]
    fn pressing_unlock_again_while_it_is_tried_changes_nothing() {
        let mut r = drive_rig("drives-press-twice");
        let secret = stick(&r, Some("SECRETS"), None, true);
        r.app.on_msg(Msg::Volumes(vec![secret.clone()]));
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        r.app.open_place(1);
        r.key(0, "x");
        r.key(k::KEY_Return, "");
        r.app.press_dialog_button(0);
        match &r.app.dialog {
            Some(Dialog::Unlock { waiting, error, field, .. }) => assert!(*waiting && error.is_none() && field.text == "x", "still waiting on the first: {error:?}"),
            _ => panic!("no dialog"),
        }
    }

    #[test]
    fn a_passphrase_can_be_pasted() {
        let mut r = drive_rig("drives-paste-passphrase");
        let secret = stick(&r, Some("SECRETS"), None, true);
        r.app.on_msg(Msg::Volumes(vec![secret.clone()]));
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        r.app.open_place(1);
        r.key(0, "a");
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no read requested") };
        // Only the first line: a passphrase copied with its line break mustn't press Unlock.
        r.app.on_msg(Msg::Clipboard(Some(b"hunter2\nmore".to_vec()), clipboard::TEXT.to_string(), asked));
        match &r.app.dialog {
            Some(Dialog::Unlock { field, waiting, .. }) => assert!(field.text == "ahunter2" && !*waiting, "pasted after what was typed: {:?}", field.text),
            _ => panic!("no dialog"),
        }
        // Not while it's being tried.
        r.key(k::KEY_Return, "");
        r.ctrl(k::KEY_v);
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadClipboard(_))), "no paste while waiting");
    }

    #[test]
    fn a_paste_asked_for_in_a_closed_prompt_doesnt_land_in_the_next() {
        let mut r = drive_rig("drives-paste-stale");
        let secret = stick(&r, Some("SECRETS"), None, true);
        r.app.on_msg(Msg::Volumes(vec![secret.clone()]));
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        r.app.open_place(1);
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no read requested") };
        r.key(k::KEY_Escape, "");
        assert!(r.app.dialog.is_none());
        r.app.open_place(1);
        r.app.on_msg(Msg::Clipboard(Some(b"old".to_vec()), clipboard::TEXT.to_string(), asked));
        match &r.app.dialog {
            Some(Dialog::Unlock { field, .. }) => assert_eq!(field.text, "", "the first prompt's paste went into the second"),
            _ => panic!("no dialog"),
        }
    }

    /// Whatever closes a passphrase prompt, a paste asked for in it is dropped, so it can't land
    /// in a field that has the keyboard afterwards, such as a Save dialog's name.
    #[test]
    fn every_way_a_prompt_closes_drops_its_paste() {
        let mut r = drive_rig("drives-paste-closed");
        let secret = stick(&r, Some("SECRETS"), None, true);
        r.app.on_msg(Msg::Volumes(vec![secret.clone()]));
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        let stale = |r: &Rig, asked: &Paste| matches!(asked, Paste::IntoField { edit } if *edit != r.app.edit_gen);
        // Cancel.
        r.app.open_place(1);
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no read requested") };
        r.key(k::KEY_Escape, "");
        assert!(r.app.dialog.is_none() && stale(&r, &asked), "cancelled");
        // udisks2 or polkit closing it.
        r.app.open_place(1);
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no read requested") };
        r.app.on_msg(Msg::DiskDone { volume: secret, doing: Doing::Unlock(String::new()), result: Err(DiskError::Cancelled) });
        assert!(r.app.dialog.is_none() && stale(&r, &asked), "closed by udisks2");
    }

    #[test]
    fn the_passphrase_dialog_goes_with_its_drive_and_a_cancelled_prompt_says_nothing() {
        let mut r = drive_rig("drives-dialog-gone");
        let secret = stick(&r, Some("SECRETS"), None, true);
        r.app.on_msg(Msg::Volumes(vec![secret.clone()]));
        r.app.open_place(1);
        r.app.on_msg(Msg::Volumes(vec![]));
        assert!(r.app.dialog.is_none(), "pulled out while it asked");
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        let photos = stick(&r, Some("PHOTOS"), Some(&mount), false);
        r.app.on_msg(Msg::DiskDone { volume: photos, doing: Doing::Eject, result: Err(DiskError::Cancelled) });
        assert!(r.app.notices.is_empty(), "the user said no to polkit, and knows: {:?}", r.app.notices);
    }

    #[test]
    fn udisks_stopping_leaves_the_window_be_and_a_drive_pulled_meanwhile_is_noticed() {
        let mut r = drive_rig("drives-udisks-gone");
        let mounted = r.root.join("media/STILL");
        fs::create_dir_all(&mounted).unwrap();
        let v = stick(&r, Some("STILL"), Some(&mounted), false);
        r.app.on_msg(Msg::Volumes(vec![v]));
        r.app.navigate(mounted.clone(), None);
        r.app.on_msg(Msg::NoUdisks);
        assert_eq!(r.app.dir, mounted, "nothing was unmounted, so it stays");
        assert!(r.app.places.iter().all(|p| p.volume.is_none()), "though udisks2's drives are gone from the sidebar");
        // Back, and the stick was pulled out meanwhile: it's gone, even if the mount table
        // hasn't caught up yet.
        r.app.on_msg(Msg::Volumes(vec![]));
        assert_eq!(r.app.dir, r.root.join("home"), "pulled out, so home");
    }

    #[test]
    fn a_drive_that_wont_go_says_why_and_the_window_stays() {
        let mut r = drive_rig("drives-busy");
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        let photos = stick(&r, Some("PHOTOS"), Some(&mount), false);
        r.app.on_msg(Msg::Volumes(vec![photos.clone()]));
        r.app.navigate(mount.clone(), None);
        r.app.on_msg(Msg::DiskDone { volume: photos.clone(), doing: Doing::Eject, result: Err(DiskError::Busy) });
        assert_eq!(r.app.notices.last().map(String::as_str), Some("Couldn't eject “PHOTOS”: files on it are in use"));
        assert_eq!(r.app.dir, mount, "still there");
        r.app.on_msg(Msg::DiskDone { volume: photos, doing: Doing::Eject, result: Ok(None) });
        assert_eq!(r.app.dir, r.root.join("home"), "ejected, so home");
    }

    #[test]
    fn the_eject_button_ejects_on_the_release_and_not_if_the_pointer_left_it() {
        let mut r = drive_rig("drives-eject-release");
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        let photos = stick(&r, Some("PHOTOS"), Some(&mount), false);
        r.app.on_msg(Msg::Volumes(vec![photos.clone()]));
        let e = r.app.eject_rect(1).unwrap();
        let (on, off) = ((e.x + e.w / 2) as f64, (e.y + e.h / 2) as f64);
        let ejecting = |r: &Rig| r.app.drives_busy.contains(&photos.block);
        // Pressed, then slid off before letting go: nothing.
        r.app.input(Input::Move { x: on, y: off });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        assert!(!ejecting(&r), "not on the press");
        r.app.input(Input::Move { x: 40.0, y: off });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(!ejecting(&r), "the pointer left it");
        // The pointer left the window while pressed: the release, wherever it comes, is nothing.
        r.app.input(Input::Move { x: on, y: off });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Leave);
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(!ejecting(&r), "the pointer left the window");
        // Another drive takes that row between the press and the release: nothing.
        let card_mount = r.root.join("media/CARD");
        fs::create_dir_all(&card_mount).unwrap();
        let mut card = stick(&r, Some("CARD"), Some(&card_mount), false);
        card.drive = "/d/card".into();
        r.app.input(Input::Move { x: on, y: off });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.on_msg(Msg::Volumes(vec![card.clone(), photos.clone()]));
        assert_eq!(r.app.places[1].label, "CARD", "the card is in that row now");
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(!ejecting(&r) && !r.app.drives_busy.contains(&card.block), "neither drive was ejected");
        // Pressed and let go on it: ejected.
        r.app.on_msg(Msg::Volumes(vec![photos.clone()]));
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(ejecting(&r), "on the release");
    }

    #[test]
    fn ejecting_lets_go_of_every_folder_on_the_drive_first() {
        let mut r = drive_rig("drives-let-go");
        // Nothing answers, so nothing's really ejected: only what happens before is looked at.
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        let (mount, other) = (r.root.join("media/PHOTOS"), r.root.join("media/CARD"));
        fs::create_dir_all(mount.join("inner")).unwrap();
        fs::create_dir_all(&other).unwrap();
        let photos = stick(&r, Some("PHOTOS"), Some(&mount), false);
        let mut card = stick(&r, Some("CARD"), Some(&other), false);
        card.drive = "/d/card".into();
        r.app.on_msg(Msg::Volumes(vec![photos.clone(), card]));
        for dir in [mount.clone(), mount.join("inner"), other.clone(), r.root.join("home"), mount.join("inner")] {
            r.app.navigate(dir, None);
            r.pump_until("read", |a| !a.loading);
        }
        r.app.previewer = Some(mount.join("inner/beach.png"));
        let held = |a: &App| a.cache.iter().map(|c| c.listing.dir.clone()).chain(a.listing.iter().map(|l| l.dir.clone())).filter(|d| d.starts_with(&mount)).collect::<Vec<_>>();
        assert!(held(&r.app).len() >= 2, "it was holding folders on the drive: {:?}", held(&r.app));
        r.app.cmds.clear();
        assert!(r.app.drive_act(photos, Doing::Eject));
        assert_eq!(r.app.dir, r.root.join("home"), "the window left the drive");
        assert_eq!(held(&r.app), Vec::<PathBuf>::new(), "and holds nothing on it");
        assert!(r.app.previewer.is_none() && r.app.cmds.iter().any(|c| matches!(c, Cmd::ClosePreview)), "the preview of a file on it closed");
        assert!(r.app.cache.iter().any(|c| c.listing.dir == other), "another drive's folder is still remembered");
        // On the card through a symlink: still the card.
        let link = r.root.join("home/card-link");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        r.app.navigate(link.clone(), None);
        r.pump_until("read", |a| !a.loading);
        assert!(r.app.listing.as_ref().unwrap().held_dirs().iter().any(|d| d.starts_with(&other)), "the listing knows where it really is");
        // And while it's still being read, when where it really is isn't known yet.
        r.app.navigate(r.root.join("home"), None);
        r.pump_until("home", |a| !a.loading);
        r.app.cache.clear();
        r.app.navigate(link, None);
        assert!(r.app.loading);
        // A preview of a file anywhere goes too: it can be on the drive through a link.
        r.app.previewer = Some(r.root.join("home/elsewhere.png"));
        let card = r.app.volumes.iter().find(|v| v.drive == "/d/card").unwrap().clone();
        assert!(r.app.drive_act(card, Doing::Unmount));
        assert_eq!(r.app.dir, r.root.join("home"), "the window left the card it reached by a symlink");
        assert!(r.app.previewer.is_none(), "the preview closed");
    }

    #[test]
    fn answers_for_a_file_youve_moved_past_are_dropped() {
        let mut r = viewer_rig("stale", "a");
        let old = r.app.preview_gen;
        r.key(k::KEY_Down, "");
        r.app.on_msg(Msg::Preview(preview::Event { generation: old, found: preview::Found::Message("old news".into()) }));
        assert!(matches!(r.app.preview.as_ref().unwrap().content, preview::Content::Waiting));
    }

    fn item(enabled: bool) -> MenuItem {
        MenuItem { label: "", keys: "", action: Action::Reload, enabled }
    }

    #[test]
    fn menu_keys_skip_disabled_items_and_wrap() {
        let items = vec![item(false), item(true), item(false), item(true)];
        assert_eq!(next_enabled(&items, usize::MAX, 1), 1);
        assert_eq!(next_enabled(&items, 1, 1), 3);
        assert_eq!(next_enabled(&items, 3, 1), 1);
        assert_eq!(next_enabled(&items, 3, 3), 1);
        assert_eq!(next_enabled(&items, 1, 3), 3);
        assert_eq!(next_enabled(&[item(false)], usize::MAX, 1), usize::MAX);
    }

    fn trash_names(r: &mut Rig, names: &[&str]) {
        for n in names {
            fs::write(r.work().join(n), n.as_bytes()).unwrap();
        }
        r.open(r.work());
        for n in names {
            r.select(n);
            r.key(k::KEY_Delete, "");
            r.idle();
        }
    }

    fn menu_has_set_as_background(r: &mut Rig) -> bool {
        r.app.context_items().iter().any(|m| m.action == Action::SetBackground)
    }

    #[test]
    fn set_as_background_is_offered_for_one_picture_where_the_portal_can_do_it() {
        let mut r = Rig::new("set-background");
        fs::write(r.work().join("sunset.PNG"), "x").unwrap();
        fs::write(r.work().join("notes.txt"), "x").unwrap();
        fs::write(r.work().join("photo.CR2"), "x").unwrap();
        fs::write(r.work().join("favicon.ico"), "x").unwrap();
        fs::create_dir(r.work().join("pictures.png")).unwrap();
        std::os::unix::fs::symlink("sunset.PNG", r.work().join("linked.png")).unwrap();
        let w = r.work();
        r.open(w);
        r.select("sunset.PNG");
        assert!(!menu_has_set_as_background(&mut r), "not until the portal is known to offer it");
        r.app.session_bus = Some("unix:path=/nonexistent".into());
        r.app.on_msg(Msg::CanSetBackground(true));
        let items = r.app.context_items();
        let labels: Vec<_> = items.iter().map(|m| m.label).collect();
        let at = labels.iter().position(|&l| l == "Set as background").expect("offered for a picture");
        assert!(at < labels.iter().position(|&l| l.is_empty()).unwrap(), "with Open and Preview: {labels:?}");
        r.select("linked.png");
        assert!(menu_has_set_as_background(&mut r), "a link to a picture is a picture too");
        for not_a_picture in ["notes.txt", "pictures.png", "photo.CR2", "favicon.ico"] {
            r.select(not_a_picture);
            assert!(!menu_has_set_as_background(&mut r), "{not_a_picture}");
        }
        r.app.select_all();
        assert!(!menu_has_set_as_background(&mut r), "not for several files");
        r.select("sunset.PNG");
        r.app.on_msg(Msg::CanSetBackground(false));
        assert!(!menu_has_set_as_background(&mut r), "the portal stopped offering it");
        r.app.on_msg(Msg::CanSetBackground(true));
        r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec::default(), &[], None));
        assert!(!menu_has_set_as_background(&mut r), "never in an Open or Save dialog");
        assert!(!r.app.chooser_allows(Action::SetBackground));
    }

    #[test]
    fn set_as_background_is_not_offered_in_the_trash() {
        let mut r = Rig::new("set-background-trash");
        trash_names(&mut r, &["sunset.png"]);
        open_trash(&mut r);
        r.app.session_bus = Some("unix:path=/nonexistent".into());
        r.app.on_msg(Msg::CanSetBackground(true));
        r.select("sunset.png");
        assert!(!menu_has_set_as_background(&mut r));
    }

    /// A stand-in `xdg-terminal-exec` in the rig, which writes the folder it started in and its
    /// arguments to `terminal.log`, or fails with `exit`.
    fn stand_in_terminal(r: &mut Rig, exit: i32) -> PathBuf {
        let bin = r.root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let log = r.root.join("terminal.log");
        let draft = r.root.join("terminal.draft");
        fs::write(&draft, format!("#!/bin/sh\nprintf '%s|%s\\n' \"$PWD\" \"$*\" >> '{}'\nexit {exit}\n", log.display())).unwrap();
        // Written by `install`, so no descriptor open for writing it can leak into another
        // test's child and make running it fail with "Text file busy".
        assert!(std::process::Command::new("install").arg("-m755").arg(&draft).arg(bin.join("xdg-terminal-exec")).status().unwrap().success());
        r.app.terminal = gannet_core::terminal::Terminal::find(Some(bin.as_os_str()), None);
        assert!(r.app.terminal.is_some());
        log
    }

    fn menu_has_open_in_terminal(r: &mut Rig) -> bool {
        r.app.context_items().iter().any(|m| m.action == Action::OpenTerminal)
    }

    #[test]
    fn open_in_terminal_is_offered_for_a_folder_and_the_empty_space() {
        let mut r = Rig::new("terminal-menu");
        fs::create_dir(r.work().join("src")).unwrap();
        fs::create_dir(r.work().join("docs")).unwrap();
        fs::write(r.work().join("notes.txt"), "x").unwrap();
        std::os::unix::fs::symlink("src", r.work().join("linked")).unwrap();
        let w = r.work();
        r.open(w);
        assert!(!menu_has_open_in_terminal(&mut r), "not without xdg-terminal-exec");
        stand_in_terminal(&mut r, 0);
        let labels: Vec<_> = r.app.context_items().iter().map(|m| m.label).collect();
        assert_eq!(labels[labels.len() - 4..], ["Open in terminal", "Reload", "New tab", "New window"], "with Reload, on the empty space");
        for folder in ["src", "linked"] {
            r.select(folder);
            assert!(menu_has_open_in_terminal(&mut r), "{folder}");
        }
        r.select("notes.txt");
        assert!(!menu_has_open_in_terminal(&mut r), "not for a file");
        r.app.select_all();
        assert!(!menu_has_open_in_terminal(&mut r), "not for several items");
        r.app.clear_selection();
        r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec::default(), &[], None));
        assert!(!menu_has_open_in_terminal(&mut r), "never in an Open or Save dialog");
        assert!(!r.app.chooser_allows(Action::OpenTerminal));
    }

    #[test]
    fn open_in_terminal_is_not_offered_in_the_trash_or_recent() {
        let mut r = Rig::new("terminal-trash");
        stand_in_terminal(&mut r, 0);
        fs::create_dir(r.work().join("old")).unwrap();
        r.open(r.work());
        r.select("old");
        r.key(k::KEY_Delete, "");
        r.idle();
        open_trash(&mut r);
        assert!(!menu_has_open_in_terminal(&mut r), "the Trash's empty space");
        r.select("old");
        assert!(!menu_has_open_in_terminal(&mut r), "a folder in the Trash");
        let recent = r.app.recent_file.clone();
        fs::create_dir_all(recent.parent().unwrap()).unwrap();
        fs::write(&recent, "<?xml version=\"1.0\"?><xbel version=\"1.0\"></xbel>").unwrap();
        r.open(recent);
        assert!(r.app.is_recent_view());
        assert!(!menu_has_open_in_terminal(&mut r), "Recent");
        r.app.action(Action::OpenTerminal);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!r.root.join("terminal.log").exists(), "nothing started from Recent");
    }

    #[test]
    fn open_in_terminal_opens_the_folder_selected_or_the_one_on_screen() {
        let mut r = Rig::new("terminal-open");
        fs::create_dir(r.work().join("my project")).unwrap();
        let w = r.work();
        r.open(w.clone());
        let log = stand_in_terminal(&mut r, 0);
        r.select("my project");
        r.app.action(Action::OpenTerminal);
        let wait = |n: usize| {
            let end = Instant::now() + Duration::from_secs(10);
            while fs::read_to_string(&log).map_or(0, |s| s.lines().count()) < n {
                assert!(Instant::now() < end, "the terminal wasn't asked for");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait(1);
        r.app.clear_selection();
        r.app.action(Action::OpenTerminal);
        wait(2);
        let p = w.join("my project");
        assert_eq!(fs::read_to_string(&log).unwrap(), format!("{}|--dir={}\n{}|--dir={}\n", p.display(), p.display(), w.display(), w.display()));
        std::thread::sleep(Duration::from_millis(200));
        while let Ok(m) = r.rx.try_recv() {
            r.app.on_msg(m);
        }
        assert!(r.app.notices.is_empty(), "{:?}", r.app.notices);
    }

    #[test]
    fn a_terminal_that_cant_start_says_so() {
        let mut r = Rig::new("terminal-fails");
        fs::create_dir(r.work().join("src")).unwrap();
        let w = r.work();
        r.open(w);
        stand_in_terminal(&mut r, 1);
        r.select("src");
        r.app.action(Action::OpenTerminal);
        r.pump_until("the notice", |a| !a.notices.is_empty());
        assert_eq!(r.app.notices, ["Couldn't open a terminal in “src”: it exited with code 1"]);
    }

    #[test]
    fn a_background_that_cant_be_set_says_so() {
        let mut r = Rig::new("set-background-fails");
        fs::write(r.work().join("sunset.png"), "x").unwrap();
        let w = r.work();
        r.open(w);
        r.select("sunset.png");
        // Nothing is listening there, so the portal can't be reached.
        r.app.session_bus = Some(format!("unix:path={}", r.root.join("no-bus").display()));
        r.app.on_msg(Msg::CanSetBackground(true));
        r.app.action(Action::SetBackground);
        r.pump_until("the notice", |a| !a.notices.is_empty());
        assert_eq!(r.app.notices, ["Couldn't set “sunset.png” as the background"]);
    }

    /// Packs the files named in `work/src` into `work/<archive>`, its format from its ending.
    fn pack(r: &Rig, archive: &str, names: &[&str]) {
        let ok = std::process::Command::new("bsdtar").arg("-a").arg("-cf").arg(r.work().join(archive)).arg("-C").arg(r.work().join("src")).args(names).status().unwrap().success();
        assert!(ok);
    }

    fn menu_has_extract(r: &Rig) -> bool {
        r.app.context_items().iter().any(|m| m.action == Action::Extract)
    }

    #[test]
    fn opening_an_archive_extracts_it_beside_itself_and_selects_the_folder() {
        let mut r = Rig::new("extract-open");
        fs::create_dir_all(r.work().join("src")).unwrap();
        fs::write(r.work().join("src/a.txt"), "a").unwrap();
        pack(&r, "photos.zip", &["a.txt"]);
        let w = r.work();
        r.open(w);
        r.select("photos.zip");
        r.key(k::KEY_Return, "");
        assert_eq!(r.app.jobs.len(), 1, "it runs as a job");
        r.pump_until("extracted and selected", |a| a.jobs.is_empty() && !a.loading && a.pending_select.is_empty() && a.listing.as_ref().is_some_and(|l| l.len() == 3));
        assert_eq!(r.selected_names(), ["photos"]);
        assert_eq!(fs::read(r.work().join("photos/a.txt")).unwrap(), b"a");
        assert!(r.app.notices.is_empty(), "{:?}", r.app.notices);
        // Undo sends the folder to the Trash.
        r.ctrl(k::KEY_z);
        r.idle();
        assert!(!r.work().join("photos").exists());
        assert!(r.root.join("data/Trash/files/photos/a.txt").exists());
    }

    #[test]
    fn extract_is_offered_only_when_every_item_selected_is_an_archive() {
        let mut r = Rig::new("extract-menu");
        fs::create_dir_all(r.work().join("src")).unwrap();
        fs::write(r.work().join("src/a.txt"), "a").unwrap();
        pack(&r, "one.tar.gz", &["a.txt"]);
        pack(&r, "one.zip", &["a.txt"]);
        fs::write(r.work().join("report.docx"), "x").unwrap();
        let w = r.work();
        r.open(w);
        r.select("one.tar.gz");
        let labels: Vec<_> = r.app.context_items().iter().map(|m| m.label).collect();
        let at = labels.iter().position(|&l| l == "Extract").expect("offered for an archive");
        assert_eq!(labels[at - 1], "Preview", "right after Preview");
        r.app.key(k::KEY_Down, "", Mods { shift: true, ..Mods::default() });
        assert_eq!(r.selected_names(), ["one.tar.gz", "one.zip"]);
        assert!(menu_has_extract(&r), "for several archives");
        r.app.action(Action::Extract);
        r.idle();
        assert!(r.work().join("one/a.txt").exists() && r.work().join("one (2)/a.txt").exists());
        for not_an_archive in ["report.docx", "src"] {
            r.select(not_an_archive);
            assert!(!menu_has_extract(&r), "{not_an_archive}");
        }
        r.app.select_all();
        assert!(!menu_has_extract(&r), "not with other things selected");
    }

    #[test]
    fn open_with_is_offered_for_files_archives_too_and_asks_for_them() {
        let mut r = Rig::new("open-with");
        fs::create_dir_all(r.work().join("sub")).unwrap();
        fs::write(r.work().join("a.txt"), "a").unwrap();
        fs::write(r.work().join("b.zip"), "PK").unwrap();
        let w = r.work();
        r.open(w.clone());
        let labels = |r: &Rig| r.app.context_items().iter().map(|m| m.label).collect::<Vec<_>>();
        r.select("a.txt");
        assert_eq!(labels(&r)[..2], ["Open", "Open with…"], "right after Open");
        // An archive opens in Gannet, so this is the way to another app.
        r.select("b.zip");
        assert!(labels(&r).contains(&"Open with…"));
        r.app.action(Action::OpenWith);
        assert!(matches!(r.app.cmds.last(), Some(Cmd::OpenWith(p)) if *p == [w.join("b.zip")]), "asks for the archive");
        assert!(r.app.jobs.is_empty(), "nothing extracted");
        r.app.select_all();
        assert!(!labels(&r).contains(&"Open with…"), "not with a folder selected");
        r.select("sub");
        assert!(!labels(&r).contains(&"Open with…"));
        r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec::default(), &[], None));
        r.select("a.txt");
        assert!(!labels(&r).contains(&"Open with…") && !r.app.chooser_allows(Action::OpenWith), "not in an Open dialog");
    }

    #[test]
    fn open_with_isnt_offered_in_the_trash() {
        let mut r = Rig::new("open-with-trash");
        trash_names(&mut r, &["a.txt"]);
        open_trash(&mut r);
        r.select("a.txt");
        assert!(r.app.open_with_files().is_none());
    }

    #[test]
    fn an_open_dialog_picks_an_archive_rather_than_extracting_it() {
        let mut r = Rig::new("extract-chooser");
        fs::create_dir_all(r.work().join("src")).unwrap();
        fs::write(r.work().join("src/a.txt"), "a").unwrap();
        pack(&r, "photos.zip", &["a.txt"]);
        let w = r.work();
        r.open(w);
        r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec::default(), &[], None));
        r.select("photos.zip");
        assert!(!menu_has_extract(&r));
        assert!(!r.app.chooser_allows(Action::Extract));
        r.key(k::KEY_Return, "");
        assert!(r.app.jobs.is_empty(), "nothing extracted");
        assert!(!r.work().join("photos").exists());
    }

    fn menu_has_compress(r: &Rig) -> bool {
        r.app.context_items().iter().any(|m| m.action == Action::Compress)
    }

    #[test]
    fn compress_to_zip_makes_a_zip_beside_the_selection_and_selects_it() {
        let mut r = Rig::new("compress");
        fs::create_dir_all(r.work().join("photos")).unwrap();
        fs::write(r.work().join("photos/a.jpg"), "a").unwrap();
        fs::write(r.work().join("notes.txt"), "n").unwrap();
        let w = r.work();
        r.open(w);
        r.select("photos");
        let labels: Vec<_> = r.app.context_items().iter().map(|m| m.label).collect();
        let at = labels.iter().position(|&l| l == "Compress to ZIP").expect("offered for a folder");
        assert_eq!(labels[at - 1], "Preview", "right after Preview");
        r.app.action(Action::Compress);
        assert_eq!(r.app.jobs.len(), 1, "it runs as a job");
        r.pump_until("compressed and selected", |a| a.jobs.is_empty() && !a.loading && a.pending_select.is_empty() && a.listing.as_ref().is_some_and(|l| l.len() == 3));
        assert_eq!(r.selected_names(), ["photos.zip"]);
        assert!(r.app.notices.is_empty(), "{:?}", r.app.notices);
        // Several are named after the folder they're in.
        r.app.select_all();
        r.app.action(Action::Compress);
        r.pump_until("the second zip", |a| a.jobs.is_empty() && !a.loading && a.pending_select.is_empty() && a.listing.as_ref().is_some_and(|l| l.len() == 4));
        assert_eq!(r.selected_names(), ["work.zip"]);
        // Undo sends it to the Trash.
        r.ctrl(k::KEY_z);
        r.idle();
        assert!(!r.work().join("work.zip").exists());
        assert!(r.root.join("data/Trash/files/work.zip").exists());
    }

    #[test]
    fn a_notice_that_only_tells_stays_one_however_many_come() {
        let mut r = Rig::new("notes");
        for i in 0..12 {
            r.app.note(format!("Stopped: job {i}"));
        }
        r.app.notice("a.txt: Permission denied".into());
        assert!(r.app.notices.iter().take(12).all(|n| r.app.info_notices.contains(n)), "the oldest showing is still news");
        assert!(!r.app.info_notices.iter().any(|n| n.contains("Permission")));
        // Dismissed ones are let go of the next time.
        r.app.notices.clear();
        r.app.note("Made “a.zip” in work".into());
        assert_eq!(r.app.info_notices, ["Made “a.zip” in work"]);
    }

    #[test]
    fn compress_to_zip_comes_after_extract_for_an_archive() {
        let mut r = Rig::new("compress-archive");
        fs::create_dir_all(r.work().join("src")).unwrap();
        fs::write(r.work().join("src/a.txt"), "a").unwrap();
        pack(&r, "one.tar.gz", &["a.txt"]);
        let w = r.work();
        r.open(w);
        r.select("one.tar.gz");
        let labels: Vec<_> = r.app.context_items().iter().map(|m| m.label).collect();
        let at = labels.iter().position(|&l| l == "Compress to ZIP").expect("offered for an archive too");
        assert_eq!(labels[at - 1], "Extract");
    }

    #[test]
    fn compress_to_zip_is_offered_for_search_results_and_recent_but_not_the_trash_or_a_chooser() {
        let mut r = search_rig("compress-where");
        r.search("notes");
        r.app.select_all();
        assert!(menu_has_compress(&r), "search results");
        r.app.action(Action::Compress);
        r.pump_until("the zip", |a| a.jobs.is_empty());
        assert!(r.app.notices.is_empty(), "{:?}", r.app.notices);
        assert!(r.work().join("work.zip").exists(), "where the results meet, the folder searched");

        r.key(k::KEY_Escape, "");
        r.pump_until("the folder again", |a| !a.loading);
        r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec::default(), &[], None));
        r.select("other.txt");
        assert!(!menu_has_compress(&r), "a chooser");
        assert!(!r.app.chooser_allows(Action::Compress));
        r.app.chooser = None;

        let mark = format!("<xbel><bookmark href=\"{}\" visited=\"2026-01-01T00:00:00Z\"/></xbel>", gannet_core::uri::to_file_uri(&r.work().join("other.txt")));
        fs::create_dir_all(r.root.join("data")).unwrap();
        fs::write(r.root.join("data/recently-used.xbel"), mark).unwrap();
        let recent = r.app.recent_file.clone();
        r.open(recent);
        assert!(r.app.is_recent_view());
        r.select("other.txt");
        assert!(menu_has_compress(&r), "Recent lists real files");
        r.app.action(Action::Compress);
        r.pump_until("the zip from Recent", |a| a.jobs.is_empty());
        assert_eq!(r.app.notices, ["Made “other.zip” in work"], "Recent isn't where it shows, so it says where it went");
        assert_eq!(r.app.info_notices, ["Made “other.zip” in work"], "it only tells, so it isn't drawn as an error");
        assert!(r.work().join("other.zip").exists(), "beside the file, where it really is");

        trash_names(&mut r, &["old.txt"]);
        open_trash(&mut r);
        r.select("old.txt");
        assert!(!menu_has_compress(&r), "the Trash");
        r.app.action(Action::Compress);
        assert!(r.app.jobs.is_empty(), "nothing compressed in the Trash");
    }

    #[test]
    fn an_archive_in_the_trash_is_restored_before_extracting() {
        let mut r = Rig::new("extract-trash");
        trash_names(&mut r, &["photos.zip"]);
        open_trash(&mut r);
        r.select("photos.zip");
        assert!(!menu_has_extract(&r));
        r.key(k::KEY_Return, "");
        assert!(r.app.jobs.is_empty());
        assert_eq!(r.app.notices, ["Restore it from the Trash first, then extract it"]);
    }

    fn open_trash(r: &mut Rig) {
        let t = r.app.trash_dir.clone();
        r.open(t);
        assert!(r.app.listing.as_ref().unwrap().is_trash());
    }

    #[test]
    fn the_trash_shows_where_items_came_from_and_restores_them() {
        let mut r = Rig::new("trash-restore");
        trash_names(&mut r, &["a.txt", "b.txt"]);
        open_trash(&mut r);
        let l = r.app.listing.clone().unwrap();
        let a = (0..l.len() as u32).find(|&i| l.name(i) == b"a.txt").unwrap();
        assert_eq!(l.original(a), Some(fs::canonicalize(r.work()).unwrap().join("a.txt").as_path()));
        r.select("a.txt");
        r.app.action(Action::Restore);
        r.pump_until("restored and reloaded", |a| a.jobs.is_empty() && !a.loading && a.listing.as_ref().is_some_and(|l| l.len() == 1));
        assert_eq!(fs::read(r.work().join("a.txt")).unwrap(), b"a.txt");
        assert!(r.app.notices.is_empty(), "{:?}", r.app.notices);
    }

    #[test]
    fn restoring_onto_something_new_leaves_both_and_says_why() {
        let mut r = Rig::new("trash-restore-clash");
        trash_names(&mut r, &["a.txt"]);
        fs::write(r.work().join("a.txt"), b"new").unwrap();
        open_trash(&mut r);
        r.select("a.txt");
        r.app.action(Action::Restore);
        r.idle();
        assert_eq!(fs::read(r.work().join("a.txt")).unwrap(), b"new");
        assert_eq!(r.app.listing.as_ref().unwrap().len(), 1);
        assert!(r.app.notices.iter().any(|n| n.contains("stayed in the Trash")), "{:?}", r.app.notices);
    }

    #[test]
    fn emptying_the_trash_asks_first_then_takes_hidden_items_too() {
        let mut r = Rig::new("trash-empty");
        trash_names(&mut r, &["a.txt"]);
        r.app.show_hidden = true;
        trash_names(&mut r, &[".h"]);
        r.app.show_hidden = false;
        open_trash(&mut r);
        assert_eq!(r.app.rows.len(), 1, "the hidden item isn't showing");
        r.app.action(Action::EmptyTrash);
        assert!(matches!(&r.app.dialog, Some(Dialog::ConfirmDelete { empty: true, paths, .. }) if paths.len() == 2));
        r.key(k::KEY_Escape, "");
        assert!(r.app.dialog.is_none());
        assert_eq!(fs::read_dir(r.root.join("data/Trash/files")).unwrap().count(), 2, "Cancel deletes nothing");
        r.app.action(Action::EmptyTrash);
        r.key(k::KEY_e, "e");
        r.pump_until("emptied", |a| a.jobs.is_empty() && !a.loading && a.listing.as_ref().is_some_and(|l| l.is_empty()));
        for sub in ["files", "info"] {
            assert_eq!(fs::read_dir(r.root.join("data/Trash").join(sub)).unwrap().count(), 0, "{sub}");
        }
    }

    #[test]
    fn the_trash_menu_offers_restore_and_empty_and_nothing_that_would_change_items() {
        let mut r = Rig::new("trash-menu");
        trash_names(&mut r, &["a.txt"]);
        open_trash(&mut r);
        r.select("a.txt");
        let mut labels: Vec<&str> = r.app.context_items().iter().map(|m| m.label).collect();
        r.app.clear_selection();
        labels.extend(r.app.context_items().iter().map(|m| m.label));
        labels.extend(r.app.sort_menu_items().iter().map(|m| m.label));
        for want in ["Restore", "Empty Trash", "Delete for good", "Date deleted"] {
            assert!(labels.contains(&want), "{want} missing from {labels:?}");
        }
        for unwanted in ["Cut", "Paste", "Rename", "Move to Trash", "New folder"] {
            assert!(!labels.contains(&unwanted), "{unwanted} in {labels:?}");
        }
    }

    #[test]
    fn up_stays_out_of_the_trashs_own_folders() {
        let mut r = Rig::new("trash-up");
        fs::create_dir_all(r.root.join("work/d/inner")).unwrap();
        r.open(r.work());
        r.select("d");
        r.key(k::KEY_Delete, "");
        r.idle();
        open_trash(&mut r);
        assert!(r.app.up_target().is_none(), "nothing above the Trash view");
        let d = r.app.trash_dir.join("d");
        r.open(d.join("inner"));
        assert_eq!(r.app.up_target().map(|s| s.dir), Some(d.clone()));
        r.open(d);
        assert_eq!(r.app.up_target().map(|s| s.dir), Some(r.app.trash_dir.clone()));
        let other = r.root.join(format!("disk/.Trash-{}/files/x", rustix::process::geteuid().as_raw()));
        fs::create_dir_all(&other).unwrap();
        r.open(other);
        assert_eq!(r.app.up_target().map(|s| s.dir), Some(r.app.trash_dir.clone()), "another disk's Trash goes up to the Trash view too");
    }

    #[test]
    fn the_empty_trash_button_shows_only_in_the_trash_view() {
        let mut r = Rig::new("trash-button");
        trash_names(&mut r, &["a.txt"]);
        assert!(r.app.empty_trash_rect().is_none());
        assert_eq!(r.app.layout().trash_bar.h, 0, "no strip outside the Trash");
        open_trash(&mut r);
        let b = r.app.empty_trash_rect().unwrap();
        let l = r.app.layout();
        assert!(l.trash_bar.contains(b.x, b.y) && l.trash_bar.contains(b.right() - 1, b.bottom() - 1), "the button sits in the Trash's strip");
        assert!(l.toolbar.bottom() <= l.trash_bar.y && l.trash_bar.bottom() <= l.header.y, "the strip sits between the toolbar and the list");
        assert_eq!(r.app.hit(b.x + b.w / 2, b.y + b.h / 2), Hit::EmptyTrash);
        assert_eq!(r.app.hit(l.trash_bar.x + 4, l.trash_bar.y + 4), Hit::None, "the rest of the strip does nothing");
        r.app.input(Input::Move { x: (b.x + 4) as f64, y: (b.y + 4) as f64 });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert!(matches!(r.app.dialog, Some(Dialog::ConfirmDelete { empty: true, .. })));
    }

    #[test]
    fn an_empty_trash_shows_no_strip_and_a_screen_reader_can_press_the_button() {
        let mut r = Rig::new("trash-strip");
        open_trash(&mut r);
        assert!(r.app.empty_trash_rect().is_none(), "nothing to empty, so no button");
        let empty = r.app.layout();
        assert_eq!(empty.trash_bar.h, 0);
        trash_names(&mut r, &["a.txt"]);
        open_trash(&mut r);
        let l = r.app.layout();
        assert!(l.header.y > empty.header.y && l.list.h < empty.list.h, "the strip pushes the list down");
        let s = a11y_snapshot(&mut r.app);
        let n = s.get(crate::a11y::EMPTY_TRASH).expect("the button is in the tree");
        assert_eq!(n.name, "Empty Trash");
        r.app.on_msg(Msg::A11y(crate::a11y::Act::Press(crate::a11y::EMPTY_TRASH)));
        assert!(matches!(r.app.dialog, Some(Dialog::ConfirmDelete { empty: true, .. })), "it asks first");
    }

    #[test]
    fn a_reload_keeps_the_selection_on_the_same_item_when_two_share_a_name() {
        let mut r = Rig::new("trash-same-name");
        trash_names(&mut r, &["a.txt"]);
        trash_names(&mut r, &["a.txt"]);
        open_trash(&mut r);
        let l = r.app.listing.clone().unwrap();
        // The lowest id is the one a lookup by name alone would lose.
        let id = (0..l.len() as u32).find(|&i| l.name(i) == b"a.txt").unwrap();
        let want = l.path(id);
        let row = r.app.rows.iter().position(|&i| i == id).unwrap();
        r.app.move_cursor(row, Mods::default());
        r.app.reload();
        r.pump_until("reloaded", |a| !a.loading && !a.listing.as_ref().is_some_and(|n| Arc::ptr_eq(n, &l)));
        let l = r.app.listing.clone().unwrap();
        let picked: Vec<PathBuf> = r.app.selected_ids().into_iter().map(|i| l.path(i)).collect();
        assert_eq!(picked, std::slice::from_ref(&want));
        assert_eq!(l.path(r.app.rows[r.app.cursor]), want);
    }

    #[test]
    fn empty_trash_takes_the_strips_full_height_and_lets_go_of_the_hover_when_the_strip_goes() {
        let mut r = Rig::new("trash-strip-hover");
        trash_names(&mut r, &["a.txt"]);
        open_trash(&mut r);
        let (b, strip) = (r.app.empty_trash_rect().unwrap(), r.app.layout().trash_bar);
        assert_eq!((b.y, b.h), (strip.y, 44), "a 44 px target, the strip's full height, though it's drawn shorter");
        assert_eq!(r.app.hit(b.x + 2, strip.y + 1), Hit::EmptyTrash, "a 44 px target, not just the drawn button");
        assert_eq!(r.app.hit(b.x + 2, strip.bottom() - 1), Hit::EmptyTrash);
        r.app.input(Input::Move { x: (b.x + 4) as f64, y: (b.y + 4) as f64 });
        assert_eq!(r.app.hover, Hit::EmptyTrash);
        // Emptied elsewhere: the strip goes, and the pointer now rests over the list.
        let home_trash = r.app.home_trash();
        for d in ["files", "info"] {
            for e in fs::read_dir(home_trash.join(d)).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() { fs::remove_dir_all(p).unwrap() } else { fs::remove_file(p).unwrap() }
            }
        }
        r.app.reload();
        r.pump_until("the Trash reads empty", |a| !a.loading && a.listing.as_ref().is_some_and(|l| l.is_empty()));
        assert!(r.app.empty_trash_rect().is_none());
        assert_ne!(r.app.hover, Hit::EmptyTrash, "no hover left on a button that's gone");
    }

    #[test]
    fn the_path_field_keeps_the_whole_toolbar_in_the_trash() {
        let mut r = Rig::new("trash-path-box");
        trash_names(&mut r, &["a.txt"]);
        open_trash(&mut r);
        assert_eq!(r.app.path_box().right(), r.app.pane_button().unwrap().x - r.app.px(8.0), "Empty Trash is in the strip, not the toolbar");
    }

    #[test]
    fn an_empty_trash_has_no_button_to_press() {
        let mut r = Rig::new("trash-empty-button");
        open_trash(&mut r);
        assert!(r.app.empty_trash_rect().is_none());
        assert!(!r.app.context_items().iter().any(|m| m.label == "Empty Trash" && m.enabled));
    }

    #[test]
    fn emptying_waits_until_every_disk_has_been_read() {
        let mut r = Rig::new("trash-empty-loading");
        trash_names(&mut r, &["a.txt"]);
        open_trash(&mut r);
        // As if another disk's Trash were still being read.
        r.app.loading = true;
        let b = r.app.empty_trash_rect().unwrap();
        assert_eq!(r.app.hit(b.x + b.w / 2, b.y + b.h / 2), Hit::None);
        assert!(!r.app.context_items().iter().any(|m| m.label == "Empty Trash" && m.enabled));
        r.app.action(Action::EmptyTrash);
        assert!(r.app.dialog.is_none());
    }

    #[test]
    fn the_path_inside_another_disks_trash_starts_at_trash() {
        let mut r = Rig::new("trash-crumbs");
        let inner = r.root.join(format!("disk/.Trash-{}/files/d/e", rustix::process::geteuid().as_raw()));
        fs::create_dir_all(&inner).unwrap();
        r.open(inner.clone());
        let crumbs: Vec<PathBuf> = r.app.crumbs().into_iter().map(|(_, _, p)| p).collect();
        assert_eq!(crumbs, [r.app.trash_dir.clone(), inner.parent().unwrap().to_path_buf(), inner]);
    }

    #[test]
    fn leaving_a_folder_in_the_trash_puts_the_cursor_back_on_it() {
        let mut r = Rig::new("trash-back-to-row");
        fs::create_dir_all(r.root.join("work/d/inner")).unwrap();
        trash_names(&mut r, &["z.txt"]);
        r.open(r.work());
        r.select("d");
        r.key(k::KEY_Delete, "");
        r.idle();
        let d = r.app.trash_dir.join("d");
        r.open(d.clone());
        r.app.go_up();
        r.pump_until("back in the Trash", |a| !a.loading && a.is_trash_view());
        let l = r.app.listing.clone().unwrap();
        assert!(r.app.cursor_shown);
        assert_eq!(l.path(r.app.rows[r.app.cursor]), d);
    }

    #[test]
    fn items_asked_for_by_name_arrive_selected_hidden_ones_too() {
        let mut r = Rig::new("select-on-arrival");
        for n in ["a", "b", ".h"] {
            fs::write(r.work().join(n), b"").unwrap();
        }
        r.app.open_selecting(r.work(), vec![b"b".to_vec(), b".h".to_vec()]);
        r.pump_until("loaded", |a| !a.loading);
        let mut got = r.selected_names();
        got.sort();
        assert_eq!(got, [".h", "b"]);
        assert!(r.app.show_hidden);
        let l = r.app.listing.clone().unwrap();
        assert_eq!(l.name(r.app.rows[r.app.cursor]), b"b", "the cursor is on the first");
    }

    #[test]
    fn a_hidden_item_asked_for_first_gets_the_cursor() {
        let mut r = Rig::new("select-hidden-first");
        for n in ["a", ".h"] {
            fs::write(r.work().join(n), b"").unwrap();
        }
        r.app.open_selecting(r.work(), vec![b".h".to_vec()]);
        r.pump_until("loaded", |a| !a.loading);
        assert_eq!(r.selected_names(), [".h"]);
        assert!(r.app.cursor_shown);
        let l = r.app.listing.clone().unwrap();
        assert_eq!(l.name(r.app.rows[r.app.cursor]), b".h");
    }

    // ---- Pins ----

    /// A window with Home, the folders in `pins` pinned in GTK's bookmarks file beside an
    /// `sftp://` bookmark it doesn't show, and folders `d` and `e` and a file `f` showing.
    fn pin_rig(tag: &str, pins: &[&str]) -> Rig {
        let mut r = Rig::new(tag);
        let home = r.root.join("home");
        fs::create_dir_all(&home).unwrap();
        r.app.standard_places = vec![Place { label: "Home".into(), path: home, kind: PlaceKind::Home, volume: None }];
        r.app.places = r.app.standard_places.clone();
        let mut text = String::new();
        for (i, p) in pins.iter().enumerate() {
            let dir = r.root.join("pins").join(p);
            fs::create_dir_all(&dir).unwrap();
            text.push_str(&format!("{}\n", gannet_core::uri::to_file_uri(&dir)));
            if i == 0 {
                text.push_str("sftp://server/srv Server\n");
            }
        }
        fs::create_dir_all(r.root.join("config/gtk-3.0")).unwrap();
        fs::write(r.bookmarks_file(), text).unwrap();
        r.app.set_bookmarks(r.bookmarks_file());
        for d in ["d", "e"] {
            fs::create_dir_all(r.work().join(d)).unwrap();
        }
        fs::write(r.work().join("f"), b"f").unwrap();
        r.open(r.work());
        r
    }

    impl Rig {
        fn bookmarks_file(&self) -> PathBuf {
            self.root.join("config/gtk-3.0/bookmarks")
        }

        fn bookmarks(&self) -> String {
            fs::read_to_string(self.bookmarks_file()).unwrap_or_default()
        }

        /// The pins, by name, as the file has them.
        fn pinned(&self) -> Vec<String> {
            gannet_core::bookmarks::read(&self.bookmarks_file()).iter().map(|p| p.name()).collect()
        }

        fn labels(&self) -> Vec<String> {
            self.app.places.iter().map(|p| p.label.clone()).collect()
        }

        fn sidebar_x(&self) -> f64 {
            (self.app.layout().sidebar.x + self.app.px(60.0)) as f64
        }

        /// The middle of place `i`'s row.
        fn place_y(&self, i: usize) -> f64 {
            (self.app.place_top(i) + self.app.px(15.0)) as f64
        }

        fn row_named(&self, name: &str) -> usize {
            let l = self.app.listing.clone().unwrap();
            self.app.rows.iter().position(|&i| l.name(i) == name.as_bytes()).unwrap()
        }

        /// Presses on a row and carries it into the window's sidebar, at `y`.
        fn carry_to_sidebar(&mut self, name: &str, y: f64) {
            let row = self.row_named(name);
            press_on_row(self, row);
            self.app.input(Input::Move { x: 540.0, y: 500.0 });
            let x = self.sidebar_x();
            self.app.input(Input::Move { x, y });
        }

        fn release(&mut self) {
            self.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        }

        fn drop_target(&self) -> Option<Hit> {
            match &self.app.file_drag {
                Some(FileDrag::Active(d)) => d.target.as_ref().map(|t| t.hit),
                _ => None,
            }
        }

        fn alt(&mut self, digit: &str) {
            self.app.key(0, digit, Mods { alt: true, ..Mods::default() });
        }
    }

    #[test]
    fn pins_follow_the_standard_places_under_their_own_heading_and_alt_numbers_follow_them() {
        let mut r = pin_rig("pins-shown", &["Projects", "Notes"]);
        assert_eq!(r.labels(), ["Home", "Projects", "Notes"], "the sftp bookmark isn't shown");
        assert_eq!(r.app.sidebar_headings(), [(0, "Places"), (1, "Pinned")]);
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&mount), false)]));
        assert_eq!(&r.labels()[..4], ["Home", "Projects", "Notes", "PHOTOS"], "drives come after the pins");
        assert_eq!(&r.app.sidebar_headings()[..3], [(0, "Places"), (1, "Pinned"), (3, "Devices")]);
        r.alt("3");
        assert_eq!(r.app.dir, r.root.join("pins/Notes"));
        r.alt("4");
        assert_eq!(r.app.dir, mount);
    }

    #[test]
    fn a_pin_thats_gone_stays_in_the_sidebar_and_says_so_when_opened() {
        let mut r = pin_rig("pins-missing", &["Projects", "Gone"]);
        fs::remove_dir(r.root.join("pins/Gone")).unwrap();
        r.app.bookmarks_changed();
        assert_eq!(r.labels(), ["Home", "Projects", "Gone"]);
        r.alt("3");
        r.pump_until("tried", |a| !a.loading);
        assert!(r.app.load_error.is_some(), "it says the folder can't be read");
        r.alt("2");
        r.pump_until("loaded", |a| !a.loading);
        assert_eq!((r.app.dir.clone(), r.app.load_error.clone()), (r.root.join("pins/Projects"), None), "and the rest still work");
    }

    #[test]
    fn dropping_a_folder_between_places_pins_it_and_leaves_it_where_it_is() {
        let mut r = pin_rig("pins-drop", &[]);
        // Just below Home, where the Pinned heading would be.
        let below_home = (r.app.place_top(0) + r.app.px(30.0) + r.app.px(SIDEBAR_GAP) / 2) as f64;
        r.carry_to_sidebar("d", below_home);
        assert_eq!(r.drop_target(), Some(Hit::PinGap(0)));
        let Some(FileDrag::Active(d)) = &r.app.file_drag else { panic!("no drag") };
        assert_eq!(r.app.drag_label(d), "Pin “d”");
        assert!(r.app.pin_bar().is_some(), "a bar marks where it lands");
        r.release();
        r.idle();
        assert_eq!(r.pinned(), ["d"]);
        assert!(r.work().join("d").is_dir(), "pinning never moves the folder");
        assert_eq!(r.labels(), ["Home", "d"]);
        assert_eq!(r.app.pin_bar(), None, "the bar goes with the drag");
        // Over the middle of the pin, the folder goes into it as with any place.
        let y = r.place_y(1);
        r.carry_to_sidebar("e", y);
        assert_eq!(r.drop_target(), Some(Hit::Place(1)));
        // Near its top edge, it's pinned in front of it.
        let (x, y) = (r.sidebar_x(), (r.app.place_top(1) + 2) as f64);
        r.app.input(Input::Move { x, y });
        assert_eq!(r.drop_target(), Some(Hit::PinGap(0)));
        r.release();
        assert_eq!(r.pinned(), ["e", "d"]);
    }

    #[test]
    fn files_cant_be_pinned_and_a_folder_is_pinned_once() {
        let mut r = pin_rig("pins-only-folders", &[]);
        let gap = (r.app.place_top(0) + r.app.px(30.0) + r.app.px(SIDEBAR_GAP)) as f64;
        r.carry_to_sidebar("f", gap);
        assert_eq!(r.drop_target(), None, "a file has nowhere to go there");
        r.release();
        assert_eq!(r.pinned(), Vec::<String>::new());
        r.carry_to_sidebar("d", gap);
        r.release();
        r.carry_to_sidebar("d", gap);
        assert_eq!(r.drop_target(), None, "already pinned");
        r.release();
        assert_eq!(r.pinned(), ["d"]);
        // A file and a folder together aren't pinned either.
        r.select("e");
        let f = r.row_named("f");
        r.app.move_cursor(f, Mods { ctrl: true, ..Mods::default() });
        r.carry_to_sidebar("f", gap + 40.0);
        assert!(!matches!(r.drop_target(), Some(Hit::PinGap(_))));
    }

    #[test]
    fn unpinning_from_its_menu_leaves_the_folder_and_other_bookmarks_alone() {
        let mut r = pin_rig("pins-unpin", &["Projects", "Notes"]);
        let (x, y) = (r.sidebar_x(), r.place_y(1));
        r.app.input(Input::Move { x, y });
        r.app.input(Input::Button { button: BTN_RIGHT, pressed: true });
        let items: Vec<&str> = r.app.menu.as_ref().unwrap().items.iter().map(|i| i.label).collect();
        assert_eq!(items, ["Open", "Open in new tab", "Unpin"]);
        r.app.action(Action::Unpin);
        assert_eq!(r.pinned(), ["Notes"]);
        assert!(r.bookmarks().contains("sftp://server/srv Server"), "a line Gannet doesn't show is kept: {}", r.bookmarks());
        assert!(r.root.join("pins/Projects").is_dir());
        assert_eq!(r.labels(), ["Home", "Notes"]);
    }

    #[test]
    fn f6_gives_the_sidebar_the_keyboard_and_the_menu_key_opens_a_pins_menu_there() {
        let mut r = pin_rig("pins-keys", &["Projects", "Notes"]);
        r.key(k::KEY_Down, "");
        assert!(r.app.cursor_shown);
        // The folder showing isn't a place, so the keyboard starts on the first.
        r.key(k::KEY_F6, "");
        assert_eq!(r.app.side_focus(), Some(0));
        // Home's, which has nothing to unpin.
        r.key(k::KEY_Menu, "");
        assert_eq!(r.app.menu.as_ref().unwrap().items.iter().map(|i| i.label).collect::<Vec<_>>(), ["Open", "Open in new tab"]);
        r.key(k::KEY_Escape, "");
        r.key(k::KEY_Down, "");
        assert_eq!(r.app.side_focus(), Some(1));
        // Keys meant for the list don't reach it while the sidebar has the keyboard.
        r.key(k::KEY_Delete, "");
        assert!(r.app.jobs.is_empty() && r.work().join("d").exists());
        r.app.key(k::KEY_F10, "", Mods { shift: true, ..Mods::default() });
        let m = r.app.menu.as_ref().expect("the pin's menu");
        assert_eq!(m.items.iter().map(|i| i.label).collect::<Vec<_>>(), ["Open", "Open in new tab", "Unpin"]);
        assert_eq!(m.at, 0, "its first item picked, as the list's keyboard menu has");
        let side = r.app.layout().sidebar;
        assert!(side.contains(m.x, m.y) && m.y >= r.app.place_top(1), "under the pin: {}, {}", m.x, m.y);
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Return, "");
        assert!(r.app.menu.is_none());
        assert_eq!(r.pinned(), ["Notes"]);
        // The keyboard stays in the sidebar, on the place that took the pin's.
        assert_eq!(r.app.side_focus(), Some(1));
        r.key(k::KEY_Return, "");
        assert_eq!(r.app.dir, r.root.join("pins/Notes"), "Enter opens it");
        assert_eq!(r.app.side_focus(), Some(1), "and the sidebar keeps the keyboard");
        // A menu closed with Escape leaves the keyboard where it was, and Escape again gives it
        // back to the list.
        r.key(k::KEY_Menu, "");
        assert!(r.app.menu.is_some());
        r.key(k::KEY_Escape, "");
        assert!(r.app.menu.is_none() && r.app.side_focus() == Some(1));
        // Escape held down doesn't go on to leave the sidebar.
        r.app.key_is_repeat = true;
        r.key(k::KEY_Escape, "");
        r.app.key_is_repeat = false;
        assert_eq!(r.app.side_focus(), Some(1));
        r.key(k::KEY_Escape, "");
        assert_eq!(r.app.side_focus(), None);
        // Tab leaves it too, for what it does in the list.
        r.key(k::KEY_F6, "");
        r.key(k::KEY_Tab, "");
        assert_eq!(r.app.side_focus(), None);
        // F6 starts on the place showing, and a click anywhere gives the keyboard back.
        r.key(k::KEY_F6, "");
        assert_eq!(r.app.side_focus(), Some(1));
        let (x, y) = (r.sidebar_x(), r.place_y(0));
        r.app.input(Input::Move { x, y });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!(r.app.side_focus(), None);
        // So does a click that closes a menu the sidebar opened, away from its items.
        r.key(k::KEY_F6, "");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Menu, "");
        assert!(r.app.menu.is_some());
        r.app.input(Input::Move { x: 900.0, y: 600.0 });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        assert!(r.app.menu.is_none());
        assert_eq!(r.app.side_focus(), None);
        // A shortcut with Ctrl or Alt goes back to the list and does what it does there.
        r.key(k::KEY_F6, "");
        r.app.key(k::KEY_Up, "", Mods { alt: true, ..Mods::default() });
        assert_eq!(r.app.side_focus(), None);
        assert_eq!(r.app.dir, r.root, "Alt+Up went up from Home");
    }

    #[test]
    fn the_format_dialog_starts_on_cancel_and_enter_never_erases() {
        use gannet_core::disks::Part;
        let mut r = drive_rig("format-keys");
        let v = stick(&r, Some("PHOTOS"), None, false);
        r.app.on_msg(Msg::Volumes(vec![v.clone()]));
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        let target = FormatTarget { drive: v.drive.clone(), identity: v.identity.clone(), whole: "/b/whole".into(), model: "SanDisk Ultra".into(), size: 16_000_000_000, parts: vec![Part { label: Some("PHOTOS".into()), size: 8_000_000_000, stored: None, locked: false }], missing: vec![], mkfs_args: true };
        r.app.on_msg(Msg::FormatLooked { volume: v.clone(), result: Ok(target.clone()) });
        let focus = |r: &Rig| match &r.app.dialog {
            Some(Dialog::Format(a)) => Some(a.focus),
            _ => None,
        };
        assert_eq!(focus(&r), Some(FormatStop::Button(crate::format_drive::CANCEL)));
        // Shift+Tab to Erase and Format, where Enter does nothing.
        r.key(k::KEY_ISO_Left_Tab, "");
        assert_eq!(focus(&r), Some(FormatStop::Button(crate::format_drive::ERASE)));
        r.key(k::KEY_Return, "");
        r.key(k::KEY_KP_Enter, "");
        assert!(r.app.jobs.is_empty() && focus(&r).is_some(), "Enter didn't erase");
        // Space does, as a job, and nothing else is done to the drive meanwhile.
        r.key(k::KEY_space, " ");
        assert!(r.app.dialog.is_none());
        assert_eq!(r.app.jobs.len(), 1);
        assert!(r.app.drives_busy.contains(&v.drive) && !r.app.drive_act(v.clone(), Doing::Mount));
        let id = r.app.jobs[0].job.id;
        r.app.on_msg(Msg::FormatDone { job: id, target, kind: FsKind::Exfat, result: Ok(None) });
        // A no at the password prompt, with all of it mounted again, says nothing; left
        // unmounted, it says so.
        let target = FormatTarget { drive: v.drive.clone(), identity: v.identity.clone(), whole: "/b/whole".into(), model: "SanDisk Ultra".into(), size: 16_000_000_000, parts: vec![], missing: vec![], mkfs_args: true };
        let before = r.app.notices.len();
        r.app.on_msg(Msg::FormatDone { job: 999, target: target.clone(), kind: FsKind::Exfat, result: Err(FormatFailed { error: DiskError::Cancelled, left: gannet_core::disks::Left::Untouched, left_unmounted: false }) });
        assert_eq!(r.app.notices.len(), before);
        r.app.on_msg(Msg::FormatDone { job: 999, target, kind: FsKind::Exfat, result: Err(FormatFailed { error: DiskError::Cancelled, left: gannet_core::disks::Left::Untouched, left_unmounted: true }) });
        assert_eq!(r.app.notices.last().map(String::as_str), Some("Didn't format “SanDisk Ultra, 16.0 GB”. Nothing was erased, but it was left unmounted"));
        assert!(r.app.jobs.is_empty() && r.app.drives_busy.is_empty());
        assert!(r.app.notices.contains(&"Formatted “SanDisk Ultra, 16.0 GB” as exFAT".to_string()), "{:?}", r.app.notices);
    }

    #[test]
    fn the_menu_key_opens_a_drives_menu_in_the_sidebar() {
        let mut r = drive_rig("drive-keys");
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&mount), false)]));
        r.key(k::KEY_F6, "");
        r.key(k::KEY_Down, "");
        assert_eq!(r.app.side_focus(), Some(1));
        assert_eq!(r.app.places[1].label, "PHOTOS");
        r.key(k::KEY_Menu, "");
        let m = r.app.menu.as_ref().expect("the drive's menu");
        assert_eq!(m.items.iter().map(|i| i.label).collect::<Vec<_>>(), ["Open", "Open in new tab", "Unmount", "Eject", "Format…"]);
        // Its items do what they do from a right-click.
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Return, "");
        assert!(r.app.notices.iter().any(|n| n.starts_with("Couldn't eject “PHOTOS”")), "the drive was asked to eject: {:?}", r.app.notices);
        // The keyboard stays on its drive when one above it comes and goes.
        let other = r.root.join("media/OTHER");
        fs::create_dir_all(&other).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("AAA"), Some(&other), false), stick(&r, Some("PHOTOS"), Some(&mount), false)]));
        let at = |r: &Rig| r.app.side_focus().map(|i| r.app.places[i].label.clone());
        assert_eq!(r.app.places[1].label, "AAA");
        assert_eq!(at(&r).as_deref(), Some("PHOTOS"));
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&mount), false)]));
        assert_eq!(at(&r).as_deref(), Some("PHOTOS"));
    }

    #[test]
    fn a_screen_reader_opens_a_places_menu_and_hears_the_sidebars_keyboard() {
        use crate::a11y::{Act, Focus as Has, MENU_ITEM0, PLACE0, SHOW_MENU};
        let mut r = pin_rig("pins-a11y-menu", &["Projects", "Notes"]);
        let s = snapshot(&mut r);
        assert_eq!(s.get(PLACE0).unwrap().more, Some(SHOW_MENU), "Home has one too");
        assert_eq!(s.get(PLACE0 + 1).unwrap().more, Some(SHOW_MENU));
        // A place that took the place of the one asked about doesn't open its menu.
        r.app.on_msg(Msg::A11y(Act::PlaceMenu(1, "Notes".into())));
        assert!(r.app.menu.is_none());
        r.app.on_msg(Msg::A11y(Act::PlaceMenu(99, "Home".into())));
        assert!(r.app.menu.is_none(), "nor does one that isn't there");
        r.app.on_msg(Msg::A11y(Act::PlaceMenu(1, "Projects".into())));
        assert_eq!(r.app.menu.as_ref().map(|m| m.at), Some(0));
        assert_eq!(snapshot(&mut r).focus, Has::Node(MENU_ITEM0), "read as it opens, from its first item");
        r.app.on_msg(Msg::A11y(Act::Choose(MENU_ITEM0 + 2, "Unpin".into())));
        assert_eq!(r.pinned(), ["Notes"]);
        // The sidebar's keyboard is the place it's on.
        r.key(k::KEY_F6, "");
        r.key(k::KEY_Down, "");
        assert_eq!(snapshot(&mut r).focus, Has::Node(PLACE0 + 1));
        r.key(k::KEY_F6, "");
        assert_ne!(snapshot(&mut r).focus, Has::Node(PLACE0 + 1), "back to the list");
    }

    #[test]
    fn another_program_changing_the_file_shows_in_the_sidebar() {
        let mut r = pin_rig("pins-watch", &["Projects"]);
        fs::create_dir_all(r.root.join("pins/New")).unwrap();
        let more = format!("{}file://{} Named\n", r.bookmarks(), r.root.join("pins/New").display());
        gannet_core::bookmarks::save(&r.bookmarks_file(), more.as_bytes()).unwrap();
        r.app.bookmarks_changed();
        assert_eq!(r.labels(), ["Home", "Projects", "Named"]);
    }

    /// Presses pin `i` (counting from the first pin) and carries it to `y`.
    fn carry_pin(r: &mut Rig, i: usize, y: f64) {
        let (first, _) = r.app.pins_at();
        let (x, from) = (r.sidebar_x(), r.place_y(first + i));
        r.app.input(Input::Move { x, y: from });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Move { x, y: from + 3.0 });
        assert!(r.app.pin_drag.as_ref().is_some_and(|d| !d.active), "a small wobble isn't a drag");
        r.app.input(Input::Move { x, y });
    }

    #[test]
    fn a_click_on_a_pin_opens_it_and_a_drag_puts_it_elsewhere() {
        let mut r = pin_rig("pins-reorder", &["A", "B", "C"]);
        let (x, y) = (r.sidebar_x(), r.place_y(2));
        r.app.input(Input::Move { x, y });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        assert_eq!(r.app.dir, r.work(), "not on the press, which may be a drag");
        r.app.input(Input::Move { x: x + 2.0, y: y + 2.0 });
        r.release();
        assert_eq!(r.app.dir, r.root.join("pins/B"), "a click opens it");
        // A to below C.
        let below_c = r.place_y(3) + 12.0;
        carry_pin(&mut r, 0, below_c);
        assert!(r.app.carried_pin().is_some(), "it's dimmed while carried");
        assert_eq!(r.app.pin_drag.as_ref().unwrap().gap, Some(3));
        assert_eq!(r.app.pin_bar(), Some(r.app.place_top(3) + r.app.px(30.0)));
        r.release();
        assert_eq!(r.pinned(), ["B", "C", "A"]);
        assert_eq!(r.app.dir, r.root.join("pins/B"), "carrying it didn't open it");
        assert!(r.bookmarks().contains("sftp://server/srv Server"));
        // The numbers follow the new order.
        r.alt("4");
        assert_eq!(r.app.dir, r.root.join("pins/A"));
    }

    #[test]
    fn a_pin_only_moves_among_the_pins_and_never_moves_its_folder() {
        let mut r = pin_rig("pins-stay", &["A", "B"]);
        // Up over Home, which a folder dropped there would go into.
        let home = r.place_y(0);
        carry_pin(&mut r, 1, home);
        assert_eq!(r.app.pin_drag.as_ref().unwrap().gap, Some(0), "it's held to the top of the pins");
        r.release();
        assert_eq!(r.pinned(), ["B", "A"]);
        assert!(r.root.join("pins/A").is_dir() && !r.root.join("home/A").exists());
        // Out over the list, it goes to the end.
        carry_pin(&mut r, 0, 500.0);
        r.app.input(Input::Move { x: 540.0, y: 500.0 });
        r.release();
        assert_eq!(r.pinned(), ["A", "B"]);
        assert!(r.app.jobs.is_empty());
    }

    #[test]
    fn escape_puts_a_carried_pin_back() {
        let mut r = pin_rig("pins-escape", &["A", "B"]);
        let below = r.place_y(2) + 12.0;
        carry_pin(&mut r, 0, below);
        r.key(k::KEY_Escape, "");
        assert!(r.app.pin_drag.is_none() && r.app.pin_bar().is_none());
        r.release();
        assert_eq!(r.pinned(), ["A", "B"]);
        assert_eq!(r.app.dir, r.work(), "and the release doesn't open it");
    }

    #[test]
    fn pins_changed_elsewhere_during_a_drag_are_kept() {
        let mut r = pin_rig("pins-meanwhile", &["A", "B"]);
        let below = r.place_y(2) + 12.0;
        carry_pin(&mut r, 0, below);
        // Another window pins C at the end meanwhile.
        fs::create_dir_all(r.root.join("pins/C")).unwrap();
        let more = format!("{}file://{}\n", r.bookmarks(), r.root.join("pins/C").display());
        gannet_core::bookmarks::save(&r.bookmarks_file(), more.as_bytes()).unwrap();
        r.app.bookmarks_changed();
        assert_eq!(r.app.hover, Hit::None, "the carried pin keeps the pointer");
        assert_eq!(r.app.pointer_cursor, Cursor::Move);
        r.release();
        assert_eq!(r.pinned(), ["B", "A", "C"], "A lands where its bar was, and C stays");
        // The pin carried being unpinned elsewhere ends the drag, and doesn't bring it back.
        let below = r.place_y(3) + 12.0;
        carry_pin(&mut r, 0, below);
        let fewer = r.bookmarks().lines().filter(|l| !l.ends_with("/pins/B")).map(|l| format!("{l}\n")).collect::<String>();
        gannet_core::bookmarks::save(&r.bookmarks_file(), fewer.as_bytes()).unwrap();
        r.app.bookmarks_changed();
        assert!(r.app.pin_drag.is_none());
        r.release();
        assert_eq!(r.pinned(), ["A", "C"]);
    }

    #[test]
    fn a_drag_from_elsewhere_pins_only_after_it_has_really_moved() {
        // Hyprland reports the middle of the window when a drag arrives (DataDevice.cpp:713),
        // which can be anywhere. Here it says the space below Home, where a drop would pin.
        let mut r = pin_rig("pins-incoming", &[]);
        let (x, gap) = (r.sidebar_x(), (r.app.place_top(0) + r.app.px(40.0)) as f64);
        r.app.input(Input::DragEnter { picture: false, x, y: gap, files: true, can_copy: true, can_move: true, marker: None });
        assert!(r.app.pin_bar().is_none(), "nothing lights up from that first position");
        r.app.cmds.clear();
        r.app.input(Input::DragDrop);
        let work = r.work();
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadDrop { dest, pin: None, .. } if *dest == work)), "a drop right away goes to the folder showing");
        // With a real motion there, it pins.
        r.app.input(Input::DragEnter { picture: false, x, y: gap, files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::DragMove { x, y: gap });
        let i = r.app.incoming.as_ref().unwrap();
        assert_eq!(r.app.incoming_label(i, i.target.as_ref().unwrap()), "Pin to the sidebar");
        assert!(r.app.pin_bar().is_some());
        r.app.cmds.clear();
        r.app.input(Input::DragDrop);
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadDrop { pin: Some(Spot::End), .. })));
    }

    #[test]
    fn a_drop_from_elsewhere_pins_its_folders_and_answers_at_once() {
        let mut r = pin_rig("pins-dropped", &[]);
        let dropped = |r: &Rig, names: &[&str], can_copy: bool| Dropped { paths: names.iter().map(|n| r.work().join(n)).collect(), dest: PathBuf::new(), trash: false, can_copy, can_move: true, decided: None, all_local: true, saved: None, link: false, pin: Some(Spot::End) };
        // Hyprland refuses the pointer to every window until a drop is finished
        // (SeatManager.cpp:352), so the answer goes out before anything is asked of the disk,
        // which could hang.
        r.app.cmds.clear();
        r.app.on_msg(Msg::Dropped(dropped(&r, &["d", "f"], true)));
        assert_eq!(answered(&r.app), (true, false));
        assert_eq!(r.pinned(), Vec::<String>::new(), "the folders are only known a moment later");
        r.pump_until("pinned", |a| a.pins.len() == 1);
        assert_eq!(r.pinned(), ["d"]);
        assert_eq!(r.app.notices, ["Only folders can be pinned"]);
        assert!(r.work().join("d").is_dir() && r.work().join("f").is_file());
        // An app that only offers a move could delete its side on hearing the drop worked.
        r.app.cmds.clear();
        r.app.on_msg(Msg::Dropped(dropped(&r, &["e"], false)));
        assert_eq!(answered(&r.app), (false, true));
        r.pump_until("pinned", |a| a.pins.len() == 2);
        assert_eq!(r.pinned(), ["d", "e"]);
    }

    #[test]
    fn nothing_is_pinned_under_a_dialog() {
        let mut r = pin_rig("pins-modal", &[]);
        let (x, gap) = (r.sidebar_x(), (r.app.place_top(0) + r.app.px(40.0)) as f64);
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 1 });
        r.app.input(Input::DragEnter { picture: false, x, y: gap, files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::DragMove { x, y: gap });
        assert!(r.app.incoming.as_ref().unwrap().target.is_none(), "the dialog takes no drop");
        assert!(r.app.pin_bar().is_none());
    }

    #[test]
    fn a_folder_already_in_the_sidebar_drops_on_whats_under_it() {
        let mut r = pin_rig("pins-already", &[]);
        let trash = r.root.join("data/Trash/files");
        r.app.places.push(Place { label: "Trash".into(), path: trash, kind: PlaceKind::Trash, volume: None });
        r.app.standard_places = r.app.places.clone();
        r.app.bookmarks_changed();
        // Near Trash's bottom edge a new folder is pinned, and a pinned one goes to the Trash.
        let edge = (r.app.place_top(1) + r.app.px(30.0) - 2) as f64;
        r.carry_to_sidebar("d", edge);
        assert_eq!(r.drop_target(), Some(Hit::PinGap(0)));
        r.release();
        r.carry_to_sidebar("d", edge);
        assert_eq!(r.drop_target(), Some(Hit::Place(1)), "it's already pinned");
        r.app.cancel_file_drag();
        // A standard place pinned in the file, as some desktops do for GTK's dialogs, shows once.
        let home = gannet_core::uri::to_file_uri(&r.root.join("home"));
        let text = format!("{home}\n{}", r.bookmarks());
        gannet_core::bookmarks::save(&r.bookmarks_file(), text.as_bytes()).unwrap();
        r.app.bookmarks_changed();
        assert_eq!(r.labels(), ["Home", "Trash", "d"]);
    }

    #[test]
    fn a_folder_carried_out_and_back_pins_only_after_a_motion() {
        let mut r = pin_rig("pins-back", &[]);
        let row = r.row_named("d");
        press_on_row(&mut r, row);
        r.app.input(Input::Move { x: -5.0, y: 200.0 });
        r.app.input(Input::Leave);
        let (x, gap) = (r.sidebar_x(), (r.app.place_top(0) + r.app.px(40.0)) as f64);
        r.app.input(Input::DragEnter { picture: false, x, y: gap, files: true, can_copy: true, can_move: true, marker: None });
        assert!(r.app.pin_bar().is_none());
        r.app.input(Input::DragMove { x, y: gap });
        assert_eq!(r.drop_target(), Some(Hit::PinGap(0)));
        r.app.cmds.clear();
        r.app.input(Input::DragDrop);
        assert_eq!(r.pinned(), ["d"]);
        assert_eq!(answered(&r.app), (true, false));
        assert!(r.work().join("d").is_dir());
    }

    // ---- A sidebar that scrolls ----

    /// Enough pins that the sidebar can't show them all in the test window.
    fn long_sidebar(tag: &str) -> Rig {
        let names: Vec<String> = (1..=30).map(|i| format!("P{i:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        pin_rig(tag, &names)
    }

    /// Lets the sidebar's timer run until it stops, as it does at the end it's scrolling to.
    fn tick_until_still(r: &mut Rig) {
        let mut now = Instant::now();
        for _ in 0..2000 {
            if r.app.side_scroll_at.is_none() {
                return;
            }
            now += Duration::from_millis(20);
            r.app.on_timer(now);
        }
        panic!("the sidebar never stopped scrolling");
    }

    #[test]
    fn a_sidebar_that_fits_doesnt_scroll() {
        let mut r = pin_rig("side-fits", &["A", "B"]);
        assert!(!r.app.scrollbar_visible(Pane::Sidebar));
        let side = r.app.layout().sidebar;
        let (x, y) = ((side.right() - 3) as f64, r.place_y(1));
        assert_eq!(r.app.hit(x as i32, y as i32), Hit::Place(1), "no scroll bar at its edge");
        // Over the sidebar, the wheel goes on scrolling the list, as before.
        for i in 0..200 {
            fs::write(r.work().join(format!("n{i:03}")), b"").unwrap();
        }
        r.app.action(Action::Reload);
        r.pump_until("listed", |a| a.rows.len() > 200);
        r.app.input(Input::Move { x: r.sidebar_x(), y });
        r.app.input(Input::Scroll { lines: 2.0, pixels: 0.0 });
        assert_eq!(r.app.side_scroll, 0.0);
        assert!(r.app.scroll > 0.0);
        // A drag at its bottom edge has nowhere to go.
        r.carry_to_sidebar("d", (side.bottom() - 4) as f64);
        assert!(r.app.side_scroll_at.is_none());
    }

    #[test]
    fn a_long_sidebar_scrolls_by_wheel_and_scroll_bar_and_what_is_under_the_pointer_follows() {
        let mut r = long_sidebar("side-wheel");
        let side = r.app.layout().sidebar;
        assert!(r.app.scrollbar_visible(Pane::Sidebar));
        let last = r.app.places.len() - 1;
        assert!(r.app.place_top(last) > side.bottom(), "the last pin is out of view");
        let (x, y) = (r.sidebar_x(), r.place_y(5));
        assert_eq!(r.app.hit(x as i32, y as i32), Hit::Place(5));
        r.app.input(Input::Move { x, y });
        // A touchpad's pixels, here exactly four rows.
        r.app.input(Input::Scroll { lines: 0.0, pixels: 4.0 * r.app.px(30.0) as f64 });
        assert_eq!(r.app.side_scroll, 4.0 * r.app.px(30.0) as f64);
        assert_eq!(r.app.scroll, 0.0, "the list stays put");
        assert_eq!(r.app.hit(x as i32, y as i32), Hit::Place(9), "the same spot is four places on");
        assert_eq!(r.app.hover, Hit::Place(9), "and the highlight moved with it");
        // The wheel stops at the end, with the last pin in full view.
        r.app.input(Input::Scroll { lines: 100.0, pixels: 0.0 });
        assert_eq!(r.app.side_scroll, r.app.max_scroll_in(Pane::Sidebar));
        assert!(r.app.place_top(last) + r.app.px(30.0) <= side.bottom());
        assert!(r.app.place_top(0) < side.y, "and Home above the top");
        // The scroll bar takes the right edge.
        let edge = side.right() - 3;
        assert_eq!(r.app.hit(edge, r.place_y(last) as i32), Hit::Scrollbar(Pane::Sidebar));
        // Its thumb dragged to the top takes the sidebar back there.
        let (top, h) = r.app.scrollbar_thumb(Pane::Sidebar);
        r.app.input(Input::Move { x: edge as f64, y: (side.y + top + h / 2) as f64 });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        // Drifting onto the places while it scrolls doesn't light them up.
        r.app.input(Input::Move { x, y: (side.y + top + h / 2 - 100) as f64 });
        assert!(r.app.side_scroll < r.app.max_scroll_in(Pane::Sidebar), "the thumb moved");
        assert_eq!(r.app.hover, Hit::Scrollbar(Pane::Sidebar), "and keeps its hover");
        r.app.input(Input::Move { x: edge as f64, y: side.y as f64 - 200.0 });
        r.release();
        assert_eq!(r.app.side_scroll, 0.0);
        assert_eq!(r.app.dir, r.work(), "the thumb's press opened nothing");
    }

    #[test]
    fn dragging_a_folder_to_the_sidebars_bottom_edge_scrolls_it_and_pins_where_it_ends_up() {
        let mut r = long_sidebar("side-drag-pin");
        let side = r.app.layout().sidebar;
        r.carry_to_sidebar("d", (side.bottom() - 4) as f64);
        assert!(r.app.side_scroll_at.is_some(), "near the bottom edge it starts scrolling");
        tick_until_still(&mut r);
        assert_eq!(r.app.side_scroll, r.app.max_scroll_in(Pane::Sidebar), "all the way down");
        assert_eq!(r.drop_target(), Some(Hit::PinGap(30)), "below the last pin now");
        assert_eq!(r.app.pin_bar(), Some(r.app.place_top(30) + r.app.px(30.0)), "and the bar is drawn there");
        r.release();
        r.idle();
        assert_eq!(r.pinned().last().map(String::as_str), Some("d"));
        // Back up at the top edge, it scrolls up, and stops when the pointer leaves the edge.
        r.carry_to_sidebar("e", (side.y + 4) as f64);
        let at = r.app.side_scroll;
        r.app.on_timer(Instant::now() + Duration::from_millis(20));
        assert!(r.app.side_scroll < at);
        r.app.input(Input::Move { x: r.sidebar_x(), y: (side.y + side.h / 2) as f64 });
        assert!(r.app.side_scroll_at.is_none());
        let at = r.app.side_scroll;
        r.app.on_timer(Instant::now() + Duration::from_secs(1));
        assert_eq!(r.app.side_scroll, at);
        // The middle of a place scrolled there is a drop into it.
        let i = r.app.place_at(side.y + side.h / 2).unwrap();
        r.app.input(Input::Move { x: r.sidebar_x(), y: r.place_y(i) });
        assert_eq!(r.drop_target(), Some(Hit::Place(i)));
    }

    #[test]
    fn a_carried_pin_scrolls_the_sidebar_even_past_its_edge_and_lands_among_the_pins() {
        let mut r = long_sidebar("side-reorder");
        let side = r.app.layout().sidebar;
        // Out over the status bar, below the sidebar.
        carry_pin(&mut r, 0, (side.bottom() + 10) as f64);
        assert!(r.app.side_scroll_at.is_some());
        tick_until_still(&mut r);
        assert_eq!(r.app.side_scroll, r.app.max_scroll_in(Pane::Sidebar));
        assert_eq!(r.app.pin_drag.as_ref().unwrap().gap, Some(30), "after the last pin");
        r.release();
        assert_eq!(r.pinned().last().map(String::as_str), Some("P01"));
        assert_eq!(r.pinned().len(), 30);
    }

    #[test]
    fn a_drag_from_elsewhere_scrolls_the_sidebar_only_once_it_has_moved() {
        // Hyprland reports the middle of the window when a drag arrives (DataDevice.cpp:713).
        // Here that's at the sidebar's bottom edge, which mustn't start it scrolling.
        let mut r = long_sidebar("side-incoming");
        let side = r.app.layout().sidebar;
        let (x, y) = (r.sidebar_x(), (side.bottom() - 4) as f64);
        r.app.input(Input::DragEnter { picture: false, x, y, files: true, can_copy: true, can_move: true, marker: None });
        assert!(r.app.side_scroll_at.is_none());
        r.app.on_timer(Instant::now() + Duration::from_secs(1));
        assert_eq!(r.app.side_scroll, 0.0);
        // The real position comes with a motion, and the pointer then stays still while the
        // timer scrolls: no more motion arrives during a Wayland drag that doesn't move.
        r.app.input(Input::DragMove { x, y });
        r.app.cmds.clear();
        tick_until_still(&mut r);
        assert_eq!(r.app.side_scroll, r.app.max_scroll_in(Pane::Sidebar));
        assert_eq!(r.app.hover, Hit::None, "no place lights up as it passes under the pointer");
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::Cursor(_))), "and the compositor's cursor is left alone");
        let i = r.app.incoming.as_ref().unwrap();
        assert_eq!(i.target.as_ref().map(|t| t.hit), Some(Hit::PinGap(30)), "the target followed the scroll");
        r.app.cmds.clear();
        r.app.input(Input::DragDrop);
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::ReadDrop { pin: Some(Spot::End), .. })));
        // Leaving stops it.
        r.app.input(Input::DragEnter { picture: false, x, y: (side.y + 4) as f64, files: true, can_copy: true, can_move: true, marker: None });
        r.app.input(Input::DragMove { x, y: (side.y + 4) as f64 });
        assert!(r.app.side_scroll_at.is_some());
        r.app.input(Input::DragLeave);
        assert!(r.app.side_scroll_at.is_none());
    }

    #[test]
    fn alt_numbers_scroll_a_place_out_of_view_into_it() {
        let mut r = long_sidebar("side-alt");
        let side = r.app.layout().sidebar;
        r.app.input(Input::Move { x: r.sidebar_x(), y: r.place_y(3) });
        r.app.input(Input::Scroll { lines: 100.0, pixels: 0.0 });
        assert!(r.app.place_top(1) < side.y);
        // Alt+2 is the first pin, which starts its section: its heading shows too.
        r.alt("2");
        assert_eq!(r.app.dir, r.root.join("pins/P01"));
        assert!(r.app.place_top(1) - r.app.px(SIDEBAR_HEADING) >= side.y, "the pin and its heading are in view");
        // One in view already doesn't move it.
        let at = r.app.side_scroll;
        r.alt("4");
        assert_eq!(r.app.side_scroll, at);
    }

    #[test]
    fn fewer_places_or_a_taller_window_never_leave_the_sidebar_scrolled_past_its_end() {
        let mut r = long_sidebar("side-clamp");
        r.app.input(Input::Move { x: r.sidebar_x(), y: r.place_y(3) });
        r.app.input(Input::Scroll { lines: 100.0, pixels: 0.0 });
        assert!(r.app.side_scroll > 0.0);
        r.app.resized(1280, 2000, 1.0);
        assert_eq!(r.app.side_scroll, 0.0, "it all fits now");
        r.app.resized(1280, 800, 1.0);
        r.app.input(Input::Scroll { lines: 100.0, pixels: 0.0 });
        let keep: String = r.bookmarks().lines().take(5).map(|l| format!("{l}\n")).collect();
        gannet_core::bookmarks::save(&r.bookmarks_file(), keep.as_bytes()).unwrap();
        r.app.bookmarks_changed();
        assert_eq!(r.app.side_scroll, 0.0);
        assert!(!r.app.scrollbar_visible(Pane::Sidebar));
    }

    /// What a screen reader would be handed now, as a server that just started gets it.
    fn a11y_snapshot(app: &mut App) -> crate::a11y::Snapshot {
        let mut link = crate::a11y::Link::new();
        let (tx, rx) = channel();
        assert!(link.shared.connect(link.shared.next_epoch(), tx));
        link.update(app);
        match rx.try_recv() {
            Ok(crate::a11y::ToServer::Snapshot(s)) => *s,
            _ => panic!("no snapshot"),
        }
    }

    fn paint_once(app: &mut App) {
        let mut px = vec![0u32; (app.w * app.h) as usize];
        app.paint(&mut crate::canvas::Canvas::new(&mut px, app.w, app.h));
    }

    /// What each row's Size cell says, by name, once every folder on screen is counted.
    fn size_cells(r: &mut Rig) -> Vec<(String, String)> {
        r.pump_until("counts known", |a| a.listing.as_ref().is_some_and(|l| a.rows.iter().all(|&e| !l.wants_count(e) && l.stat(e) != Stat::Unknown)));
        let l = r.app.listing.clone().unwrap();
        r.app.rows.iter().map(|&i| (String::from_utf8_lossy(l.name(i)).into_owned(), crate::format::size_cell(&l, i, r.app.show_hidden))).collect()
    }

    fn cells(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn a_folders_size_is_how_many_items_it_holds_following_hidden_files() {
        let mut r = Rig::new("counts");
        fs::create_dir(r.work().join("eight")).unwrap();
        for i in 0..8 {
            fs::write(r.work().join("eight").join(i.to_string()), "").unwrap();
        }
        fs::create_dir_all(r.work().join("one/sub")).unwrap();
        fs::create_dir(r.work().join("none")).unwrap();
        fs::create_dir(r.work().join("secret")).unwrap();
        fs::write(r.work().join("secret/.hidden"), "").unwrap();
        fs::write(r.work().join("file.txt"), "abc").unwrap();
        r.open(r.work());
        assert_eq!(size_cells(&mut r), cells(&[("eight", "8 items"), ("none", "Empty"), ("one", "1 item"), ("secret", "Empty"), ("file.txt", "3 B")]));
        r.app.action(Action::ToggleHidden);
        r.pump_until("hidden shown", |a| a.show_hidden);
        assert_eq!(size_cells(&mut r).iter().find(|(n, _)| n == "secret").unwrap().1, "1 item", "a hidden file counts once hidden files show");
    }

    #[test]
    fn sorting_by_size_keeps_folders_first_ordered_by_how_many_items_they_hold() {
        let mut r = Rig::new("counts-sort");
        for (dir, n) in [("a", 3), ("b", 1), ("c", 5)] {
            fs::create_dir(r.work().join(dir)).unwrap();
            for i in 0..n {
                fs::write(r.work().join(dir).join(i.to_string()), "").unwrap();
            }
        }
        fs::write(r.work().join("big.bin"), vec![0u8; 5000]).unwrap();
        fs::write(r.work().join("small.txt"), "x").unwrap();
        r.open(r.work());
        r.app.action(Action::SortBy(SortKey::Size));
        r.pump_until("sorted by size", |a| a.sort.key == SortKey::Size && !a.loading && a.rows.len() == 5 && !a.resort_pending);
        assert_eq!(r.row_names(), ["c", "a", "b", "big.bin", "small.txt"], "biggest first, folders before files");
        r.app.action(Action::SortBy(SortKey::Size));
        r.pump_until("reversed", |a| !a.sort.descending && !a.resort_pending);
        assert_eq!(r.row_names(), ["b", "a", "c", "small.txt", "big.bin"]);
    }

    /// Folders whose order by size depends on hidden files: `many` 2 + 1 hidden, `few` 1,
    /// `lots` 4 hidden.
    fn hidden_sized(r: &Rig) {
        for (f, names) in [("many", &["a", "b", ".c"][..]), ("few", &["a"][..]), ("lots", &[".a", ".b", ".c", ".d"][..])] {
            fs::create_dir(r.work().join(f)).unwrap();
            for n in names {
                fs::write(r.work().join(f).join(n), "").unwrap();
            }
        }
    }

    fn settled(a: &App) -> bool {
        !a.loading && !a.resort_pending && a.rows.len() == 3
    }

    #[test]
    fn showing_hidden_files_during_a_load_sorts_by_size_again() {
        let mut r = Rig::new("counts-hidden-load");
        hidden_sized(&r);
        r.open(r.work());
        r.app.action(Action::SortBy(SortKey::Size));
        r.pump_until("sorted", |a| a.sort.key == SortKey::Size && settled(a));
        assert_eq!(r.row_names(), ["many", "few", "lots"]);
        // Read again, and hidden files shown before that's done.
        r.app.reload();
        r.app.show_hidden = true;
        r.pump_until("read and sorted again", settled);
        r.pump_until("sorted by what shows now", |a| settled(a) && a.sorted_hidden);
        assert_eq!(r.row_names(), ["lots", "many", "few"]);
    }

    #[test]
    fn a_folder_shown_again_sorts_by_size_again_if_hidden_files_changed_meanwhile() {
        let mut r = Rig::new("counts-hidden-cache");
        hidden_sized(&r);
        r.open(r.work());
        r.app.action(Action::SortBy(SortKey::Size));
        r.pump_until("sorted", |a| a.sort.key == SortKey::Size && settled(a));
        assert_eq!(r.row_names(), ["many", "few", "lots"]);
        r.open(r.work().join("few"));
        r.app.action(Action::ToggleHidden);
        // Back, from what was kept of it: sorted again at once, not only once it's read again.
        r.app.go(Stop { dir: r.work(), cursor_name: None, search: None });
        assert!(r.app.resort_pending, "the kept order was for hidden files hidden");
        let work = r.work();
        r.pump_until("shown again, and sorted", |a| a.dir == work && settled(a) && a.sorted_hidden);
        assert_eq!(r.row_names(), ["lots", "many", "few"]);
    }

    #[test]
    fn a_change_in_a_counted_folder_counts_it_again_without_reading_the_folder_showing() {
        let mut r = Rig::new("counts-watch");
        r.app.counts = Some(Arc::new(gannet_core::counts::Watches::new().unwrap()));
        fs::create_dir(r.work().join("sub")).unwrap();
        r.open(r.work());
        assert_eq!(size_cells(&mut r), cells(&[("sub", "Empty")]));
        let loads = r.app.loads();
        fs::write(r.work().join("sub/new.txt"), "").unwrap();
        // The window polls the watches; here they're drained as it would on hearing from them.
        let cell = |a: &App| a.listing.as_ref().map(|l| crate::format::size_cell(l, a.rows[0], false)).unwrap_or_default();
        let end = Instant::now() + Duration::from_secs(10);
        while cell(&r.app) != "1 item" {
            assert!(Instant::now() < end, "timed out: counted again");
            r.app.counts_changed();
            assert!(!cell(&r.app).is_empty(), "the old count shows until the new one");
            if let Ok(m) = r.rx.recv_timeout(Duration::from_millis(20)) {
                r.app.on_msg(m);
            }
            r.app.on_timer(Instant::now());
        }
        assert_eq!(r.app.loads(), loads, "only the folder that changed is read again");
    }

    #[test]
    fn a_folder_that_keeps_changing_is_counted_again_less_and_less_often() {
        let mut r = Rig::new("counts-backoff");
        r.app.counts = Some(Arc::new(gannet_core::counts::Watches::new().unwrap()));
        fs::create_dir(r.work().join("busy")).unwrap();
        r.open(r.work());
        assert_eq!(size_cells(&mut r), cells(&[("busy", "Empty")]));
        let row = r.app.rows[0];
        let mut waits = Vec::new();
        for n in 1..=6 {
            fs::write(r.work().join(format!("busy/{n}")), "").unwrap();
            let end = Instant::now() + Duration::from_secs(10);
            // Heard, then counted again once its wait is over.
            while !r.app.recount_due.contains_key(&row) {
                assert!(Instant::now() < end, "timed out: heard");
                r.app.counts_changed();
            }
            waits.push(r.app.recounted[&row].1);
            let want = if n == 1 { "1 item".to_string() } else { format!("{n} items") };
            let cell = |a: &App| a.listing.as_ref().map(|l| crate::format::size_cell(l, a.rows[0], false)).unwrap_or_default();
            while cell(&r.app) != want {
                assert!(Instant::now() < end, "timed out: counted again");
                if let Ok(m) = r.rx.recv_timeout(Duration::from_millis(10)) {
                    r.app.on_msg(m);
                }
                r.app.on_timer(Instant::now());
            }
        }
        assert_eq!(waits, [RECOUNT_AFTER, RECOUNT_AFTER * 2, RECOUNT_AFTER * 4, RECOUNT_AFTER * 8, RECOUNT_AFTER * 16, RECOUNT_MAX_WAIT], "doubling, up to the most");
        // Quiet for a while, it's back to the first wait.
        r.app.recounted.insert(row, (Instant::now() - RECOUNT_QUIET, RECOUNT_MAX_WAIT));
        fs::write(r.work().join("busy/quiet"), "").unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        while !r.app.recount_due.contains_key(&row) {
            assert!(Instant::now() < end, "timed out: heard after quiet");
            r.app.counts_changed();
        }
        assert_eq!(r.app.recounted[&row].1, RECOUNT_AFTER);
    }

    #[test]
    fn reading_the_folder_again_keeps_its_counts_showing() {
        let mut r = Rig::new("counts-reload");
        fs::create_dir(r.work().join("sub")).unwrap();
        fs::write(r.work().join("sub/x"), "").unwrap();
        r.open(r.work());
        assert_eq!(size_cells(&mut r), cells(&[("sub", "1 item")]));
        let old = r.app.listing.clone().unwrap();
        r.app.reload();
        r.pump_until("read again", |a| a.listing.as_ref().is_some_and(|l| !Arc::ptr_eq(l, &old)));
        let l = r.app.listing.clone().unwrap();
        assert_eq!(crate::format::size_cell(&l, r.app.rows[0], false), "1 item", "shown from the last reading until it's counted again");
    }

    #[test]
    fn a_screen_reader_reads_the_list_as_a_table_and_sorts_by_its_headings() {
        use crate::a11y::{Act, Column, Role, COLUMN_LOCATION, COLUMN_MODIFIED, COLUMN_NAME, COLUMN_SIZE, FRAME, LIST};
        let mut r = Rig::new("a11y-columns");
        fs::write(r.work().join("a.txt"), "aaaa").unwrap();
        fs::create_dir(r.work().join("sub")).unwrap();
        r.open(r.work());
        r.pump_until("sizes and counts known", |a| a.listing.as_ref().is_some_and(|l| a.rows.iter().all(|&e| matches!(l.stat(e), Stat::Known { .. }) && !l.wants_count(e))));
        let s = a11y_snapshot(&mut r.app);
        assert_eq!(s.get(LIST).map(|n| n.role), Some(Role::Table));
        assert_eq!(s.get(LIST).unwrap().name, s.get(FRAME).unwrap().name.trim_end_matches(" - Gannet"), "the table is named for its folder");
        assert_eq!(s.rows.columns.iter().map(|c| c.name).collect::<Vec<_>>(), ["Name", "Size", "Modified"]);
        let frame = &s.get(FRAME).unwrap().children;
        assert!([COLUMN_NAME, COLUMN_SIZE, COLUMN_MODIFIED].iter().all(|h| frame.contains(h)) && !frame.contains(&COLUMN_LOCATION), "{frame:?}");
        let size = s.get(COLUMN_SIZE).unwrap();
        assert_eq!((size.role, size.action.map(|a| a.keys)), (Role::ColumnHeader, Some("<Control>2")));
        assert_eq!(s.rows.sort, (Column::Name, false));
        // Each row's cells read as the list shows them: a folder's size is how many items it holds.
        let now = gannet_core::time::now();
        let (sub, a) = (s.rows.entry(0).unwrap(), s.rows.entry(1).unwrap());
        assert_eq!((s.rows.name(a), s.rows.cell(a, Column::Size, now)), ("a.txt".to_string(), "4 B".to_string()));
        assert_eq!(s.rows.cell(sub, Column::Size, now), "Empty");
        let date = s.rows.cell(a, Column::Modified, now);
        assert!(!date.is_empty());
        assert_eq!(s.rows.summary(a, now), format!("4 B, {date}"), "the row says its other cells");
        // A folder says so first, as its icon does: its name alone can't tell it from a file.
        assert_eq!(s.rows.summary(sub, now), format!("folder, Empty, {date}"));
        // A heading sorts by its column, as a click does, and the new order is news.
        r.app.on_msg(Msg::A11y(Act::Press(COLUMN_SIZE)));
        r.pump_until("sorted by size", |a| a.sort.key == SortKey::Size && !a.rows.is_empty());
        let t = a11y_snapshot(&mut r.app);
        assert_eq!(t.rows.sort, (Column::Size, SortKey::Size.first_order().descending));
        let said = if t.rows.sort.1 { "Sorted by size, descending" } else { "Sorted by size, ascending" };
        assert_eq!(t.news_since(&s), [(said.to_string(), false)]);
        // Where search results are has a column of its own, which nothing sorts by.
        r.search("a.txt");
        let s = a11y_snapshot(&mut r.app);
        assert_eq!(s.rows.columns.iter().map(|c| c.name).collect::<Vec<_>>(), ["Name", "Location", "Size", "Modified"]);
        assert!(s.get(COLUMN_LOCATION).is_some_and(|n| n.action.is_none()));
        let e = s.rows.entry(0).unwrap();
        assert_eq!(s.rows.cell(e, Column::Location, now), "work");
    }

    #[test]
    fn a_screen_reader_goes_up_the_path_bar() {
        use crate::a11y::{Act, Role, PATH};
        let mut r = Rig::new("a11y-path");
        fs::create_dir_all(r.work().join("x/y")).unwrap();
        r.open(r.work().join("x/y"));
        paint_once(&mut r.app);
        let s = a11y_snapshot(&mut r.app);
        let links: Vec<_> = s.get(PATH).unwrap().children.iter().map(|&c| s.get(c).unwrap()).collect();
        assert!(links.iter().all(|n| n.role == Role::Link && n.parent == PATH));
        let names: Vec<&str> = links.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names[names.len() - 3..], ["work", "x", "y"]);
        assert!(links.last().is_some_and(|n| n.selected && n.showing), "the folder shown is the current part, and in view");
        assert!(links.iter().filter(|n| n.showing).all(|n| !n.rect.is_empty()), "placed as drawn");
        let x = links.len() - 2;
        // A request about a folder the window has left does nothing.
        r.app.on_msg(Msg::A11y(Act::OpenCrumb(Arc::new(r.work()), x)));
        assert_eq!(r.app.dir, r.work().join("x/y"));
        r.app.on_msg(Msg::A11y(Act::OpenCrumb(Arc::new(r.work().join("x/y")), x)));
        r.pump_until("up to x", |a| !a.loading && a.dir.ends_with("x"));
        assert_eq!(r.row_names(), ["y"]);
        assert!(r.app.cursor_shown && r.app.cursor == 0, "the cursor on the folder come from");
        // While the path is typed, the links aren't showing.
        r.app.start_path_edit();
        let s = a11y_snapshot(&mut r.app);
        assert!(!s.get(PATH).unwrap().showing);
    }

    #[test]
    fn a_screen_reader_hears_the_sidebars_headings_and_ejects_a_drive_by_name() {
        use crate::a11y::{Act, Role, EJECT0, HEADING_DEVICES, HEADING_PLACES, PLACE0, SIDEBAR};
        let mut r = drive_rig("a11y-eject");
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&mount), false)]));
        let s = a11y_snapshot(&mut r.app);
        let side = &s.get(SIDEBAR).unwrap().children;
        assert_eq!(side[..4], [HEADING_PLACES, PLACE0, HEADING_DEVICES, PLACE0 + 1], "each heading before its section's first place");
        let devices = s.get(HEADING_DEVICES).unwrap();
        assert_eq!((devices.role, devices.name.as_str()), (Role::Heading, "Devices"));
        assert!(s.get(PLACE0).unwrap().children.is_empty(), "Home has no eject button");
        assert_eq!(s.get(PLACE0 + 1).unwrap().children, [EJECT0 + 1]);
        let eject = s.get(EJECT0 + 1).unwrap();
        assert_eq!((eject.role, eject.name.as_str(), eject.parent, eject.enabled), (Role::PushButton, "Eject PHOTOS", PLACE0 + 1, true));
        assert_eq!(Some(eject.rect), r.app.eject_rect(1));
        // A drive that took the place of the one asked about isn't ejected.
        r.app.on_msg(Msg::A11y(Act::Eject(1, "OTHER".into())));
        assert!(r.app.notices.is_empty());
        r.app.on_msg(Msg::A11y(Act::Eject(1, "PHOTOS".into())));
        assert!(r.app.notices.iter().any(|n| n.starts_with("Couldn't eject “PHOTOS”")), "the drive was asked to eject: {:?}", r.app.notices);
    }

    #[test]
    fn a_share_shows_its_short_name_and_a_screen_reader_hears_its_server() {
        use crate::a11y::{EJECT0, PLACE0};
        let mut r = drive_rig("a11y-share-name");
        let nas = r.root.join("gvfs/smb-share:server=192.168.1.76,share=files");
        let box_ = r.root.join("gvfs/sftp:host=box");
        fs::create_dir_all(&nas).unwrap();
        fs::create_dir_all(&box_).unwrap();
        r.app.on_msg(Msg::Shares(vec![share("box", &box_), Share { label: "files".into(), ..share("files on 192.168.1.76", &nas) }]));
        let i = r.app.places.iter().position(|p| p.path == nas).unwrap();
        assert_eq!(r.app.places[i].label, "files", "the sidebar shows the share's own name");
        let s = a11y_snapshot(&mut r.app);
        let place = s.get(PLACE0 + i as u64).unwrap();
        assert_eq!((place.name.as_str(), place.description.as_str()), ("files", "files on 192.168.1.76"), "and says which server it's on");
        assert_eq!(s.get(EJECT0 + i as u64).unwrap().name, "Disconnect files");
        let other = s.get(PLACE0 + r.app.places.iter().position(|p| p.path == box_).unwrap() as u64).unwrap();
        assert_eq!((other.name.as_str(), other.description.as_str()), ("box", ""), "nothing said twice");
    }

    #[test]
    fn notices_and_jobs_are_news_to_a_screen_reader() {
        use crate::a11y::{Act, Role, DISMISS0, JOB0, LIST, NOTICE0, NOTICES, STOP0};
        let mut r = Rig::new("a11y-news");
        r.open(r.work());
        let s = a11y_snapshot(&mut r.app);
        assert_eq!(s.get(LIST).unwrap().description, "This folder is empty");
        // Not while a folder is being named in it.
        r.app.action(Action::NewFolder);
        assert!(matches!(r.app.edit, Edit::NewFolder(_)));
        assert_eq!(a11y_snapshot(&mut r.app).get(LIST).unwrap().description, "");
        r.key(k::KEY_Escape, "");
        // The same notice twice is two notices.
        r.app.notice("Something broke".into());
        r.app.notice("Something broke".into());
        let t = a11y_snapshot(&mut r.app);
        assert_eq!(t.news_since(&s), [("Something broke".to_string(), true), ("Something broke".to_string(), true)]);
        assert_eq!(t.get(NOTICES).unwrap().children, [NOTICE0, DISMISS0, NOTICE0 + 1, DISMISS0 + 1]);
        assert_eq!(t.get(DISMISS0 + 1).unwrap().description, "Something broke");
        // A request for a notice that has moved since does nothing.
        r.app.on_msg(Msg::A11y(Act::Dismiss(0, "Something else".into())));
        assert_eq!(r.app.notices.len(), 2);
        r.app.on_msg(Msg::A11y(Act::Dismiss(0, "Something broke".into())));
        let u = a11y_snapshot(&mut r.app);
        assert_eq!(r.app.notices.len(), 1);
        assert!(u.news_since(&t).is_empty(), "dismissing one isn't news");
        r.app.notices.clear();

        // A copy waiting on a question has lasted long enough to show, with a Stop button.
        fs::create_dir(r.work().join("dest")).unwrap();
        fs::write(r.work().join("a.txt"), "a").unwrap();
        fs::write(r.work().join("dest/a.txt"), "old").unwrap();
        r.app.start_job(Request::Copy { sources: vec![r.work().join("a.txt")], dest: r.work().join("dest") });
        r.pump_until("the question", |a| matches!(a.dialog, Some(Dialog::Conflict { .. })));
        std::thread::sleep(JOB_SHOW_AFTER);
        let s = a11y_snapshot(&mut r.app);
        let job = s.news.jobs.first().expect("the job").clone();
        assert_eq!(job.label, "Copying “a.txt” to dest");
        let bar = s.get(JOB0 + job.id).unwrap();
        assert_eq!((bar.role, bar.name.as_str(), bar.parent), (Role::ProgressBar, "Copying “a.txt” to dest", NOTICES));
        assert!(s.get(STOP0 + job.id).is_some_and(|b| b.enabled && b.description == job.label));
        // Answered, it finishes, and that's news.
        // Skip.
        r.app.press_dialog_button(1);
        r.pump_until("copied", |a| a.jobs.is_empty());
        let t = a11y_snapshot(&mut r.app);
        assert_eq!(t.news_since(&s), [("Finished: Copying “a.txt” to dest".to_string(), false)]);
        // Had it ended with errors, which post notices of their own, it wouldn't be finished.
        let mut failed = t.clone();
        failed.news.ended = vec![(job.id, false)];
        assert!(failed.news_since(&s).is_empty(), "a job with errors announced as finished");

        // A job stopped through its button posts a notice that it stopped, not that it finished.
        r.app.start_job(Request::Copy { sources: vec![r.work().join("a.txt")], dest: r.work().join("dest") });
        r.pump_until("the question again", |a| matches!(a.dialog, Some(Dialog::Conflict { .. })));
        std::thread::sleep(JOB_SHOW_AFTER);
        let s = a11y_snapshot(&mut r.app);
        let id = s.news.jobs.first().expect("the job").id;
        // Nothing behind the question can be used, so it's set aside for the button.
        r.app.on_msg(Msg::A11y(Act::Press(STOP0 + id)));
        assert!(!r.app.jobs[0].job.is_cancelled(), "stopped from behind the question");
        let question = r.app.dialog.take();
        r.app.on_msg(Msg::A11y(Act::Press(STOP0 + id)));
        r.app.dialog = question;
        let s = a11y_snapshot(&mut r.app);
        assert!(s.news.jobs.first().is_some_and(|j| j.stopping && j.progress == "stopping"));
        assert!(!s.get(STOP0 + id).unwrap().enabled, "stopping already");
        // Skip.
        r.app.press_dialog_button(1);
        r.pump_until("stopped", |a| a.jobs.is_empty());
        assert_eq!(a11y_snapshot(&mut r.app).news_since(&s), [("Stopped: Copying “a.txt” to dest".to_string(), false)], "asked for, so read out politely");
    }

    #[test]
    fn a_screen_reader_hears_the_preview_and_walks_it() {
        use crate::a11y::{Act, BACK, PREVIEW_CLOSE, PREVIEW_NEXT, PREVIEW_PREVIOUS};
        let mut r = viewer_rig("a11y-viewer", "a");
        let t = r.app.a11y_preview();
        assert_eq!((t.name.as_str(), t.can_step), ("a", (false, true)), "the first of three");
        r.app.on_msg(Msg::A11y(Act::Press(PREVIEW_NEXT)));
        assert_eq!(showing(&r).as_deref(), Some("b"));
        assert_eq!(r.app.a11y_preview().can_step, (true, true));
        r.app.on_msg(Msg::A11y(Act::Press(PREVIEW_PREVIOUS)));
        assert_eq!(showing(&r).as_deref(), Some("a"));
        // The preview has no Back button: a request meant for a list's does nothing here.
        r.app.cmds.clear();
        r.app.on_msg(Msg::A11y(Act::Press(BACK)));
        assert_eq!(showing(&r).as_deref(), Some("a"));
        r.app.on_msg(Msg::A11y(Act::Press(PREVIEW_CLOSE)));
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::Quit)), "closed");
    }

    #[test]
    fn a_screen_reader_can_use_the_save_dialogs_bar() {
        use crate::a11y::{Act, CHOOSER_CANCEL, CHOOSER_SAVE_NAME, CHOOSER_TYPE0, CHOOSER_TYPES, Role};
        let mut r = Rig::new("a11y-chooser");
        fs::write(r.work().join("a.txt"), "a").unwrap();
        fs::write(r.work().join("b.png"), "b").unwrap();
        let glob = |g: &str| vec![crate::chooser::Pattern::Glob(g.into())];
        let filters = vec![crate::chooser::Filter { label: "Text".into(), patterns: glob("*.txt") }, crate::chooser::Filter { label: "All files".into(), patterns: glob("*") }];
        let spec = crate::chooser::Spec { mode: crate::chooser::Mode::Save, name: Some("new.txt".into()), filters, ..crate::chooser::Spec::default() };
        r.app.chooser = Some(crate::chooser::Chooser::new(spec, &[], None));
        r.open(r.work());
        // The bar is placed as it was last drawn.
        let mut px = vec![0u32; (r.app.w * r.app.h) as usize];
        r.app.paint(&mut crate::canvas::Canvas::new(&mut px, r.app.w, r.app.h));
        let parts = r.app.a11y_chooser_parts();
        let name = parts.iter().find(|n| n.id == CHOOSER_SAVE_NAME).expect("the name field");
        assert_eq!((name.role, name.field.as_ref().map(|f| f.text.as_str())), (Role::Entry, Some("new.txt")));
        assert!(!name.rect.is_empty() && r.app.a11y_name_has_keyboard());
        let types = parts.iter().find(|n| n.id == CHOOSER_TYPES).expect("the file types");
        assert_eq!(types.children, [CHOOSER_TYPE0, CHOOSER_TYPE0 + 1]);
        assert!(parts.iter().any(|n| n.id == CHOOSER_TYPE0 && n.selected));
        assert!(parts.iter().filter(|n| n.parent == CHOOSER_TYPES).all(|n| n.showing && n.rect == types.rect), "the types count as showing, or a screen reader leaves them out");
        // Picking a file type shows its files.
        r.app.on_msg(Msg::A11y(Act::Focus(CHOOSER_TYPE0 + 1)));
        r.pump_until("every file", |a| a.rows.len() == 2);
        assert_eq!(r.app.chooser.as_ref().unwrap().filter, Some(1));
        // Moving to a row takes the keyboard from the name, and moving to the name gives it back.
        let dir = Arc::new(r.work());
        r.app.on_msg(Msg::A11y(Act::FocusRow(dir, b"b.png".to_vec())));
        assert!(!r.app.a11y_name_has_keyboard() && r.app.cursor_shown);
        r.app.on_msg(Msg::A11y(Act::Focus(CHOOSER_SAVE_NAME)));
        assert!(r.app.a11y_name_has_keyboard());
        // A late request about a folder the dialog has left doesn't take the keyboard from the name.
        r.app.on_msg(Msg::A11y(Act::FocusRow(Arc::new(r.work().join("gone")), b"b.png".to_vec())));
        assert!(r.app.a11y_name_has_keyboard(), "a request about another folder took the keyboard");
        r.app.on_msg(Msg::A11y(Act::Press(CHOOSER_CANCEL)));
        assert!(r.app.cmds.iter().any(|c| matches!(c, Cmd::Quit)) && r.app.chooser.as_ref().unwrap().picked.is_none(), "cancelled");
    }

    // ---- Menus and dialogs for screen readers ----

    fn snapshot(r: &mut Rig) -> crate::a11y::Snapshot {
        crate::a11y::Link::new().build(&mut r.app)
    }

    #[test]
    fn a_screen_reader_answers_a_dialog_and_cant_act_behind_it() {
        use crate::a11y::{Act, BACK, DIALOG, DIALOG_BUTTON0, FRAME, Focus as Has, LIST, PLACE0, Role};
        let mut r = Rig::new("a11y-dialog");
        fs::write(r.work().join("a.txt"), "a").unwrap();
        r.open(r.work());
        r.select("a.txt");
        r.app.key(k::KEY_Delete, "", Mods { shift: true, ..Mods::default() });
        let s = snapshot(&mut r);
        let d = s.get(DIALOG).expect("the dialog");
        assert_eq!((d.role, d.name.as_str(), d.description.as_str()), (Role::Alert, "Delete “a.txt” for good?", "This can't be undone."));
        assert_eq!(s.get(FRAME).unwrap().children.last(), Some(&DIALOG), "over the rest");
        let buttons: Vec<&str> = d.children.iter().map(|&c| s.get(c).unwrap().name.as_str()).collect();
        assert_eq!(buttons, ["Delete", "Cancel"]);
        // The keyboard is on the safe choice, which Enter presses.
        assert_eq!(s.focus, Has::Node(DIALOG_BUTTON0 + 1));
        assert_eq!(s.modal.and_then(|m| m.default), Some(DIALOG_BUTTON0 + 1));
        assert!(s.behind(LIST) && s.behind(BACK) && s.rows_behind(), "what's behind can't be used");
        use crate::a11y::{COLUMN_NAME, CRUMB0, NOTICES, PATH};
        assert!(s.behind(PATH) && s.behind(CRUMB0) && s.behind(COLUMN_NAME) && s.behind(NOTICES), "the path bar, the headings and the notices too");
        assert!(!s.behind(FRAME) && !s.behind(DIALOG) && !s.behind(DIALOG_BUTTON0), "the dialog can, in its window");
        // Behind it, nothing happens.
        r.app.on_msg(Msg::A11y(Act::OpenPlace(0)));
        r.app.on_msg(Msg::A11y(Act::Press(BACK)));
        r.app.on_msg(Msg::A11y(Act::Focus(PLACE0)));
        assert!(r.app.dialog.is_some() && r.app.dir == r.work());
        // A button is pressed only if it's still the one the screen reader saw.
        r.app.on_msg(Msg::A11y(Act::Choose(DIALOG_BUTTON0, "Cancel".into())));
        assert!(r.app.dialog.is_some(), "not pressed under another's name");
        r.app.on_msg(Msg::A11y(Act::Focus(DIALOG_BUTTON0)));
        assert_eq!(snapshot(&mut r).focus, Has::Node(DIALOG_BUTTON0), "moving to a button picks it");
        r.app.on_msg(Msg::A11y(Act::Choose(DIALOG_BUTTON0 + 1, "Cancel".into())));
        assert!(r.app.dialog.is_none(), "cancelled");
        let s = snapshot(&mut r);
        assert!(s.modal.is_none() && s.get(DIALOG).is_none() && !s.behind(LIST));
        assert!(matches!(s.focus, Has::Row(_)), "the keyboard is back on the row");
        assert!(r.work().join("a.txt").exists());
    }

    #[test]
    fn a_screen_reader_reads_a_menu_and_chooses_from_it() {
        use crate::a11y::{Act, MENU, MENU_ITEM0, Focus as Has, Role};
        let mut r = Rig::new("a11y-menu");
        fs::write(r.work().join("a.txt"), "a").unwrap();
        r.open(r.work());
        r.select("a.txt");
        r.app.open_menu(100, 100);
        let s = snapshot(&mut r);
        let m = s.get(MENU).expect("the menu");
        assert_eq!(m.role, Role::Menu);
        assert_eq!(s.focus, Has::Node(MENU), "nothing picked yet, as when the pointer opens it");
        let items: Vec<&crate::a11y::Node> = m.children.iter().map(|&c| s.get(c).unwrap()).collect();
        let copy = items.iter().find(|n| n.name == "Copy").unwrap();
        assert_eq!((copy.role, copy.description.as_str(), copy.enabled), (Role::MenuItem, "Ctrl+C", true), "the shortcut is said after it");
        assert_eq!(items.iter().filter(|n| n.role == Role::Separator).count(), 2, "where each group ends");
        // The folder's menu, with nothing selected.
        r.app.close_menu();
        r.app.clear_selection();
        r.app.open_menu(100, 100);
        let s = snapshot(&mut r);
        let items: Vec<&crate::a11y::Node> = s.get(MENU).unwrap().children.iter().map(|&c| s.get(c).unwrap()).collect();
        assert!(!items.iter().any(|n| n.name == "Undo"), "nothing to undo");
        let hidden = items.iter().position(|n| n.name == "Show hidden files").unwrap() as u64;
        // Moving to an item picks it, and a row behind the menu can't be moved to.
        r.app.on_msg(Msg::A11y(Act::Focus(MENU_ITEM0 + hidden)));
        assert_eq!(snapshot(&mut r).focus, Has::Node(MENU_ITEM0 + hidden));
        let dir = Arc::new(r.work());
        r.app.on_msg(Msg::A11y(Act::SelectRow(dir, b"a.txt".to_vec(), false)));
        assert!(r.app.menu.is_some() && r.app.sel_count == 0, "the menu stays, and the selection with it");
        r.app.on_msg(Msg::A11y(Act::Choose(MENU_ITEM0 + hidden, "Copy".into())));
        assert!(r.app.menu.is_some() && !r.app.show_hidden, "not chosen under another's name");
        r.app.on_msg(Msg::A11y(Act::Choose(MENU_ITEM0 + hidden, "Show hidden files".into())));
        assert!(r.app.menu.is_none() && r.app.show_hidden, "chosen, as clicking it does");
    }

    #[test]
    fn the_rename_dialog_has_its_fields_and_names_for_a_screen_reader() {
        use crate::a11y::{Act, DIALOG, DIALOG_BUTTON0, Focus as Has, RENAME_FIND, RENAME_NAME0, RENAME_NAMES, RENAME_REPLACE, Role};
        let mut r = Rig::new("a11y-rename-many");
        for n in ["a.jpg", "b.jpg", "keep.txt"] {
            fs::write(r.work().join(n), n).unwrap();
        }
        r.open(r.work());
        r.ctrl(k::KEY_a);
        r.key(k::KEY_F2, "");
        let s = snapshot(&mut r);
        let d = s.get(DIALOG).unwrap();
        assert_eq!((d.role, d.name.as_str()), (Role::Dialog, "Rename 3 items"));
        assert_eq!(s.focus, Has::Node(RENAME_FIND));
        assert!(!s.get(DIALOG_BUTTON0).unwrap().enabled, "nothing to rename yet");
        type_in(&mut r, ".jpg");
        // Typing into Replace through AT-SPI gives it the keyboard first, as clicking it does.
        let edit_gen = snapshot(&mut r).edit_gen;
        r.app.on_msg(Msg::A11y(Act::EditText(RENAME_REPLACE, edit_gen, crate::a11y::TextEdit::Replace(0, 0, ".jpeg".into()))));
        let s = snapshot(&mut r);
        assert_eq!(s.focus, Has::Node(RENAME_REPLACE));
        let field = |id| s.get(id).and_then(|n| n.field.as_ref()).map(|f| f.text.as_str());
        assert_eq!((field(RENAME_FIND), field(RENAME_REPLACE)), (Some(".jpg"), Some(".jpeg")), "each field carries its text");
        assert_eq!(s.get(DIALOG).unwrap().description, "2 items will be renamed, 1 unchanged");
        let names: Vec<(&str, &str)> = s.get(RENAME_NAMES).unwrap().children.iter().map(|&c| s.get(c).unwrap()).map(|n| (n.name.as_str(), n.description.as_str())).collect();
        assert_eq!(names, [("a.jpg", "becomes “a.jpeg”"), ("b.jpg", "becomes “b.jpeg”"), ("keep.txt", "unchanged")]);
        assert!(s.get(RENAME_NAME0).unwrap().showing);
        assert!(s.get(DIALOG_BUTTON0).unwrap().enabled);
        r.app.on_msg(Msg::A11y(Act::Choose(DIALOG_BUTTON0, "Rename".into())));
        r.idle();
        assert!(r.app.dialog.is_none() && r.work().join("a.jpeg").exists());
    }

    #[test]
    fn a_clash_just_asked_cant_be_answered_by_a_screen_reader_either() {
        use crate::a11y::{Act, DIALOG_BUTTON0, DIALOG_CHECK};
        let mut r = Rig::new("a11y-clash");
        let (reply, answers) = std::sync::mpsc::sync_channel(2);
        let clash = |reply| gannet_core::ops::Conflict { job: 1, source: "/a/b.txt".into(), target: "/w/b.txt".into(), both_folders: false, can_replace: true, reply };
        r.app.show_conflict(clash(reply.clone()));
        let s = snapshot(&mut r);
        let asked = s.modal.and_then(|m| m.asked);
        assert!(asked.is_some(), "a clash says when it was asked");
        // Skip and the box wait a moment, as with the keyboard, but aren't said to be
        // unavailable: a screen reader would read "grayed" and never hear that it's over. The
        // server refuses a press while `asked` is that recent.
        assert!(s.get(DIALOG_BUTTON0 + 1).unwrap().enabled && s.get(DIALOG_CHECK).unwrap().enabled, "not grayed");
        assert!(r.app.next_deadline().is_some(), "and the window wakes when they can be used");
        r.app.on_msg(Msg::A11y(Act::Choose(DIALOG_BUTTON0 + 1, "Skip".into())));
        assert!(answers.try_recv().is_err() && r.app.dialog.is_some(), "dropped meanwhile");
        r.app.dialog_guard = Some(Instant::now() - DIALOG_GUARD);
        let s = snapshot(&mut r);
        assert!(s.get(DIALOG_BUTTON0 + 1).unwrap().enabled && s.get(DIALOG_CHECK).unwrap().enabled);
        // The next clash about the same name is still a new question.
        r.app.pending_questions.push(Asked::Conflict(clash(reply)));
        r.app.on_msg(Msg::A11y(Act::Choose(DIALOG_BUTTON0 + 1, "Skip".into())));
        assert!(matches!(answers.try_recv(), Ok(Answer { choice: Choice::Skip, .. })));
        let s = snapshot(&mut r);
        assert!(s.modal.and_then(|m| m.asked).is_some_and(|t| Some(t) != asked), "asked again");
    }

    // ---- Connecting to servers ----

    /// A window that can connect: GVfs's bus is somewhere (nowhere real), and recent servers are
    /// kept in the rig's state folder.
    fn connect_rig(tag: &str) -> Rig {
        let mut r = drive_rig(tag);
        r.app.network_bus = Some("unix:path=/nonexistent".into());
        r.app.servers_file = Some(r.root.join("state/gannet/servers"));
        r.app.on_msg(Msg::Volumes(vec![]));
        r.app.on_msg(Msg::Shares(vec![]));
        r
    }

    fn address(text: &str) -> Address {
        servers::parse(text).unwrap().unwrap()
    }

    /// GVfs asking connection `connect` something, as its backend would. Returns what the window
    /// answers, once it has.
    fn ask(r: &mut Rig, connect: u64, ask: crate::network::Ask) -> Arc<crate::portal::Slot<crate::network::Reply>> {
        let (reply, slot) = crate::network::Replier::for_test();
        r.app.on_msg(Msg::ServerAsks(crate::network::Asked { connect, ask, reply }));
        // It appeared on its own: typing meant for the window waits a moment.
        r.app.dialog_guard = None;
        slot
    }

    fn login(flags: u32) -> crate::network::Ask {
        crate::network::Ask::Password { message: "Authentication Required\nEnter password for “nas”:".into(), user: String::new(), domain: String::new(), flags }
    }

    fn server_dialog(r: &Rig) -> &ServerAsk {
        match &r.app.dialog {
            Some(Dialog::Server(a)) => a,
            _ => panic!("no server dialog"),
        }
    }

    #[test]
    fn connect_to_server_is_the_last_row_under_network_and_opens_the_path_bar() {
        let mut r = connect_rig("connect-row");
        let i = r.app.places.iter().position(|p| p.kind == PlaceKind::Connect).expect("the row");
        assert_eq!((i + 1, r.app.places[i].label.as_str()), (r.app.places.len(), "Connect…"));
        assert_eq!(r.app.sidebar_headings().last(), Some(&(i, "Network")), "the Network heading shows with no shares");
        assert!(!r.app.place_has_menu(i) && r.app.eject_rect(i).is_none(), "no menu or button");
        let nas = r.root.join("gvfs/sftp:host=nas");
        fs::create_dir_all(&nas).unwrap();
        r.app.on_msg(Msg::Shares(vec![share("nas", &nas)]));
        assert_eq!(r.app.places.iter().rev().map(|p| p.kind).take(2).collect::<Vec<_>>(), [PlaceKind::Connect, PlaceKind::Network], "after the shares");
        let heading = r.app.sidebar_headings().last().copied();
        assert_eq!(heading, Some((i, "Network")), "one heading, over the share");
        // Drives and pins coming and going keep it.
        r.app.on_msg(Msg::Volumes(vec![]));
        assert!(r.app.places.last().is_some_and(|p| p.kind == PlaceKind::Connect));
        fs::create_dir_all(r.root.join("state/gannet")).unwrap();
        fs::write(r.root.join("state/gannet/servers"), "smb://nas/photos\nsftp://mike@web\n").unwrap();
        let i = r.app.places.len() - 1;
        r.app.open_place(i);
        assert!(matches!(&r.app.edit, Edit::Path(f) if f.text == "sftp://" && f.caret == f.text.len()), "sftp:// filled in, ready to type after");
        assert_eq!(r.app.suggest.as_ref().map(|s| s.items.clone()), Some(vec!["smb://nas/photos".to_string(), "sftp://mike@web".to_string()]), "every recent server");
        r.type_text("mi");
        assert_eq!(r.app.suggest.as_ref().map(|s| s.items.clone()), Some(vec!["sftp://mike@web".to_string()]), "narrowed as it's typed");
        r.key(k::KEY_Escape, "");
        assert!(r.app.suggest.is_none() && matches!(r.app.edit, Edit::Path(_)), "Escape closes the list first");
        r.key(k::KEY_Escape, "");
        assert!(r.app.suggest.is_none() && r.app.edit == Edit::None, "then the field");
    }

    #[test]
    fn a_window_without_gvfs_has_no_connect_row() {
        let mut r = drive_rig("connect-no-bus");
        r.app.on_msg(Msg::Shares(vec![]));
        assert!(!r.app.places.iter().any(|p| p.kind == PlaceKind::Connect));
    }

    #[test]
    fn an_address_in_the_path_bar_connects_and_one_gannet_cant_use_says_why() {
        let mut r = connect_rig("connect-typed");
        r.app.start_path_edit();
        r.app.edit = Edit::Path(Field::new("http://example.org"));
        r.key(k::KEY_Return, "");
        assert_eq!(r.app.notices.last().map(String::as_str), Some("Gannet can't connect to http:// addresses. Try sftp://, smb://, ftp://, dav:// or nfs://"));
        r.app.start_path_edit();
        r.app.edit = Edit::Path(Field::new("sftp://mike:pw@nas/srv"));
        r.key(k::KEY_Return, "");
        assert_eq!(r.app.connecting.as_ref().map(|(_, a)| a.uri.as_str()), Some("sftp://mike@nas/srv"), "under way, without the password");
        assert!(r.app.notices.iter().any(|n| n == "Connecting to “sftp://mike@nas/srv”…"), "{:?}", r.app.notices);
        // A second while one's under way waits.
        r.app.start_path_edit();
        r.app.edit = Edit::Path(Field::new("smb://nas/x"));
        r.key(k::KEY_Return, "");
        assert!(r.app.notices.iter().any(|n| n.starts_with("Still connecting to “sftp://mike@nas/srv”")));
        // There's no bus there, which it says once it's tried.
        r.pump_until("tried", |a| a.connecting.is_none());
        assert!(!r.app.notices.iter().any(|n| n.starts_with("Connecting to")), "the note goes: {:?}", r.app.notices);
        assert_eq!(r.app.notices.last().map(String::as_str), Some("Couldn't connect to “sftp://mike@nas/srv”: there's no session bus"));
        assert!(servers::read(&r.root.join("state/gannet/servers")).is_empty(), "not remembered, as it didn't connect");
        // A file: URI is a path.
        let work = r.root.join("work");
        r.app.start_path_edit();
        r.app.edit = Edit::Path(Field::new(&gannet_core::uri::to_file_uri(&work)));
        r.key(k::KEY_Return, "");
        assert_eq!(r.app.dir, work);
    }

    #[test]
    fn connected_goes_to_the_folder_with_a_file_named_under_the_cursor() {
        let mut r = connect_rig("connect-done");
        let share = r.root.join("gvfs/sftp:host=nas/srv");
        fs::create_dir_all(&share).unwrap();
        fs::write(share.join("notes.txt"), "x").unwrap();
        r.app.connecting = Some((4, address("sftp://nas/srv/notes.txt")));
        r.app.on_msg(Msg::Connected { connect: 4, address: address("sftp://nas/srv/notes.txt"), result: Ok((share.clone(), Some(b"notes.txt".to_vec()))) });
        r.pump_until("listed", |a| !a.loading);
        assert_eq!(r.app.dir, share);
        assert_eq!(r.app.rows.get(r.app.cursor).map(|&i| r.app.listing.as_ref().unwrap().name(i).to_vec()), Some(b"notes.txt".to_vec()));
        assert!(r.app.connecting.is_none());
        // Why one didn't, in words: a missing backend names its package.
        r.app.on_msg(Msg::Connected { connect: 5, address: address("smb://nas/photos"), result: Err(ConnectError::Unsupported) });
        assert_eq!(r.app.notices.last().map(String::as_str), Some("Couldn't connect to “smb://nas/photos”: smb:// needs the gvfs-smb package"));
        r.app.on_msg(Msg::Connected { connect: 6, address: address("sftp://gone"), result: Err(ConnectError::NotFound) });
        assert_eq!(r.app.notices.last().map(String::as_str), Some("Couldn't connect to “sftp://gone”: there's no server by that name"));
    }

    #[test]
    fn a_password_is_asked_for_in_gannets_own_dialog_and_can_be_pasted() {
        use crate::network::{NEED_PASSWORD, NEED_USERNAME, Reply, SAVING_SUPPORTED};
        let mut r = connect_rig("connect-login");
        r.app.connecting = Some((7, address("sftp://nas")));
        // One for a connection that isn't under way is cancelled, unasked.
        let stale = ask(&mut r, 3, login(NEED_PASSWORD));
        assert!(r.app.dialog.is_none());
        assert_eq!(stale.take_for_test(), Some(None), "GVfs hears it was aborted");
        let slot = ask(&mut r, 7, login(NEED_USERNAME | NEED_PASSWORD | SAVING_SUPPORTED));
        let (title, body) = r.app.dialog_text(r.app.dialog.as_ref().unwrap());
        assert_eq!((title.as_str(), body.as_str()), ("Connect to “nas”", "Enter password for “nas”"));
        assert_eq!(server_dialog(&r).focus, ServerStop::User);
        r.type_text("bob");
        r.key(k::KEY_Tab, "");
        r.type_text("x");
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no paste asked for") };
        r.app.on_msg(Msg::Clipboard(Some(b"s3cret\nmore".to_vec()), clipboard::TEXT.to_string(), asked));
        r.key(k::KEY_Tab, "");
        r.key(k::KEY_space, "");
        assert!(server_dialog(&r).saving(), "Space ticks Remember password");
        r.key(k::KEY_Return, "");
        assert!(r.app.dialog.is_none());
        assert_eq!(slot.take_for_test(), Some(Some(Reply::Login { user: "bob".into(), domain: String::new(), password: "xs3cret".into(), save: true })), "Enter connects from anywhere but a button");
        // Asked again: what was given wasn't accepted.
        let _refused = ask(&mut r, 7, login(NEED_PASSWORD));
        assert_eq!(server_dialog(&r).body(), "That wasn't accepted. Try again.");
        r.key(k::KEY_Escape, "");
        // Something else asked after it, like a password after a key's passphrase, is new.
        let passphrase = crate::network::Ask::Password { message: "Enter passphrase for secure key\nEnter passphrase for secure key for “nas”".into(), user: String::new(), domain: String::new(), flags: NEED_PASSWORD };
        let _other = ask(&mut r, 7, passphrase);
        assert_eq!(server_dialog(&r).body(), "Enter passphrase for secure key for “nas”", "not taken for a refusal");
        r.key(k::KEY_Escape, "");
        let slot = ask(&mut r, 7, login(NEED_PASSWORD));
        assert_eq!(server_dialog(&r).body(), "Enter password for “nas”");
        // Escape cancels, and the window doesn't then say it didn't connect.
        r.key(k::KEY_Escape, "");
        assert_eq!(slot.take_for_test(), Some(Some(Reply::Abort)));
        r.app.on_msg(Msg::Connected { connect: 7, address: address("sftp://nas"), result: Err(ConnectError::Other("Password dialog cancelled".into())) });
        assert!(!r.app.notices.iter().any(|n| n.starts_with("Couldn't")), "{:?}", r.app.notices);
    }

    #[test]
    fn a_login_asked_over_the_path_bar_takes_the_paste_and_leaves_the_path_bar_be() {
        use crate::network::{NEED_PASSWORD, Reply};
        let mut r = connect_rig("connect-paste-over-path");
        r.app.connecting = Some((7, address("sftp://nas")));
        // The path bar opened again while it connects.
        r.ctrl(k::KEY_l);
        assert!(matches!(r.app.edit, Edit::Path(_)));
        r.type_text("/srv");
        let slot = ask(&mut r, 7, login(NEED_PASSWORD));
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no paste asked for") };
        r.app.on_msg(Msg::Clipboard(Some(b"s3cret".to_vec()), clipboard::TEXT.to_string(), asked));
        r.key(k::KEY_Return, "");
        assert_eq!(slot.take_for_test(), Some(Some(Reply::Login { user: String::new(), domain: String::new(), password: "s3cret".into(), save: false })), "the paste went to the password");
        assert!(matches!(&r.app.edit, Edit::Path(f) if !f.text.contains("s3cret") && f.text.ends_with("/srv")), "and what was typed in the path bar is still there");
    }

    #[test]
    fn a_paste_asked_for_in_one_field_doesnt_land_in_another() {
        use crate::network::{NEED_PASSWORD, NEED_USERNAME};
        let mut r = connect_rig("connect-paste-moved");
        r.app.connecting = Some((7, address("sftp://nas")));
        let _slot = ask(&mut r, 7, login(NEED_USERNAME | NEED_PASSWORD));
        r.ctrl(k::KEY_v);
        let Some(Cmd::ReadClipboard(asked)) = r.app.cmds.pop() else { panic!("no paste asked for") };
        r.key(k::KEY_Tab, "");
        r.app.on_msg(Msg::Clipboard(Some(b"s3cret".to_vec()), clipboard::TEXT.to_string(), asked));
        let a = server_dialog(&r);
        assert_eq!((a.field(ServerStop::User).unwrap().text.as_str(), a.field(ServerStop::Password).unwrap().text.as_str()), ("", ""));
    }

    /// A plain dialog's message wraps at its edge instead of losing its middle. Two lines fit the
    /// usual height, more make it taller, and in a window too short for them all the last one
    /// that fits ends in "…", above the buttons.
    #[test]
    fn a_long_message_wraps_and_its_dialog_grows_when_it_must() {
        let Some((path, index)) = crate::text::fc_match("sans") else { return };
        let mut r = connect_rig("long-messages");
        assert!(r.app.text.add_font(&path, index));
        let file = r.work().join("Receipts and letters from the year we moved").join("a.txt");
        let replace = Dialog::ConfirmReplace { paths: vec![file.clone()], existing: vec![file], at: 1 };
        let file = r.work().join("receipts_and_letters_".repeat(6)).join("a.txt");
        let unspaced = Dialog::ConfirmReplace { paths: vec![file.clone()], existing: vec![file], at: 1 };
        r.app.load_error = Some("a disk".into());
        let empty = Dialog::ConfirmDelete { paths: vec!["/t/a".into(), "/t/b".into()], at: 1, empty: true };
        let volume = Volume { block: "/b/s".into(), drive: "/d/s".into(), label: Some("Backup".into()), size: 8_000_000_000, mount: None, locked: true, unlocked: false, removable: true, formattable: true, identity: gannet_core::disks::Identity { id: "s".into(), size: 1, media_detected: 1 } };
        let unlock = Dialog::Unlock { volume, field: crate::field::Field::new(""), at: 0, error: Some("The drive didn't answer, so it may have been pulled out. ".repeat(4).trim().to_string()), waiting: false };
        for scale in [1, 2] {
            r.app.text.set_size(crate::text::UI_PX * scale as f32, false);
            for (d, lines) in [(&replace, 2..=2), (&empty, 1..=2), (&unspaced, 3..=6), (&unlock, 3..=9)] {
                let whole = r.app.dialog_text(d).1;
                for (w, h, short) in [(900, 700, false), (size::MIN_WINDOW_WIDTH as i32, 230, true)] {
                    r.app.resized(w * scale, h * scale, scale as f64);
                    let message = r.app.dialog_message(d);
                    let rect = r.app.dialog_rect_for(d);
                    let line = matches!(d, Dialog::Unlock { .. });
                    let max = (rect.w - 2 * r.app.px(spacing::SPACE_16)) as f32;
                    assert!(message.iter().all(|l| r.app.text.measure(l) <= max), "{scale}x, {w}x{h}: {message:?}");
                    if !short {
                        let bare = |s: &str| s.replace(' ', "");
                        assert_eq!(bare(&message.concat()), bare(&whole), "{scale}x: every letter is there");
                        assert!(lines.contains(&message.len()), "{scale}x: {message:?}");
                        assert_eq!(rect.h > r.app.dialog_rect_sized(line, 1).h, message.len() > 2, "{scale}x: only a longer one makes it taller");
                    } else if line {
                        assert!(message.last().unwrap().ends_with('…'), "{scale}x: {message:?}");
                    }
                    let end = rect.y + r.app.px(spacing::SPACE_12) + r.app.px(size::DIALOG_LINE) * (1 + message.len() as i32);
                    let next = if line { r.app.dialog_check_rect_in(rect).y } else { r.app.dialog_button_rects(d)[0].y };
                    assert!(end <= next && rect.y >= 0 && rect.bottom() <= h * scale, "{scale}x, {w}x{h}: ends at {end}, the next part starts at {next}, in {rect:?}");
                }
            }
        }
    }

    #[test]
    fn a_servers_question_offers_its_answers_and_enter_takes_the_safe_one() {
        use crate::network::{Ask, Reply};
        let mut r = connect_rig("connect-question");
        r.app.connecting = Some((9, address("sftp://nas")));
        let q = || Ask::Question { message: "Identity Verification Failed\nVerifying the identity of “nas” failed, this happens when you log in to a computer the first time.\n\nThe identity sent by the remote computer is “SHA256:abc”.".into(), choices: vec!["Log In Anyway".into(), "Cancel Login".into()] };
        let slot = ask(&mut r, 9, q());
        let d = r.app.dialog.take().unwrap();
        assert_eq!(App::dialog_buttons(&d).iter().map(|b| b.label.clone()).collect::<Vec<_>>(), ["Log In Anyway", "Cancel Login"]);
        // The question wraps to fit (see `connect::wrap`), and the dialog grows to hold it.
        let Dialog::Server(a) = &d else { unreachable!() };
        let l = r.app.server_layout(a);
        assert!(l.lines.len() >= 3, "{:?}", l.lines);
        let rects = r.app.dialog_button_rects(&d);
        assert!(rects.iter().all(|b| b.y > l.rect.y + r.app.px(26.0) * (1 + l.lines.len() as i32)), "the buttons are under the words");
        // At twice the size in a short window, the words that don't fit go, rather than run
        // under the buttons.
        r.app.resized(400, 320, 2.0);
        let l = r.app.server_layout(a);
        let rects = r.app.dialog_button_rects(&d);
        assert!(l.lines.last().is_some_and(|s| s.ends_with('…')), "{:?}", l.lines);
        let room = (l.rect.w - 2 * r.app.px(16.0)) as f32;
        assert!(l.lines.iter().all(|s| r.app.text.measure(s) <= room), "the \"…\" fits too: {:?}", l.lines);
        assert!(rects.iter().all(|b| b.y >= l.rect.y + r.app.px(12.0) + r.app.px(26.0) * (1 + l.lines.len() as i32)), "the buttons are still under the words");
        r.app.resized(1000, 700, 1.0);
        r.app.dialog = Some(d);
        r.key(k::KEY_Return, "");
        assert_eq!(slot.take_for_test(), Some(Some(Reply::Choice(1))), "Cancel Login, unless chosen");
        assert_eq!(r.app.connect_cancelled, Some(9), "which needs no notice when the connection fails");
        let slot = ask(&mut r, 9, q());
        r.key(k::KEY_Left, "");
        r.key(k::KEY_Return, "");
        assert_eq!(slot.take_for_test(), Some(Some(Reply::Choice(0))));
        // GVfs giving up on it closes it.
        let slot = ask(&mut r, 9, q());
        r.app.on_msg(Msg::ServerAskGone { connect: 9 });
        assert!(r.app.dialog.is_none());
        assert_eq!(slot.take_for_test(), Some(None));
    }

    #[test]
    fn a_servers_question_waits_behind_another_dialog() {
        use crate::network::NEED_PASSWORD;
        let mut r = connect_rig("connect-queued");
        r.app.connecting = Some((2, address("sftp://nas")));
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 1 });
        let _slot = ask(&mut r, 2, login(NEED_PASSWORD));
        assert!(matches!(r.app.dialog, Some(Dialog::ConfirmQuit { .. })));
        r.key(k::KEY_Escape, "");
        assert!(matches!(r.app.dialog, Some(Dialog::Server(_))), "asked once the other's answered");
    }

    #[test]
    fn up_and_down_pick_a_recent_server_and_shift_delete_forgets_it() {
        let mut r = connect_rig("connect-suggest");
        let file = r.root.join("state/gannet/servers");
        for a in ["sftp://web", "smb://nas/photos", "sftp://mike@nas/srv"] {
            servers::remember(&file, &address(a)).unwrap();
        }
        r.app.start_connect_edit();
        let items = |r: &Rig| r.app.suggest.as_ref().map(|s| s.items.clone()).unwrap_or_default();
        assert_eq!(items(&r), ["sftp://mike@nas/srv", "smb://nas/photos", "sftp://web"], "newest first");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Down, "");
        assert!(matches!(&r.app.edit, Edit::Path(f) if f.text == "smb://nas/photos"), "the one picked is in the field");
        assert_eq!(items(&r).len(), 3, "and the rest are still offered");
        r.app.key(k::KEY_Delete, "", Mods { shift: true, ..Mods::default() });
        assert_eq!(servers::read(&file), ["sftp://mike@nas/srv", "sftp://web"], "forgotten");
        assert!(matches!(&r.app.edit, Edit::Path(f) if f.text == "sftp://"), "back to what was typed");
        assert_eq!(items(&r), ["sftp://mike@nas/srv", "sftp://web"]);
        r.key(k::KEY_Up, "");
        r.key(k::KEY_Return, "");
        assert_eq!(r.app.connecting.as_ref().map(|(_, a)| a.uri.as_str()), Some("sftp://web"), "Enter connects to it");
        assert!(r.app.suggest.is_none());
        // A path typed offers none.
        r.app.start_path_edit();
        assert!(r.app.suggest.is_none());
    }

    /// A window whose home holds some folders, a hidden one and a file, with the path bar open
    /// and emptied.
    fn folders_rig(tag: &str) -> Rig {
        let mut r = connect_rig(tag);
        let home = r.root.join("home");
        for d in ["Projects", "Programs", "Public", "Music", ".config", ".cache", "Music/Live", "Projects/gannet"] {
            fs::create_dir_all(home.join(d)).unwrap();
        }
        fs::write(home.join("Pro notes.txt"), "").unwrap();
        r.app.start_path_edit();
        assert!(r.app.suggest.is_none(), "nothing while the whole path is selected");
        r.ctrl(k::KEY_a);
        r.key(k::KEY_BackSpace, "");
        r
    }

    fn offered(r: &Rig) -> Vec<String> {
        r.app.suggest.as_ref().filter(|s| s.folders).map(|s| (0..s.items.len()).map(|i| s.label(i).to_string()).collect()).unwrap_or_default()
    }

    fn path_text(r: &Rig) -> String {
        match &r.app.edit {
            Edit::Path(f) => f.text.clone(),
            _ => String::new(),
        }
    }

    #[test]
    fn folders_are_offered_as_a_path_is_typed() {
        let mut r = folders_rig("folders-offered");
        r.type_text("~/pro");
        r.pump_until("the home folder listed", |a| a.suggest.is_some());
        assert_eq!(offered(&r), ["Programs", "Projects"], "folders only, case ignored, in order");
        let s = r.app.suggest.clone().unwrap();
        assert_eq!(s.items, ["~/Programs/", "~/Projects/"], "each as typed, with a / after it");
        assert_eq!(s.more, 0);
        r.type_text("j");
        assert_eq!(offered(&r), ["Projects"], "narrowed as it's typed, without listing again");
        assert!(!r.app.path_listing);
        for _ in 0..4 {
            r.key(k::KEY_BackSpace, "");
        }
        assert_eq!(path_text(&r), "~/");
        assert_eq!(offered(&r), ["Music", "Programs", "Projects", "Public"], "hidden ones wait for a dot");
        r.type_text(".");
        assert_eq!(offered(&r), [".cache", ".config"]);
        // A path from /, and its suggestions, then one picked with the pointer.
        r.ctrl(k::KEY_a);
        let root = r.root.display().to_string();
        r.type_text(&format!("{root}/home/m"));
        r.pump_until("the folder listed", |a| a.suggest.is_some());
        assert_eq!(r.app.suggest.as_ref().unwrap().items, [format!("{root}/home/Music/")]);
        let (rect, row) = r.app.suggestions_rect().unwrap();
        let (x, y) = (rect.x + 40, rect.y + r.app.px(4.0) + row / 2);
        assert_eq!(r.app.hit(x, y), Hit::Suggestion(0));
        r.app.pointer = (x, y);
        r.app.button(BTN_LEFT, true);
        assert_eq!(r.app.dir, r.root.join("home/Music"), "gone to");
        assert!(r.app.suggest.is_none() && r.app.path_folders.is_none() && r.app.path_wanted.is_none(), "nothing kept once the field's closed");
    }

    #[test]
    fn tab_completes_a_folder_and_then_steps_through_them() {
        let mut r = folders_rig("folders-tab");
        r.type_text("~/mu");
        r.pump_until("listed", |a| a.suggest.is_some());
        r.key(k::KEY_Tab, "");
        assert_eq!(path_text(&r), "~/Music/", "the one that fits, and a /");
        r.pump_until("Music listed", |a| a.suggest.is_some());
        assert_eq!(offered(&r), ["Live"], "and what's in it is offered");
        r.ctrl(k::KEY_a);
        r.type_text("~/p");
        r.pump_until("listed", |a| a.suggest.is_some());
        r.type_text("r");
        r.key(k::KEY_Tab, "");
        assert_eq!(path_text(&r), "~/Pro", "what the ones that fit share, written as they are");
        assert_eq!(offered(&r), ["Programs", "Projects"]);
        r.key(k::KEY_Tab, "");
        assert_eq!(path_text(&r), "~/Programs/", "a second Tab steps to the first");
        r.key(k::KEY_Tab, "");
        assert_eq!(path_text(&r), "~/Projects/");
        assert_eq!(r.app.suggest.as_ref().map(|s| s.at), Some(Some(1)), "and the list stays as it was");
        r.app.key(k::KEY_Tab, "", Mods { shift: true, ..Mods::default() });
        assert_eq!(path_text(&r), "~/Programs/", "Shift+Tab steps back");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Down, "");
        assert_eq!(path_text(&r), "~/Pro", "Down goes on past the last to what was typed");
        r.key(k::KEY_Up, "");
        r.key(k::KEY_Return, "");
        assert_eq!(r.app.dir, r.root.join("home/Projects"), "Enter goes to what's in the field");
    }

    #[test]
    fn a_tab_before_the_folder_is_listed_completes_once_it_is() {
        let mut r = folders_rig("folders-tab-early");
        r.type_text("~/mu");
        assert!(r.app.path_listing && r.app.suggest.is_none(), "still being listed");
        r.key(k::KEY_Tab, "");
        assert_eq!(path_text(&r), "~/mu", "nothing yet");
        r.pump_until("listed and completed", |a| matches!(&a.edit, Edit::Path(f) if f.text == "~/Music/"));
        // Typed over meanwhile, it's dropped.
        r.ctrl(k::KEY_a);
        r.type_text(&format!("{}/home/Projects/g", r.root.display()));
        assert!(r.app.path_listing && r.app.suggest.is_none(), "Projects still being listed");
        r.key(k::KEY_Tab, "");
        r.type_text("x");
        r.pump_until("Projects listed", |a| !a.path_listing && a.path_folders.as_ref().is_some_and(|f| f.parent.ends_with("Projects")));
        assert_eq!(path_text(&r), format!("{}/home/Projects/gx", r.root.display()), "the Tab was for what was there then");
        assert!(r.app.tab_pending.is_none());
    }

    #[test]
    fn a_tab_waits_only_for_the_folder_typed() {
        let mut r = folders_rig("folders-tab-other");
        r.type_text("~/");
        r.pump_until("home listed", |a| a.suggest.is_some());
        r.ctrl(k::KEY_a);
        r.type_text("/etc/x");
        assert!(r.app.path_listing, "/etc being listed");
        r.ctrl(k::KEY_a);
        r.type_text("~/zz");
        assert_eq!(r.app.path_wanted, Some(r.root.join("home")), "home is wanted now, and is listed already");
        r.key(k::KEY_Tab, "");
        assert!(r.app.tab_pending.is_none(), "the Tab isn't held for /etc");
        r.pump_until("/etc back", |a| !a.path_listing);
        assert_eq!(path_text(&r), "~/zz");
        assert_eq!(r.app.path_folders.as_ref().map(|f| f.parent.clone()), Some(r.root.join("home")), "home kept, not listed again");
    }

    #[test]
    fn a_path_typed_over_with_an_address_isnt_listed_again() {
        let mut r = folders_rig("folders-stale");
        r.type_text("~/P");
        assert!(r.app.path_listing && r.app.path_wanted.is_some());
        r.ctrl(k::KEY_a);
        r.type_text("smb://nas/");
        assert!(r.app.path_wanted.is_none(), "not wanted any more");
        r.pump_until("the listing back", |a| !a.path_listing);
        assert!(r.app.path_folders.is_none() && r.app.path_wanted.is_none() && r.app.suggest.is_none(), "dropped, and nothing listed again");
    }

    #[test]
    fn escape_closes_the_list_then_the_field_and_addresses_offer_no_folders() {
        let mut r = folders_rig("folders-escape");
        r.type_text("~/");
        r.pump_until("listed", |a| a.suggest.is_some());
        r.key(k::KEY_Escape, "");
        assert!(r.app.suggest.is_none() && matches!(r.app.edit, Edit::Path(_)), "the list first");
        r.type_text("P");
        assert_eq!(offered(&r), ["Programs", "Projects", "Public"], "back as soon as it's typed in");
        r.key(k::KEY_Escape, "");
        r.key(k::KEY_Escape, "");
        assert_eq!(r.app.edit, Edit::None, "then the field");
        // Addresses aren't paths: no folders are listed for them, but recent servers still show.
        servers::remember(&r.root.join("state/gannet/servers"), &address("smb://nas/photos")).unwrap();
        r.app.start_path_edit();
        r.ctrl(k::KEY_a);
        r.type_text("smb://nas/");
        assert!(r.app.path_wanted.is_none() && !r.app.path_listing, "no listing on the network");
        assert_eq!(r.app.suggest.as_ref().map(|s| (s.folders, s.items.clone())), Some((false, vec!["smb://nas/photos".to_string()])));
        // A caret moved back into the path offers nothing.
        r.ctrl(k::KEY_a);
        r.type_text("~/P");
        r.pump_until("listed", |a| a.suggest.is_some());
        r.key(k::KEY_Left, "");
        assert!(r.app.suggest.is_none());
    }

    #[test]
    fn at_most_eight_folders_show_and_how_many_more() {
        let mut r = folders_rig("folders-more");
        for i in 0..20 {
            fs::create_dir_all(r.root.join(format!("home/many/d{i}"))).unwrap();
        }
        r.type_text("~/many/");
        r.pump_until("listed", |a| a.suggest.is_some());
        let s = r.app.suggest.clone().unwrap();
        assert_eq!((s.items.len(), s.more), (SUGGESTIONS, 12));
        assert_eq!(s.label(0), "d0");
        assert_eq!(s.label(2), "d2", "natural order");
        let (rect, row) = r.app.suggestions_rect().unwrap();
        assert!(rect.h >= row * 9, "a row for the count");
        assert_eq!(r.app.suggestion_at(rect.x + 40, rect.y + r.app.px(4.0) + row * 8 + row / 2), None, "which can't be picked");
        let nodes = snapshot(&mut r).fixed;
        let list = nodes.iter().find(|n| n.id == crate::a11y::SUGGESTIONS).unwrap();
        assert_eq!((list.name.as_str(), list.children.len()), ("Folders", 8));
        assert!(list.description.starts_with("12 more folders."), "{}", list.description);
        r.key(k::KEY_Down, "");
        let picked = snapshot(&mut r).fixed.into_iter().find(|n| n.id == crate::a11y::SUGGESTION0).unwrap();
        assert!(picked.selected && picked.name == "d0", "the one picked is selected, by its name");
    }

    #[test]
    fn nine_suggestions_in_a_short_window_keep_44_px_rows_scroll_and_keep_the_pick_in_view() {
        let mut r = folders_rig("folders-short");
        for i in 0..20 {
            fs::create_dir_all(r.root.join(format!("home/many/d{i}"))).unwrap();
        }
        r.app.resized(900, 400, 1.0);
        r.type_text("~/many/");
        r.pump_until("listed", |a| a.suggest.is_some());
        let (rect, _) = r.app.suggestions_rect().unwrap();
        let sc = r.app.suggest_scroller().unwrap();
        assert_eq!((sc.row, sc.n), (44, 9), "eight and the count, 44 each");
        assert!(sc.most() > 0 && rect.bottom() <= 400, "taller than the room, so it scrolls: {sc:?} {rect:?}");
        assert!(sc.cues().0.is_none() && sc.cues().1.is_some(), "a cue below at first");
        let in_view = |r: &mut Rig| {
            let sc = r.app.suggest_scroller().unwrap();
            let at = r.app.suggest.as_ref().unwrap().at.expect("one picked");
            let i = sc.item(at);
            let (above, below) = sc.cues();
            let (top, bottom) = (above.map_or(sc.view.y, |c| c.bottom()), below.map_or(sc.view.bottom(), |c| c.y));
            assert!(i.y >= top && i.bottom() <= bottom, "{at} at {i:?}, {sc:?}");
            assert_eq!(r.app.hit(i.x + 40, i.y + i.h / 2), Hit::Suggestion(at), "and pressed where it shows");
        };
        // Down to the last folder, and back up to the first.
        for _ in 0..SUGGESTIONS {
            r.key(k::KEY_Down, "");
            in_view(&mut r);
        }
        assert_eq!(r.app.suggest.as_ref().unwrap().at, Some(SUGGESTIONS - 1));
        let s = snapshot(&mut r).fixed;
        assert!(!s.iter().find(|n| n.id == crate::a11y::SUGGESTION0).unwrap().showing, "the first scrolled out of view, not showing");
        for _ in 1..SUGGESTIONS {
            r.key(k::KEY_Up, "");
            in_view(&mut r);
        }
        assert_eq!(r.app.suggest_scroller().unwrap().scroll, 0);
        // The wheel over them scrolls them to the end, repainting only their box.
        r.app.pointer = (rect.x + 40, rect.y + 60);
        r.app.dirty = Rect::default();
        r.app.input(Input::Scroll { lines: 100.0, pixels: 0.0 });
        let sc = r.app.suggest_scroller().unwrap();
        assert_eq!(sc.scroll, sc.most());
        assert_eq!(r.app.dirty, rect);
        let (px, py) = r.app.pointer;
        let under = r.app.hit(px, py);
        assert_eq!(r.app.hover, under, "the hover follows the rows the wheel moved under the pointer");
        assert!(matches!(r.app.hover, Hit::Suggestion(_)));
        assert!(sc.cues().0.is_some() && sc.cues().1.is_none());
        // The count, last, shows, and takes no clicks; nor does the cue.
        let count = sc.item(SUGGESTIONS);
        assert!(count.bottom() <= sc.view.bottom());
        assert_eq!(r.app.hit(count.x + 40, count.y + 10), Hit::Popup);
        let cue = sc.cues().0.unwrap();
        assert_eq!(r.app.hit(cue.x + 40, cue.y + 5), Hit::Popup);
        r.app.pointer = (cue.x + 40, cue.y + 5);
        r.app.button(BTN_LEFT, true);
        r.app.button(BTN_LEFT, false);
        assert!(r.app.suggest.is_some() && matches!(r.app.edit, Edit::Path(_)), "the list and the field still open");
        // Taller, it all fits, and isn't scrolled.
        r.app.resized(900, 1000, 1.0);
        let sc = r.app.suggest_scroller().unwrap();
        assert_eq!((sc.most(), sc.scroll, sc.cues()), (0, 0, (None, None)));
    }

    #[test]
    fn a_recent_server_can_be_clicked() {
        let mut r = connect_rig("connect-suggest-click");
        servers::remember(&r.root.join("state/gannet/servers"), &address("sftp://web")).unwrap();
        r.app.start_connect_edit();
        let (rect, row) = r.app.suggestions_rect().unwrap();
        assert!(row >= r.app.target(28.0) && rect.y >= r.app.layout().toolbar.bottom(), "under the path bar");
        let (x, y) = (rect.x + 40, rect.y + r.app.px(4.0) + row / 2);
        assert_eq!(r.app.hit(x, y), Hit::Suggestion(0));
        r.app.pointer = (x, y);
        r.app.button(BTN_LEFT, true);
        assert_eq!(r.app.connecting.as_ref().map(|(_, a)| a.uri.as_str()), Some("sftp://web"));
    }

    #[test]
    fn a_server_password_is_never_given_to_a_screen_reader() {
        use crate::a11y::{Act, DIALOG, DIALOG_CHECK, Focus as Has, PASSPHRASE, Role, SERVER_USER, TextEdit};
        use crate::network::{NEED_PASSWORD, NEED_USERNAME, SAVING_SUPPORTED};
        let mut r = connect_rig("connect-a11y");
        r.app.connecting = Some((7, address("sftp://nas")));
        let _slot = ask(&mut r, 7, login(NEED_USERNAME | NEED_PASSWORD | SAVING_SUPPORTED));
        r.type_text("bob");
        r.key(k::KEY_Tab, "");
        r.type_text("pä");
        let s = snapshot(&mut r);
        assert_eq!(s.get(DIALOG).map(|d| (d.role, d.name.as_str(), d.description.as_str())), Some((Role::Dialog, "Connect to “nas”", "Enter password for “nas”")));
        assert_eq!(s.get(SERVER_USER).and_then(|n| n.field.as_ref()).map(|f| f.text.as_str()), Some("bob"));
        let p = s.get(PASSPHRASE).unwrap();
        assert_eq!((p.role, p.name.as_str(), p.field.as_ref().unwrap().text.as_str()), (Role::PasswordText, "Password", "••"), "a dot for each character");
        assert_eq!(s.focus, Has::Node(PASSPHRASE));
        assert_eq!(s.get(DIALOG_CHECK).map(|c| (c.name.as_str(), c.checked)), Some(("Remember password", Some(false))));
        // It can type in it, and tick the box, but never take the password out.
        let asked = r.app.edit_gen;
        r.app.on_msg(Msg::A11y(Act::EditText(PASSPHRASE, asked, TextEdit::Replace(2, 2, "x".into()))));
        r.app.on_msg(Msg::A11y(Act::EditText(PASSPHRASE, asked, TextEdit::Copy(0, 3))));
        assert!(!r.app.cmds.iter().any(|c| matches!(c, Cmd::SetClipboard(_))));
        assert_eq!(server_dialog(&r).field(ServerStop::Password).unwrap().text, "päx");
        r.app.on_msg(Msg::A11y(Act::Press(DIALOG_CHECK)));
        assert!(server_dialog(&r).saving());
        r.app.on_msg(Msg::A11y(Act::Focus(SERVER_USER)));
        assert_eq!(server_dialog(&r).focus, ServerStop::User);
    }

    #[test]
    fn a_hosts_question_is_an_alert_and_its_fields_are_44_px_with_large_targets() {
        use crate::a11y::{DIALOG, DIALOG_BUTTON0, Role};
        use crate::network::{Ask, NEED_PASSWORD, SAVING_SUPPORTED};
        let mut r = connect_rig("connect-a11y-question");
        r.app.connecting = Some((7, address("sftp://nas")));
        let _slot = ask(&mut r, 7, Ask::Question { message: "Identity Verification Failed\nNot known.".into(), choices: vec!["Log In Anyway".into(), "Cancel Login".into()] });
        let s = snapshot(&mut r);
        assert_eq!(s.get(DIALOG).map(|d| (d.role, d.name.as_str())), Some((Role::Alert, "Identity Verification Failed")));
        assert_eq!(s.get(DIALOG_BUTTON0 + 1).map(|b| b.name.as_str()), Some("Cancel Login"));
        r.key(k::KEY_Escape, "");
        r.app.set_large_targets(true);
        let _slot = ask(&mut r, 7, login(NEED_PASSWORD | SAVING_SUPPORTED));
        let d = r.app.dialog.take().unwrap();
        let Dialog::Server(a) = &d else { unreachable!() };
        let l = r.app.server_layout(a);
        let big = r.app.target(0.0);
        assert!(l.fields.iter().all(|f| f.2.h >= big) && l.check.is_some_and(|c| c.h >= big), "{l:?}", l = l.fields);
        assert!(r.app.dialog_button_rects(&d).iter().all(|b| b.h >= big && b.w >= big));
        r.app.dialog = Some(d);
    }

    #[test]
    fn the_passphrase_is_never_given_to_a_screen_reader() {
        use crate::a11y::{DIALOG, Focus as Has, PASSPHRASE, Role};
        let mut r = drive_rig("a11y-unlock");
        let v = stick(&r, Some("SECRET"), None, true);
        let mut field = Field::new("pa");
        field.insert("ß");
        field.left(false, false);
        r.app.dialog = Some(Dialog::Unlock { volume: v, field, at: 0, error: None, waiting: false });
        let s = snapshot(&mut r);
        assert_eq!(s.get(DIALOG).map(|d| (d.role, d.name.as_str())), Some((Role::Dialog, "Unlock “SECRET”")));
        let p = s.get(PASSPHRASE).unwrap();
        let f = p.field.as_ref().unwrap();
        assert_eq!((p.role, f.text.as_str()), (Role::PasswordText, "•••"), "a dot for each character");
        assert_eq!(f.caret, "••".len(), "the caret among the dots where it is in the passphrase");
        assert_eq!(s.focus, Has::Node(PASSPHRASE), "typing goes to it");
        if let Some(Dialog::Unlock { waiting, .. }) = r.app.dialog.as_mut() {
            *waiting = true;
        }
        let s = snapshot(&mut r);
        assert!(!s.get(PASSPHRASE).unwrap().enabled && s.get(DIALOG).unwrap().description == "Unlocking…", "left alone while it's tried");
    }

    #[test]
    fn a_screen_reader_types_the_passphrase_but_never_takes_it_out() {
        use crate::a11y::{Act, PASSPHRASE, TextEdit};
        let mut r = drive_rig("a11y-unlock-type");
        let v = stick(&r, Some("SECRET"), None, true);
        r.app.dialog = Some(Dialog::Unlock { volume: v, field: Field::new(""), at: 0, error: None, waiting: false });
        let phrase = |r: &Rig| match &r.app.dialog {
            Some(Dialog::Unlock { field, .. }) => (field.text.clone(), field.anchor, field.caret),
            _ => panic!("the prompt closed"),
        };
        let edit = |r: &mut Rig, op| {
            let edit_gen = r.app.edit_gen;
            r.app.on_msg(Msg::A11y(Act::EditText(PASSPHRASE, edit_gen, op)));
        };
        // Counted in characters, as its dots are: ß is two bytes.
        edit(&mut r, TextEdit::Replace(0, 0, "paß\nword".into()));
        assert_eq!(phrase(&r), ("paßword".into(), 8, 8), "typed, with no line break");
        edit(&mut r, TextEdit::Select(1, 3));
        assert_eq!(phrase(&r), ("paßword".into(), 1, 4));
        edit(&mut r, TextEdit::Replace(1, 3, "A".into()));
        assert_eq!(phrase(&r).0, "pAword");
        edit(&mut r, TextEdit::Caret(99));
        assert_eq!(phrase(&r), ("pAword".into(), 6, 6), "a caret past the end stays at the end");
        let cmds = r.app.cmds.len();
        edit(&mut r, TextEdit::Copy(0, 6));
        edit(&mut r, TextEdit::Cut(0, 6));
        edit(&mut r, TextEdit::Paste(0));
        assert_eq!(phrase(&r).0, "pAword", "never cut");
        assert_eq!(r.app.cmds.len(), cmds, "nothing copied to the clipboard or read from it");
        // One about an earlier field is dropped.
        r.app.on_msg(Msg::A11y(Act::EditText(PASSPHRASE, r.app.edit_gen.wrapping_sub(1), TextEdit::Replace(0, 6, "no".into()))));
        assert_eq!(phrase(&r).0, "pAword");
        // Left alone while it's tried.
        if let Some(Dialog::Unlock { waiting, .. }) = r.app.dialog.as_mut() {
            *waiting = true;
        }
        edit(&mut r, TextEdit::Replace(0, 6, "no".into()));
        assert_eq!(phrase(&r).0, "pAword");
    }

    #[test]
    fn a_screen_readers_edit_for_one_prompt_doesnt_land_in_the_next() {
        use crate::a11y::{Act, PASSPHRASE, TextEdit};
        let mut r = drive_rig("a11y-unlock-stale");
        let secret = stick(&r, Some("SECRETS"), None, true);
        r.app.on_msg(Msg::Volumes(vec![secret]));
        r.app.system_bus = Some("unix:path=/nonexistent".into());
        r.app.open_place(1);
        assert!(matches!(r.app.dialog, Some(Dialog::Unlock { .. })), "asked");
        let first = r.app.edit_gen;
        r.key(k::KEY_Escape, "");
        assert!(r.app.dialog.is_none(), "cancelled");
        r.app.open_place(1);
        assert!(matches!(r.app.dialog, Some(Dialog::Unlock { .. })), "asked again");
        r.app.on_msg(Msg::A11y(Act::EditText(PASSPHRASE, first, TextEdit::Replace(0, 0, "old".into()))));
        assert!(matches!(&r.app.dialog, Some(Dialog::Unlock { field, .. }) if field.text.is_empty()), "the first prompt's edit dropped");
        let now = r.app.edit_gen;
        r.app.on_msg(Msg::A11y(Act::EditText(PASSPHRASE, now, TextEdit::Replace(0, 0, "new".into()))));
        assert!(matches!(&r.app.dialog, Some(Dialog::Unlock { field, .. }) if field.text == "new"));
    }

    #[test]
    fn a_screen_reader_types_the_name_to_save_as() {
        use crate::a11y::{Act, CHOOSER_SAVE_NAME, Focus, Link, TextEdit};
        let mut r = Rig::new("a11y-save-name");
        fs::write(r.work().join("a.txt"), "a").unwrap();
        let spec = crate::chooser::Spec { mode: crate::chooser::Mode::Save, name: Some("new.txt".into()), ..crate::chooser::Spec::default() };
        r.app.chooser = Some(crate::chooser::Chooser::new(spec, &[], None));
        r.open(r.work());
        let mut px = vec![0u32; (r.app.w * r.app.h) as usize];
        r.app.paint(&mut crate::canvas::Canvas::new(&mut px, r.app.w, r.app.h));
        let name = |r: &Rig| r.app.chooser.as_ref().unwrap().name.text.clone();
        // The snapshot has where its characters are, and the number its requests carry.
        let s = Link::new().build(&mut r.app);
        assert_eq!(s.focus, Focus::Node(CHOOSER_SAVE_NAME));
        assert_eq!(s.geometry(CHOOSER_SAVE_NAME).map(|g| g.edges.len()), Some("new.txt".len() + 1));
        r.app.on_msg(Msg::A11y(Act::EditText(CHOOSER_SAVE_NAME, s.edit_gen, TextEdit::Replace(0, 3, "report".into()))));
        assert_eq!(name(&r), "report.txt");
        // With the keyboard in the list, typing in the name gives it the keyboard first, as a
        // click on it does.
        r.app.on_msg(Msg::A11y(Act::FocusRow(Arc::new(r.work()), b"a.txt".to_vec())));
        assert!(!r.app.a11y_name_has_keyboard());
        let edit_gen = r.app.edit_gen;
        r.app.on_msg(Msg::A11y(Act::EditText(CHOOSER_SAVE_NAME, edit_gen, TextEdit::Replace(0, usize::MAX, "b.txt".into()))));
        assert!(r.app.a11y_name_has_keyboard());
        assert_eq!(name(&r), "b.txt");
        // A request from before the filter box opened is dropped.
        r.key(k::KEY_Tab, "");
        r.key(0, "/");
        assert!(matches!(r.app.edit, Edit::Filter(_)));
        r.app.on_msg(Msg::A11y(Act::EditText(CHOOSER_SAVE_NAME, edit_gen, TextEdit::Replace(0, 0, "x".into()))));
        assert_eq!(name(&r), "b.txt");
    }

    // ---- Targets ----

    #[test]
    fn back_forward_and_up_are_each_pressed_anywhere_in_a_44_square() {
        let mut r = Rig::new("targets-nav");
        let t = r.app.px(TARGET);
        for (i, want) in [Hit::Back, Hit::Forward, Hit::Up].into_iter().enumerate() {
            let b = r.app.nav_rect(i);
            assert_eq!((b.w, b.h), (t, t), "{want:?}: {b:?}");
            for (x, y) in [(b.x, b.y), (b.right() - 1, b.y), (b.x, b.bottom() - 1), (b.right() - 1, b.bottom() - 1)] {
                assert_eq!(r.app.hit(x, y), want, "every corner of {want:?}'s square, at {x},{y}");
            }
        }
        assert_eq!(r.app.nav_rect(0).right(), r.app.nav_rect(1).x, "side by side, none overlapping");
        assert!(r.app.crumbs().first().is_some_and(|c| c.0 >= r.app.nav_rect(2).right()), "the path starts after Up");
        // A screen reader finds Back where it's pressed.
        let s = crate::a11y::Link::new().build(&mut r.app);
        assert_eq!(s.fixed.iter().find(|n| n.id == crate::a11y::BACK).map(|n| n.rect), Some(r.app.nav_rect(0)));
    }

    #[test]
    fn eject_takes_clicks_44_wide_across_its_row_and_no_further() {
        let mut r = drive_rig("targets-eject");
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&mount), false), stick(&r, Some("CARD"), None, false)]));
        let (e, row) = (r.app.eject_rect(1).unwrap(), r.app.place_h());
        assert_eq!((e.w, e.h, e.y), (r.app.px(TARGET), row, r.app.place_top(1)), "44 wide, as tall as its row: {e:?}");
        assert!(e.x >= r.app.layout().sidebar.x && e.right() <= r.app.layout().sidebar.right(), "inside the sidebar");
        for (x, y) in [(e.x, e.y), (e.right() - 1, e.bottom() - 1)] {
            assert_eq!(r.app.hit(x, y), Hit::Eject(1), "at {x},{y}");
        }
        assert_eq!(r.app.hit(e.x - 1, e.y + e.h / 2), Hit::Place(1), "the place itself left of it");
        assert_eq!(r.app.hit(e.x, e.bottom()), Hit::Eject(2), "the next drive's eject right under it, not this one's");
        assert_eq!(r.app.eject_rect(2).unwrap().y, e.bottom(), "and the two don't overlap");
        let face = r.app.eject_face(e);
        assert!(face.w < e.w && e.contains(face.x, face.y) && e.contains(face.right() - 1, face.y), "drawn inside it: {face:?}");
        assert!(((face.x - e.x) - (e.right() - face.right())).abs() <= 1, "in its middle: {face:?} in {e:?}");
    }

    #[test]
    fn close_on_a_notice_takes_clicks_44_wide_across_its_row() {
        let mut r = Rig::new("targets-notice");
        r.app.notice("first".into());
        r.app.notice("second".into());
        let l = r.app.layout();
        let row = r.app.panel_row_h();
        for k in 0..2 {
            let c = r.app.panel_close_rect(k);
            assert_eq!(c, Rect::new(l.notices.right() - r.app.px(TARGET), l.notices.y + k as i32 * row, r.app.px(TARGET), row));
            assert_eq!(r.app.hit(c.x, c.y), Hit::NoticeClose(k));
            assert_eq!(r.app.hit(c.right() - 1, c.bottom() - 1), Hit::NoticeClose(k));
            assert_eq!(r.app.hit(c.x - 1, c.y + c.h / 2), Hit::None, "the notice's text isn't a button");
        }
        // A screen reader's Dismiss buttons are where they're pressed.
        let s = crate::a11y::Link::new().build(&mut r.app);
        let dismiss: Vec<Rect> = s.fixed.iter().filter(|n| n.name == "Dismiss").map(|n| n.rect).collect();
        assert_eq!(dismiss, [r.app.panel_close_rect(0), r.app.panel_close_rect(1)]);
    }

    /// A folder of `n` files, open, with larger targets as given.
    fn target_rig(tag: &str, n: usize, large: bool) -> Rig {
        let mut r = Rig::new(tag);
        for i in 0..n {
            fs::write(r.work().join(format!("f{i:03}.txt")), "x").unwrap();
        }
        r.app.set_large_targets(large);
        r.open(r.work());
        r
    }

    #[test]
    fn a_target_is_its_size_or_44_with_larger_targets() {
        let mut r = Rig::new("targets-size");
        assert_eq!((r.app.target(26.0), r.app.target(50.0)), (26, 50));
        r.app.set_large_targets(true);
        assert_eq!((r.app.target(26.0), r.app.target(50.0), r.app.target(0.0)), (44, 50, 44), "never smaller than before");
        r.app.resized(1280, 800, 2.0);
        assert_eq!(r.app.target(26.0), 88, "scaled as everything else is");
        r.app.resized(1280, 800, 1.0);
        r.app.set_large_targets(false);
        assert_eq!(r.app.target(26.0), 26);
    }

    #[test]
    fn a_copys_progress_bar_ends_short_of_its_stop_button() {
        for large in [false, true] {
            let r = target_rig(if large { "targets-bar-large" } else { "targets-bar" }, 3, large);
            for k in 0..2 {
                let (bar, stop) = (r.app.job_bar_rect(k), r.app.panel_close_rect(k));
                assert!(bar.right() <= stop.x && bar.y >= stop.y && bar.bottom() <= stop.bottom(), "large: {large}: {bar:?} {stop:?}");
            }
        }
    }

    #[test]
    fn each_kind_of_target_keeps_its_size_or_takes_44() {
        // Menu items and dialog buttons (ALI-2665), and dialog fields and checkbox rows
        // (ALI-2669), are 44 either way, so larger targets don't grow them again.
        for (large, row, header, place, menu, panel, button, field, check) in [(false, 26, 28, 30, 44, 30, 44, 44, 44), (true, 44, 44, 44, 44, 44, 44, 44, 44)] {
            let mut r = target_rig(if large { "targets-kinds-large" } else { "targets-kinds" }, 3, large);
            let l = r.app.layout();
            assert_eq!((l.row_h, l.header.h, r.app.place_h(), r.app.menu_row_h(), r.app.panel_row_h()), (row, header, place, menu, panel), "large: {large}");
            assert_eq!(l.list.y, l.header.bottom(), "the list starts under the headings");
            // A dialog's buttons and the line above them, and it's tall enough for both.
            r.app.dialog = Some(Dialog::ConfirmQuit { at: 1 });
            let d = r.app.dialog.take().unwrap();
            let (rects, plain) = (r.app.dialog_button_rects(&d), r.app.dialog_rect_for(&d));
            assert!(rects.iter().all(|b| b.h == button && b.w >= 44 && plain.contains(b.x, b.y) && b.bottom() < plain.bottom()), "large: {large}: {rects:?}");
            // One with a line above its buttons, a conflict's or the passphrase's.
            let (check_r, dialog) = (r.app.dialog_check_rect(), r.app.dialog_rect());
            let buttons_y = dialog.bottom() - r.app.px(12.0) - button;
            assert_eq!(check_r.h, check);
            assert!(check_r.y >= dialog.y + r.app.px(12.0 + 26.0 * 2.0) && check_r.bottom() < buttons_y, "the line is between the text and the buttons: {check_r:?} {buttons_y}");
            let base_h = r.app.px(170.0);
            assert_eq!(dialog.h, base_h + (button - 30) + (check - 24), "only as much taller as its targets grew");
            assert_eq!(plain.h, base_h + (button - 30), "and one with no line above its buttons doesn't grow for one");
            // The rename dialog's fields and buttons.
            let rl = r.app.rename_layout(5);
            assert_eq!((rl.find.h, rl.replace.h), (field, field));
            assert!(rl.list.h >= rl.row_h * 4, "room for four names still: {}", rl.list.h);
            // The path: no crumb narrower than a target.
            let crumbs = r.app.crumbs();
            assert!(crumbs.iter().all(|c| c.1 >= r.app.target(0.0)), "{crumbs:?}");
            // Back, Forward and Up are 44 either way.
            assert!((0..3).all(|i| r.app.nav_rect(i).w == 44 && r.app.nav_rect(i).h == 44));
        }
    }

    #[test]
    fn a_choosers_bar_grows_with_its_buttons() {
        for (large, button, bar) in [(false, 44, 66), (true, 44, 66)] {
            let mut r = Rig::new(if large { "targets-chooser-large" } else { "targets-chooser" });
            r.app.set_large_targets(large);
            let spec = crate::chooser::Spec { mode: crate::chooser::Mode::Save, name: Some("new.txt".into()), ..crate::chooser::Spec::default() };
            r.app.chooser = Some(crate::chooser::Chooser::new(spec, &[], None));
            let status = r.app.layout().status;
            assert_eq!(status.h, bar);
            let b = r.app.chooser_bar();
            for part in [b.accept, b.cancel, b.name.unwrap().0] {
                assert_eq!(part.h, button);
                assert!(part.y > status.y && part.bottom() < status.bottom(), "inside the bar, with room around it: {part:?}");
            }
            assert_eq!(r.app.hit(b.accept.x + 1, b.accept.y + 1), if r.app.chooser_can_accept() { Hit::ChooserAccept } else { Hit::None });
            assert_eq!(r.app.hit(b.cancel.x, b.cancel.bottom() - 1), Hit::ChooserCancel);
        }
    }

    /// Each scale and larger-targets setting the 44 px targets are checked at, with how big
    /// 44 px is there and a tag for the rig.
    fn target_cases() -> [(f64, bool, i32, String); 4] {
        [(1.0, false), (1.0, true), (2.0, false), (2.0, true)].map(|(scale, large)| (scale, large, (44.0 * scale) as i32, format!("{}x-{}", scale as i32, if large { "large" } else { "default" })))
    }

    #[test]
    fn a_conflicts_check_row_and_the_passphrase_are_44_and_the_whole_row_takes_the_click() {
        for (scale, large, t, tag) in target_cases() {
            let mut r = target_rig(&format!("targets-check-{tag}"), 3, large);
            r.app.resized((1000.0 * scale) as i32, (700.0 * scale) as i32, scale);
            let (tx, _rx) = std::sync::mpsc::sync_channel(1);
            let conflict = Conflict { job: 1, source: r.work().join("f000.txt"), target: r.work().join("f001.txt"), both_folders: false, can_replace: true, reply: tx };
            r.app.dialog = Some(Dialog::Conflict { conflict, apply_to_all: false, at: 0 });
            let (row, dialog) = (r.app.dialog_check_rect(), r.app.dialog_rect());
            assert_eq!(row.h, t, "{tag}");
            // Taller by what the buttons and the row have over the sizes it's made of, once.
            assert_eq!(dialog.h, r.app.px(170.0) + (t - r.app.px(30.0)) + (t - r.app.px(24.0)), "{tag}");
            let d = r.app.dialog.take().unwrap();
            let buttons = r.app.dialog_button_rects(&d);
            r.app.dialog = Some(d);
            assert!(dialog.contains(row.x, row.y) && row.bottom() < buttons[0].y && row.y >= dialog.y + r.app.px(12.0 + 26.0 * 2.0), "{tag}: between the text and the buttons");
            // Any point of the row ticks the box, not just the box.
            for (x, y) in [(row.x, row.y), (row.right() - 1, row.bottom() - 1), (row.x + row.w / 2, row.y + row.h / 2)] {
                assert_eq!(r.app.hit(x, y), Hit::DialogCheck, "{tag}: ({x}, {y})");
            }
            // A drive's passphrase field is in the same place, as tall.
            r.app.dialog = Some(Dialog::Unlock { volume: stick(&r, Some("SECRET"), None, true), field: Field::new(""), at: 0, error: None, waiting: false });
            assert_eq!(r.app.dialog_check_rect().h, t, "{tag}");
            let s = crate::a11y::Link::new().build(&mut r.app);
            assert_eq!(s.fixed.iter().find(|n| n.id == crate::a11y::PASSPHRASE).map(|n| n.rect.h), Some(t), "{tag}: a screen reader finds it where it's drawn");
        }
    }

    #[test]
    fn dialog_fields_are_44_in_rename_many_connect_sign_in_and_format() {
        use crate::network::{NEED_PASSWORD, NEED_USERNAME, SAVING_SUPPORTED};
        for (scale, large, t, tag) in target_cases() {
            let mut r = connect_rig(&format!("targets-fields-{tag}"));
            r.app.set_large_targets(large);
            r.app.resized((1000.0 * scale) as i32, (800.0 * scale) as i32, scale);
            // Rename many's Find and Replace, with room for four names still.
            let rl = r.app.rename_layout(5);
            assert_eq!((rl.find.h, rl.replace.h), (t, t), "{tag}");
            assert!(rl.find.bottom() <= rl.replace.y && rl.list.h >= rl.row_h * 4, "{tag}: {rl:?}", rl = rl.list);
            // A share's sign-in: its fields and "Remember password", the whole row of which
            // takes the click.
            r.app.connecting = Some((7, address("sftp://nas")));
            let _slot = ask(&mut r, 7, login(NEED_USERNAME | NEED_PASSWORD | SAVING_SUPPORTED));
            let d = r.app.dialog.take().unwrap();
            let Dialog::Server(a) = &d else { unreachable!() };
            let l = r.app.server_layout(a);
            let check = l.check.expect("Remember password");
            assert!(l.fields.len() >= 2 && l.fields.iter().all(|f| f.2.h == t), "{tag}: {:?}", l.fields);
            assert_eq!(check.h, t, "{tag}");
            let buttons = r.app.dialog_button_rects(&d);
            assert!(l.fields.iter().all(|f| l.rect.contains(f.2.x, f.2.y)) && check.bottom() < buttons[0].y && buttons[0].bottom() < l.rect.bottom(), "{tag}: all inside, in order");
            r.app.dialog = Some(d);
            assert_eq!(r.app.hit(check.right() - 1, check.bottom() - 1), Hit::ServerField(ServerStop::Remember), "{tag}");
            r.app.dialog = None;
            // Format's label.
            let target = gannet_core::disks::FormatTarget { drive: "/d".into(), identity: gannet_core::disks::Identity { id: "x".into(), size: 1, media_detected: 1 }, whole: "/b".into(), model: "SanDisk Ultra".into(), size: 116_000_000_000, parts: vec![], missing: vec![], mkfs_args: true };
            let f = r.app.format_layout(&FormatAsk::new(target));
            assert_eq!(f.name.h, t, "{tag}");
            assert!(f.rect.contains(f.name.x, f.name.y) && f.kinds.iter().all(|k| k.y >= f.name_line.bottom()), "{tag}");
        }
    }

    #[test]
    fn the_baselines_dialogs_and_bars_are_worked_out_from_keep_their_heights() {
        // control-height, check-row, always-row and bar-control are now only what dialog-height,
        // rename-many-fixed, chooser-bar and open-with-bar(-always) are worked out from: the
        // targets themselves are button-height, field-height and check-target. Retuning one of
        // them alone would silently change these heights, so they're pinned here together.
        assert_eq!((size::CONTROL_HEIGHT, size::CHECK_ROW, size::ALWAYS_ROW, size::BAR_CONTROL), (30.0, 24.0, 28.0, 32.0));
        assert_eq!((size::DIALOG_HEIGHT, size::RENAME_MANY_FIXED, size::CHOOSER_BAR, size::OPEN_WITH_BAR, size::OPEN_WITH_BAR_ALWAYS), (170.0, 228.0, 54.0, 60.0, 96.0));
        assert_eq!((size::BUTTON_HEIGHT, size::FIELD_HEIGHT, size::CHECK_TARGET, size::TARGET), (44.0, 44.0, 44.0, 44.0));
        for large in [false, true] {
            let mut r = target_rig(if large { "targets-baselines-large" } else { "targets-baselines" }, 1, large);
            r.app.resized(1280, 800, 1.0);
            // A question, a conflict, and Rename many apart from its list of names (four rows).
            assert_eq!((r.app.dialog_rect_sized(false, 1).h, r.app.dialog_rect_sized(true, 1).h), (184, 204), "large: {large}");
            assert_eq!(r.app.rename_rect(4).h, 270 + r.app.px(size::RENAME_ROW) * 4, "large: {large}");
        }
    }

    /// Every dialog's title is in the title text: bold, and as many times the body text's size
    /// as 16 is to 13, at 1x and 2x and with text twice the size, so it stands out from the
    /// message under it. The bold fontconfig names reaches the titles already drawn, with the
    /// body's regular kept behind it, and so does a change of the body's font (ALI-3175).
    #[test]
    fn a_dialogs_title_is_bold_and_bigger_than_its_message() {
        use crate::network::{NEED_PASSWORD, NEED_USERNAME};
        let Some((path, index)) = crate::text::fc_match("monospace") else { return };
        // Where the desktop has no bold apart from its regular, only the size can be checked.
        let bold = crate::text::fc_match("monospace:bold").filter(|b| *b != (path.clone(), index));
        for (scale, big) in [(1, 1), (2, 1), (1, 2)] {
            let mut r = connect_rig(&format!("dialog-titles-{scale}-{big}"));
            assert!(r.app.text.add_font(&path, index));
            let (w, h) = (900 * scale, 700 * scale);
            r.app.resized(w, h, scale as f64);
            r.app.text.set_size(crate::text::UI_PX * (scale * big) as f32, false);
            if let Some((b, i)) = bold.clone() {
                // Drawn once before fontconfig answers, in the body's font.
                assert_eq!(r.app.title_text().fonts()[0], (path.clone(), index));
                r.app.on_msg(Msg::DocFont(crate::docview::Role::Bold, b.clone(), i));
                assert_eq!(r.app.title_text().fonts()[..2], [(b, i), (path.clone(), index)], "{scale}x, text {big}x: the bold fontconfig named, then the regular");
            }
            let px = r.app.title_text().px();
            assert!((px - r.app.text.px() * 16.0 / 13.0).abs() < 0.01, "{scale}x, text {big}x: {px} px");
            let file = r.work().join("notes.txt");
            fs::write(&file, "x").unwrap();
            let target = gannet_core::disks::FormatTarget { drive: "/d".into(), identity: gannet_core::disks::Identity { id: "x".into(), size: 1, media_detected: 1 }, whole: "/b".into(), model: "SanDisk Ultra".into(), size: 116_000_000_000, parts: vec![], missing: vec![], mkfs_args: true };
            r.app.connecting = Some((7, address("sftp://nas")));
            let _slot = ask(&mut r, 7, login(NEED_USERNAME | NEED_PASSWORD));
            let server = r.app.dialog.take().unwrap();
            let dialogs = [Dialog::ConfirmQuit { at: 1 }, Dialog::ConfirmDelete { paths: vec![file], at: 1, empty: false }, Dialog::Format(Box::new(FormatAsk::new(target))), server];
            for d in dialogs {
                let title = r.app.dialog_text(&d).0;
                let rect = r.app.dialog_rect_for(&d);
                let top = match &d {
                    Dialog::Format(a) => r.app.format_layout(a).top,
                    Dialog::Server(a) => r.app.server_layout(a).top,
                    _ => rect.y + r.app.px(spacing::SPACE_12),
                };
                let row = r.app.px(size::DIALOG_LINE);
                r.app.dialog = Some(d);
                r.app.invalidate_all();
                let mut shot = vec![0u32; (w * h) as usize];
                let mut canvas = crate::canvas::Canvas::new(&mut shot, w, h);
                canvas.set_clip(Rect::new(0, 0, w, h));
                r.app.paint(&mut canvas);
                // How tall and wide the ink is between two lines, inside the dialog's edge.
                let surface = r.app.colors.surface;
                let ink = |px: &[u32], x0: i32, x1: i32, y0: i32, y1: i32| {
                    let rows: Vec<i32> = (y0..y1).filter(|&y| (x0..x1).any(|x| px[(y * w + x) as usize] != surface)).collect();
                    let cols: Vec<i32> = (x0..x1).filter(|&x| (y0..y1).any(|y| px[(y * w + x) as usize] != surface)).collect();
                    (rows.last().map_or(0, |l| l - rows[0] + 1), cols.last().map_or(0, |l| l - cols[0] + 1))
                };
                let (x0, x1) = (rect.x + 2, rect.right() - 2);
                let drawn = ink(&shot, x0, x1, top, top + row);
                // With text twice the size, a title can take two lines: its first line is compared.
                let max = (rect.w - r.app.px(spacing::SPACE_16 * 2.0)) as f32;
                let mut lines = r.app.title_lines(&title, max);
                let under = top + row * lines.len() as i32;
                assert!(ink(&shot, x0, x1, under, under + row).0 > 0, "{scale}x, text {big}x, “{title}”: a message under it");
                let title = lines.swap_remove(0);
                // The same words in the body text, alone on the dialog's surface.
                let mut alone = vec![surface; (w * h) as usize];
                let mut canvas = crate::canvas::Canvas::new(&mut alone, w, h);
                canvas.set_clip(Rect::new(0, 0, w, h));
                let x = (rect.x + r.app.px(spacing::SPACE_16)) as f32;
                let by = r.app.baseline(top, row);
                r.app.text.draw_fitted(&mut canvas, &title, x, by, (rect.w - r.app.px(spacing::SPACE_16 * 2.0)) as f32, r.app.colors.foreground);
                let body = ink(&alone, x0, x1, top - row, top + 2 * row);
                // With text twice the size, as body text does, the title runs past its row's edges,
                // so only its width is compared there.
                assert!((big > 1 || drawn.0 > body.0) && drawn.1 > body.1, "{scale}x, text {big}x, “{title}”: the title is {drawn:?} px tall and wide, the same words in body text {body:?}");
                // Bold: more ink than the same words at the title's size in the regular.
                if bold.is_some() {
                    let count = |px: &[u32]| (top..top + row).flat_map(|y| (x0..x1).map(move |x| (x, y))).filter(|&(x, y)| px[(y * w + x) as usize] != surface).count();
                    let mut regular = crate::text::Text::new(px, false);
                    regular.add_font(&path, index);
                    let mut alone = vec![surface; (w * h) as usize];
                    let mut canvas = crate::canvas::Canvas::new(&mut alone, w, h);
                    canvas.set_clip(Rect::new(0, 0, w, h));
                    let by = top + ((row as f32 + regular.ascent - regular.descent) / 2.0).round() as i32;
                    regular.draw_fitted(&mut canvas, &title, x, by, (rect.w - r.app.px(spacing::SPACE_16 * 2.0)) as f32, r.app.colors.foreground);
                    let (inked, thin) = (count(&shot), count(&alone));
                    assert!(inked * 10 > thin * 11, "{scale}x, text {big}x, “{title}”: {inked} px of ink, and {thin} for the same words at its size in the regular");
                }
                r.app.dialog = None;
            }
            // Another body font: the titles are made again with it, and its bold is asked for,
            // then put in front of it.
            if let Some(sans) = crate::text::fc_match("sans").filter(|s| *s != (path.clone(), index)) {
                r.app.on_msg(Msg::PrimaryFont(sans.0.clone(), sans.1));
                assert!(!r.app.title_bold_asked, "{scale}x, text {big}x: the new font's bold to be asked for");
                assert_eq!(r.app.title_text().fonts()[0], sans, "{scale}x, text {big}x: the new body font, until its bold is known");
                assert!(r.app.title_bold_asked);
                if let Some(sans_bold) = crate::text::fc_match("sans:bold").filter(|b| *b != sans) {
                    r.app.on_msg(Msg::DocFont(crate::docview::Role::Bold, sans_bold.0.clone(), sans_bold.1));
                    assert_eq!(r.app.title_text().fonts()[..2], [sans_bold, sans], "{scale}x, text {big}x: the new font's bold, then the new font");
                }
            }
        }
    }

    /// A title too long for a line takes two, and the dialog grows by that line, so the message,
    /// the fields, the checkbox row and the buttons all sit under it, whichever dialog has the
    /// long name, at 1x and 2x, with text twice the size and with larger targets. The second line
    /// keeps the end of the name and the question. Where the title fits, nothing moves.
    #[test]
    fn a_long_title_takes_two_lines_and_its_dialog_grows_to_fit_them() {
        use crate::network::{NEED_PASSWORD, NEED_USERNAME};
        let Some((path, index)) = crate::text::fc_match("sans") else { return };
        let long_name = format!("{}the-end.txt", "holiday-photos-from-the-coast-".repeat(3));
        let long_host = "the-family-photo-archive-in-the-basement.home.example.org";
        // The last is the smallest window.
        for (scale, big, large, small) in [(1, 1, false, false), (2, 1, false, false), (1, 2, false, false), (1, 1, true, false), (1, 1, false, true), (2, 1, true, true)] {
            let tag = format!("{scale}x, text {big}x, large targets {large}, smallest window {small}");
            let mut r = connect_rig(&format!("long-titles-{scale}-{big}-{large}-{small}"));
            r.app.set_large_targets(large);
            assert!(r.app.text.add_font(&path, index));
            let (w, h) = if small { ((size::MIN_WINDOW_WIDTH as i32) * scale, (size::MIN_WINDOW_HEIGHT as i32) * scale) } else { (900 * scale, 700 * scale) };
            r.app.resized(w, h, scale as f64);
            r.app.text.set_size(crate::text::UI_PX * (scale * big) as f32, false);
            let row = r.app.px(size::DIALOG_LINE);
            let (reply, _answers) = std::sync::mpsc::sync_channel(1);
            // Each dialog that can have a name in its title, with a short one and a long one.
            let pair = |r: &mut Rig, name: &str, host: &str| -> Vec<Dialog> {
                let file = r.work().join(name);
                fs::write(&file, "x").unwrap();
                let volume = Volume { block: "/b/s".into(), drive: "/d/s".into(), label: Some(name.into()), size: 8_000_000_000, mount: None, locked: true, unlocked: false, removable: true, formattable: true, identity: gannet_core::disks::Identity { id: "s".into(), size: 1, media_detected: 1 } };
                let target = gannet_core::disks::FormatTarget { drive: "/d".into(), identity: gannet_core::disks::Identity { id: "x".into(), size: 1, media_detected: 1 }, whole: "/b".into(), model: name.into(), size: 116_000_000_000, parts: vec![], missing: vec![], mkfs_args: true };
                let clash = gannet_core::ops::Conflict { job: 1, source: "/a/x".into(), target: file.clone(), both_folders: false, can_replace: true, reply: reply.clone() };
                r.app.connecting = Some((7, address(&format!("sftp://{host}"))));
                let _slot = ask(r, 7, login(NEED_USERNAME | NEED_PASSWORD));
                let server = r.app.dialog.take().unwrap();
                vec![
                    Dialog::ConfirmDelete { paths: vec![file.clone()], at: 1, empty: false },
                    Dialog::ConfirmReplace { paths: vec![file.clone()], existing: vec![file.clone()], at: 1 },
                    Dialog::Conflict { conflict: clash, apply_to_all: false, at: 0 },
                    Dialog::Unlock { volume, field: crate::field::Field::new(""), at: 0, error: None, waiting: false },
                    server,
                    Dialog::Format(Box::new(FormatAsk::new(target))),
                ]
            };
            let short = pair(&mut r, "notes.txt", "nas");
            let long = pair(&mut r, &long_name, long_host);
            // Where the title starts, how many lines it takes, where what's under it ends, and
            // where the next part starts: a field, the checkbox row, or the buttons.
            let place = |r: &mut Rig, d: &Dialog| -> (Rect, i32, Vec<String>, i32, i32) {
                let rect = r.app.dialog_rect_for(d);
                let buttons = r.app.dialog_button_rects(d)[0].y;
                match d {
                    Dialog::Server(a) => {
                        let l = r.app.server_layout(a);
                        let next = l.fields.first().map_or(buttons, |f| f.2.y);
                        (rect, l.top, l.title.clone(), l.top + row * (l.title.len() + l.lines.len()) as i32, next)
                    }
                    Dialog::Format(a) => {
                        let l = r.app.format_layout(a);
                        (rect, l.top, l.title.clone(), l.top + row * (l.title.len() + l.lines.len()) as i32, l.name.y)
                    }
                    _ => {
                        let (title, _) = r.app.dialog_text(d);
                        let message = r.app.dialog_message(d).len();
                        let lines = r.app.title_lines(&title, (rect.w - r.app.px(spacing::SPACE_16 * 2.0)) as f32);
                        let top = rect.y + r.app.px(spacing::SPACE_12);
                        let next = if matches!(d, Dialog::Conflict { .. } | Dialog::Unlock { .. }) { r.app.dialog_check_rect_in(rect).y } else { buttons };
                        (rect, top, lines.clone(), top + row * (lines.len() + message) as i32, next)
                    }
                }
            };
            for (s, l) in short.iter().zip(long) {
                let full = match &l {
                    Dialog::Server(a) => a.title(),
                    Dialog::Format(a) => a.title(),
                    _ => r.app.dialog_text(&l).0,
                };
                let (sr, _, st, s_end, s_next) = place(&mut r, s);
                let (lr, top, lt, l_end, l_next) = place(&mut r, &l);
                assert_eq!(lt.len(), 2, "{tag}: “{full}” in two lines");
                assert!(full.starts_with(&lt[0]) && full.ends_with(&lt[1]), "{tag}: “{full}” as {lt:?}");
                if big == 1 {
                    assert_eq!(st.len(), 1, "{tag}: {st:?} in one line");
                }
                // A line taller, centred where it was, unless the window is too short for that, and
                // nothing under the title moved into it.
                if !small {
                    assert_eq!(lr.h - sr.h, row * (lt.len() - st.len()) as i32, "{tag}: “{full}”");
                }
                assert!(lr.bottom() <= h && lr.y >= 0, "{tag}: “{full}”: {lr:?} in the window");
                assert!(s_end <= s_next && l_end <= l_next, "{tag}: “{full}”: what's under the title ends at {l_end}, the next part starts at {l_next}");
                // Drawn: ink on both of the title's lines, and on the message's line under them.
                r.app.dialog = Some(l);
                r.app.invalidate_all();
                let mut shot = vec![0u32; (w * h) as usize];
                let mut canvas = crate::canvas::Canvas::new(&mut shot, w, h);
                canvas.set_clip(Rect::new(0, 0, w, h));
                r.app.paint(&mut canvas);
                let surface = r.app.colors.surface;
                let inked = |y0: i32| (y0 + 2..y0 + row - 2).any(|y| (lr.x + 2..lr.right() - 2).any(|x| shot[(y * w + x) as usize] != surface));
                assert!(inked(top) && inked(top + row) && inked(top + 2 * row), "{tag}: “{full}”: the title's two lines, then the message");
                r.app.dialog = None;
            }
        }
        // Where every title fits, every dialog is the size it always was.
        let mut r = connect_rig("long-titles-short");
        r.app.resized(900, 700, 1.0);
        let file = r.work().join("notes.txt");
        fs::write(&file, "x").unwrap();
        for d in [Dialog::ConfirmDelete { paths: vec![file.clone()], at: 1, empty: false }, Dialog::ConfirmQuit { at: 1 }] {
            assert_eq!(r.app.dialog_rect_for(&d), r.app.dialog_rect_sized(false, 1));
        }
    }

    #[test]
    fn squeezed_gaps_never_take_more_than_the_room_left_for_them() {
        // The sign-in's gaps with three fields and "Remember password", and the format
        // dialog's, at 1x, 1.5x and 2x, over every amount too tall they can be squeezed by.
        for base in [[12.0, 8.0, 8.0, 8.0, 8.0, 10.0, 10.0].as_slice(), [12.0, 8.0, 8.0, 10.0].as_slice()] {
            for scale in [1.0, 1.25, 1.5, 2.0] {
                let gaps: Vec<i32> = base.iter().map(|v: &f64| (v * scale).round() as i32).collect();
                let all: i32 = gaps.iter().sum();
                for over in 0..=all {
                    let f = squeeze(1000 + over, 1000, all);
                    let kept: i32 = gaps.iter().map(|&g| kept_gap(g, f)).sum();
                    assert!(kept <= all - over, "{scale}x, {over} px over: kept {kept} of {all}");
                }
            }
        }
    }

    #[test]
    fn a_sign_in_with_every_field_and_the_format_dialog_fit_the_smallest_window() {
        use crate::network::{NEED_DOMAIN, NEED_PASSWORD, NEED_USERNAME, SAVING_SUPPORTED};
        let apart = |a: Rect, b: Rect| a.bottom() <= b.y || b.bottom() <= a.y;
        // The smallest window, and every height from it to where all fits with room to spare,
        // a device pixel at a time, so no rounding of the squeezed gaps lets parts touch.
        let cases: Vec<(f64, i32)> = (320..=360).map(|h| (1.0, h)).chain((640..=720).map(|h| (2.0, h))).collect();
        for (scale, h) in cases {
            let mut r = connect_rig(&format!("targets-min-window-{scale}-{h}"));
            let w = (size::MIN_WINDOW_WIDTH as f64 * scale) as i32;
            r.app.resized(w, h, scale);
            let t = r.app.px(44.0);
            r.app.connecting = Some((7, address("sftp://nas")));
            let _slot = ask(&mut r, 7, login(NEED_USERNAME | NEED_DOMAIN | NEED_PASSWORD | SAVING_SUPPORTED));
            let d = r.app.dialog.take().unwrap();
            let Dialog::Server(a) = &d else { unreachable!() };
            let l = r.app.server_layout(a);
            let buttons = r.app.dialog_button_rects(&d);
            let check = l.check.expect("Remember password");
            let mut parts: Vec<Rect> = l.fields.iter().map(|f| f.2).collect();
            parts.push(check);
            assert_eq!(parts.len(), 4, "three fields and the check row");
            assert!(parts.iter().all(|p| p.h == t), "{scale}x {h}: still 44 px targets: {parts:?}");
            assert!(l.rect.y >= 0 && l.rect.bottom() <= h, "{scale}x {h}: in the window: {:?}", l.rect);
            for (i, p) in parts.iter().enumerate() {
                assert!(p.y >= l.rect.y && p.bottom() <= l.rect.bottom(), "{scale}x {h}: {p:?} inside {:?}", l.rect);
                assert!(buttons.iter().all(|b| apart(*p, *b)), "{scale}x {h}: {p:?} clear of the buttons {buttons:?}");
                assert!(parts[i + 1..].iter().all(|q| apart(*p, *q)), "{scale}x {h}: {p:?} clear of the others {parts:?}");
            }
            assert!(buttons.iter().all(|b| b.y >= l.rect.y && b.bottom() <= l.rect.bottom()), "{scale}x {h}: {buttons:?}");
            let text_end = l.top + r.app.px(26.0) * (1 + l.lines.len() as i32);
            assert!(l.top >= l.rect.y && text_end <= parts[0].y, "{scale}x {h}: the title and its line above the fields");
            r.app.dialog = Some(d);
            // Format's name, its note, and the formats, which scroll where they don't all fit:
            // all clear of each other and of the buttons. Before ALI-3116 the last format ran
            // under the buttons here, by 14 px with this test's fonts, about 40 with real ones.
            let ask = FormatAsk::new(format_target());
            let f = r.app.format_layout(&ask);
            let fd = Dialog::Format(Box::new(ask));
            let buttons = r.app.dialog_button_rects(&fd);
            assert_eq!(f.name.h, t);
            let parts = [f.name, f.name_line, f.kinds_view.view];
            assert!(f.top >= f.rect.y && f.top + r.app.px(26.0) * (1 + f.lines.len() as i32) <= f.name.y, "{scale}x {h}: format: the title and warning above the name");
            for (i, p) in parts.iter().enumerate() {
                assert!(p.y >= f.rect.y && p.bottom() <= f.rect.bottom(), "{scale}x {h}: {p:?} inside {:?}", f.rect);
                assert!(parts[i + 1..].iter().all(|q| apart(*p, *q)), "{scale}x {h}: format: {p:?} clear of the others");
                assert!(buttons.iter().all(|b| apart(*p, *b)), "{scale}x {h}: format: {p:?} clear of the buttons {buttons:?}");
            }
            assert!(f.kinds_view.view.h >= t, "{scale}x {h}: a whole format shows: {:?}", f.kinds_view.view);
        }
    }

    /// The drive the format dialog's layout tests format.
    fn format_target() -> FormatTarget {
        use gannet_core::disks::Part;
        let part = |label: &str, size: u64, stored: Option<u64>| Part { label: Some(label.into()), size, stored, locked: false };
        FormatTarget { drive: "/d".into(), identity: gannet_core::disks::Identity { id: "x".into(), size: 1, media_detected: 1 }, whole: "/b".into(), model: "SanDisk Ultra".into(), size: 16_000_000_000, parts: vec![part("ARCH_202512", 1_300_000_000, Some(5_000)), part("ARCHISO_EF1", 8_000_000_000, None)], missing: vec![], mkfs_args: true }
    }

    /// The format dialog open in `r`, as the e2e checks open it, its layout and buttons.
    fn format_open(r: &mut Rig) -> (FormatLayout, Vec<Rect>) {
        let Some(d) = r.app.dialog.take() else { panic!("no dialog") };
        let Dialog::Format(a) = &d else { panic!("not the format dialog") };
        let l = r.app.format_layout(a);
        let b = r.app.dialog_button_rects(&d);
        r.app.dialog = Some(d);
        (l, b)
    }

    /// Where the format dialog's box, title, name, note and formats' view are, and each format.
    fn format_rects(l: &FormatLayout) -> (Rect, i32, Rect, Rect, Rect, Vec<Rect>) {
        (l.rect, l.top, l.name, l.name_line, l.kinds_view.view, l.kinds.clone())
    }

    fn format_ask(r: &mut Rig) -> &mut FormatAsk {
        match r.app.dialog.as_mut() {
            Some(Dialog::Format(a)) => a,
            _ => panic!("not the format dialog"),
        }
    }

    /// The window sizes the format dialog is checked at: 1280 x 800 and the smallest, at 1x and
    /// 2x, and at 1x with its text twice the size, as 200% text would make it.
    fn format_sizes() -> Vec<(String, i32, i32, f64, bool)> {
        let mut out = Vec::new();
        for (w, h) in [(1280, 800), (480, 320)] {
            for (scale, big) in [(1.0, false), (2.0, false), (1.0, true)] {
                out.push((format!("{w}x{h} {scale}x{}", if big { " 200% text" } else { "" }), (w as f64 * scale) as i32, (h as f64 * scale) as i32, scale, big));
            }
        }
        out
    }

    /// The format dialog open at a size, with a real font where there is one, so its lines wrap
    /// as they do in the app. The rig's own text has none, and measures nothing.
    fn format_rig(tag: &str, w: i32, h: i32, scale: f64, big: bool) -> Rig {
        let mut r = connect_rig(tag);
        if let Some((path, index)) = crate::text::fc_match("sans") {
            r.app.text.add_font(&path, index);
        }
        r.app.resized(w, h, scale);
        if big {
            r.app.text.set_size(crate::text::UI_PX * 2.0 * scale as f32, false);
        }
        r.app.dialog = Some(Dialog::Format(Box::new(FormatAsk::new(format_target()))));
        r
    }

    #[test]
    fn the_format_dialogs_note_keeps_at_least_the_usual_gap_and_nothing_moves_as_a_name_is_typed() {
        for (tag, w, h, scale, big) in format_sizes() {
            let mut r = format_rig(&format!("format-gap-{w}-{h}-{scale}-{big}"), w, h, scale, big);
            let row = r.app.px(size::DIALOG_LINE);
            let roomy = h == (800.0 * scale) as i32;
            let (l, first_buttons) = format_open(&mut r);
            let first = format_rects(&l);
            // Names the note says can't be used, then one that can: nothing moves.
            for name in ["Holiday photos 2026", "a/b", " x", "Fine"] {
                let a = format_ask(&mut r);
                a.name = Field::new(name);
                a.check();
                assert_eq!(a.name.error.is_some(), name != "Fine", "{tag}: {name}");
                let (l, buttons) = format_open(&mut r);
                assert_eq!((format_rects(&l), buttons), (first.clone(), first_buttons.clone()), "{tag}: {name:?} moved the dialog");
                assert!(l.name_lines.len() as i32 * row <= l.name_line.h, "{tag}: {name:?} fits its room");
            }
            // Picking another format, with a name it can use or one it can't: the dialog, its
            // title, the name, the formats and the buttons stay. The formats are at least the
            // usual gap under the note, whatever it says.
            for kind in [FsKind::Fat32, FsKind::Ext4, FsKind::Exfat] {
                for name in ["", "a/b"] {
                    let a = format_ask(&mut r);
                    a.pick(kind);
                    a.name = Field::new(name);
                    a.check();
                    let error = a.name.error.is_some();
                    let (l, buttons) = format_open(&mut r);
                    let tag = format!("{tag}: {kind:?} {name:?}");
                    assert_eq!((l.rect, l.top, l.name, l.kinds_view.view), (first.0, first.1, first.2, first.4), "{tag}: the formats moved");
                    assert_eq!(l.kinds, first.5, "{tag}: a format moved");
                    assert_eq!(buttons, first_buttons, "{tag}: the buttons moved");
                    let gap = l.kinds_view.view.y - l.name_line.bottom();
                    assert!(gap >= 0, "{tag}: the note clear of the formats");
                    assert!(l.kinds_view.view.bottom() <= buttons[0].y, "{tag}: the formats clear of the buttons");
                    if roomy {
                        assert!(gap >= r.app.px(spacing::SPACE_8), "{tag}: at least the usual gap");
                        let said = format_ask(&mut r).name_line();
                        let text = &mut r.app.text;
                        let shown = crate::connect::wrap(&said, l.name_line.w as f32, |s| text.measure(s)).len().max(crate::connect::wrap(kind.label_rule(), l.name_line.w as f32, |s| text.measure(s)).len()) as i32;
                        assert_eq!(l.name_line.h, row * shown, "{tag}: the note's room is what it says (error: {error})");
                    }
                }
            }
        }
    }

    #[test]
    fn the_format_warning_always_says_the_drive_will_be_erased_and_cant_be_undone() {
        // A drive with a long name, in the smallest window at 1x and 2x, and with text twice the
        // size: the partitions may go, and the note, but never what the warning must say.
        for (tag, w, h, scale, big) in format_sizes().into_iter().filter(|s| s.1 < 1000 * s.3 as i32) {
            for model in ["SanDisk Ultra", "Generic Mass-Storage USB3.0 Multi-Card Reader Device"] {
                let mut r = format_rig(&format!("format-warning-{w}-{h}-{scale}-{big}"), w, h, scale, big);
                format_ask(&mut r).target.model = model.into();
                let (l, buttons) = format_open(&mut r);
                let drawn = l.lines.join(" ");
                let tag = format!("{tag}: {model}");
                assert!(drawn.contains("erased") && drawn.contains("can't be undone."), "{tag}: {drawn:?}");
                assert!(!drawn.contains('…'), "{tag}: nothing of it cut: {drawn:?}");
                // Still all inside, in order, with a whole format showing.
                let t = r.app.px(44.0);
                assert!(l.rect.y >= 0 && l.rect.bottom() <= h && l.top + r.app.px(26.0) * (1 + l.lines.len() as i32) <= l.name.y, "{tag}: {l:?}", l = l.rect);
                assert!(l.kinds_view.view.h >= t && l.kinds_view.view.y >= l.name_line.bottom() && buttons.iter().all(|b| l.kinds_view.view.bottom() <= b.y), "{tag}: {:?}", l.kinds_view.view);
                // A name that can't be used still says why on screen, whatever else gives way.
                let a = format_ask(&mut r);
                a.name.text = "a/b".into();
                a.check();
                let why = a.name.error.clone().unwrap();
                let (l, buttons) = format_open(&mut r);
                assert!(!l.name_lines.is_empty() && why.starts_with(l.name_lines[0].trim_end_matches('…')), "{tag}: the reason shows: {:?}", l.name_lines);
                assert!(l.rect.bottom() <= h && buttons.iter().all(|b| l.name_line.bottom() <= b.y && l.kinds_view.view.bottom() <= b.y), "{tag}: still nothing under the buttons");
            }
        }
    }

    #[test]
    fn the_format_picked_where_exfat_cant_be_made_shows_when_the_dialog_opens() {
        for (tag, w, h, scale, big) in format_sizes() {
            for (missing, kind) in [(vec![FsKind::Exfat], FsKind::Fat32), (vec![FsKind::Exfat, FsKind::Fat32], FsKind::Ext4)] {
                let mut r = format_rig(&format!("format-open-{w}-{h}-{scale}-{big}"), w, h, scale, big);
                r.app.dialog = None;
                let mut target = format_target();
                target.missing = missing.into_iter().map(|k| (k, "needs a package".to_string())).collect();
                r.app.open_format(target);
                assert_eq!(format_ask(&mut r).kind, kind, "{tag}");
                let (l, _) = format_open(&mut r);
                let i = FsKind::ALL.iter().position(|k| *k == kind).unwrap();
                let (v, k) = (l.kinds_view.view, l.kinds[i]);
                assert!(k.y >= v.y && k.bottom() <= v.bottom(), "{tag}: {kind:?} shows whole: {k:?} in {v:?}");
            }
        }
    }

    #[test]
    fn a_names_errors_never_wrap_longer_than_its_formats_rule() {
        // The note's room is the picked format's rule, so a name's error must never need more.
        let names = ["a/b", "a\u{7}", " a", "a ", &"a".repeat(1000), "café", "NO NAME", "Holiday photos 2026", &"😀".repeat(500)];
        for (tag, w, h, scale, big) in format_sizes() {
            let mut r = format_rig(&format!("format-errors-{w}-{h}-{scale}-{big}"), w, h, scale, big);
            let (l, _) = format_open(&mut r);
            let width = l.name_line.w as f32;
            let text = &mut r.app.text;
            for kind in FsKind::ALL {
                let rule = crate::connect::wrap(kind.label_rule(), width, |s| text.measure(s)).len();
                for name in names {
                    if let Err(e) = kind.label(name) {
                        let said = crate::connect::wrap(&e, width, |s| text.measure(s)).len();
                        assert!(said <= rule, "{tag}: {kind:?}: {e:?} takes {said} lines, its rule {rule}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_format_dialogs_scrolling_leaves_other_dialogs_alone() {
        // A resize and the wheel look for the format dialog's formats; any other dialog stays.
        let mut r = format_rig("format-others", 480, 320, 1.0, false);
        r.app.dialog = Some(Dialog::ConfirmQuit { at: 0 });
        r.app.resized(500, 340, 1.0);
        r.app.input(Input::Scroll { lines: 1.0, pixels: 0.0 });
        assert!(matches!(r.app.dialog, Some(Dialog::ConfirmQuit { .. })), "kept");
    }

    #[test]
    fn every_format_can_be_seen_and_picked_in_the_smallest_window() {
        for (tag, w, h, scale, big) in format_sizes() {
            let mut r = format_rig(&format!("format-fit-{w}-{h}-{scale}-{big}"), w, h, scale, big);
            let t = r.app.px(44.0);
            let small = w < 1000;
            // From the keyboard: Tab to the formats, and down through them and round.
            r.key(k::KEY_Tab, "");
            r.key(k::KEY_Tab, "");
            assert_eq!(format_ask(&mut r).focus, FormatStop::Kind, "{tag}");
            for (step, kind) in [FsKind::Exfat, FsKind::Fat32, FsKind::Ext4, FsKind::Exfat, FsKind::Ext4, FsKind::Fat32].into_iter().enumerate() {
                if step > 0 {
                    r.key(if step < 4 { k::KEY_Down } else { k::KEY_Up }, "");
                }
                assert_eq!(format_ask(&mut r).kind, kind, "{tag}: step {step}");
                let i = FsKind::ALL.iter().position(|k| *k == kind).unwrap();
                let (l, buttons) = format_open(&mut r);
                let (v, row) = (l.kinds_view.view, l.kinds[i]);
                assert!(row.h == t && row.y >= v.y && row.bottom() <= v.bottom(), "{tag}: {kind:?} shows whole: {row:?} in {v:?}");
                assert!(v.y >= l.name_line.bottom() && v.bottom() <= l.rect.bottom() && buttons.iter().all(|b| v.bottom() <= b.y), "{tag}: {v:?} clear of the note and the buttons {buttons:?}");
                assert!(l.rect.y >= 0 && l.rect.bottom() <= h, "{tag}: in the window");
                // And by the pointer, where it shows.
                assert_eq!(r.app.hit(row.x + row.w / 2, row.y + row.h / 2), Hit::FormatKind(i), "{tag}: {kind:?}");
                if !small {
                    assert_eq!(l.kinds_view.most(), 0, "{tag}: all show, nothing scrolls");
                }
            }
            if !small {
                continue;
            }
            // The wheel scrolls them, over the dialog, and a row partly shown comes into view
            // whole when it's clicked.
            r.app.input(Input::Scroll { lines: -10.0, pixels: 0.0 });
            let (l, buttons) = format_open(&mut r);
            assert!(l.kinds_view.most() > 0 && l.kinds_view.scroll == 0, "{tag}: the formats scroll, back at the top");
            let last = l.kinds.len() - 1;
            assert!(!l.kinds_view.shows(last) || l.kinds[last].bottom() > l.kinds_view.view.bottom(), "{tag}: ext4 isn't all in view");
            r.app.input(Input::Scroll { lines: 10.0, pixels: 0.0 });
            let (l, _) = format_open(&mut r);
            assert_eq!(l.kinds_view.scroll, l.kinds_view.most(), "{tag}");
            assert!(l.kinds[last].bottom() == l.kinds_view.view.bottom(), "{tag}: ext4 at the bottom");
            // A click on the buttons still presses them: nothing of the formats is over them.
            let b = buttons[crate::format_drive::CANCEL];
            assert_eq!(r.app.hit(b.x + b.w / 2, b.y + 1), Hit::DialogButton(crate::format_drive::CANCEL), "{tag}");
            r.app.input(Input::Scroll { lines: -10.0, pixels: 0.0 });
            let (l, _) = format_open(&mut r);
            let v = l.kinds_view.view;
            let partly = (0..l.kinds.len()).find(|&i| l.kinds[i].y < v.bottom() && l.kinds[i].bottom() > v.bottom()).expect("one cut by the view's bottom");
            let y = (v.bottom() - 2).max(l.kinds[partly].y);
            r.app.input(Input::Move { x: (v.x + 20) as f64 / scale, y: y as f64 / scale });
            r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
            r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
            assert_eq!(format_ask(&mut r).kind, FsKind::ALL[partly], "{tag}: picked");
            let (l, _) = format_open(&mut r);
            assert!(l.kinds[partly].y >= l.kinds_view.view.y && l.kinds[partly].bottom() <= l.kinds_view.view.bottom(), "{tag}: now whole");
        }
    }

    #[test]
    fn empty_trash_and_quick_views_open_take_44_px() {
        use crate::preview::{Event, Found, Info};
        for (scale, large, t, tag) in target_cases() {
            let mut r = Rig::new(&format!("targets-trash-{tag}"));
            r.app.set_large_targets(large);
            r.app.resized((1000.0 * scale) as i32, (700.0 * scale) as i32, scale);
            trash_names(&mut r, &["a.txt"]);
            open_trash(&mut r);
            let (b, strip) = (r.app.empty_trash_rect().unwrap(), r.app.layout().trash_bar);
            assert_eq!((b.y, b.h, strip.h), (strip.y, t, t), "{tag}: the strip's full height");
            assert!(b.w >= t, "{tag}");
            for (x, y) in [(b.x, b.y), (b.right() - 1, b.bottom() - 1)] {
                assert_eq!(r.app.hit(x, y), Hit::EmptyTrash, "{tag}: ({x}, {y})");
            }
            let s = crate::a11y::Link::new().build(&mut r.app);
            assert_eq!(s.fixed.iter().find(|n| n.name == "Empty Trash").map(|n| n.rect), Some(b), "{tag}");
            // Quick View's Open, under a file it can't show.
            let mut r = viewer_rig(&format!("targets-open-{tag}"), "a");
            r.app.set_large_targets(large);
            r.app.resized((1000.0 * scale) as i32, (700.0 * scale) as i32, scale);
            let generation = r.app.preview_gen;
            let info = Info { mime: "application/octet-stream".into(), description: "Binary".into(), icon: crate::icons::Icon::Document, size: Some(1), modified: None, thumbnail: None, folder: None };
            r.app.on_msg(Msg::Preview(Event { generation, found: Found::Info(info) }));
            let open = r.app.info_open_rect().expect("Open");
            assert_eq!(open.h, t, "{tag}");
            assert!(open.w >= t && r.app.preview_rect().contains(open.x, open.y) && r.app.preview_rect().contains(open.right() - 1, open.bottom() - 1), "{tag}: {open:?}");
        }
    }

    #[test]
    fn with_larger_targets_every_place_eject_and_notice_button_is_44_square() {
        let mut r = drive_rig("targets-large-side");
        r.app.set_large_targets(true);
        let mount = r.root.join("media/PHOTOS");
        fs::create_dir_all(&mount).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&mount), false), stick(&r, Some("CARD"), None, false)]));
        let x = r.app.layout().sidebar.x + r.app.px(40.0);
        for i in 0..3 {
            let top = r.app.place_top(i);
            assert_eq!((r.app.hit(x, top), r.app.hit(x, top + 43)), (Hit::Place(i), Hit::Place(i)), "place {i} is 44 tall");
        }
        assert_eq!(r.app.place_top(2), r.app.place_top(1) + 44, "one under the other");
        for i in [1, 2] {
            let e = r.app.eject_rect(i).unwrap();
            assert_eq!((e.w, e.h), (44, 44), "{i}: {e:?}");
            assert_eq!((r.app.hit(e.x, e.y), r.app.hit(e.right() - 1, e.bottom() - 1)), (Hit::Eject(i), Hit::Eject(i)));
        }
        r.app.notice("one".into());
        r.app.notice("two".into());
        let (a, b) = (r.app.panel_close_rect(0), r.app.panel_close_rect(1));
        assert_eq!((a.w, a.h, b.y), (44, 44, a.bottom()), "44 square, the second right under the first");
        assert_eq!(r.app.layout().notices.h, 88);
        assert_eq!((r.app.hit(a.x, a.bottom() - 1), r.app.hit(b.x, b.y)), (Hit::NoticeClose(0), Hit::NoticeClose(1)));
        // A screen reader finds each where it's pressed.
        let s = crate::a11y::Link::new().build(&mut r.app);
        let rect = |name: &str| s.fixed.iter().find(|n| n.name == name).map(|n| n.rect);
        assert_eq!(rect("Home").map(|r| r.h), Some(44));
        assert_eq!(rect("Eject PHOTOS"), r.app.eject_rect(1));
        let dismiss: Vec<Rect> = s.fixed.iter().filter(|n| n.name == "Dismiss").map(|n| n.rect).collect();
        assert_eq!(dismiss, [a, b]);
    }

    #[test]
    fn with_larger_targets_rows_headings_crumbs_and_menu_items_are_44_tall() {
        let mut r = target_rig("targets-large-list", 5, true);
        // Tall enough for the whole menu at 44 an item.
        r.app.resized(1280, 1000, 1.0);
        let l = r.app.layout();
        let x = l.list.x + r.app.px(60.0);
        for i in 0..3 {
            let top = l.list.y + i * 44;
            assert_eq!((r.app.hit(x, top), r.app.hit(x, top + 43)), (Hit::Row(i as usize), Hit::Row(i as usize)));
        }
        assert_eq!((r.app.hit(x, l.header.y), r.app.hit(x, l.header.bottom() - 1)), (Hit::Header(SortKey::Name), Hit::Header(SortKey::Name)));
        for (i, (cx, w, _)) in r.app.crumbs().into_iter().enumerate() {
            assert!(w >= 44);
            assert_eq!((r.app.hit(cx, 0), r.app.hit(cx + w - 1, l.toolbar.bottom() - 1)), (Hit::Crumb(i), Hit::Crumb(i)), "crumb {i} across the toolbar's height");
        }
        r.app.input(Input::Move { x: x as f64, y: (l.list.y + 10) as f64 });
        r.app.input(Input::Button { button: BTN_RIGHT, pressed: true });
        r.app.input(Input::Button { button: BTN_RIGHT, pressed: false });
        let m = r.app.menu.as_ref().expect("a menu");
        let mr = r.app.menu_rect(m);
        let (n, seps) = (m.items.iter().filter(|i| !i.is_separator()).count() as i32, m.items.iter().filter(|i| i.is_separator()).count() as i32);
        assert_eq!(mr.h, n * 44 + seps * 9 + r.app.px(8.0));
        let ends: Vec<(usize, Rect)> = [0, m.items.len() - 1].into_iter().map(|i| (i, r.app.menu_item_rect(m, i))).collect();
        for (i, it) in ends {
            assert_eq!(it.h, 44);
            assert_eq!((r.app.hit(mr.x + 20, it.y), r.app.hit(mr.x + 20, it.y + 43)), (Hit::MenuItem(i), Hit::MenuItem(i)));
        }
        let s = crate::a11y::Link::new().build(&mut r.app);
        let items: Vec<Rect> = s.fixed.iter().filter(|n| n.role == crate::a11y::Role::MenuItem).map(|n| n.rect).collect();
        assert!(items.len() == n as usize && items.iter().all(|i| i.h == 44), "{items:?}");
        assert_eq!(s.rows.row_h, 44, "a screen reader finds the rows where they're drawn");
        let crumbs: Vec<Rect> = s.fixed.iter().filter(|n| n.role == crate::a11y::Role::Link && n.showing).map(|n| n.rect).collect();
        assert!(!crumbs.is_empty() && crumbs.iter().all(|c| c.h == 44 && c.w >= 44), "{crumbs:?}");
    }

    #[test]
    fn the_filter_box_takes_clicks_across_the_toolbars_height() {
        let mut r = target_rig("targets-filter", 3, false);
        r.app.start_filter("");
        let f = r.app.filter_rect().expect("the box");
        assert!(f.h < 44);
        let t = r.app.layout().toolbar;
        for y in [t.y, f.y + f.h / 2, t.bottom() - 1] {
            assert_eq!(r.app.hit(f.x + 5, y), Hit::FilterBox, "at {y}");
        }
        assert_ne!(r.app.hit(f.x - 1, t.y), Hit::FilterBox, "not left of it");
    }

    /// The context menu, opened by the pointer on the first row, in a `w` × `h` window.
    fn open_long_menu(r: &mut Rig, w: i32, h: i32) -> (Rect, usize) {
        r.app.resized(w, h, 1.0);
        let l = r.app.layout();
        r.app.input(Input::Move { x: (l.list.x + 60) as f64, y: (l.list.y + 10) as f64 });
        r.app.input(Input::Button { button: BTN_RIGHT, pressed: true });
        r.app.input(Input::Button { button: BTN_RIGHT, pressed: false });
        let m = r.app.menu.as_ref().expect("a menu");
        (r.app.menu_rect(m), m.items.len())
    }

    #[test]
    fn a_long_menu_in_a_short_window_keeps_44_px_items_and_scrolls() {
        for large in [false, true] {
            let mut r = target_rig(if large { "targets-short-menu-large" } else { "targets-short-menu" }, 3, large);
            let (mr, n) = open_long_menu(&mut r, 900, 300);
            assert!(n * 44 > 300, "{n} items");
            assert_eq!(r.app.menu_row_h(), 44, "large: {large}");
            assert!(mr.y >= 0 && mr.bottom() <= 300 && mr.h == 300, "as tall as the window, and in it: {mr:?}");
            let m = r.app.menu.as_ref().unwrap();
            let (above, below) = r.app.menu_scroller(m).cues();
            assert!(above.is_none() && below.is_some(), "only the cue below, at the top");
            let cue = below.unwrap();
            assert_eq!((cue.h, cue.bottom()), (20, mr.bottom() - 4));
            // Every item showing is 44 tall where it takes clicks.
            let v = r.app.menu_view(m);
            let first = r.app.menu_item_rect(m, 0);
            assert_eq!(r.app.hit(cue.x + 20, cue.y + 2), Hit::Popup, "the cue takes no clicks, and doesn't close the menu");
            assert_eq!((first.y, first.h), (v.y, 44));
            assert_eq!((r.app.hit(mr.x + 20, first.y), r.app.hit(mr.x + 20, first.bottom() - 1)), (Hit::MenuItem(0), Hit::MenuItem(0)));
            // The wheel scrolls it to the end, and no further.
            r.app.dirty = Rect::default();
            r.app.input(Input::Scroll { lines: 100.0, pixels: 0.0 });
            let m = r.app.menu.as_ref().unwrap();
            let most = r.app.menu_scroller(m).total() - v.h;
            assert_eq!(r.app.menu_scroller(m).scroll, most);
            assert!(r.app.dirty.intersects(mr), "repainted");
            let (above, below) = r.app.menu_scroller(m).cues();
            assert!(above.is_some() && below.is_none(), "only the cue above, at the end");
            let last = r.app.menu_item_rect(m, n - 1);
            assert_eq!(last.bottom(), v.bottom(), "the last item ends at the view's bottom");
            assert_eq!((r.app.hit(mr.x + 20, last.y), r.app.hit(mr.x + 20, last.bottom() - 1)), (Hit::MenuItem(n - 1), Hit::MenuItem(n - 1)), "and is pressed across its 44 px");
            // The wheel at the end does nothing, and repaints nothing.
            r.app.dirty = Rect::default();
            r.app.input(Input::Scroll { lines: 3.0, pixels: 0.0 });
            assert_eq!(r.app.dirty, Rect::default());
            // A screen reader finds each item where it is, those scrolled away not showing.
            let s = crate::a11y::Link::new().build(&mut r.app);
            let items: Vec<&crate::a11y::Node> = s.fixed.iter().filter(|n| n.role == crate::a11y::Role::MenuItem).collect();
            assert_eq!(items.len(), r.app.menu.as_ref().unwrap().items.iter().filter(|i| !i.is_separator()).count());
            assert!(items.iter().all(|i| i.rect.h == 44));
            assert!(!items[0].showing && items.last().unwrap().showing);
            // Pressing the last item does what it says.
            let action = r.app.menu.as_ref().unwrap().items[n - 1].action;
            assert_eq!(action, Action::DeleteForGood);
            r.app.input(Input::Move { x: (mr.x + 20) as f64, y: (last.y + 22) as f64 });
            assert_eq!(r.app.menu.as_ref().unwrap().at, n - 1, "hovered");
            // Taller, it all fits again, and isn't scrolled.
            r.app.resized(900, 2000, 1.0);
            let m = r.app.menu.as_ref().unwrap();
            assert_eq!((r.app.menu_scroller(m).scroll, r.app.menu_scroller(m).cues()), (0, (None, None)));
        }
    }

    #[test]
    fn the_keyboard_keeps_a_long_menus_item_in_view() {
        let mut r = target_rig("targets-menu-keys", 3, false);
        let (_, n) = open_long_menu(&mut r, 900, 250);
        let in_view = |r: &mut Rig| {
            let m = r.app.menu.as_ref().unwrap();
            let (v, i, at) = (r.app.menu_view(m), r.app.menu_item_rect(m, m.at), m.at);
            let (above, below) = r.app.menu_scroller(m).cues();
            // Whole, and clear of the cues.
            let top = above.map_or(v.y, |c| c.bottom());
            let bottom = below.map_or(v.bottom(), |c| c.y);
            assert!(i.y >= top && i.bottom() <= bottom, "item {at} at {i:?}, view {v:?}, cues {above:?} {below:?}");
            assert_eq!(r.app.hit(i.x + 20, i.y + 22), Hit::MenuItem(at), "and pressed where it shows");
        };
        // Down through every item, then wrapping to the top.
        for _ in 0..n + 1 {
            r.key(k::KEY_Down, "");
            in_view(&mut r);
        }
        r.key(k::KEY_End, "");
        assert_eq!(r.app.menu.as_ref().unwrap().at, n - 1);
        in_view(&mut r);
        assert!(r.app.menu_scroller(r.app.menu.as_ref().unwrap()).cues().1.is_none(), "no cue below the last");
        r.key(k::KEY_Home, "");
        let m = r.app.menu.as_ref().unwrap();
        assert_eq!((m.at, r.app.menu_scroller(m).scroll), (0, 0), "the first, with no cue above it");
        // Up from the top wraps to the last.
        r.key(k::KEY_Up, "");
        assert_eq!(r.app.menu.as_ref().unwrap().at, n - 1);
        in_view(&mut r);
        // A page at a time, down and up, stopping at either end on an item that can be pressed.
        r.key(k::KEY_Home, "");
        let page = (r.app.menu_view(r.app.menu.as_ref().unwrap()).h / 44) as usize;
        r.key(k::KEY_Page_Down, "");
        let m = r.app.menu.as_ref().unwrap();
        assert!(m.at >= page.min(n - 1) || !m.items[page.min(n - 1)].enabled, "a page on: {} of {page}", m.at);
        assert!(m.items[m.at].enabled);
        in_view(&mut r);
        for _ in 0..n {
            r.key(k::KEY_Page_Down, "");
            in_view(&mut r);
        }
        assert_eq!(r.app.menu.as_ref().unwrap().at, n - 1, "Page Down stops at the end");
        for _ in 0..n {
            r.key(k::KEY_Page_Up, "");
            in_view(&mut r);
        }
        let m = r.app.menu.as_ref().unwrap();
        assert_eq!(m.at, next_enabled(&m.items, usize::MAX, 1), "Page Up stops at the first");
    }

    /// The menu's item picked shows whole where it's drawn, clear of the cues, and is pressed
    /// there.
    fn assert_menu_pick_in_view(r: &mut Rig) {
        let m = r.app.menu.as_ref().unwrap();
        let (sc, at) = (r.app.menu_scroller(m), m.at);
        let i = sc.item(at);
        let (above, below) = sc.cues();
        let (top, bottom) = (above.map_or(sc.view.y, |c| c.bottom()), below.map_or(sc.view.bottom(), |c| c.y));
        assert!(i.y >= top && i.bottom() <= bottom, "item {at} at {i:?}, {sc:?}");
        assert_eq!(r.app.hit(i.x + 20, i.y + i.h / 2), Hit::MenuItem(at));
    }

    #[test]
    fn a_screen_reader_focusing_a_menu_item_scrolls_it_into_view() {
        let mut r = target_rig("targets-menu-a11y", 3, false);
        let (_, n) = open_long_menu(&mut r, 900, 250);
        r.app.a11y_menu_act(crate::a11y::Act::Focus(crate::a11y::MENU_ITEM0 + (n - 1) as u64));
        assert_eq!(r.app.menu.as_ref().unwrap().at, n - 1);
        assert_menu_pick_in_view(&mut r);
        let s = crate::a11y::Link::new().build(&mut r.app);
        let last = s.fixed.iter().find(|x| x.id == crate::a11y::MENU_ITEM0 + (n - 1) as u64).unwrap();
        assert!(last.showing && last.selected, "showing where it's read");
        r.app.a11y_menu_act(crate::a11y::Act::Focus(crate::a11y::MENU_ITEM0));
        assert_eq!(r.app.menu_scroller(r.app.menu.as_ref().unwrap()).scroll, 0, "and back to the first");
    }

    #[test]
    fn a_menus_padding_and_cues_take_no_clicks_and_close_nothing() {
        let mut r = target_rig("targets-menu-cue-clicks", 3, false);
        let (mr, n) = open_long_menu(&mut r, 900, 250);
        r.key(k::KEY_End, "");
        let m = r.app.menu.as_ref().unwrap();
        let (sc, at) = (r.app.menu_scroller(m), m.at);
        let (above, below) = sc.cues();
        let cue = above.expect("a cue above, scrolled to the end");
        assert!(below.is_none());
        // A right or left click on the cue, or on the padding, leaves the menu as it was.
        for (x, y) in [(cue.x + 30, cue.y + 5), (mr.x + 30, mr.y + 1), (mr.x + 30, mr.bottom() - 2)] {
            assert_eq!(r.app.hit(x, y), Hit::Popup, "at {x}, {y}");
            for button in [BTN_RIGHT, BTN_LEFT] {
                r.app.pointer = (x, y);
                r.app.button(button, true);
                r.app.button(button, false);
                let m = r.app.menu.as_ref().expect("still open");
                assert_eq!((m.items.len(), m.at, r.app.menu_scroller(m).scroll), (n, at, sc.scroll), "the same menu, as it was");
            }
        }
        // Outside it, a click still closes it.
        r.app.pointer = (mr.right() + 20, mr.y + 50);
        r.app.button(BTN_LEFT, true);
        r.app.button(BTN_LEFT, false);
        assert!(r.app.menu.is_none());
    }

    #[test]
    fn a_click_on_a_sidebar_menus_padding_keeps_the_sidebars_keyboard() {
        let mut r = pin_rig("pins-menu-padding", &["Projects", "Notes"]);
        r.key(k::KEY_F6, "");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Menu, "");
        let m = r.app.menu.as_ref().expect("the pin's menu");
        let mr = r.app.menu_rect(m);
        let side = r.app.side_focus();
        assert!(side.is_some());
        r.app.pointer = (mr.x + 30, mr.y + 1);
        r.app.button(BTN_LEFT, true);
        r.app.button(BTN_LEFT, false);
        assert!(r.app.menu.is_some() && r.app.side_focus() == side, "the menu open, and the sidebar still has the keyboard");
    }

    #[test]
    fn a_resize_keeps_a_long_menus_pick_in_view() {
        let mut r = target_rig("targets-menu-resize", 3, false);
        let (_, n) = open_long_menu(&mut r, 900, 300);
        r.key(k::KEY_End, "");
        assert_menu_pick_in_view(&mut r);
        for (w, h, scale) in [(900, 250, 1.0), (900, 600, 2.0), (900, 450, 1.5), (900, 2000, 1.0), (900, 250, 1.0)] {
            r.app.resized(w, h, scale);
            assert_eq!(r.app.menu.as_ref().unwrap().at, n - 1);
            assert_menu_pick_in_view(&mut r);
            let m = r.app.menu.as_ref().unwrap();
            assert_eq!(m.scroll, r.app.menu_scroller(m).scroll, "held to what it can be at {w}x{h}@{scale}");
        }
    }

    #[test]
    fn dialog_buttons_menu_items_and_suggestions_are_44_by_default() {
        // At 1x and 2x, larger targets off and on: never less than 44 logical px, and never
        // grown past it twice.
        for (scale, large) in [(1.0, false), (2.0, false), (1.0, true), (2.0, true)] {
            let mut r = target_rig(&format!("targets-44-{scale}-{large}"), 3, large);
            r.app.resized(1000, 800, scale);
            let t = r.app.px(44.0);
            for d in [Dialog::ConfirmQuit { at: 1 }, Dialog::ConfirmDelete { paths: vec![PathBuf::from("a")], at: 0, empty: false }] {
                let rects = r.app.dialog_button_rects(&d);
                assert!(!rects.is_empty() && rects.iter().all(|b| b.h == t && b.w >= t), "{scale} {large}: {rects:?}");
            }
            assert_eq!(r.app.menu_row_h(), t);
            // The path suggestions, as typing a path offers them.
            r.app.suggest = Some(crate::connect::Suggest { items: vec!["~/a/".into(), "~/b/".into()], at: None, typed: "~/".into(), folders: true, more: 0 });
            let (_, row) = r.app.suggestions_rect().expect("offered");
            assert_eq!(row, t);
            // The chooser's and Open With's buttons are in their own tests; here, the bar.
        }
    }

    #[test]
    fn turning_larger_targets_on_and_off_keeps_the_top_row_and_repaints() {
        let mut r = target_rig("targets-toggle", 200, false);
        r.app.scroll_to(26.0 * 40.0);
        assert_eq!(r.app.scroll, 26.0 * 40.0);
        r.app.dirty = Rect::default();
        r.app.set_large_targets(true);
        assert_eq!(r.app.scroll, 44.0 * 40.0, "row 40 still at the top");
        assert_eq!(r.app.dirty, FULL, "all of it repainted");
        r.app.set_large_targets(false);
        assert_eq!(r.app.scroll, 26.0 * 40.0);
        // Near the end, the list can't scroll as far once its rows are smaller.
        r.app.set_large_targets(true);
        let end = r.app.max_scroll_in(Pane::List);
        r.app.scroll_to(end);
        r.app.set_large_targets(false);
        assert_eq!(r.app.scroll, r.app.max_scroll_in(Pane::List));
        // The same setting again does nothing.
        r.app.dirty = Rect::default();
        r.app.set_large_targets(false);
        assert!(r.app.dirty.is_empty());
    }

    // ---- The folder showing deleted or moved ----

    impl Rig {
        /// Watches folders as the window does, reloading on a change.
        fn watching(&mut self) {
            self.app.watch = Some(Arc::new(Watch::threaded().unwrap()));
        }

        fn pump_watching(&mut self, what: &str, done: impl Fn(&App) -> bool) {
            let end = Instant::now() + Duration::from_secs(10);
            while !done(&self.app) {
                assert!(Instant::now() < end, "timed out: {what}");
                if let Ok(m) = self.rx.recv_timeout(Duration::from_millis(20)) {
                    self.app.on_msg(m);
                }
                if self.app.watch.as_ref().is_some_and(|w| w.drain()) {
                    self.app.folder_changed();
                }
                self.app.on_timer(Instant::now());
            }
        }

        fn gone_labels(&mut self) -> Vec<String> {
            self.app.gone_buttons().into_iter().map(|b| b.1).collect()
        }
    }

    fn gone_looked(a: &App) -> bool {
        !a.loading && a.gone.as_ref().is_some_and(|g| g.looked)
    }

    #[test]
    fn a_folder_deleted_while_showing_says_so_once_and_offers_the_folder_above() {
        let mut r = Rig::new("gone-deleted");
        let dir = r.work().join("a/b");
        fs::create_dir_all(dir.join("c")).unwrap();
        fs::write(dir.join("x.txt"), "x").unwrap();
        r.open(r.work());
        r.app.navigate(dir.clone(), None);
        r.pump_until("loaded", |a| !a.loading);
        fs::remove_dir_all(r.work().join("a")).unwrap();
        r.app.reload();
        r.pump_until("found gone", gone_looked);
        assert_eq!(r.app.list_message().unwrap().0, "This folder was deleted or moved");
        assert_eq!(r.app.dir, dir, "it stays where it was");
        assert_eq!(r.gone_labels(), ["Go to “work”"], "the nearest folder above that's there");
        assert_eq!(r.app.gone_said, (1, "This folder was deleted or moved".to_string()));
        // Reloading again, as a change above it does, isn't heard again.
        r.app.reload();
        r.pump_until("reloaded", |a| !a.loading);
        assert_eq!(r.app.gone_said.0, 1);
        // Go to is at least 44 px, and goes there.
        let (b, _, rect) = r.app.gone_buttons().remove(0);
        assert!(rect.h >= 44 && rect.w >= 44, "{rect:?}");
        assert_eq!(r.app.hit(rect.x + rect.w / 2, rect.y + rect.h - 1), Hit::Gone(b));
        r.app.pointer = (rect.x + rect.w / 2, rect.y + rect.h / 2);
        r.app.button(BTN_LEFT, true);
        r.app.button(BTN_LEFT, false);
        r.pump_until("went", |a| !a.loading && a.dir == r_work(a));
        assert!(r.app.gone.is_none() && r.app.gone_buttons().is_empty());
        assert!(r.app.history.can_go_back(), "Back still goes to it");
    }

    fn r_work(a: &App) -> PathBuf {
        a.trash_dir.parent().and_then(Path::parent).and_then(Path::parent).unwrap().join("work")
    }

    #[test]
    fn a_folder_moved_to_the_trash_offers_restore_from_the_keyboard_and_comes_back_by_itself() {
        use crate::a11y::{Focus as Has, GONE_GO_TO, GONE_RESTORE, Role};
        let mut r = Rig::new("gone-trashed");
        r.watching();
        let dir = r.work().join("Projects");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("plan.txt"), "x").unwrap();
        r.open(dir.clone());
        let mut cfg = TrashConfig::new(&r.root.join("data"), 1000);
        cfg.mount_of = Arc::new(|_| None);
        gannet_core::trash::trash(&cfg, &dir).unwrap();
        r.pump_watching("found in the Trash", gone_looked);
        assert_eq!(r.app.list_message().unwrap().0, "This folder was moved to the Trash");
        assert_eq!(r.gone_labels(), ["Go to “work”", "Restore"]);
        assert_eq!(r.app.gone_said, (2, "This folder was moved to the Trash".to_string()), "said at once, and again when the Trash answered");
        // Both are labelled buttons a screen reader can reach.
        let s = snapshot(&mut r);
        let (restore, go) = (s.get(GONE_RESTORE).unwrap(), s.get(GONE_GO_TO).unwrap());
        assert_eq!((restore.role, restore.name.as_str(), go.role, go.name.as_str()), (Role::PushButton, "Restore", Role::PushButton, "Go to “work”"));
        assert!(s.news_since(&s).is_empty());
        // Tab goes round the buttons, in the order they're drawn, and back to the list.
        r.key(k::KEY_Tab, "");
        assert_eq!(snapshot(&mut r).focus, Has::Node(GONE_GO_TO));
        r.key(k::KEY_Tab, "");
        assert_eq!(snapshot(&mut r).focus, Has::Node(GONE_RESTORE));
        r.key(k::KEY_Tab, "");
        assert_eq!(snapshot(&mut r).focus, Has::Node(crate::a11y::LIST));
        r.app.key(k::KEY_ISO_Left_Tab, "", Mods { shift: true, ..Mods::default() });
        assert_eq!(snapshot(&mut r).focus, Has::Node(GONE_RESTORE));
        r.key(k::KEY_Left, "");
        assert_eq!(snapshot(&mut r).focus, Has::Node(GONE_GO_TO));
        r.key(k::KEY_Right, "");
        // Pressed twice, as a double-press does: one job, as the second would only fail.
        r.key(k::KEY_Return, "");
        r.key(k::KEY_Return, "");
        assert_eq!(r.app.jobs.len(), 1, "one restore");
        r.pump_watching("restored, and the list back by itself", |a| a.jobs.is_empty() && !a.loading && a.gone.is_none() && a.rows.len() == 1);
        assert_eq!(fs::read(dir.join("plan.txt")).unwrap(), b"x");
        assert_eq!(r.app.dir, dir);
        assert!(r.app.notices.is_empty(), "{:?}", r.app.notices);
    }

    #[test]
    fn a_folder_made_again_shows_by_itself() {
        let mut r = Rig::new("gone-recreated");
        r.watching();
        let dir = r.work().join("a/b");
        fs::create_dir_all(&dir).unwrap();
        r.open(dir.clone());
        fs::remove_dir_all(r.work().join("a")).unwrap();
        r.pump_watching("found gone", gone_looked);
        // One watch, on the nearest folder above, and nothing on a timer.
        assert_eq!(r.app.watch.as_ref().unwrap().watched(), [r.work()]);
        r.app.on_timer(Instant::now() + Duration::from_secs(10));
        assert_eq!(r.app.next_deadline(), None);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("new.txt"), "x").unwrap();
        r.pump_watching("back by itself", |a| !a.loading && a.gone.is_none() && a.rows.len() == 1);
        assert_eq!(r.row_names(), ["new.txt"]);
        assert_eq!(r.app.watch.as_ref().unwrap().watched(), watch_set(&dir), "the folder, and each folder above it on its disk for it going");
        // Leaving a gone folder leaves nothing watching it or above it.
        fs::remove_dir_all(r.work().join("a")).unwrap();
        r.pump_watching("gone again", gone_looked);
        let elsewhere = r.root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        r.app.navigate(elsewhere.clone(), None);
        r.pump_watching("left", |a| !a.loading && a.gone.is_none());
        assert_eq!(r.app.watch.as_ref().unwrap().watched(), watch_set(&elsewhere));
    }

    /// What's watched while a folder shows: it, and each folder above it up to the top of its disk.
    fn watch_set(dir: &Path) -> Vec<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &Path| fs::metadata(p).unwrap().dev();
        std::iter::once(dir).chain(dir.ancestors().skip(1).take_while(|a| dev(a) == dev(dir))).map(Path::to_path_buf).collect()
    }

    #[test]
    fn a_folder_above_moved_to_the_trash_or_deleted_is_noticed_and_restore_brings_back_that_one() {
        let mut r = Rig::new("gone-above");
        r.watching();
        let middle = r.work().join("New Folder/New Folder");
        let dir = middle.join("New Folder");
        fs::create_dir_all(&dir).unwrap();
        r.open(dir.clone());
        assert_eq!(r.app.watch.as_ref().unwrap().watched(), watch_set(&dir));
        // Two folders up, as another window's Delete does. The folder showing is empty, and held
        // open, so it hears nothing itself.
        let mut cfg = TrashConfig::new(&r.root.join("data"), 1000);
        cfg.mount_of = Arc::new(|_| None);
        let t = gannet_core::trash::trash(&cfg, &middle).unwrap();
        r.pump_watching("found in the Trash", gone_looked);
        assert_eq!(r.app.list_message().unwrap().0, "This folder was moved to the Trash");
        assert_eq!(r.app.gone.as_ref().unwrap().trashed, Some(t), "the folder above is what's restored");
        assert_eq!(r.gone_labels(), ["Go to “New Folder”", "Restore"]);
        r.key(k::KEY_Tab, "");
        r.key(k::KEY_Tab, "");
        r.key(k::KEY_Return, "");
        r.pump_watching("restored, and back by itself", |a| a.jobs.is_empty() && !a.loading && a.gone.is_none() && a.listing.is_some());
        assert!(dir.is_dir() && r.app.notices.is_empty(), "{:?}", r.app.notices);
        // Deleted from outside, two folders up.
        fs::remove_dir_all(&middle).unwrap();
        r.pump_watching("found gone", gone_looked);
        assert_eq!(r.app.list_message().unwrap().0, "This folder was deleted or moved");
        assert_eq!(r.gone_labels(), ["Go to “New Folder”"]);
        assert_eq!(r.app.gone.as_ref().unwrap().above, r.work().join("New Folder"));
    }

    #[test]
    fn getting_the_keyboard_back_notices_a_folder_put_in_the_place_of_the_one_showing() {
        let mut r = Rig::new("gone-focus");
        let dir = r.work().join("d");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        // Nothing watches here, as nothing can see a disk unmounted under a folder.
        fs::rename(&dir, r.work().join("old")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("new.txt"), "x").unwrap();
        r.app.input(Input::Focus(true));
        r.pump_until("looked again", |a| !a.loading && a.rows.len() == 1);
        assert_eq!(r.row_names(), ["new.txt"]);
        // The same folder, looked at again, isn't read again.
        let loads = r.app.loads();
        r.app.input(Input::Focus(true));
        std::thread::sleep(Duration::from_millis(200));
        r.pump_until("idle", |a| !a.loading);
        assert_eq!(r.app.loads(), loads);
    }

    #[test]
    fn only_a_folder_that_showed_and_went_gets_the_message() {
        let mut r = Rig::new("gone-only");
        // A path that was never there keeps the system's words.
        r.open(r.work().join("nope"));
        assert!(r.app.gone.is_none());
        assert_eq!(r.app.list_message().unwrap().0, "Can't open this folder: No such file or directory");
        // A folder that became a file has gone.
        let dir = r.work().join("d");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        fs::remove_dir(&dir).unwrap();
        fs::write(&dir, "now a file").unwrap();
        r.app.reload();
        r.pump_until("found gone", gone_looked);
        assert_eq!(r.app.list_message().unwrap().0, "This folder was deleted or moved");
        // One that can't be read any more says why.
        let locked = r.work().join("locked");
        fs::create_dir(&locked).unwrap();
        r.open(locked.clone());
        fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        r.app.reload();
        r.pump_until("reloaded", |a| !a.loading);
        fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert!(r.app.gone.is_none());
        assert_eq!(r.app.list_message().unwrap().0, "Can't open this folder: Permission denied");
    }

    #[test]
    fn a_folder_gone_and_back_unreadable_says_why_not_that_its_gone() {
        let mut r = Rig::new("gone-then-denied");
        r.watching();
        let dir = r.work().join("d");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        fs::remove_dir(&dir).unwrap();
        r.pump_watching("found gone", gone_looked);
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        r.pump_watching("reloaded", |a| !a.loading && a.gone.is_none());
        fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert_eq!(r.app.list_message().unwrap().0, "Can't open this folder: Permission denied");
        assert!(r.app.gone_buttons().is_empty());
    }

    #[test]
    fn in_a_file_dialog_tab_reaches_the_buttons_and_goes_on_to_the_name() {
        use crate::a11y::{Focus as Has, GONE_GO_TO};
        let mut r = Rig::new("gone-chooser");
        let spec = crate::chooser::Spec { mode: crate::chooser::Mode::Save, ..crate::chooser::Spec::default() };
        r.app.chooser = Some(crate::chooser::Chooser::new(spec, &[], None));
        let dir = r.work().join("d");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        let mut cfg = TrashConfig::new(&r.root.join("data"), 1000);
        cfg.mount_of = Arc::new(|_| None);
        gannet_core::trash::trash(&cfg, &dir).unwrap();
        r.app.reload();
        r.pump_until("found gone", gone_looked);
        assert_eq!(r.gone_labels(), ["Go to “work”"], "a file dialog only picks, so it offers no Restore");
        r.app.chooser.as_mut().unwrap().name_focused = false;
        r.key(k::KEY_Tab, "");
        assert_eq!(snapshot(&mut r).focus, Has::Node(GONE_GO_TO));
        // Past the last button, Tab goes on to the name, and from there back to the list.
        r.key(k::KEY_Tab, "");
        assert!(r.app.chooser.as_ref().unwrap().name_focused && r.app.gone.as_ref().unwrap().focus.is_none());
        r.key(k::KEY_Tab, "");
        assert!(!r.app.chooser.as_ref().unwrap().name_focused);
        r.app.key(k::KEY_ISO_Left_Tab, "", Mods { shift: true, ..Mods::default() });
        assert_eq!(snapshot(&mut r).focus, Has::Node(GONE_GO_TO));
        // Shift+Tab from the first button goes back to the list, as Tab from the list came.
        r.app.key(k::KEY_ISO_Left_Tab, "", Mods { shift: true, ..Mods::default() });
        assert!(r.app.gone.as_ref().unwrap().focus.is_none() && !r.app.chooser.as_ref().unwrap().name_focused);
        r.key(k::KEY_Tab, "");
        r.key(k::KEY_Return, "");
        r.pump_until("went", |a| !a.loading && a.dir == a.trash_dir.parent().unwrap().parent().unwrap().parent().unwrap().join("work"));
    }

    #[test]
    fn a_look_at_the_folder_already_under_way_isnt_started_again() {
        let mut r = Rig::new("gone-check-once");
        let dir = r.work().join("d");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        fs::rename(&dir, r.work().join("old")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("new.txt"), "x").unwrap();
        // One stuck on a disk that stopped answering.
        r.app.checking.store(true, Ordering::Release);
        let loads = r.app.loads();
        r.app.input(Input::Focus(true));
        std::thread::sleep(Duration::from_millis(200));
        r.pump_until("idle", |a| !a.loading);
        assert_eq!(r.app.loads(), loads, "no second look while one is under way");
        r.app.checking.store(false, Ordering::Release);
        r.app.input(Input::Focus(true));
        r.pump_until("looked", |a| !a.loading && a.rows.len() == 1);
        assert!(!r.app.checking.load(Ordering::Acquire));
        assert!(gannet_core::mounts::inodes_may_change("fuse.gvfsd-fuse") && gannet_core::mounts::inodes_may_change("cifs") && !gannet_core::mounts::inodes_may_change("ext4"));
    }

    #[test]
    fn a_late_answer_from_the_trash_is_dropped_and_the_message_is_said_once() {
        let mut r = Rig::new("gone-late");
        let dir = r.work().join("d");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        fs::remove_dir(&dir).unwrap();
        r.app.reload();
        r.pump_until("found gone", gone_looked);
        r.app.reload();
        r.pump_until("looked again", |a| gone_looked(a) && a.gone.as_ref().unwrap().looking > 0);
        assert_eq!(r.app.gone_said.0, 1, "looked at twice, said once");
        let fake = gannet_core::trash::Trashed { original: dir.clone(), file: r.root.join("x"), info: r.root.join("y") };
        r.app.on_msg(Msg::GoneLooked { dir: dir.clone(), looking: 0, trashed: Some(fake) });
        assert_eq!(r.app.list_message().unwrap().0, "This folder was deleted or moved", "an older look's answer");
        assert_eq!(r.app.gone_said.0, 1);
    }

    #[test]
    fn back_to_a_folder_trashed_while_away_offers_restore() {
        let mut r = Rig::new("gone-back");
        let dir = r.work().join("Projects");
        fs::create_dir_all(dir.join("2026")).unwrap();
        r.open(dir.clone());
        r.app.navigate(r.work(), None);
        r.pump_until("up", |a| !a.loading);
        let mut cfg = TrashConfig::new(&r.root.join("data"), 1000);
        cfg.mount_of = Arc::new(|_| None);
        gannet_core::trash::trash(&cfg, &dir).unwrap();
        r.app.cache.clear();
        r.app.go_back();
        r.pump_until("found gone", gone_looked);
        assert_eq!(r.app.list_message().unwrap().0, "This folder was moved to the Trash");
        assert_eq!(r.gone_labels(), ["Go to “work”", "Restore"]);
        r.app.press_gone(GoneButton::Restore);
        r.pump_until("restored", |a| a.jobs.is_empty());
        assert!(dir.join("2026").is_dir());
        // A path typed that was never there isn't a folder gone.
        r.app.navigate(r.work().join("never"), None);
        r.pump_until("tried", |a| !a.loading);
        assert!(r.app.gone.is_none());
    }

    #[test]
    fn in_the_smallest_window_the_buttons_stay_44_px_and_inside_the_list() {
        let mut r = Rig::new("gone-small");
        let dir = r.work().join("a folder with a name far too long to fit beside a Restore button/inner");
        fs::create_dir_all(&dir).unwrap();
        r.open(dir.clone());
        let mut cfg = TrashConfig::new(&r.root.join("data"), 1000);
        cfg.mount_of = Arc::new(|_| None);
        gannet_core::trash::trash(&cfg, &dir).unwrap();
        r.app.reload();
        r.pump_until("found gone", gone_looked);
        r.app.resized(480, 320, 1.0);
        let list = r.app.layout().list;
        let b = r.app.gone_buttons();
        assert_eq!(b.len(), 2);
        for (_, label, rect) in &b {
            assert!(rect.w >= 44 && rect.h >= 44, "{label}: {rect:?}");
            assert!(rect.x >= list.x && rect.right() <= list.right() && rect.y >= list.y && rect.bottom() <= list.bottom(), "{label}: {rect:?} outside {list:?}");
        }
        assert!(b[0].2.intersect(b[1].2).is_empty(), "{b:?}");
    }

    #[test]
    fn back_to_a_path_typed_that_never_was_keeps_the_plain_message() {
        let mut r = Rig::new("gone-never");
        r.open(r.work());
        r.app.navigate(r.work().join("never"), None);
        r.pump_until("tried", |a| !a.loading);
        r.app.navigate(r.work(), None);
        r.pump_until("back home", |a| !a.loading);
        r.app.go_back();
        r.pump_until("tried again", |a| !a.loading);
        assert!(r.app.gone.is_none());
        assert_eq!(r.app.list_message().unwrap().0, "Can't open this folder: No such file or directory");
    }

    #[test]
    fn back_to_a_folder_finds_only_what_was_trashed_after_it_showed() {
        let mut r = Rig::new("gone-since");
        let dir = r.work().join("Projects");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        r.app.navigate(r.work(), None);
        r.pump_until("up", |a| !a.loading);
        let mut cfg = TrashConfig::new(&r.root.join("data"), 1000);
        cfg.mount_of = Arc::new(|_| None);
        let t = gannet_core::trash::trash(&cfg, &dir).unwrap();
        // As if it was trashed an hour before it last showed: an older item of the same path.
        let text = fs::read_to_string(&t.info).unwrap();
        let date = text.lines().find_map(|l| l.strip_prefix("DeletionDate=")).unwrap().to_string();
        let older = gannet_core::time::Local::parse_rfc3339_local(&date).and_then(gannet_core::time::from_local).unwrap() - 3600;
        r.app.seen.iter_mut().filter(|(d, _)| *d == dir).for_each(|(_, t)| *t = older + 7200);
        r.app.cache.clear();
        r.app.go_back();
        r.pump_until("found gone", gone_looked);
        assert_eq!(r.app.list_message().unwrap().0, "This folder was deleted or moved");
        assert_eq!(r.gone_labels(), ["Go to “work”"]);
    }

    #[test]
    fn the_message_and_go_to_show_before_the_trash_answers() {
        let mut r = Rig::new("gone-at-once");
        let dir = r.work().join("d");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        fs::remove_dir(&dir).unwrap();
        r.app.reload();
        // The load's answer, without the Trash's.
        r.pump_until("found gone", |a| a.gone.is_some());
        r.app.gone.as_mut().unwrap().looking = u64::MAX;
        assert_eq!(r.app.list_message().unwrap().0, "This folder was deleted or moved");
        assert_eq!(r.gone_labels(), ["Go to “work”"]);
        assert_eq!(r.app.gone_said.0, 1, "said at once");
        // Each look has its own number, which only grows, so one from before can't match a later.
        let first = r.app.gone_looks;
        r.app.reload();
        r.pump_until("looked again", |a| !a.loading && a.gone_looks > first);
    }

    #[test]
    fn taking_out_the_drive_lets_go_of_a_gone_folder_held_open() {
        let mut r = Rig::new("gone-eject");
        let real = r.root.join("drive/dir");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, r.work().join("link")).unwrap();
        let dir = r.work().join("link");
        r.open(dir.clone());
        fs::remove_dir(&real).unwrap();
        r.app.reload();
        r.pump_until("found gone", |a| a.gone.is_some());
        assert!(r.app.drop_held(&[r.root.join("drive")], false), "the gone folder is held on the drive");
    }

    #[test]
    fn restore_arriving_leaves_go_to_where_it_was_and_a_click_elsewhere_takes_the_keyboard() {
        let mut r = Rig::new("gone-stable");
        let dir = r.work().join("d");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        let mut cfg = TrashConfig::new(&r.root.join("data"), 1000);
        cfg.mount_of = Arc::new(|_| None);
        let t = gannet_core::trash::trash(&cfg, &dir).unwrap();
        r.app.reload();
        r.pump_until("found gone", |a| a.gone.is_some());
        let looking = r.app.gone.as_ref().unwrap().looking;
        // As the window shows it before the Trash answers, then after.
        r.app.gone.as_mut().unwrap().trashed = None;
        let before = r.app.gone_buttons();
        r.app.on_msg(Msg::GoneLooked { dir: dir.clone(), looking, trashed: Some(t) });
        let after = r.app.gone_buttons();
        assert_eq!((after[0].0, after[0].2), (GoneButton::GoTo, before[0].2), "Go to stays put");
        assert_eq!(after[1].0, GoneButton::Restore);
        assert!(after[1].2.x > after[0].2.right() || after[1].2.y > after[0].2.bottom(), "Restore after it");
        // With a button holding the keyboard, a click on the path bar takes it away.
        r.key(k::KEY_Tab, "");
        assert!(r.app.gone.as_ref().unwrap().focus.is_some());
        let bar = r.app.layout().toolbar;
        r.app.pointer = (bar.x + bar.w / 2, bar.y + bar.h / 2);
        r.app.button(BTN_LEFT, true);
        r.app.button(BTN_LEFT, false);
        assert!(r.app.gone.as_ref().is_none_or(|g| g.focus.is_none()));
    }

    #[test]
    fn no_new_folder_in_a_folder_thats_gone() {
        let mut r = Rig::new("gone-no-new-folder");
        let dir = r.work().join("d");
        fs::create_dir(&dir).unwrap();
        r.open(dir.clone());
        fs::remove_dir(&dir).unwrap();
        r.app.reload();
        r.pump_until("found gone", gone_looked);
        r.app.key(k::KEY_N, "", CTRL_SHIFT);
        assert!(matches!(r.app.edit, Edit::None), "no name field beside the gone buttons");
        assert_eq!(r.app.notices, ["This folder is gone, so nothing can be made in it"]);
        assert_eq!(r.gone_labels(), ["Go to “work”"]);
        // Nor from the menu.
        r.app.keyboard_menu();
        let item = r.app.menu.as_ref().and_then(|m| m.items.iter().find(|i| i.action == Action::NewFolder)).map(|i| i.enabled);
        assert_ne!(item, Some(true), "New folder offered in a folder that's gone");
    }

    // ---- The shorter context menu (ALI-3112) ----

    /// The list's menu as it'd open now, with "-" for each separator.
    fn menu_labels(r: &Rig) -> Vec<&'static str> {
        r.app.context_items().iter().map(|m| if m.is_separator() { "-" } else { m.label }).collect()
    }

    /// Recent, listing `names` from the work folder.
    fn open_recent(r: &mut Rig, names: &[&str]) {
        let marks: String = names
            .iter()
            .map(|n| {
                fs::write(r.work().join(n), "x").unwrap();
                format!("<bookmark href=\"{}\" visited=\"2026-01-01T00:00:00Z\"/>", gannet_core::uri::to_file_uri(&r.work().join(n)))
            })
            .collect();
        fs::create_dir_all(r.root.join("data")).unwrap();
        fs::write(r.root.join("data/recently-used.xbel"), format!("<xbel>{marks}</xbel>")).unwrap();
        let recent = r.app.recent_file.clone();
        r.open(recent);
        assert!(r.app.is_recent_view());
    }

    /// The menu opened by the pointer at a place, as a right-click there does.
    fn right_click(r: &mut Rig, x: i32, y: i32) {
        move_to(r, x, y);
        r.app.input(Input::Button { button: BTN_RIGHT, pressed: true });
        r.app.input(Input::Button { button: BTN_RIGHT, pressed: false });
    }

    fn move_to(r: &mut Rig, x: i32, y: i32) {
        let s = r.app.scale;
        r.app.input(Input::Move { x: x as f64 / s, y: y as f64 / s });
    }

    fn press_at(r: &mut Rig, x: i32, y: i32) {
        move_to(r, x, y);
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
    }

    /// Where the open menu's item with `label` is.
    fn menu_item(r: &Rig, label: &str) -> Rect {
        let m = r.app.menu.as_ref().expect("a menu");
        let i = m.items.iter().position(|i| i.label == label).unwrap_or_else(|| panic!("{label} not in the menu"));
        r.app.menu_item_rect(m, i)
    }

    fn submenu_item(r: &Rig, label: &str) -> Rect {
        let s = r.app.menu.as_ref().and_then(|m| m.sub.as_deref()).expect("a submenu");
        let i = s.items.iter().position(|i| i.label == label).unwrap();
        r.app.menu_item_rect(s, i)
    }

    #[test]
    fn a_folders_menu_has_what_can_be_done_to_the_files_selected_or_in_the_folder() {
        let mut r = Rig::new("menu-split-folder");
        fs::write(r.work().join("a.txt"), "a").unwrap();
        fs::write(r.work().join("b.zip"), "b").unwrap();
        fs::create_dir(r.work().join("d")).unwrap();
        r.open(r.work());
        r.select("a.txt");
        assert_eq!(menu_labels(&r), ["Open", "Open with…", "Preview", "Compress to ZIP", "-", "Cut", "Copy", "Rename", "-", "Move to Trash", "Delete for good"]);
        r.select("b.zip");
        assert_eq!(menu_labels(&r)[..6], ["Open", "Open with…", "Preview", "Extract", "Compress to ZIP", "-"], "Extract when it applies");
        r.select("d");
        assert_eq!(menu_labels(&r)[..5], ["Open", "Open in new tab", "Preview", "Compress to ZIP", "-"], "no Open with… for a folder");
        // Several, of which one is a folder: Rename renames them together.
        r.app.select_all();
        assert_eq!(menu_labels(&r), ["Open", "Open in new tab", "Preview", "Compress to ZIP", "-", "Cut", "Copy", "Rename", "-", "Move to Trash", "Delete for good"]);
        assert!(r.app.context_items().iter().all(|i| i.enabled || i.is_separator()), "nothing that can't be pressed");
        r.app.clear_selection();
        assert_eq!(menu_labels(&r), ["Paste", "New folder", "-", "Sort by", "Show hidden files", "-", "Reload", "New tab", "New window"]);
        // Undo once there's something to undo, and Redo once something's undone.
        r.select("a.txt");
        r.key(k::KEY_Delete, "");
        r.idle();
        r.app.clear_selection();
        assert_eq!(menu_labels(&r)[9..], ["-", "Undo"]);
        r.ctrl(k::KEY_z);
        r.idle();
        r.app.clear_selection();
        assert_eq!(menu_labels(&r)[9..], ["-", "Redo"]);
        r.app.show_hidden = true;
        assert!(menu_labels(&r).contains(&"Hide hidden files"));
    }

    #[test]
    fn open_in_terminal_is_with_the_files_for_one_folder_and_with_the_folder_otherwise() {
        let mut r = Rig::new("menu-split-terminal");
        let bin = r.root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let exec = bin.join("xdg-terminal-exec");
        fs::write(&exec, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&exec, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        r.app.terminal = gannet_core::terminal::Terminal::find(Some(bin.as_os_str()), None);
        assert!(r.app.terminal.is_some());
        fs::create_dir(r.work().join("d")).unwrap();
        r.open(r.work());
        r.select("d");
        assert_eq!(menu_labels(&r)[..5], ["Open", "Open in new tab", "Preview", "Compress to ZIP", "Open in terminal"]);
        r.app.clear_selection();
        assert_eq!(menu_labels(&r)[5..], ["-", "Open in terminal", "Reload", "New tab", "New window"]);
    }

    #[test]
    fn recent_search_and_the_trash_split_their_menus_too() {
        // Recent: no Cut, Rename or Trash, and nothing to sort by, paste or make.
        let mut r = Rig::new("menu-split-recent");
        open_recent(&mut r, &["n.txt"]);
        r.select("n.txt");
        assert_eq!(menu_labels(&r), ["Open", "Open with…", "Preview", "Show in folder", "Compress to ZIP", "-", "Copy"]);
        r.app.clear_selection();
        assert_eq!(menu_labels(&r), ["Show hidden files", "-", "Reload", "New tab", "New window"]);
        // A search: Show in folder with the opening, Rename only for one, and Search again.
        let mut r = search_rig("menu-split-search");
        r.search("notes");
        r.select("notes.txt");
        assert_eq!(menu_labels(&r), ["Open", "Open with…", "Preview", "Show in folder", "Compress to ZIP", "-", "Cut", "Copy", "Rename", "-", "Move to Trash", "Delete for good"]);
        r.app.select_all();
        assert!(!menu_labels(&r).contains(&"Rename"), "matches are renamed one at a time");
        r.app.clear_selection();
        assert_eq!(menu_labels(&r), ["Sort by", "Show hidden files", "-", "Search again", "New tab", "New window"]);
        // The Trash: restoring and deleting for good, or emptying it.
        let mut r = Rig::new("menu-split-trash");
        trash_names(&mut r, &["a.txt"]);
        open_trash(&mut r);
        r.select("a.txt");
        assert_eq!(menu_labels(&r), ["Open", "Preview", "Copy", "-", "Restore", "Delete for good"]);
        r.app.clear_selection();
        assert_eq!(menu_labels(&r), ["Empty Trash", "-", "Sort by", "Show hidden files", "-", "Reload", "New tab", "New window"]);
        assert_eq!(r.app.sort_menu_items().iter().map(|i| i.label).collect::<Vec<_>>(), ["Name", "Size", "Date deleted"]);
    }

    #[test]
    fn a_right_click_on_a_file_or_on_empty_space_picks_the_menu() {
        let mut r = target_rig("menu-split-click", 3, false);
        let l = r.app.layout();
        right_click(&mut r, l.list.x + 60, l.list.y + 10);
        assert_eq!(r.selected_names(), ["f000.txt"], "the file clicked is selected");
        assert_eq!(r.app.menu.as_ref().unwrap().items[0].label, "Open");
        r.key(k::KEY_Escape, "");
        right_click(&mut r, l.list.x + 60, l.list.bottom() - 10);
        assert!(r.selected_names().is_empty(), "empty space clears the selection");
        assert_eq!(r.app.menu.as_ref().unwrap().items[0].label, "Paste");
        r.key(k::KEY_Escape, "");
        // The Menu key uses the selection there is.
        r.select("f001.txt");
        r.key(k::KEY_Menu, "");
        assert_eq!(r.app.menu.as_ref().unwrap().items[0].label, "Open");
    }

    #[test]
    fn separators_are_9_px_take_no_clicks_and_the_keyboard_passes_over_them() {
        for (scale, large) in [(1.0, false), (1.0, true), (2.0, false), (2.0, true)] {
            let mut r = target_rig("menu-separators", 3, large);
            r.app.resized(1280, 1000, scale);
            r.select("f000.txt");
            r.key(k::KEY_Menu, "");
            let m = r.app.menu.as_ref().unwrap();
            let px = |v: i32| (v as f64 * scale) as i32;
            let (rows, seps) = (m.items.iter().filter(|i| !i.is_separator()).count() as i32, m.items.iter().filter(|i| i.is_separator()).count() as i32);
            assert_eq!((rows, seps), (9, 2));
            let mr = r.app.menu_rect(m);
            assert_eq!(mr.h, rows * px(44) + seps * px(9) + px(8), "scale {scale}, large {large}");
            let rects: Vec<(bool, Rect)> = (0..m.items.len()).map(|i| (m.items[i].is_separator(), r.app.menu_item_rect(m, i))).collect();
            for (i, &(sep, it)) in rects.iter().enumerate() {
                assert_eq!(it.h, if sep { px(9) } else { px(44) }, "item {i}");
                if i > 0 {
                    assert_eq!(it.y, rects[i - 1].1.bottom(), "item {i} follows the last");
                }
                let hit = r.app.hit(it.x + 20, it.y + it.h / 2);
                assert_eq!(hit, if sep { Hit::Popup } else { Hit::MenuItem(i) }, "item {i}");
            }
            // A click on a separator leaves the menu open.
            let it = rects.iter().find(|(sep, _)| *sep).unwrap().1;
            press_at(&mut r, it.x + 20, it.y + 4);
            assert!(r.app.menu.is_some());
            // Down from Preview goes to Cut, over the separator, and End to Delete for good.
            let pos = |r: &Rig, l: &str| r.app.menu.as_ref().unwrap().items.iter().position(|i| i.label == l).unwrap();
            r.app.menu.as_mut().unwrap().at = pos(&r, "Compress to ZIP");
            r.key(k::KEY_Down, "");
            assert_eq!(r.app.menu.as_ref().unwrap().at, pos(&r, "Cut"));
            r.key(k::KEY_Up, "");
            assert_eq!(r.app.menu.as_ref().unwrap().at, pos(&r, "Compress to ZIP"));
            r.key(k::KEY_End, "");
            assert_eq!(r.app.menu.as_ref().unwrap().at, pos(&r, "Delete for good"));
            r.key(k::KEY_Page_Up, "");
            assert!(!r.app.menu.as_ref().unwrap().items[r.app.menu.as_ref().unwrap().at].is_separator());
            // A screen reader hears each separator.
            let s = crate::a11y::Link::new().build(&mut r.app);
            let roles: Vec<_> = s.fixed.iter().filter(|n| n.parent == crate::a11y::MENU).map(|n| n.role).collect();
            assert_eq!(roles.iter().filter(|&&r| r == crate::a11y::Role::Separator).count(), 2);
            assert_eq!(roles.len(), 11);
        }
    }

    #[test]
    fn the_menus_are_shorter_than_before() {
        let mut r = target_rig("menu-heights", 3, false);
        r.select("f000.txt");
        r.key(k::KEY_Menu, "");
        let files = r.app.menu_rect(r.app.menu.as_ref().unwrap()).h;
        r.key(k::KEY_Escape, "");
        r.app.clear_selection();
        r.key(k::KEY_Menu, "");
        let folder = r.app.menu_rect(r.app.menu.as_ref().unwrap()).h;
        // 9 items and 2 separators for a file, and 7 items and 2 separators for the folder,
        // against 17 items for either before.
        assert_eq!((files, folder), (9 * 44 + 2 * 9 + 8, 7 * 44 + 2 * 9 + 8));
        assert!(files < 17 * 44 + 8 - 300 && folder < (17 * 44 + 8) / 2, "{files} {folder}");
    }

    /// A rig showing its work folder in a chooser for `mode`, with a.txt, b.zip and c.txt.
    fn chooser_menu_rig(name: &str, mode: crate::chooser::Mode) -> Rig {
        let mut r = Rig::new(name);
        for (f, body) in [("a.txt", "a"), ("b.zip", "bb"), ("c.txt", "ccc")] {
            fs::write(r.work().join(f), body).unwrap();
        }
        let spec = crate::chooser::Spec { mode, ..crate::chooser::Spec::default() };
        r.app.chooser = Some(crate::chooser::Chooser::new(spec, &[], None));
        r.open(r.work());
        r
    }

    #[test]
    fn an_open_or_save_dialogs_menu_is_split_the_same_way_with_only_what_it_allows() {
        use crate::chooser::Mode;
        for mode in [Mode::Open, Mode::Save] {
            let mut r = chooser_menu_rig(&format!("menu-split-chooser-{mode:?}"), mode);
            r.select("a.txt");
            assert_eq!(menu_labels(&r), ["Open", "Preview", "-", "Rename", "-", "Move to Trash"], "{mode:?}");
            r.select("b.zip");
            assert_eq!(menu_labels(&r), ["Open", "Preview", "-", "Rename", "-", "Move to Trash"], "{mode:?}: no Extract or Compress");
            // Several: a dialog renames one at a time, so Rename and its group go.
            r.app.select_all();
            assert_eq!(menu_labels(&r), ["Open", "Preview", "-", "Move to Trash"], "{mode:?}");
            assert!(r.app.context_items().iter().all(|i| i.enabled || i.is_separator()), "{mode:?}: nothing that can't be pressed");
            r.app.clear_selection();
            assert_eq!(menu_labels(&r), ["New folder", "-", "Sort by", "Show hidden files", "-", "Reload"], "{mode:?}");
            assert!(r.app.context_items().iter().all(|i| i.is_separator() || r.app.chooser_allows(i.action)));
            // Undo once there's something to undo, and Redo once it's undone.
            // From the menu, as a Save dialog's name field has the keys.
            r.select("c.txt");
            r.app.action(Action::Trash);
            r.idle();
            r.app.clear_selection();
            assert_eq!(menu_labels(&r)[6..], ["-", "Undo"], "{mode:?}");
            r.app.action(Action::Undo);
            r.idle();
            r.app.clear_selection();
            assert_eq!(menu_labels(&r)[6..], ["-", "Redo"], "{mode:?}");
        }
        // Where folders are picked, Open is "Open folder".
        let mut r = chooser_menu_rig("menu-split-chooser-folder", Mode::Folder);
        fs::create_dir(r.work().join("d")).unwrap();
        r.open(r.work());
        r.select("d");
        assert_eq!(menu_labels(&r)[0], "Open folder");
    }

    /// A menu's labels, checked for separators only between groups that have something.
    fn split_menu_labels(r: &Rig) -> Vec<&'static str> {
        let m = menu_labels(r);
        assert!(m.first() != Some(&"-") && m.last() != Some(&"-") && !m.windows(2).any(|w| w == ["-", "-"]), "{m:?}");
        m
    }

    #[test]
    fn an_open_or_save_dialogs_menu_in_recent_a_search_and_the_trash() {
        use crate::chooser::Mode;
        let chooser = |r: &mut Rig, mode| r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec { mode, ..crate::chooser::Spec::default() }, &[], None));
        for mode in [Mode::Open, Mode::Save] {
            // Recent: Show in folder, and nothing that changes a folder, so no Copy group.
            let mut r = Rig::new(&format!("menu-chooser-recent-{mode:?}"));
            chooser(&mut r, mode);
            open_recent(&mut r, &["n.txt"]);
            r.select("n.txt");
            assert_eq!(split_menu_labels(&r), ["Open", "Preview", "Show in folder"], "{mode:?}");
            r.app.clear_selection();
            assert_eq!(split_menu_labels(&r), ["Show hidden files", "-", "Reload"], "{mode:?}");
            // A search: Show in folder, Rename for one match, and no New folder.
            let mut r = search_rig(&format!("menu-chooser-search-{mode:?}"));
            chooser(&mut r, mode);
            r.search("notes");
            r.select("notes.txt");
            assert_eq!(split_menu_labels(&r), ["Open", "Preview", "Show in folder", "-", "Rename", "-", "Move to Trash"], "{mode:?}");
            r.app.select_all();
            assert_eq!(split_menu_labels(&r), ["Open", "Preview", "Show in folder", "-", "Move to Trash"], "{mode:?}");
            r.app.clear_selection();
            assert_eq!(split_menu_labels(&r), ["Sort by", "Show hidden files", "-", "Search again"], "{mode:?}");
            // The Trash: nothing to restore, delete or empty from a dialog.
            let mut r = Rig::new(&format!("menu-chooser-trash-{mode:?}"));
            trash_names(&mut r, &["a.txt"]);
            chooser(&mut r, mode);
            open_trash(&mut r);
            r.select("a.txt");
            assert_eq!(split_menu_labels(&r), ["Open", "Preview"], "{mode:?}");
            r.app.clear_selection();
            assert_eq!(split_menu_labels(&r), ["Sort by", "Show hidden files", "-", "Reload"], "{mode:?}");
        }
    }

    #[test]
    fn a_folder_pickers_menu_offers_open_folder_only_for_a_folder() {
        use crate::chooser::Mode;
        for mode in [Mode::Folder, Mode::SaveFiles] {
            // Files are hidden where folders are picked, so the dialog comes after the listing
            // to hold one: the menu shouldn't rest on that alone.
            let mut r = Rig::new(&format!("menu-chooser-open-folder-{mode:?}"));
            fs::write(r.work().join("a.txt"), "a").unwrap();
            fs::create_dir(r.work().join("d")).unwrap();
            let w = r.work();
            r.open(w.clone());
            r.app.chooser = Some(crate::chooser::Chooser::new(crate::chooser::Spec { mode, ..crate::chooser::Spec::default() }, &[], None));
            // A file has nothing to open where folders are picked, by menu or by Enter.
            r.select("a.txt");
            assert_eq!(split_menu_labels(&r), ["Preview", "-", "Rename", "-", "Move to Trash"], "{mode:?}");
            r.key(k::KEY_Return, "");
            r.idle();
            assert_eq!(r.app.dir, w, "{mode:?}: Enter on a file stays");
            assert!(r.app.chooser.is_some(), "{mode:?}: and picks nothing");
            // With a folder among them, Open folder goes into it.
            r.app.select_all();
            assert_eq!(split_menu_labels(&r)[0], "Open folder", "{mode:?}");
            r.select("d");
            assert_eq!(split_menu_labels(&r)[0], "Open folder", "{mode:?}");
            r.key(k::KEY_Return, "");
            r.idle();
            assert_eq!(r.app.dir, w.join("d"), "{mode:?}");
        }
    }

    #[test]
    fn a_dialogs_menu_is_as_short_as_the_lists_and_sorts_through_its_submenu() {
        let mut r = chooser_menu_rig("menu-sub-chooser", crate::chooser::Mode::Open);
        r.select("a.txt");
        r.key(k::KEY_Menu, "");
        let files = r.app.menu_rect(r.app.menu.as_ref().unwrap()).h;
        r.key(k::KEY_Escape, "");
        r.app.clear_selection();
        r.key(k::KEY_Menu, "");
        let folder = r.app.menu_rect(r.app.menu.as_ref().unwrap()).h;
        // 4 items and 2 separators for a file, and 4 items and 2 separators for the folder,
        // against 10 items for either before.
        assert_eq!((files, folder), (4 * 44 + 2 * 9 + 8, 4 * 44 + 2 * 9 + 8));
        let m = r.app.menu.as_ref().unwrap();
        assert_eq!(m.items[m.at].label, "New folder");
        r.key(k::KEY_Down, "");
        assert_eq!(r.app.menu.as_ref().map(|m| m.items[m.at].label), Some("Sort by"), "over the separator");
        // Right opens the same submenu as the list's, with the sort in use picked.
        r.key(k::KEY_Right, "");
        let sub = r.app.menu.as_ref().unwrap().sub.as_deref().expect("open");
        assert_eq!(sub.items.iter().map(|i| i.label).collect::<Vec<_>>(), ["Name", "Size", "Modified"]);
        assert_eq!(sub.items[sub.at].label, "Name");
        let s = crate::a11y::Link::new().build(&mut r.app);
        let sort = s.fixed.iter().find(|n| n.name == "Sort by").unwrap();
        assert_eq!((sort.role, sort.expanded, sort.children.len()), (crate::a11y::Role::Menu, Some(true), 3));
        assert!(s.fixed.iter().any(|n| n.role == crate::a11y::Role::Separator), "separators are there for a screen reader");
        r.key(k::KEY_Left, "");
        assert!(r.app.menu.as_ref().is_some_and(|m| m.sub.is_none()), "Left closes only the submenu");
        r.key(k::KEY_Return, "");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Return, "");
        assert!(r.app.menu.is_none());
        assert_eq!(r.app.view_sort().key, SortKey::Size, "sorted in the dialog");
        // The pointer opens it too.
        r.key(k::KEY_Menu, "");
        let at = menu_item(&r, "Sort by");
        move_to(&mut r, at.x + 10, at.y + at.h / 2);
        assert!(r.app.menu.as_ref().is_some_and(|m| m.sub.is_some()), "hover opens it");
        let modified = submenu_item(&r, "Modified");
        press_at(&mut r, modified.x + 10, modified.y + modified.h / 2);
        assert!(r.app.menu.is_none());
        assert_eq!(r.app.view_sort().key, SortKey::Modified);
    }

    #[test]
    fn sort_by_opens_its_submenu_from_the_keyboard_and_closes_it_alone() {
        let mut r = target_rig("menu-sub-keys", 3, false);
        r.key(k::KEY_Menu, "");
        r.app.clear_selection();
        r.app.close_menu();
        r.key(k::KEY_Menu, "");
        let m = r.app.menu.as_ref().unwrap();
        assert_eq!(m.items[m.at].label, "Paste");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Down, "");
        assert_eq!(r.app.menu.as_ref().map(|m| m.items[m.at].label), Some("Sort by"), "over the separator");
        assert!(r.app.menu.as_ref().unwrap().sub.is_none(), "not open until asked");
        // Right opens it, with the sort in use picked and checked.
        r.key(k::KEY_Right, "");
        let sub = r.app.menu.as_ref().unwrap().sub.as_deref().expect("open");
        assert_eq!(sub.items.iter().map(|i| i.label).collect::<Vec<_>>(), ["Name", "Size", "Modified"]);
        assert_eq!(sub.items[sub.at].label, "Name");
        let s = crate::a11y::Link::new().build(&mut r.app);
        let sort = s.fixed.iter().find(|n| n.name == "Sort by").unwrap();
        assert_eq!((sort.role, sort.expanded, sort.children.len()), (crate::a11y::Role::Menu, Some(true), 3));
        let name = s.fixed.iter().find(|n| n.id == sort.children[0]).unwrap();
        assert_eq!((name.role, name.checked, name.parent), (crate::a11y::Role::RadioMenuItem, Some(true), sort.id));
        assert_eq!(s.fixed.iter().find(|n| n.id == sort.children[1]).unwrap().checked, Some(false));
        assert_eq!(s.focus, crate::a11y::Focus::Node(sort.children[0]), "the keyboard's in the submenu");
        // Left closes only the submenu, and Escape too.
        r.key(k::KEY_Left, "");
        let m = r.app.menu.as_ref().expect("the menu stays");
        assert!(m.sub.is_none() && m.items[m.at].label == "Sort by");
        let s = crate::a11y::Link::new().build(&mut r.app);
        assert_eq!(s.fixed.iter().find(|n| n.name == "Sort by").unwrap().expanded, Some(false));
        r.key(k::KEY_Return, "");
        assert!(r.app.menu.as_ref().unwrap().sub.is_some(), "Enter opens it too");
        r.key(k::KEY_Escape, "");
        assert!(r.app.menu.as_ref().is_some_and(|m| m.sub.is_none()));
        // Down and Enter in it sort, and close the menu.
        r.key(k::KEY_Right, "");
        r.key(k::KEY_Down, "");
        r.key(k::KEY_Return, "");
        assert!(r.app.menu.is_none());
        assert_eq!(r.app.sort.key, SortKey::Size);
        // Opened again, Size is checked and picked; Up passes to Name, and wraps.
        r.key(k::KEY_Menu, "");
        r.app.open_submenu(true);
        let sub = r.app.menu.as_ref().unwrap().sub.as_deref().unwrap();
        assert_eq!(sub.items[sub.at].label, "Size");
        r.key(k::KEY_Up, "");
        r.key(k::KEY_Up, "");
        let sub = r.app.menu.as_ref().unwrap().sub.as_deref().unwrap();
        assert_eq!(sub.items[sub.at].label, "Modified");
        // Moving off Sort by in the menu closes it.
        r.key(k::KEY_Left, "");
        r.key(k::KEY_Down, "");
        assert!(r.app.menu.as_ref().unwrap().sub.is_none());
    }

    #[test]
    fn the_pointer_opens_sort_by_and_crosses_the_items_on_the_way_to_it() {
        let mut r = target_rig("menu-sub-pointer", 3, false);
        let l = r.app.layout();
        right_click(&mut r, l.list.x + 60, l.list.bottom() - 10);
        let sort = menu_item(&r, "Sort by");
        move_to(&mut r, sort.x + 40, sort.y + sort.h / 2);
        let m = r.app.menu.as_ref().unwrap();
        let sub = m.sub.as_deref().expect("hover opens it");
        assert_eq!(sub.at, usize::MAX, "nothing picked in it yet");
        let (mr, sr) = (r.app.menu_rect(m), r.app.menu_rect(sub));
        assert_eq!((sr.x, sr.w), (mr.right() - 4, 200), "on the right, overlapping the menu's padding");
        assert_eq!(r.app.menu_item_rect(sub, 0).y, sort.y, "its first item level with Sort by");
        // Heading down and right for it across Show hidden files leaves it open.
        let hidden = menu_item(&r, "Show hidden files");
        move_to(&mut r, sort.right() - 30, hidden.y + 6);
        assert!(r.app.menu.as_ref().unwrap().sub.is_some(), "on the way");
        let name = submenu_item(&r, "Name");
        let size = submenu_item(&r, "Size");
        move_to(&mut r, size.x + 30, size.y + size.h / 2);
        let sub = r.app.menu.as_ref().unwrap().sub.as_deref().unwrap();
        assert_eq!(sub.items[sub.at].label, "Size");
        assert_eq!(r.app.hit(name.x + 30, name.y + 2), Hit::SubmenuItem(0));
        // Straight down onto another item closes it.
        move_to(&mut r, sort.x + 40, sort.y + sort.h / 2);
        move_to(&mut r, sort.x + 40, hidden.y + hidden.h / 2);
        let m = r.app.menu.as_ref().unwrap();
        assert!(m.sub.is_none() && m.items[m.at].label == "Show hidden files");
        // A click on Sort by opens it too, and a click in it sorts and closes the menu.
        press_at(&mut r, sort.x + 40, sort.y + sort.h / 2);
        assert!(r.app.menu.as_ref().unwrap().sub.is_some());
        let size = submenu_item(&r, "Size");
        press_at(&mut r, size.x + 30, size.y + size.h / 2);
        assert!(r.app.menu.is_none());
        assert_eq!(r.app.sort.key, SortKey::Size);
    }

    #[test]
    fn the_wheel_over_a_menu_that_fits_closes_its_submenu() {
        let mut r = target_rig("menu-sub-wheel", 3, false);
        let l = r.app.layout();
        right_click(&mut r, l.list.x + 60, l.list.bottom() - 10);
        let sort = menu_item(&r, "Sort by");
        move_to(&mut r, sort.x + 40, sort.y + sort.h / 2);
        let m = r.app.menu.as_ref().unwrap();
        assert!(m.sub.is_some() && r.app.menu_scroller(m).most() == 0, "open, on a menu that fits");
        // Over the submenu, the wheel does nothing.
        let name = submenu_item(&r, "Name");
        move_to(&mut r, name.x + 30, name.y + name.h / 2);
        r.app.input(Input::Scroll { lines: 3.0, pixels: 0.0 });
        assert!(r.app.menu.as_ref().unwrap().sub.is_some());
        // Over the menu, it closes it, though the menu doesn't scroll.
        let hidden = menu_item(&r, "Show hidden files");
        r.app.pointer = (hidden.x + 40, hidden.y + hidden.h / 2);
        r.app.input(Input::Scroll { lines: 3.0, pixels: 0.0 });
        let m = r.app.menu.as_ref().expect("the menu stays");
        assert!(m.sub.is_none() && m.scroll == 0);
    }

    #[test]
    fn the_submenu_opens_on_the_left_where_the_right_has_no_room_and_stays_in_the_window() {
        for scale in [1.0, 2.0] {
            let mut r = target_rig("menu-sub-flip", 3, false);
            r.app.resized(1280, 800, scale);
            let (w, h) = (r.app.w, r.app.h);
            // Low and to the right: the menu's held in the window, and the submenu goes left.
            let l = r.app.layout();
            let x = l.list.right() - r.app.px(30.0);
            right_click(&mut r, x, l.list.bottom() - 5);
            assert!(r.selected_names().is_empty());
            let sort = menu_item(&r, "Sort by");
            move_to(&mut r, sort.x + 40, sort.y + sort.h / 2);
            let m = r.app.menu.as_ref().unwrap();
            let (mr, sr) = (r.app.menu_rect(m), r.app.menu_rect(m.sub.as_deref().expect("open")));
            assert_eq!(sr.right(), mr.x + r.app.px(4.0), "on the left, at scale {scale}");
            assert!(sr.x >= 0 && sr.right() <= w && sr.y >= 0 && sr.bottom() <= h, "{sr:?}");
            assert_eq!(sr.w, r.app.px(200.0));
        }
        // In a window too narrow for either side, it's held inside it.
        let mut r = target_rig("menu-sub-narrow", 3, false);
        r.app.resized(400, 600, 1.0);
        let l = r.app.layout();
        right_click(&mut r, l.list.x + 60, l.list.bottom() - 10);
        r.app.open_submenu(true);
        let m = r.app.menu.as_ref().unwrap();
        let sr = r.app.menu_rect(m.sub.as_deref().unwrap());
        assert!(sr.x >= 0 && sr.right() <= 400, "{sr:?}");
    }

    #[test]
    fn a_screen_reader_opens_sort_by_and_sorts_from_it() {
        use crate::a11y::{Act, MENU_ITEM0, SUBMENU_ITEM0};
        let mut r = target_rig("menu-sub-a11y", 3, false);
        r.app.keyboard_menu();
        r.app.clear_selection();
        r.app.close_menu();
        r.app.keyboard_menu();
        let i = r.app.menu.as_ref().unwrap().items.iter().position(|i| i.action == Action::SortMenu).unwrap();
        r.app.a11y_menu_act(Act::Choose(MENU_ITEM0 + i as u64, "Sort by".into()));
        let sub = r.app.menu.as_ref().unwrap().sub.as_deref().expect("opened");
        assert_eq!(sub.items[sub.at].label, "Name");
        r.app.a11y_menu_act(Act::Focus(SUBMENU_ITEM0 + 2));
        let sub = r.app.menu.as_ref().unwrap().sub.as_deref().unwrap();
        assert_eq!(sub.at, 2);
        r.app.a11y_menu_act(Act::Choose(SUBMENU_ITEM0 + 1, "Name".into()));
        assert!(r.app.menu.is_some(), "a name that isn't the item's does nothing");
        r.app.a11y_menu_act(Act::Choose(SUBMENU_ITEM0 + 2, "Modified".into()));
        assert!(r.app.menu.is_none());
        assert_eq!(r.app.sort.key, SortKey::Modified);
    }

    // ---- Tooltips ----

    fn tip(app: &App) -> Option<&str> {
        app.tips.shown.as_ref().map(|t| t.text())
    }

    impl Rig {
        fn point(&mut self, r: Rect) {
            self.app.input(Input::Move { x: (r.x + r.w / 2) as f64 / self.app.scale, y: (r.y + r.h / 2) as f64 / self.app.scale });
        }

        fn wait_for_tip(&mut self) {
            self.app.on_timer(Instant::now() + gannet_core::tokens::motion::TOOLTIP_AFTER);
        }

        fn press(&mut self, keysym: u32, repeat: bool) {
            self.app.input(Input::Key { keysym, utf8: String::new(), mods: Mods::default(), repeat });
        }

        fn row_rect(&self, row: usize) -> Rect {
            let l = self.app.layout();
            Rect::new(l.list.x, l.list.y + row as i32 * l.row_h, l.list.w, l.row_h)
        }
    }

    /// Two names too long for the list, with a short one after them. None with no font to measure
    /// them in, as in CI.
    fn long_names(tag: &str) -> Option<(Rig, String, String)> {
        let mut r = Rig::new(tag);
        let (path, index) = crate::text::fc_match("sans")?;
        assert!(r.app.text.add_font(&path, index));
        let (a, b) = (format!("a{}.txt", "long name ".repeat(20)), format!("b{}.txt", "x".repeat(240)));
        for n in [a.as_str(), b.as_str(), "short.txt"] {
            fs::write(r.work().join(n), "x").unwrap();
        }
        let w = r.work();
        r.open(w);
        Some((r, a, b))
    }

    #[test]
    fn a_tooltip_waits_for_the_pointer_to_rest_and_the_next_shows_at_once() {
        let mut r = Rig::new("tip-nav");
        let w = r.work();
        r.open(w);
        let (back, up) = (r.app.nav_rect(0), r.app.nav_rect(2));
        r.point(back);
        assert_eq!(tip(&r.app), None);
        let due = r.app.next_deadline().expect("a wake for it");
        assert!(due > Instant::now() + Duration::from_millis(300));
        r.app.on_timer(due);
        assert_eq!(tip(&r.app), Some("Back (Alt+Left)"));
        assert_eq!(r.app.tip_due(), None, "nothing wakes the window while it's up");
        r.point(up);
        assert_eq!(tip(&r.app), Some("Up (Alt+Up)"), "at once");
        // It stays while the pointer is on it, and what's under it takes no hover.
        let t = r.app.tips.shown.as_ref().unwrap().rect;
        assert_eq!(t.y, up.bottom(), "no gap to cross");
        r.point(t);
        assert_eq!((tip(&r.app), r.app.hover), (Some("Up (Alt+Up)"), Hit::None));
        // Off it, it's gone, and the window repaints where it was.
        r.app.dirty = Rect::default();
        r.point(r.app.layout().status);
        assert!(tip(&r.app).is_none() && r.app.dirty.intersects(t));
        r.point(back);
        r.app.input(Input::Leave);
        r.wait_for_tip();
        assert_eq!(tip(&r.app), None, "none once the pointer has left");
    }

    #[test]
    fn escape_only_hides_the_tooltip_and_a_click_hides_it_too() {
        let mut r = Rig::new("tip-escape");
        fs::write(r.work().join("f.txt"), "x").unwrap();
        let w = r.work();
        r.open(w);
        r.select("f.txt");
        let up = r.app.nav_rect(2);
        r.point(up);
        r.wait_for_tip();
        r.press(k::KEY_Escape, false);
        r.press(k::KEY_Escape, true);
        assert_eq!((tip(&r.app), r.selected_names()), (None, vec!["f.txt".to_string()]), "nothing else, held or not");
        // It doesn't come back until the pointer has been elsewhere.
        r.app.input(Input::Move { x: (up.x + 5) as f64, y: 20.0 });
        assert_eq!(r.app.tip_due(), None);
        r.point(r.app.layout().status);
        r.point(up);
        r.wait_for_tip();
        assert!(tip(&r.app).is_some());
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        assert_eq!(tip(&r.app), None);
    }

    #[test]
    fn only_a_cut_name_has_a_tooltip_and_it_lies_over_its_own_row() {
        let Some((mut r, a, b)) = long_names("tip-names") else { return };
        for scale in [1.0, 2.0] {
            r.app.resized((1280.0 * scale) as i32, (800.0 * scale) as i32, scale);
            r.app.text.set_size(crate::text::UI_PX * scale as f32, false);
            r.point(r.row_rect(0));
            r.wait_for_tip();
            assert_eq!(tip(&r.app), Some(a.as_str()), "the whole name at {scale}");
            let (w, h, t) = (r.app.w, r.app.h, r.app.tips.shown.as_ref().unwrap().rect);
            assert_eq!(t.y, r.row_rect(0).y);
            assert!(t.x >= 0 && t.right() <= w && t.bottom() <= h, "{t:?}");
            r.point(r.row_rect(2));
            assert_eq!(tip(&r.app), None, "a name that fits has none");
            r.point(r.app.layout().status);
        }
        // In the smallest window, one with no spaces still fits, on more lines.
        let (w, h) = (size::MIN_WINDOW_WIDTH as i32, size::MIN_WINDOW_HEIGHT as i32);
        r.app.resized(w, h, 1.0);
        r.app.text.set_size(crate::text::UI_PX, false);
        r.point(r.row_rect(1));
        r.wait_for_tip();
        assert_eq!(tip(&r.app), Some(b.as_str()));
        let t = r.app.tips.shown.as_ref().unwrap().rect;
        assert!(t.x >= 0 && t.y >= 0 && t.right() <= w && t.bottom() <= h, "{t:?}");
        assert!(t.h > r.row_rect(1).h, "several lines: {t:?}");
    }

    #[test]
    fn a_click_on_a_tooltip_is_for_nothing_under_it() {
        let Some((mut r, ..)) = long_names("tip-click") else { return };
        r.app.resized(700, 500, 1.0);
        r.point(r.row_rect(0));
        r.wait_for_tip();
        let t = r.app.tips.shown.as_ref().unwrap().rect;
        assert!(t.bottom() > r.row_rect(1).y + 10, "it reaches the next row: {t:?}");
        let before = r.selected_names();
        r.app.input(Input::Move { x: (t.x + 30) as f64, y: (r.row_rect(1).y + 8) as f64 });
        assert!(tip(&r.app).is_some());
        r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
        r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        assert_eq!((tip(&r.app), r.selected_names()), (None, before));
    }

    #[test]
    fn the_keyboard_shows_a_cut_names_tooltip_where_it_stops() {
        let Some((mut r, _, b)) = long_names("tip-keys") else { return };
        r.press(k::KEY_Home, false);
        r.press(k::KEY_Down, false);
        assert_eq!(tip(&r.app), None, "not while moving");
        r.wait_for_tip();
        assert_eq!(tip(&r.app), Some(b.as_str()));
        r.press(k::KEY_Shift_L, false);
        assert!(tip(&r.app).is_some(), "a modifier leaves it be");
        r.press(k::KEY_Down, false);
        r.wait_for_tip();
        assert_eq!(tip(&r.app), None, "short.txt fits");
    }

    #[test]
    fn a_name_scrolled_out_of_view_has_no_tooltip() {
        let Some((mut r, ..)) = long_names("tip-away") else { return };
        for i in 0..100 {
            fs::write(r.work().join(format!("z{i}")), "x").unwrap();
        }
        r.app.folder_changed();
        r.pump_until("read again", |app| !app.loading && app.rows.len() == 103);
        r.press(k::KEY_Home, false);
        r.wait_for_tip();
        assert!(tip(&r.app).is_some(), "in view");
        r.app.input(Input::Scroll { lines: 20.0, pixels: 0.0 });
        assert!(r.app.scroll > 100.0 && r.app.cursor == 0);
        r.app.input(Input::Key { keysym: k::KEY_c, utf8: "c".into(), mods: Mods { ctrl: true, ..Mods::default() }, repeat: false });
        assert!(r.app.scroll > 100.0, "copying leaves it scrolled");
        r.wait_for_tip();
        assert_eq!(tip(&r.app), None);
    }

    #[test]
    fn a_key_that_scrolls_the_list_gives_a_still_pointer_no_tooltip() {
        let mut r = Rig::new("tip-still");
        let Some((path, index)) = crate::text::fc_match("sans") else { return };
        assert!(r.app.text.add_font(&path, index));
        for i in 0..100 {
            fs::write(r.work().join(format!("{i:03}{}", "long name ".repeat(20))), "x").unwrap();
        }
        let w = r.work();
        r.open(w);
        r.press(k::KEY_Home, false);
        r.point(r.row_rect(3));
        r.press(k::KEY_End, false);
        assert!(r.app.scroll > 0.0 && r.app.hover != Hit::Row(3), "another row is under the pointer");
        r.wait_for_tip();
        assert!(tip(&r.app).is_some_and(|t| t.starts_with("099")));
        assert_eq!(r.app.tip_due(), None, "the pointer's isn't waiting to replace it");
    }

    #[test]
    fn the_keyboards_tooltip_doesnt_mind_the_pointer() {
        let Some((mut r, a, _)) = long_names("tip-nudge") else { return };
        let short = r.row_rect(2);
        r.point(short);
        r.press(k::KEY_Home, false);
        // Leaving while it's due doesn't cancel it.
        r.app.input(Input::Leave);
        r.wait_for_tip();
        assert_eq!(tip(&r.app), Some(a.as_str()));
        // Nor does a nudge over a name that has none of its own hide it.
        r.app.input(Input::Move { x: 500.0, y: (short.y + 9) as f64 });
        r.app.input(Input::Move { x: 501.0, y: (short.y + 9) as f64 });
        r.wait_for_tip();
        assert_eq!(tip(&r.app), Some(a.as_str()));
        r.press(k::KEY_ISO_Level3_Shift, false);
        assert!(tip(&r.app).is_some(), "AltGr is a modifier too");
        // Nor does a nudge while it's due, onto nothing or onto a name that fits.
        for at in [r.app.layout().status, short] {
            r.press(k::KEY_Home, false);
            r.point(at);
            r.wait_for_tip();
            assert_eq!(tip(&r.app), Some(a.as_str()));
        }
        // What the pointer moved onto meanwhile has its turn after the keyboard's.
        r.press(k::KEY_Home, false);
        r.point(r.app.nav_rect(2));
        r.wait_for_tip();
        assert_eq!(tip(&r.app), Some(a.as_str()));
        r.app.on_timer(Instant::now() + Duration::from_secs(1));
        assert_eq!(tip(&r.app), Some("Up (Alt+Up)"));
        // And when the keyboard had none to show.
        r.press(k::KEY_End, false);
        r.point(r.app.nav_rect(0));
        r.wait_for_tip();
        assert_eq!(tip(&r.app), None);
        r.app.on_timer(Instant::now() + Duration::from_secs(1));
        assert_eq!(tip(&r.app), Some("Back (Alt+Left)"));
        r.point(r.app.layout().status);
        // One that has takes its place.
        r.point(r.app.nav_rect(2));
        r.wait_for_tip();
        assert_eq!(tip(&r.app), Some("Up (Alt+Up)"));
    }

    #[test]
    fn a_click_that_opens_a_folder_leaves_the_row_then_under_the_pointer_its_tooltip() {
        let Some((mut r, a, _)) = long_names("tip-open") else { return };
        fs::create_dir_all(r.work().join("sub")).unwrap();
        fs::write(r.work().join("sub").join(&a), "x").unwrap();
        r.app.folder_changed();
        r.pump_until("read again", |app| !app.loading && app.rows.len() == 4);
        let first = r.row_rect(0);
        r.point(first);
        for _ in 0..2 {
            r.app.input(Input::Button { button: BTN_LEFT, pressed: true });
            r.app.input(Input::Button { button: BTN_LEFT, pressed: false });
        }
        r.pump_until("opened", |app| !app.loading && app.dir.ends_with("sub"));
        r.app.input(Input::Move { x: (first.x + 60) as f64, y: (first.y + 5) as f64 });
        r.wait_for_tip();
        assert_eq!(tip(&r.app), Some(a.as_str()));
        // Reading the same folder again doesn't bring back one that was hidden.
        r.press(k::KEY_Escape, false);
        fs::write(r.work().join("sub/z"), "x").unwrap();
        r.app.folder_changed();
        r.pump_until("read again", |app| !app.loading && app.rows.len() == 2);
        r.app.input(Input::Move { x: (first.x + 70) as f64, y: (first.y + 5) as f64 });
        r.wait_for_tip();
        assert_eq!(tip(&r.app), None);
    }

    #[test]
    fn a_screen_reader_goes_forward_and_up() {
        use crate::a11y::{Act, FORWARD, UP};
        let mut r = Rig::new("a11y-nav");
        let (w, sub) = (r.work(), r.work().join("sub"));
        fs::create_dir_all(&sub).unwrap();
        r.open(w.clone());
        r.app.navigate(sub.clone(), None);
        r.pump_until("in", |a| !a.loading);
        let s = a11y_snapshot(&mut r.app);
        assert!(!s.get(FORWARD).unwrap().enabled && s.get(UP).unwrap().enabled);
        r.app.go_back();
        r.pump_until("back", |a| !a.loading);
        assert!(a11y_snapshot(&mut r.app).get(FORWARD).unwrap().enabled);
        r.app.on_msg(Msg::A11y(Act::Press(FORWARD)));
        r.pump_until("forward", |a| !a.loading);
        assert_eq!(r.app.dir, sub);
        r.app.on_msg(Msg::A11y(Act::Press(UP)));
        r.pump_until("up", |a| !a.loading);
        assert_eq!(r.app.dir, w);
    }

    #[test]
    fn scrolling_hides_a_tooltip_and_so_does_its_name_changing() {
        let Some((mut r, a, _)) = long_names("tip-scroll") else { return };
        r.point(r.row_rect(0));
        r.wait_for_tip();
        r.app.input(Input::Scroll { lines: 1.0, pixels: 0.0 });
        assert_eq!(tip(&r.app), None);
        r.wait_for_tip();
        assert!(tip(&r.app).is_some(), "and it's back once the list is still");
        fs::remove_file(r.work().join(&a)).unwrap();
        r.app.folder_changed();
        r.pump_until("read again", |app| !app.loading && app.rows.len() == 2);
        assert_ne!(tip(&r.app), Some(a.as_str()));
    }

    #[test]
    fn eject_disconnect_stop_and_dismiss_say_which_they_are() {
        let mut r = drive_rig("tip-eject");
        let (mount, files) = (r.root.join("media/PHOTOS"), r.root.join("gvfs/files"));
        fs::create_dir_all(&mount).unwrap();
        fs::create_dir_all(&files).unwrap();
        r.app.on_msg(Msg::Volumes(vec![stick(&r, Some("PHOTOS"), Some(&mount), false)]));
        r.app.on_msg(Msg::Shares(vec![share("music", &files)]));
        let spots: Vec<usize> = (0..r.app.places.len()).filter(|&i| r.app.eject_rect(i).is_some()).collect();
        let said: Vec<String> = spots
            .into_iter()
            .map(|i| {
                let e = r.app.eject_rect(i).unwrap();
                r.point(e);
                r.wait_for_tip();
                assert_eq!(r.app.tips.shown.as_ref().unwrap().rect.x, e.right(), "beside it, so it covers no other button");
                tip(&r.app).unwrap().to_string()
            })
            .collect();
        assert_eq!(said, ["Eject PHOTOS", "Disconnect music"]);
        r.app.notice("Something went wrong".into());
        let close = r.app.panel_close_rect(0);
        r.point(close);
        r.wait_for_tip();
        assert_eq!(tip(&r.app), Some("Dismiss"));
        painted(&mut r.app);
    }

    /// Folders `a`, with twelve files, and `b`, with one, in the work folder.
    fn tab_rig(tag: &str) -> Rig {
        let mut r = Rig::new(tag);
        let w = r.work();
        for d in ["a", "b"] {
            fs::create_dir_all(w.join(d)).unwrap();
        }
        for i in 0..12 {
            fs::write(w.join(format!("a/f{i:02}")), "x").unwrap();
        }
        fs::write(w.join("b/only"), "x").unwrap();
        r.open(w.join("a"));
        r
    }

    fn settle(r: &mut Rig) {
        r.pump_until("the tab's folder", |a| !a.loading);
    }

    const CTRL: Mods = Mods { ctrl: true, shift: false, alt: false, logo: false };

    #[test]
    fn a_tab_comes_back_as_it_was_left() {
        let mut r = tab_rig("tabs-back");
        let w = r.work();
        r.select("f03");
        for _ in 0..2 {
            r.app.key(k::KEY_Down, "", Mods { shift: true, ..Mods::default() });
        }
        r.ctrl(k::KEY_t);
        assert_eq!((r.app.tabs.len(), r.app.tabs.at()), (2, 1));
        assert_eq!(r.app.dir, w.join("a"), "a new tab is on the same folder");
        settle(&mut r);
        assert!(!r.app.history.can_go_back(), "with a history of its own");
        assert!(r.selected_names().len() < 3, "and not the selection");
        r.app.navigate(w.join("b"), None);
        settle(&mut r);
        assert!(r.app.history.can_go_back());
        r.app.key(k::KEY_Tab, "", CTRL);
        settle(&mut r);
        assert_eq!(r.app.dir, w.join("a"));
        assert_eq!(r.selected_names(), ["f03", "f04", "f05"]);
        // Extending goes on from where the selection began.
        r.app.key(k::KEY_Down, "", Mods { shift: true, ..Mods::default() });
        assert_eq!(r.selected_names(), ["f03", "f04", "f05", "f06"]);
        r.app.key(k::KEY_ISO_Left_Tab, "", CTRL_SHIFT);
        settle(&mut r);
        assert_eq!(r.app.dir, w.join("b"));
        assert!(r.app.history.can_go_back(), "its history came back too");
    }

    #[test]
    fn a_tab_keeps_its_filter_and_nothing_selected_stays_so() {
        let mut r = tab_rig("tabs-filter");
        r.ctrl(k::KEY_t);
        settle(&mut r);
        r.ctrl(k::KEY_f);
        r.ctrl(k::KEY_f);
        r.type_text("f1");
        r.key(k::KEY_Return, "");
        assert_eq!(r.row_names(), ["f10", "f11"]);
        r.app.clear_selection();
        r.app.switch_tab(0);
        settle(&mut r);
        assert_eq!(r.row_names().len(), 12);
        r.app.switch_tab(1);
        settle(&mut r);
        assert_eq!(r.row_names(), ["f10", "f11"]);
        assert!(r.selected_names().is_empty());
    }

    #[test]
    fn a_tab_comes_back_when_the_window_forgot_its_folder() {
        let mut r = tab_rig("tabs-uncached");
        let w = r.work();
        r.select("f07");
        r.ctrl(k::KEY_t);
        r.open(w.join("b"));
        r.app.cache.clear();
        // A file gone meanwhile is just not selected.
        fs::remove_file(w.join("a/f00")).unwrap();
        r.app.switch_tab(0);
        // Left again before it was read, it still knows.
        r.app.switch_tab(1);
        r.app.switch_tab(0);
        settle(&mut r);
        assert_eq!(r.selected_names(), ["f07"]);
        assert_eq!(r.row_names().len(), 11);
    }

    #[test]
    fn a_tab_keeps_a_search() {
        let mut r = search_rig("tabs-search");
        r.search("notes");
        let found = r.found();
        r.ctrl(k::KEY_t);
        settle(&mut r);
        assert!(!r.app.search_below && r.app.filter.is_empty(), "the new tab isn't searching");
        r.app.switch_tab(0);
        r.settle_search("notes");
        assert!(r.app.search_below);
        assert_eq!(r.found(), found);
    }

    #[test]
    fn closing_tabs_shows_a_neighbour_and_they_open_again() {
        let mut r = tab_rig("tabs-close");
        let w = r.work();
        r.app.open_in_tabs(vec![w.join("b"), w.clone()]);
        assert_eq!((r.app.tabs.len(), r.app.tabs.at()), (3, 0), "they open behind");
        r.app.switch_tab(1);
        r.ctrl(k::KEY_w);
        assert_eq!((r.app.tabs.len(), r.app.tabs.at()), (2, 1));
        assert_eq!(r.app.dir, w);
        // The last in the bar goes to the one before it.
        r.ctrl(k::KEY_w);
        assert_eq!((r.app.tabs.len(), r.app.dir.clone()), (1, w.join("a")));
        assert!(r.app.tab_strip().is_none());
        r.app.key(k::KEY_T, "", CTRL_SHIFT);
        assert_eq!((r.app.tabs.len(), r.app.tabs.at(), r.app.dir.clone()), (2, 1, w.clone()));
        r.app.key(k::KEY_T, "", CTRL_SHIFT);
        assert_eq!((r.app.tabs.len(), r.app.tabs.at(), r.app.dir.clone()), (3, 1, w.join("b")));
        // One behind goes without changing what's in front.
        r.app.close_tab(0);
        assert_eq!((r.app.tabs.at(), r.app.dir.clone()), (0, w.join("b")));
        settle(&mut r);
    }

    /// A big folder's first rows show before the rest are read, so they can be selected while the
    /// tab still waits to put back what it had.
    #[test]
    fn rows_selected_while_a_tab_is_still_read_are_what_it_keeps() {
        let mut r = tab_rig("tabs-early-click");
        r.select("f03");
        r.ctrl(k::KEY_t);
        settle(&mut r);
        r.app.key(k::KEY_Tab, "", CTRL);
        settle(&mut r);
        assert_eq!(r.selected_names(), ["f03"]);
        // As it is between the first rows and the rest: the view waits, and a row is picked.
        r.app.tab_view = Some(Default::default());
        r.select("f07");
        r.app.switch_tab(1);
        settle(&mut r);
        r.app.switch_tab(0);
        settle(&mut r);
        assert_eq!(r.selected_names(), ["f07"], "the row picked, not what was waiting");
    }

    #[test]
    fn a_copy_carries_on_when_the_tab_that_started_it_closes() {
        let mut r = tab_rig("tabs-copy");
        let w = r.work();
        fs::write(w.join("b/f01"), "old").unwrap();
        r.app.open_in_tabs(vec![w.join("b")]);
        r.app.start_job(Request::Copy { sources: (1..4).map(|i| w.join(format!("a/f{i:02}"))).collect(), dest: w.join("b") });
        // It waits on the clash, so it can't have finished before the tab closes.
        r.pump_until("the clash", |a| matches!(a.dialog, Some(Dialog::Conflict { .. })));
        r.app.close_tab(0);
        assert_eq!((r.app.tabs.len(), r.app.dir.clone(), r.app.jobs.len()), (1, w.join("b"), 1), "still going");
        std::thread::sleep(DIALOG_GUARD);
        r.key(k::KEY_Return, "");
        r.idle();
        for i in 1..4 {
            assert!(w.join(format!("b/f{i:02}")).exists(), "f{i:02} was copied");
        }
    }

    #[test]
    fn tabs_of_one_name_say_where_each_is_and_move_along_the_bar() {
        let mut r = tab_rig("tabs-names");
        let w = r.work();
        for d in ["a/photos", "b/photos"] {
            fs::create_dir_all(w.join(d)).unwrap();
        }
        r.app.open_in_tabs(vec![w.join("a/photos"), w.join("b/photos")]);
        assert_eq!(r.app.tab_labels(), ["a", "photos · a", "photos · b"]);
        r.app.shift_tab(false);
        assert_eq!(r.app.tab_labels(), ["photos · a", "a", "photos · b"]);
        assert_eq!((r.app.tabs.at(), r.app.dir.clone()), (1, w.join("a")));
        r.app.shift_tab(true);
        r.app.shift_tab(true);
        assert_eq!(r.app.tabs.at(), 0, "the first goes no further");
        // Folders selected open together, and a file among them stays.
        fs::write(w.join("z.txt"), "z").unwrap();
        r.open(w.clone());
        r.app.select_all();
        assert_eq!(menu_labels(&r)[1], "Open in new tabs");
        r.app.key(k::KEY_Return, "", CTRL);
        assert_eq!(r.app.tab_labels()[3..], ["a", "b"]);
    }

    #[test]
    fn files_dropped_on_a_tab_go_to_its_folder_under_a_places_rules() {
        let mut r = tab_rig("tabs-drop");
        let w = r.work();
        let trash = r.app.trash_dir.clone();
        r.app.open_in_tabs(vec![w.join("b"), trash, w.join("a")]);
        let file = [w.join("a/f01")];
        let dest = |t: Option<DropTarget>| t.map(|t| (t.dest, t.trash));
        assert_eq!(dest(r.app.tab_drop(0, Some(&file), true)), None, "it's there already");
        assert_eq!(dest(r.app.tab_drop(1, Some(&file), true)), Some((w.join("b"), false)));
        assert!(dest(r.app.tab_drop(2, Some(&file), true)).is_some_and(|t| t.1), "the Trash");
        assert_eq!(dest(r.app.tab_drop(2, Some(&file), false)), None, "copies can't go there");
        assert_eq!(dest(r.app.tab_drop(3, Some(&file), true)), None, "another tab on its own folder");
        assert_eq!(dest(r.app.tab_drop(1, Some(&[w.join("b")]), true)), None, "into itself");
    }

    #[test]
    fn tabs_behind_leave_a_drive_that_goes() {
        let mut r = tab_rig("tabs-drive");
        let w = r.work();
        r.app.standard_places = vec![Place { label: "Home".into(), path: w.clone(), kind: PlaceKind::Home, volume: None }];
        r.app.open_in_tabs(vec![w.join("b")]);
        r.app.tabs_leave(&[w.join("b")]);
        assert_eq!(r.app.tab_dir(1), w);
        r.app.switch_tab(1);
        assert!(r.app.history.can_go_back(), "as going home from it would leave");
        settle(&mut r);
    }

    #[test]
    fn a_folder_gone_while_its_tab_was_behind_says_so() {
        let mut r = tab_rig("tabs-gone");
        let w = r.work();
        r.ctrl(k::KEY_t);
        r.open(w.join("b"));
        fs::remove_dir_all(w.join("a")).unwrap();
        r.app.switch_tab(0);
        r.pump_until("told it's gone", |a| a.gone.is_some());
        r.app.switch_tab(1);
        settle(&mut r);
        assert!(r.app.gone.is_none());
        assert_eq!(r.row_names(), ["only"]);
    }

    #[test]
    fn many_tabs_scroll_and_keep_the_one_in_front_in_view() {
        let mut r = tab_rig("tabs-many");
        let w = r.work();
        r.app.open_in_tabs(vec![w.join("b"); 15]);
        let s = r.app.tab_strip().unwrap();
        assert!(s.arrows.is_some());
        assert!(s.tab(0).w >= 120 && s.new.right() <= 1280, "{s:?}");
        r.app.key(k::KEY_ISO_Left_Tab, "", CTRL_SHIFT);
        let s = r.app.tab_strip().unwrap();
        assert_eq!(r.app.tabs.at(), 15);
        assert!(s.tab(15).x >= s.view.x && s.tab(15).right() <= s.view.right(), "{s:?}");
        assert_eq!(r.app.tab_hit(s.arrows.unwrap().1.x + 5, s.view.y + 5), Hit::None, "there's nothing later");
        r.app.open_in_tabs(vec![w.join("b"); 21]);
        assert_eq!(r.app.tabs.len(), 16, "too many at once are refused");
        assert!(!r.app.notices.is_empty());
        settle(&mut r);
    }

    #[test]
    fn a_tab_carried_along_the_bar_takes_the_place_it_is_over() {
        let mut r = tab_rig("tabs-drag");
        let w = r.work();
        r.app.open_in_tabs(vec![w.join("b"), w.clone()]);
        let s = r.app.tab_strip().unwrap();
        let mid = |i: usize| s.tab(i).x + 30;
        r.app.press_tab(0, mid(0));
        assert!(!r.app.tab_drag_moved(mid(0) + 2), "a click isn't a drag");
        assert!(r.app.tab_drag_moved(mid(2)));
        r.app.tab_released();
        assert_eq!(r.app.tab_labels(), ["b", "work", "a"]);
        assert_eq!(r.app.tabs.at(), 2);
        assert!(!r.app.tab_drag_moved(mid(0)), "let go");
    }
}
