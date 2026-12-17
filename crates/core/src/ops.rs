//! File operations, each on its own thread, so nothing here can block the UI.
//!
//! Rules this module keeps:
//! - A file never appears at its destination half-written. Copies go to a temporary
//!   name and get renamed into place; cancel or failure removes the temporary file.
//! - Nothing gets overwritten. Replace first moves the item already there to the Trash,
//!   and if it can't go there, both stay as they were.
//! - Symlinks are copied and moved as symlinks, never followed.
//! - One item failing doesn't stop the others. Each failure gets reported, once per job for
//!   items that failed the same way. Renaming several items at once is the exception: it's all
//!   or nothing, so the names never end up half changed.
//! - A full destination is the other exception. A copy or move stops at the first "no space",
//!   and everything the job made is taken away again, never anything that was there before.
//!   A copy to another disk is checked for room before it starts, when that's cheap and the
//!   answer is clear. A move across disks that is stopped is taken back the same way.
//! - A move across disks removes the sources only once all of it has been copied, and each
//!   source only if its copy succeeded.
//! - Folders never get replaced wholesale. Replace on two folders means merge.
//! - Delete and cross-disk move stop at mount points inside a folder: another disk's
//!   contents are never removed because it happens to be mounted there.
//! - A cross-disk move syncs each copy to disk before removing its source.
//! - Two known limits of taking a copy back. A move across disks notes each source it copied
//!   until the end, so a tree of millions of files holds millions of paths for a while. And a
//!   folder the job made goes with everything in it, which includes anything another program
//!   put there while the job ran.
//! - Undo and redo act only on the item a change left behind, told apart by its disk,
//!   inode, birth time and inode generation, never on something else that has since taken
//!   its name. Neither ever deletes anything but an empty folder that the change made.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, IntoRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use rustix::fs::{
    AtFlags, CWD, RenameFlags, StatxAttributes, StatxFlags, Timespec, Timestamps, XattrFlags,
    copy_file_range, fgetxattr, flistxattr, fsetxattr, futimens, renameat_with, sendfile, statx,
    syncfs,
};
use rustix::io::Errno;

use crate::listing::{describe, size};
use crate::space;
use crate::trash::{self, MountCache, TrashConfig, TrashError, Trashed};

#[derive(Clone, Debug)]
pub enum Request {
    Copy {
        sources: Vec<PathBuf>,
        dest: PathBuf,
    },
    Move {
        sources: Vec<PathBuf>,
        dest: PathBuf,
    },
    /// Makes a symbolic link in `dest` to each source.
    Link {
        sources: Vec<PathBuf>,
        dest: PathBuf,
    },
    Trash {
        paths: Vec<PathBuf>,
    },
    /// Deletes for good. The UI must have asked first.
    Delete {
        paths: Vec<PathBuf>,
    },
    Rename {
        from: PathBuf,
        to_name: OsString,
    },
    /// Renames each item to its new name, in its own folder, all or nothing. Items can take
    /// each other's names. See [`Run::rename_many`].
    RenameMany {
        renames: Vec<(PathBuf, OsString)>,
    },
    NewFolder {
        parent: PathBuf,
        name: OsString,
    },
    /// Puts items from the Trash back where they came from. Never overwrites.
    Restore {
        items: Vec<Trashed>,
    },
    /// Unpacks each archive into a new folder beside it. See [`crate::archive`].
    Extract {
        archives: Vec<PathBuf>,
    },
    /// Makes one zip of the items. See [`zip_place`] for where it goes and its name.
    Compress {
        items: Vec<PathBuf>,
    },
    /// Reverses a finished operation. Its outcome's `undo` is how to redo it.
    Undo(Undo),
    /// The same as `Undo`, for something undo reversed, so it's labelled as a redo.
    Redo(Undo),
}

/// How to reverse a finished operation: its steps, in the order they were done. They're
/// reversed last first, and reversing them gives the steps that would reverse that.
#[derive(Clone, Debug, PartialEq)]
pub struct Undo(pub Vec<Step>);

/// One change an operation made.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Moved or renamed from `from` to where `to` is.
    Moved { from: PathBuf, to: Stamp },
    /// Made by a copy, a link or a restore from the Trash. Reversing it moves it to the Trash.
    Made(Stamp),
    /// A new folder. Reversing it removes the folder if it's still empty, and moves it to
    /// the Trash if not.
    NewFolder(Stamp),
    /// An empty folder that reversing a `NewFolder` removed. Reversing this makes it again.
    Removed(PathBuf),
    /// Moved to the Trash, by Move to Trash or by a Replace. `at` is the item in the Trash.
    Trashed { item: Trashed, at: Stamp },
}

/// Where a change left an item, and which item it was: its disk, inode and birth time.
#[derive(Clone, Debug, PartialEq)]
pub struct Stamp {
    pub path: PathBuf,
    pub id: Identity,
}

/// Which item is at a path. ext4 often gives a new file the inode number of one just deleted,
/// and its clock is coarse enough that both can have the same birth time too. The inode's
/// generation number, which ext4 and btrfs set afresh for each new inode, tells them apart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub born: Option<(i64, u32)>,
    pub generation: Option<u32>,
}

impl Identity {
    /// Whether `o` is the same item. Each part is compared only where both sides have it: a
    /// file can become unreadable after the change, and that doesn't make it another file.
    fn same_item(&self, o: &Identity) -> bool {
        fn same<T: PartialEq>(a: Option<T>, b: Option<T>) -> bool {
            a.zip(b).is_none_or(|(a, b)| a == b)
        }
        self.dev == o.dev
            && self.ino == o.ino
            && same(self.born, o.born)
            && same(self.generation, o.generation)
    }

    fn of(path: &Path) -> io::Result<Identity> {
        let st = match statx(
            CWD,
            path,
            AtFlags::SYMLINK_NOFOLLOW,
            StatxFlags::TYPE | StatxFlags::INO | StatxFlags::BTIME,
        ) {
            Ok(st) => st,
            // Some sandboxes refuse statx; plain stat still says which inode it is.
            Err(Errno::NOSYS | Errno::PERM) => {
                let m = fs::symlink_metadata(path)?;
                return Ok(Identity {
                    dev: m.dev(),
                    ino: m.ino(),
                    born: None,
                    generation: None,
                });
            }
            Err(e) => return Err(e.into()),
        };
        let dev = rustix::fs::makedev(st.stx_dev_major, st.stx_dev_minor);
        let born = StatxFlags::from_bits_retain(st.stx_mask)
            .contains(StatxFlags::BTIME)
            .then_some((st.stx_btime.tv_sec, st.stx_btime.tv_nsec));
        // Only files and folders are opened to ask: opening a device or a pipe can do things.
        let kind = u32::from(st.stx_mode) & libc::S_IFMT;
        let generation = (kind == libc::S_IFREG || kind == libc::S_IFDIR)
            .then(|| generation(path))
            .flatten();
        Ok(Identity {
            dev,
            ino: st.stx_ino,
            born,
            generation,
        })
    }
}

/// The inode's generation number, where the filesystem has one and the item can be opened.
fn generation(path: &Path) -> Option<u32> {
    use rustix::fs::{Mode, OFlags, open};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    // ext4, btrfs and xfs write an int, though the request is sized for a long, which another
    // driver might write in full. Room for either, and the int is the first.
    let mut g: [libc::c_int; 2] = [0; 2];
    let r = unsafe {
        libc::ioctl(
            std::os::fd::AsRawFd::as_raw_fd(&fd),
            libc::FS_IOC_GETVERSION,
            g.as_mut_ptr(),
        )
    };
    (r == 0).then_some(g[0] as u32)
}

impl Stamp {
    pub fn of(path: &Path) -> Option<Stamp> {
        Identity::of(path).ok().map(|id| Stamp {
            path: path.to_path_buf(),
            id,
        })
    }

    /// Why this item can't be undone or redone now, if it can't.
    fn changed(&self) -> Option<&'static str> {
        match Identity::of(&self.path) {
            Ok(id) if id.same_item(&self.id) => None,
            Ok(_) => Some("Something else has this name now, so it was left alone"),
            Err(_) => Some("This isn't where the change left it any more, so it was left alone"),
        }
    }
}

#[derive(Default)]
pub struct Progress {
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    pub total_items: AtomicU64,
    pub done_items: AtomicU64,
    /// Still measuring; totals are only a lower bound.
    pub scanning: AtomicBool,
    pub current: Mutex<String>,
}

#[derive(Clone)]
pub struct Job {
    pub id: u64,
    pub label: String,
    pub progress: Arc<Progress>,
    cancel: Arc<AtomicBool>,
}

impl Job {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Replace,
    Skip,
    KeepBoth,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer {
    pub choice: Choice,
    pub apply_to_all: bool,
}

pub struct Conflict {
    pub job: u64,
    pub source: PathBuf,
    pub target: PathBuf,
    /// Both folders: Replace will merge.
    pub both_folders: bool,
    /// A file and a folder: Replace isn't offered.
    pub can_replace: bool,
    pub reply: mpsc::SyncSender<Answer>,
}

/// An archive being extracted has unpacked far more than its size, as a zip bomb does. bsdtar
/// is paused until `reply` hears whether to keep going. Stopping is the same as Cancel.
pub struct Expands {
    pub job: u64,
    pub archive: PathBuf,
    /// The archive's size, and how much it has unpacked so far.
    pub size: u64,
    pub written: u64,
    pub reply: mpsc::SyncSender<bool>,
}

pub struct Outcome {
    pub job: u64,
    pub cancelled: bool,
    pub errors: usize,
    /// Items left where they were because of an answer to a conflict, or part of a merge.
    pub skipped: usize,
    pub undo: Option<Undo>,
    /// For an undo or a redo: how many of its steps were reversed, out of how many.
    pub reversed: Option<(usize, usize)>,
    /// New top-level paths, so the UI can select them.
    pub created: Vec<PathBuf>,
    /// Folders that changed, so the UI can refresh them if inotify can't see them.
    pub touched: Vec<PathBuf>,
    /// For a cancelled job that was taken back, what to say instead of that it stopped.
    pub stopped: Option<String>,
}

pub enum Event {
    /// Totals moved. Throttled to about 20 per second per job.
    Progress(u64),
    Conflict(Conflict),
    Expands(Expands),
    /// Something went wrong, told when the job ends, one message for each reason. `path` is
    /// the item when only one failed this way, and empty when the message counts several or is
    /// about no one item. `paths` holds the first few that failed this way, of `count` in all.
    Error {
        job: u64,
        path: PathBuf,
        message: String,
        paths: Vec<PathBuf>,
        count: usize,
    },
    Finished(Outcome),
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

#[derive(Clone)]
pub struct Engine {
    pub trash: TrashConfig,
    sink: Sink,
    next_id: Arc<AtomicU64>,
    /// Test seam: make every rename between folders fail like a move across disks.
    pub force_exdev: bool,
    /// Test seam: make syncing a moved file fail, as a full or removed disk would.
    pub force_sync_error: bool,
    /// Test seam: copy with read and write, as on a kernel that refuses `sendfile`.
    pub force_no_sendfile: bool,
    /// Test seam: don't check for room before a copy, so one can fill its destination partway.
    pub skip_space_check: bool,
    /// Tell each failure as it happens, with its own path, rather than once per reason at the
    /// end. For the command line, which reports each path it was given.
    pub tell_each: bool,
    /// Test seam: wait this long between a file's chunks as `copy_file_range` copies it, so a
    /// copy lasts long enough to follow its progress without writing gigabytes. The `sendfile`
    /// and read-and-write fallbacks don't wait.
    pub slow_copy: Option<std::time::Duration>,
    /// The program that unpacks archives and makes zips. Test seam: one that isn't there.
    pub extractor: OsString,
    /// What unpacking lets bsdtar do. Test seam: limits a small archive reaches.
    pub extract_limits: crate::archive::Limits,
}

impl Engine {
    pub fn new(trash: TrashConfig, sink: Sink) -> Self {
        Self {
            trash,
            sink,
            next_id: Arc::new(AtomicU64::new(1)),
            force_exdev: false,
            force_sync_error: false,
            force_no_sendfile: false,
            skip_space_check: false,
            tell_each: false,
            slow_copy: None,
            extractor: crate::archive::BSDTAR.into(),
            extract_limits: crate::archive::Limits::default(),
        }
    }

    /// A job for work done somewhere else, like formatting a drive, so it shows and can be
    /// stopped as the others are. Its number is from the same count. Whatever does the work
    /// keeps its progress and says when it's over; nothing here runs it.
    pub fn outside_job(&self, label: String) -> Job {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        Job {
            id,
            label,
            progress: Arc::new(Progress::default()),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn start(&self, request: Request) -> Job {
        let request = clean_request(request);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let job = Job {
            id,
            label: label_for(&request),
            progress: Arc::new(Progress::default()),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let mut run = Run {
            job: job.clone(),
            sink: self.sink.clone(),
            trash: self.trash.clone(),
            force_exdev: self.force_exdev,
            force_sync_error: self.force_sync_error,
            force_no_sendfile: self.force_no_sendfile,
            skip_space_check: self.skip_space_check,
            slow_copy: self.slow_copy,
            extractor: self.extractor.clone(),
            extract_limits: self.extract_limits,
            asked_expands: false,
            errors: 0,
            failures: Failures::default(),
            tell_each: self.tell_each,
            stopped: None,
            noted_leftovers: 0,
            private_seen: false,
            sticky_files: None,
            sticky_folders: None,
            last_merged: false,
            last_replaced: None,
            top_dev: 0,
            need: 0,
            measured: Default::default(),
            full: false,
            made: Vec::new(),
            inside_new: false,
            to_delete: Vec::new(),
            renamed: 0,
            care: None,
            looked_at: std::time::SystemTime::now(),
            moving_top: None,
            started: std::time::SystemTime::now(),
            mount_table: None,
            finished_anyway: false,
            steps: Vec::new(),
            trashed: Vec::new(),
            mounts: MountCache::default(),
            reversed: None,
            last_target: None,
            depth: 0,
            created: Vec::new(),
            touched: Vec::new(),
            last_progress: Instant::now() - Duration::from_secs(1),
        };
        std::thread::Builder::new()
            .name("gannet-op".into())
            .spawn(move || {
                run.execute(request);
                let trashed = std::mem::take(&mut run.trashed);
                run.sync_trash(&trashed);
                run.tell_failures();
                let steps = std::mem::take(&mut run.steps);
                let outcome = Outcome {
                    job: run.job.id,
                    cancelled: run.job.is_cancelled() && !run.finished_anyway,
                    errors: run.errors,
                    skipped: run.noted_leftovers,
                    undo: (!steps.is_empty()).then_some(Undo(steps)),
                    reversed: run.reversed,
                    created: std::mem::take(&mut run.created),
                    touched: std::mem::take(&mut run.touched),
                    stopped: run.stopped.take(),
                };
                (run.sink)(Event::Finished(outcome));
            })
            .expect("spawn operation thread");
        job
    }
}

/// Removes trailing slashes and `.` parts. They matter: `lstat("link/")` follows the
/// link, which would defeat every no-follow rule below.
fn clean_path(p: PathBuf) -> PathBuf {
    p.components().collect()
}

fn clean_request(r: Request) -> Request {
    let many = |v: Vec<PathBuf>| v.into_iter().map(clean_path).collect::<Vec<_>>();
    match r {
        Request::Copy { sources, dest } => Request::Copy {
            sources: many(sources),
            dest: clean_path(dest),
        },
        Request::Move { sources, dest } => Request::Move {
            sources: many(sources),
            dest: clean_path(dest),
        },
        Request::Link { sources, dest } => Request::Link {
            sources: many(sources),
            dest: clean_path(dest),
        },
        Request::Trash { paths } => Request::Trash { paths: many(paths) },
        Request::Delete { paths } => Request::Delete { paths: many(paths) },
        Request::Rename { from, to_name } => Request::Rename {
            from: clean_path(from),
            to_name,
        },
        Request::RenameMany { renames } => Request::RenameMany {
            renames: renames
                .into_iter()
                .map(|(from, name)| (clean_path(from), name))
                .collect(),
        },
        Request::NewFolder { parent, name } => Request::NewFolder {
            parent: clean_path(parent),
            name,
        },
        Request::Restore { items } => Request::Restore { items },
        Request::Extract { archives } => Request::Extract {
            archives: many(archives),
        },
        Request::Compress { items } => Request::Compress { items: many(items) },
        Request::Undo(u) => Request::Undo(u),
        Request::Redo(u) => Request::Redo(u),
    }
}

fn label_for(r: &Request) -> String {
    fn count(paths: &[PathBuf]) -> String {
        match paths {
            [one] => format!(
                "“{}”",
                one.file_name().unwrap_or(OsStr::new("/")).to_string_lossy()
            ),
            many => format!("{} items", many.len()),
        }
    }
    fn folder(p: &Path) -> String {
        p.file_name()
            .unwrap_or(p.as_os_str())
            .to_string_lossy()
            .into_owned()
    }
    match r {
        Request::Copy { sources, dest } => {
            format!("Copying {} to {}", count(sources), folder(dest))
        }
        Request::Move { sources, dest } => format!("Moving {} to {}", count(sources), folder(dest)),
        Request::Link { sources, dest } => {
            format!("Linking {} in {}", count(sources), folder(dest))
        }
        Request::Trash { paths } => format!("Moving {} to Trash", count(paths)),
        Request::Delete { paths } => format!("Deleting {}", count(paths)),
        Request::Rename { from, to_name } => format!(
            "Renaming {} to “{}”",
            count(std::slice::from_ref(from)),
            to_name.to_string_lossy()
        ),
        Request::RenameMany { renames } => format!(
            "Renaming {}",
            count(&renames.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>())
        ),
        Request::NewFolder { name, .. } => format!("Creating “{}”", name.to_string_lossy()),
        Request::Restore { items } => format!(
            "Restoring {}",
            count(&items.iter().map(|t| t.original.clone()).collect::<Vec<_>>())
        ),
        Request::Extract { archives } => format!("Extracting {}", count(archives)),
        Request::Compress { items } => format!("Compressing {}", count(items)),
        Request::Undo(_) => "Undoing".to_string(),
        Request::Redo(_) => "Redoing".to_string(),
    }
}

/// A name the app may create: one path component, not `.` or `..`, not too long.
pub fn validate_name(name: &str) -> Result<(), &'static str> {
    validate_name_bytes(name.as_bytes())
}

/// [`validate_name`] for a name that may not be UTF-8.
pub fn validate_name_bytes(name: &[u8]) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("The name can't be empty");
    }
    if name == b"." || name == b".." {
        return Err("That name is reserved");
    }
    if name.contains(&b'/') {
        return Err("A name can't contain “/”");
    }
    if name.contains(&0) {
        return Err("A name can't contain a null character");
    }
    if name.len() > 255 {
        return Err("That name is too long");
    }
    Ok(())
}

/// What a drag does when it's dropped on a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropVerb {
    Move,
    Copy,
    Link,
}

/// The keys held at the drop decide: Ctrl copies, Shift moves, and both make a link. With
/// neither, a drag moves on the same disk and copies to another. It also copies when the
/// disks can't be told apart (`same_disk` is `None`), or when the source can't be deleted.
pub fn drop_verb(ctrl: bool, shift: bool, same_disk: Option<bool>, can_delete: bool) -> DropVerb {
    match (ctrl, shift) {
        (true, true) => DropVerb::Link,
        (true, false) => DropVerb::Copy,
        (false, true) => DropVerb::Move,
        (false, false) if same_disk == Some(true) && can_delete => DropVerb::Move,
        (false, false) => DropVerb::Copy,
    }
}

/// How far `sendfile_rest` got. Each holds the bytes sent, except `Cancelled`.
#[derive(Debug, PartialEq)]
enum Sent {
    /// Reached the end of the input.
    Complete(u64),
    /// `sendfile` can't do this pair, or found nothing to send. Pseudo files can report
    /// that and still have data, so the rest has to be read and written.
    Unsupported(u64),
    Cancelled,
}

/// Copies from the input's current position to its end. Faster than reading and writing
/// when `copy_file_range` won't cross filesystems. `chunk_done` gets each chunk's size
/// and returns false to stop.
fn sendfile_rest(
    input: &File,
    output: &File,
    mut chunk_done: impl FnMut(u64) -> bool,
) -> io::Result<Sent> {
    const CHUNK: usize = 8 * 1024 * 1024;
    let mut sent = 0u64;
    loop {
        match sendfile(output, input, None, CHUNK) {
            Ok(0) if sent == 0 => return Ok(Sent::Unsupported(0)),
            Ok(0) => return Ok(Sent::Complete(sent)),
            Ok(n) => {
                sent += n as u64;
                if !chunk_done(n as u64) {
                    return Ok(Sent::Cancelled);
                }
            }
            Err(Errno::INTR) => continue,
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP | Errno::BADF | Errno::PERM) => {
                return Ok(Sent::Unsupported(sent));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Renames without replacing. Filesystems without `RENAME_NOREPLACE` fall back to a
/// check first, which has a small race but is the best they allow.
pub fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(Errno::INVAL | Errno::NOSYS) => {
            if fs::symlink_metadata(to).is_ok() {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            fs::rename(from, to)
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Copy,
    Move,
}

enum Flow {
    Go,
    Stop,
}

/// Which side of a change an error came from, so its reason names the right thing.
#[derive(Clone, Copy)]
enum Side<'a> {
    /// Reading the item.
    Read,
    /// Writing in this folder.
    Write(&'a Path),
    /// Changing the item where it is, as renaming or deleting it does.
    Change,
}

/// Which file of a copy an error came from.
enum End {
    Source,
    Copy,
}

/// What went wrong, in plain words. `one` follows a single item's name, and `many` follows a
/// count of items that failed the same way. Failures with the same `key` are told as one.
#[derive(Debug, PartialEq)]
struct Reason {
    key: String,
    one: String,
    many: String,
}

impl Reason {
    fn same(text: String) -> Reason {
        Reason {
            key: text.clone(),
            one: text.clone(),
            many: text,
        }
    }
}

/// `“name”`, for a path in a message.
fn quoted(p: &Path) -> String {
    format!(
        "“{}”",
        p.file_name().unwrap_or(p.as_os_str()).to_string_lossy()
    )
}

/// Says why `item` failed, by the kind of error rather than the system's words for it, which
/// stay for kinds not listed here.
fn reason(e: &io::Error, item: &Path, side: Side) -> Reason {
    let folder = match side {
        Side::Read => None,
        Side::Write(f) => Some(f),
        Side::Change => item.parent().filter(|p| !p.as_os_str().is_empty()),
    };
    let kind = e.raw_os_error().map(Errno::from_raw_os_error);
    let fixed = |key: &str, one: &str, many: &str| Reason {
        key: key.into(),
        one: one.into(),
        many: many.into(),
    };
    match (kind, folder) {
        (Some(Errno::NOSPC | Errno::DQUOT), Some(f)) => {
            let short = format!("There isn't enough space in {}", quoted(f));
            // Asking a share costs a round trip that can hang.
            let free = if space::is_remote(f) {
                None
            } else {
                space::free(f)
            };
            let text = match free {
                Some(free) => format!("{short}, which has {} free", size(free)),
                None => short,
            };
            Reason {
                key: format!("no space {}", f.display()),
                one: text.clone(),
                many: text,
            }
        }
        (Some(Errno::ACCESS | Errno::PERM), Some(f)) => {
            Reason::same(format!("You don't have permission to change {}", quoted(f)))
        }
        (Some(Errno::ACCESS | Errno::PERM), None) => fixed(
            "read permission",
            "You don't have permission to read it",
            "You don't have permission to read them",
        ),
        (Some(Errno::ROFS), Some(f)) => {
            Reason::same(format!("{} is on a read-only drive", quoted(f)))
        }
        (Some(Errno::NAMETOOLONG), Some(f)) => Reason {
            key: format!("too long {}", f.display()),
            one: format!("The name is too long for {}", quoted(f)),
            many: format!("The names are too long for {}", quoted(f)),
        },
        (Some(Errno::IO), _) => Reason {
            key: "io".into(),
            one: "The drive couldn't read or write it. It may be failing or have been unplugged"
                .into(),
            many: "The drive couldn't read or write them. It may be failing or have been unplugged"
                .into(),
        },
        // The folder being written in has gone.
        (Some(Errno::NOENT), Some(f)) if matches!(side, Side::Write(_)) => {
            Reason::same(format!("{} is no longer there", quoted(f)))
        }
        (Some(Errno::NOENT), _) => fixed("gone", "It's no longer there", "They're no longer there"),
        _ => Reason::same(describe(e)),
    }
}

/// Whether an error means the destination has no room left, on the disk or in the user's quota.
fn is_full(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error().map(Errno::from_raw_os_error),
        Some(Errno::NOSPC | Errno::DQUOT)
    )
}

/// `20000` as `20,000`.
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// How many of a group's paths are kept to tell, however many failed.
const NAMED: usize = 5;

/// Failures with one reason, told together when the job ends. Only the first few paths are
/// kept, so a job where every file fails holds a count, not a list of them all.
struct Group {
    one: String,
    many: String,
    paths: Vec<PathBuf>,
    count: usize,
    folders: bool,
}

/// What a job has failed at so far, by reason, in the order each reason first came up.
#[derive(Default)]
struct Failures {
    groups: Vec<Group>,
    by_key: std::collections::HashMap<String, usize>,
}

impl Failures {
    fn add(&mut self, path: &Path, reason: Reason) {
        let i = match self.by_key.get(&reason.key) {
            Some(&i) => i,
            None => {
                self.by_key.insert(reason.key.clone(), self.groups.len());
                self.groups.push(Group {
                    one: reason.one.clone(),
                    many: String::new(),
                    paths: Vec::new(),
                    count: 0,
                    folders: false,
                });
                self.groups.len() - 1
            }
        };
        let g = &mut self.groups[i];
        g.count += 1;
        // The newest words, as how much space is free changes as a job goes on.
        g.many = reason.many;
        if g.paths.len() < NAMED {
            g.folders |= fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
            g.paths.push(path.to_path_buf());
        }
    }

    /// One message for each reason. A reason only one item had keeps the item's name first;
    /// several items with the same reason are counted instead of named, and the first few
    /// of them go with the message.
    fn told(self) -> Vec<Told> {
        self.groups
            .into_iter()
            .map(|g| {
                if g.count == 1 {
                    return Told {
                        path: g.paths[0].clone(),
                        message: g.one,
                        paths: g.paths,
                        count: 1,
                    };
                }
                let noun = if g.folders { "items" } else { "files" };
                Told {
                    path: PathBuf::new(),
                    message: format!("{} {noun}: {}", thousands(g.count), g.many),
                    paths: g.paths,
                    count: g.count,
                }
            })
            .collect()
    }
}

/// One message about a job's failures. See [`Event::Error`].
#[derive(Debug, PartialEq)]
struct Told {
    path: PathBuf,
    message: String,
    paths: Vec<PathBuf>,
    count: usize,
}

/// A top-level item placed by a copy or move, noted once the job settles.
struct Top {
    src: PathBuf,
    target: Option<PathBuf>,
    merged: bool,
    replaced: Option<bool>,
}

/// What a copy or move made, so a full destination can take it away again.
enum Made {
    /// A file, link or folder that wasn't there before. A folder is taken away with
    /// everything in it, which this job put there.
    Item(PathBuf),
    /// What a Replace moved to the Trash, to put back.
    Replaced(Trashed),
}

/// What a source was when it was copied, to tell whether it has changed since.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Seen {
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    /// 0 where the filesystem doesn't say.
    ctime: (i64, i64),
}

/// How a filesystem's files can be told apart over time. See [`Seen::unchanged`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Care {
    /// A local disk with fine times: the inode, size and time say.
    Strict,
    /// A local disk with coarse times (vfat, exFAT and msdos keep 2 s, ext3 1 s), where a
    /// change soon after a look can leave the time the same.
    Coarse,
    /// A share whose inode numbers change between looks, and whose times come from another
    /// machine's clock.
    Loose,
}

/// How far around the reference time a file's time is taken as too close to tell. Wide
/// enough for coarse clocks and for a server's clock a little off from this one's.
const WINDOW: i64 = 10;

impl Seen {
    fn of(m: &Metadata) -> Seen {
        Seen {
            ino: m.ino(),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }

    /// Whether `now` is still the file as it was. `reference` is when it was looked at before
    /// copying, or the job's start if earlier, in seconds since the epoch.
    ///
    /// On a local disk with fine times the inode, size and time say. Where the times are coarse,
    /// or on a share, a change soon after the look can leave the times as they were, so the
    /// change time is compared too where the filesystem keeps one, and a file whose time is
    /// at or after 10 s before the reference is taken as changed, which keeps the original.
    /// That also covers a server whose clock runs ahead of this one. A share's inode numbers
    /// can change between looks, so there they aren't compared.
    ///
    /// The limit: a server whose clock is more than 10 s behind can stamp a change made during
    /// the job with a time before the window, and then only the size and change time can tell.
    fn unchanged(&self, now: &Seen, care: Care, reference: i64) -> bool {
        let same_times = self.len == now.len && self.mtime == now.mtime;
        if care == Care::Strict {
            return self.ino == now.ino && same_times;
        }
        let ctime_same = self.ctime == (0, 0) || now.ctime == (0, 0) || self.ctime == now.ctime;
        let recent = now.mtime.0 >= reference - WINDOW;
        let ino_same = care == Care::Loose || self.ino == now.ino;
        ino_same && same_times && ctime_same && !recent
    }
}

/// How the files on the filesystem `path` is on, as the mount table has it, can be told apart.
/// See [`crate::mounts::inodes_renumbered`].
fn care_in(all: &[crate::mounts::Mount], path: &Path) -> Care {
    let point = crate::mounts::mount_point_of(all, path);
    match all
        .iter()
        .rev()
        .find(|m| Some(&m.point) == point.as_ref())
        .map(|m| m.fs_type.as_str())
    {
        Some(t) if crate::mounts::inodes_renumbered(t) => Care::Loose,
        Some("vfat" | "exfat" | "msdos" | "ext3") => Care::Coarse,
        _ => Care::Strict,
    }
}

/// A source a move across disks has copied, removed once everything has been.
enum Moved {
    /// With what it was before it was copied, and the reference time for that (see
    /// [`Seen::unchanged`]), so a file changed since is kept.
    File {
        src: PathBuf,
        was: Seen,
        reference: i64,
        care: Care,
    },
    /// Removed once empty. `clean` if nothing in it failed or was left on purpose.
    Folder { src: PathBuf, clean: bool },
}

struct Run {
    job: Job,
    sink: Sink,
    trash: TrashConfig,
    force_exdev: bool,
    force_sync_error: bool,
    force_no_sendfile: bool,
    slow_copy: Option<std::time::Duration>,
    extractor: OsString,
    extract_limits: crate::archive::Limits,
    /// Whether this job has asked about an archive unpacking far more than its size. It asks
    /// once: Keep going covers the rest of the job's archives too.
    asked_expands: bool,
    errors: usize,
    /// What went wrong, told when the job ends. See [`Failures`].
    failures: Failures,
    tell_each: bool,
    /// Said instead of "Stopped" when a cancelled move was taken back.
    stopped: Option<String>,
    /// Items left in place on purpose, so a folder that won't empty isn't a surprise.
    noted_leftovers: usize,
    /// Whether `scan` met anything other users can't read.
    private_seen: bool,
    /// The answers given with "apply to all". Folders and files are kept apart, because
    /// Replace on a folder only merges, and that must never authorize overwriting files.
    sticky_files: Option<Answer>,
    sticky_folders: Option<Answer>,
    last_merged: bool,
    /// Whether a top-level Replace was asked for (`Some`) and went through (`Some(true)`), so
    /// the item it was to replace isn't taken for the new one when it didn't. Not by inode:
    /// a hard link of the same file can be what it replaces.
    last_replaced: Option<bool>,
    top_dev: u64,
    /// What the scanned files will take on a disk.
    need: u64,
    /// Sources scanned before a move, so they aren't again when the move turns out to cross disks.
    measured: std::collections::HashSet<PathBuf>,
    /// The destination filled up, so the copy or move stops and is undone.
    full: bool,
    /// What this copy or move made, outside the folders it made. See [`Made`].
    made: Vec<Made>,
    /// Inside a folder this job made, whose contents go with it.
    inside_new: bool,
    /// What a move across disks has copied, for removing once it all has.
    to_delete: Vec<Moved>,
    /// Top-level items this move renamed on their own disk, which a full disk or a stop doesn't
    /// take back.
    renamed: usize,
    /// Whether the top-level item being moved, `moving_top`, is on a share whose inode numbers
    /// can change. See [`Seen::unchanged`].
    care: Option<Care>,
    /// When the item being placed was last looked at, before it's copied.
    looked_at: std::time::SystemTime,
    moving_top: Option<PathBuf>,
    /// When the job started, as the clock has it, for telling a source changed during it.
    started: std::time::SystemTime,
    /// The mount table, read once a move needs it.
    mount_table: Option<Vec<crate::mounts::Mount>>,
    /// A stop came once every copy had arrived, so the move was finished.
    finished_anyway: bool,
    skip_space_check: bool,
    /// What this job changed, for its undo.
    steps: Vec<Step>,
    /// Everything this job moved to the Trash, to save to disk at the end.
    trashed: Vec<Trashed>,
    mounts: MountCache,
    reversed: Option<(usize, usize)>,
    /// Where the current top-level item is going.
    last_target: Option<PathBuf>,
    depth: usize,
    created: Vec<PathBuf>,
    touched: Vec<PathBuf>,
    last_progress: Instant,
}

impl Run {
    /// Does the request, noting each change in `steps`.
    fn execute(&mut self, request: Request) {
        match request {
            Request::Copy { sources, dest } => {
                let (need, away) = self.measure(&sources, &dest, Mode::Copy);
                if self.room_for(&away, &dest, need) {
                    self.place_all(&sources, &dest, Mode::Copy);
                }
            }
            Request::Move { sources, dest } => {
                self.job
                    .progress
                    .total_items
                    .store(sources.len() as u64, Ordering::Relaxed);
                // What goes to another disk is copied, so it's measured first, as a copy is.
                let dest_dev = fs::metadata(&dest).map(|m| m.dev()).ok();
                let copied: Vec<PathBuf> = sources
                    .iter()
                    .filter(|s| {
                        self.force_exdev
                            || fs::symlink_metadata(s).is_ok_and(|m| Some(m.dev()) != dest_dev)
                    })
                    .cloned()
                    .collect();
                let (need, away) = self.measure(&copied, &dest, Mode::Move);
                self.measured = copied.into_iter().collect();
                if self.room_for(&away, &dest, need) {
                    self.place_all(&sources, &dest, Mode::Move);
                }
            }
            Request::Link { sources, dest } => {
                self.job
                    .progress
                    .total_items
                    .store(sources.len() as u64, Ordering::Relaxed);
                self.link_all(&sources, &dest);
            }
            Request::Trash { paths } => self.trash_all(paths),
            Request::Delete { paths } => {
                self.scan(&paths, true);
                for p in &paths {
                    if self.job.is_cancelled() {
                        break;
                    }
                    if let Ok(m) = fs::symlink_metadata(p) {
                        self.top_dev = m.dev();
                    }
                    self.delete_tree(p);
                    if fs::symlink_metadata(p).is_err()
                        && let Some(info) = trash::info_file_for(&self.trash, p)
                    {
                        let _ = fs::remove_file(info);
                    }
                    self.touch_parent(p);
                }
            }
            Request::Rename { from, to_name } => self.rename(from, to_name),
            Request::RenameMany { renames } => self.rename_many(renames),
            Request::NewFolder { parent, name } => {
                let target = parent.join(&name);
                match validate_name(&name.to_string_lossy())
                    .map_err(io::Error::other)
                    .and_then(|_| fs::create_dir(&target))
                {
                    Ok(()) => {
                        if let Some(stamp) = Stamp::of(&target) {
                            self.steps.push(Step::NewFolder(stamp));
                        }
                        self.created.push(target);
                        self.touched.push(parent);
                    }
                    Err(e) => self.fail(&target, &e),
                }
            }
            Request::Restore { items } => self.restore_all(items),
            Request::Extract { archives } => self.extract_all(archives),
            Request::Compress { items } => self.compress(items),
            Request::Undo(u) | Request::Redo(u) => self.reverse(u),
        }
    }

    fn restore_all(&mut self, items: Vec<Trashed>) {
        self.job
            .progress
            .total_items
            .store(items.len() as u64, Ordering::Relaxed);
        for t in items {
            if self.job.is_cancelled() {
                break;
            }
            match trash::restore(&t) {
                Ok(()) => {
                    if let Some(stamp) = Stamp::of(&t.original) {
                        self.steps.push(Step::Made(stamp));
                    }
                    self.created.push(t.original.clone());
                    self.touch_parent(&t.original);
                    self.touch_parent(&t.file);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let at = t
                        .original
                        .parent()
                        .map_or_else(String::new, |p| format!(" in {}", p.display()));
                    self.report(
                        &t.original,
                        format!(
                            "Something with this name is already{at}, so it stayed in the Trash"
                        ),
                    );
                }
                Err(e) => self.fail(&t.original, &e),
            }
            self.job.progress.done_items.fetch_add(1, Ordering::Relaxed);
            self.tick();
        }
    }

    fn extract_all(&mut self, archives: Vec<PathBuf>) {
        let sizes: Vec<u64> = archives
            .iter()
            .map(|a| fs::metadata(a).map_or(0, |m| m.len()))
            .collect();
        self.job
            .progress
            .total_bytes
            .store(sizes.iter().sum(), Ordering::Relaxed);
        self.job
            .progress
            .total_items
            .store(archives.len() as u64, Ordering::Relaxed);
        let mut before = 0;
        for (a, size) in archives.iter().zip(sizes) {
            if self.job.is_cancelled() {
                break;
            }
            self.extract_one(a, before, size);
            before += size;
            self.job
                .progress
                .done_bytes
                .store(before, Ordering::Relaxed);
            self.job.progress.done_items.fetch_add(1, Ordering::Relaxed);
            self.tick();
        }
    }

    /// Unpacks into a hidden folder beside the archive, then renames that into place, so a
    /// half-unpacked folder never shows under the real name, and a failure leaves nothing.
    /// When everything is in one folder, that folder is what goes into place.
    fn extract_one(&mut self, archive: &Path, before: u64, size: u64) {
        self.set_current(archive);
        let Some(parent) = archive.parent() else {
            return;
        };
        let file = match File::open(archive) {
            Ok(f) => f,
            Err(e) => return self.fail_as(archive, &e, Side::Read),
        };
        let tmp = temp_name(archive);
        if let Err(e) = fs::create_dir(&tmp) {
            return self.fail(archive, &e);
        }
        let (progress, sink, job, cancel) = (
            self.job.progress.clone(),
            self.sink.clone(),
            self.job.id,
            self.job.cancel.clone(),
        );
        let mut last = Instant::now();
        let mut asked = self.asked_expands;
        let unpacked = crate::archive::unpack(
            &self.extractor,
            &file,
            &tmp,
            &self.extract_limits,
            crate::archive::has_index(archive.file_name().map_or(&b""[..], |n| n.as_bytes())),
            |name| {
                if let Ok(mut c) = progress.current.lock() {
                    *c = name
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or(name)
                        .to_string();
                }
            },
            |at| {
                // Zip and 7z read their tables at the end first, then go back for the entries, so
                // this follows where it's reading now rather than the furthest it has been.
                progress
                    .done_bytes
                    .store(before + at.min(size), Ordering::Relaxed);
                if last.elapsed() >= Duration::from_millis(50) {
                    last = Instant::now();
                    sink(Event::Progress(job));
                }
                !cancel.load(Ordering::Relaxed)
            },
            |written| {
                if asked {
                    return true;
                }
                asked = true;
                let (tx, rx) = mpsc::sync_channel(1);
                sink(Event::Expands(Expands {
                    job,
                    archive: archive.to_path_buf(),
                    size,
                    written,
                    reply: tx,
                }));
                loop {
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(true) => return true,
                        // Stop is Cancel, for the rest of the job too.
                        Ok(false) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) if !cancel.load(Ordering::Relaxed) => {
                        }
                        // Cancelled, or the UI went away.
                        Err(_) => break,
                    }
                }
                cancel.store(true, Ordering::Relaxed);
                false
            },
        );
        self.asked_expands = asked;
        if let Err(why) = unpacked {
            remove_partial(&tmp);
            match why {
                crate::archive::Failed::Cancelled => {}
                // Said in full, as a copy that won't fit is, since it names the folder too.
                crate::archive::Failed::WontFit { needs, keep, free } => {
                    let what = format!(
                        "Extracting {} needs {}",
                        quoted(archive),
                        crate::listing::size(needs)
                    );
                    // The archive alone would fit, so what's kept free is why it doesn't start.
                    let kept = if needs <= free {
                        format!(" plus {} kept free", crate::listing::size(keep))
                    } else {
                        String::new()
                    };
                    self.report(
                        Path::new(""),
                        format!(
                            "{what}{kept}, but {} only has {} free",
                            quoted(parent),
                            crate::listing::size(free)
                        ),
                    );
                }
                why => self.report(archive, why.message()),
            }
            return;
        }
        // What goes into place is decided once, and that same folder is what the links are
        // checked against: a link can stay inside the hidden folder yet leave the one put in place.
        let only = only_folder(&tmp);
        let (from, name) = match &only {
            Some(n) => (tmp.join(n), n.as_bytes().to_vec()),
            None => (
                tmp.clone(),
                crate::archive::folder_name(archive.file_name().map_or(&b""[..], |n| n.as_bytes())),
            ),
        };
        let opened = match crate::archive::check_links(&from, &self.job.cancel) {
            Ok(o) => o,
            Err(why) => {
                remove_partial(&tmp);
                if !matches!(why, crate::archive::Failed::Cancelled) {
                    self.report(archive, why.message());
                }
                return;
            }
        };
        // Something could take the name between choosing it and the rename, so it tries again.
        let mut placed = Err(io::Error::from(io::ErrorKind::AlreadyExists));
        let mut target = PathBuf::new();
        for _ in 0..100 {
            target = numbered_name(parent, &name);
            placed = rename_noreplace(&from, &target);
            if !matches!(&placed, Err(e) if e.kind() == io::ErrorKind::AlreadyExists) {
                break;
            }
        }
        if let Err(e) = placed {
            remove_partial(&tmp);
            return self.fail(archive, &e);
        }
        if only.is_some() {
            let _ = fs::remove_dir(&tmp);
        }
        // Folders opened up for the check get their own modes back now they're in place. The one
        // moved had to be writable to move to another folder, so this waits until now, and that
        // one stays writable for its owner so undo can move it to the Trash.
        crate::archive::restore_modes(&target, &opened);
        if let Some(stamp) = Stamp::of(&target) {
            self.steps.push(Step::Made(stamp));
        }
        self.created.push(target.clone());
        self.touch_parent(&target);
    }

    /// Makes the zip in a hidden file beside where it goes, then renames that into place, so a
    /// half-made zip never shows under the real name, and a failure leaves nothing. The folder
    /// on screen sees the hidden file appear, close and move: a few changes whatever the size.
    fn compress(&mut self, items: Vec<PathBuf>) {
        let Some(place) = zip_place(&items).map(|p| through_links(p, &items)) else {
            return;
        };
        self.touched.push(place.folder.clone());
        let full: Vec<PathBuf> = place.names.iter().map(|n| place.folder.join(n)).collect();
        self.scan(&full, false);
        if self.job.is_cancelled() {
            return;
        }
        // Folders on the way to an item, as from search results or Recent, guard it too: a file
        // other users could read in a folder they can't enter is still private.
        for name in &place.names {
            let mut dir = place.folder.clone();
            for part in name.parent().into_iter().flat_map(Path::components) {
                dir.push(part);
                if fs::metadata(&dir).is_ok_and(|m| m.mode() & 0o005 != 0o005) {
                    self.private_seen = true;
                }
            }
        }
        let tmp = temp_name(&place.folder.join("zip"));
        // A zip holding anything other users can't read is only for its owner too.
        let mode = if self.private_seen { 0o600 } else { 0o666 };
        let file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) => return self.cant_make_zip_in(&place.folder, &e),
        };
        let (progress, sink, job, cancel) = (
            self.job.progress.clone(),
            self.sink.clone(),
            self.job.id,
            self.job.cancel.clone(),
        );
        let mut last = Instant::now();
        // bsdtar tells of an entry once it's done, so progress says what's done.
        let folder = place.folder.clone();
        let packed = crate::archive::pack(
            &self.extractor,
            &place.folder,
            &place.names,
            &file,
            |name| {
                let bytes = fs::symlink_metadata(folder.join(name))
                    .map_or(0, |m| if m.is_dir() { 0 } else { m.len() });
                progress.done_bytes.fetch_add(bytes, Ordering::Relaxed);
                progress.done_items.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut c) = progress.current.lock() {
                    *c = name
                        .file_name()
                        .unwrap_or(name.as_os_str())
                        .to_string_lossy()
                        .into_owned();
                }
            },
            || {
                if last.elapsed() >= Duration::from_millis(50) {
                    last = Instant::now();
                    sink(Event::Progress(job));
                }
                !cancel.load(Ordering::Relaxed)
            },
        );
        // Written out before it takes the name, so a crash can't leave an empty zip there. Stop can
        // come while that's done, and then the zip doesn't take its name either.
        let packed = packed
            .and_then(|()| file.sync_all().map_err(crate::archive::Failed::Io))
            .and_then(|()| {
                if self.job.is_cancelled() {
                    Err(crate::archive::Failed::Cancelled)
                } else {
                    Ok(())
                }
            });
        drop(file);
        if let Err(why) = packed {
            let _ = fs::remove_file(&tmp);
            if !matches!(why, crate::archive::Failed::Cancelled) {
                // The message names what failed, so no item goes in front of it.
                self.report(Path::new(""), why.compress_message());
            }
            return;
        }
        // Something could take the name between choosing it and the rename, so it tries again.
        let mut placed = Err(io::Error::from(io::ErrorKind::AlreadyExists));
        let mut target = PathBuf::new();
        for _ in 0..100 {
            target = numbered_file_name(&place.folder, &place.stem, b".zip");
            placed = rename_noreplace(&tmp, &target);
            if !matches!(&placed, Err(e) if e.kind() == io::ErrorKind::AlreadyExists) {
                break;
            }
        }
        if let Err(e) = placed {
            let _ = fs::remove_file(&tmp);
            return self.cant_make_zip_in(&place.folder, &e);
        }
        if let Some(stamp) = Stamp::of(&target) {
            self.steps.push(Step::Made(stamp));
        }
        self.created.push(target);
    }

    /// The zip couldn't be made in `folder`, or put in place there. Said without an item's name in
    /// front, since it's about the folder, which can be one the user never opened, as `/`.
    fn cant_make_zip_in(&mut self, folder: &Path, e: &io::Error) {
        let name = folder.file_name().map_or_else(
            || folder.to_string_lossy().into_owned(),
            |n| n.to_string_lossy().into_owned(),
        );
        self.report(
            Path::new(""),
            format!("Gannet couldn't make the ZIP in “{name}”: {}", describe(e)),
        );
    }

    fn rename(&mut self, from: PathBuf, to_name: OsString) {
        if let Err(msg) = validate_name(&to_name.to_string_lossy()) {
            self.fail(&from, &io::Error::other(msg));
            return;
        }
        let parent = from.parent().unwrap_or(Path::new("/")).to_path_buf();
        let to = parent.join(&to_name);
        match rename_noreplace(&from, &to) {
            Ok(()) => {
                if let Some(stamp) = Stamp::of(&to) {
                    self.steps.push(Step::Moved { from, to: stamp });
                }
                self.created.push(to);
                self.touched.push(parent);
            }
            Err(e) => self.fail(&from, &e),
        }
    }

    /// Renames several items, all or nothing. Everything is checked first, so a clash changes
    /// nothing. Each item goes once its new name is free: when one is waiting for another to
    /// move off its name, the other goes first, and items swapping names round a loop free one
    /// name by moving one of them to a hidden temporary name. Each rename is a step, so one
    /// undo reverses them all, in reverse order, through the same names. If a rename fails or
    /// the job is cancelled, the ones done are put back and nothing is left to undo.
    fn rename_many(&mut self, renames: Vec<(PathBuf, OsString)>) {
        let Some((moves, case_only)) = self.plan_renames(&renames) else {
            return;
        };
        self.job
            .progress
            .total_items
            .store(moves.len() as u64, Ordering::Relaxed);
        for (from, _) in &moves {
            self.touch_parent(from);
        }
        let mut at: Vec<PathBuf> = moves.iter().map(|(from, _)| from.clone()).collect();
        // Each rename done, as where it came from, where it went and the item, for undo.
        let mut done: Vec<(PathBuf, PathBuf, Option<Stamp>)> = Vec::new();
        // A disk that ignores case finds `a.JPG` already at `a.jpg`, so a rename that only
        // changes case can't go straight there without replacing. It steps aside first.
        for &i in &case_only {
            let temp = rename_temp_name(&at[i]);
            if self.job.is_cancelled() || !self.rename_step(&at[i], &temp, &moves[i].0, &mut done) {
                return self.unrename(done);
            }
            at[i] = temp;
        }
        // Which item is waiting for each name. Names are unique, so each item waits on at most
        // one other and at most one waits on it: once nothing is ready, what's left is loops.
        let wants: std::collections::HashMap<&Path, usize> = moves
            .iter()
            .enumerate()
            .map(|(i, (_, to))| (to.as_path(), i))
            .collect();
        let held: std::collections::HashSet<&Path> = at.iter().map(PathBuf::as_path).collect();
        let mut ready: Vec<usize> = (0..moves.len())
            .rev()
            .filter(|&i| !held.contains(moves[i].1.as_path()))
            .collect();
        let mut finished = vec![false; moves.len()];
        let mut left = moves.len();
        let mut next_loop = 0;
        while left > 0 {
            if self.job.is_cancelled() {
                return self.unrename(done);
            }
            let (i, to) = match ready.pop() {
                Some(i) => (i, moves[i].1.clone()),
                None => {
                    // Everything left is waiting on another in a loop.
                    while finished[next_loop] {
                        next_loop += 1;
                    }
                    (next_loop, rename_temp_name(&at[next_loop]))
                }
            };
            let from = at[i].clone();
            if !self.rename_step(&from, &to, &moves[i].0, &mut done) {
                return self.unrename(done);
            }
            if let Some(&j) = wants.get(from.as_path())
                && !finished[j]
            {
                ready.push(j);
            }
            at[i] = to;
            if at[i] == moves[i].1 {
                finished[i] = true;
                left -= 1;
                self.created.push(at[i].clone());
                self.job.progress.done_items.fetch_add(1, Ordering::Relaxed);
                self.tick();
            }
        }
        for (from, _, stamp) in done {
            if let Some(to) = stamp {
                self.steps.push(Step::Moved { from, to });
            }
        }
    }

    /// One rename of a batch, from where the item is to `to`, noted in `done`. `item` is where it
    /// started, to name it if this fails. False if it failed, which has been reported.
    fn rename_step(
        &mut self,
        from: &Path,
        to: &Path,
        item: &Path,
        done: &mut Vec<(PathBuf, PathBuf, Option<Stamp>)>,
    ) -> bool {
        self.set_current(item);
        // A temporary name means nothing to the user, so a failure there names the item.
        let shown = if to
            .file_name()
            .is_some_and(|n| n.as_bytes().starts_with(RENAME_TEMP.as_bytes()))
        {
            item
        } else {
            to
        };
        if let Err(e) = rename_noreplace(from, to) {
            self.report(shown, format!("{}, so nothing was renamed", describe(&e)));
            return false;
        }
        let stamp = Stamp::of(to);
        let found = stamp.is_some();
        done.push((from.to_path_buf(), to.to_path_buf(), stamp));
        // Without knowing which item it is, undo couldn't take it back through this step.
        if !found {
            self.report(
                shown,
                "It couldn't be found after renaming, so nothing was renamed".into(),
            );
        }
        found
    }

    /// The renames that change a name, as from and to, once each name is checked: valid, not
    /// given twice, and not already taken by something that isn't being renamed. Also which
    /// of them only change the case of letters, or find the item itself at its new name, as a
    /// disk that ignores case does.
    #[allow(clippy::type_complexity)]
    fn plan_renames(
        &mut self,
        renames: &[(PathBuf, OsString)],
    ) -> Option<(Vec<(PathBuf, PathBuf)>, Vec<usize>)> {
        let mut moves = Vec::new();
        let mut targets = std::collections::HashSet::new();
        for (from, name) in renames {
            let target = from.parent().unwrap_or(Path::new("/")).join(name);
            let unchanged = target == *from;
            if !unchanged && let Err(msg) = validate_name_bytes(name.as_bytes()) {
                self.report(from, format!("{msg}, so nothing was renamed"));
                return None;
            }
            if !unchanged && fs::symlink_metadata(from).is_err() {
                self.report(
                    from,
                    "This isn't here any more, so nothing was renamed".into(),
                );
                return None;
            }
            if !targets.insert(target.clone()) {
                self.report(
                    &target,
                    "Two items would get this name, so nothing was renamed".into(),
                );
                return None;
            }
            if !unchanged {
                moves.push((from.clone(), target));
            }
        }
        let moving: std::collections::HashSet<&Path> =
            moves.iter().map(|(from, _)| from.as_path()).collect();
        let mut case_only = Vec::new();
        for (i, (from, to)) in moves.iter().enumerate() {
            // Only a name that differs in case: a hard link under another name is the same
            // item too, but it's another name, and taken.
            let same_but_case = from.file_name().zip(to.file_name()).is_some_and(|(a, b)| {
                a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
            });
            let itself = same_but_case
                && Identity::of(to)
                    .ok()
                    .zip(Identity::of(from).ok())
                    .is_some_and(|(a, b)| a.same_item(&b));
            if same_but_case {
                case_only.push(i);
            }
            if !itself && !moving.contains(to.as_path()) && fs::symlink_metadata(to).is_ok() {
                self.report(
                    to,
                    "Something already has this name, so nothing was renamed".into(),
                );
                return None;
            }
        }
        Some((moves, case_only))
    }

    /// Puts back the renames done, last first. One that can't be put back stops it there, as
    /// the ones before it may need its name, and what's still renamed is left to undo.
    fn unrename(&mut self, mut done: Vec<(PathBuf, PathBuf, Option<Stamp>)>) {
        while let Some((from, to, stamp)) = done.pop() {
            if let Err(e) = rename_noreplace(&to, &from) {
                let name = from
                    .file_name()
                    .unwrap_or(from.as_os_str())
                    .to_string_lossy();
                self.report(
                    &to,
                    format!(
                        "Couldn't be put back as “{name}”: {}. Undo can try again",
                        describe(&e)
                    ),
                );
                done.push((from, to, stamp));
                break;
            }
        }
        self.created.clear();
        for (from, _, stamp) in done {
            if let Some(to) = stamp {
                self.steps.push(Step::Moved { from, to });
            }
        }
    }

    fn trash_all(&mut self, paths: Vec<PathBuf>) {
        self.job
            .progress
            .total_items
            .store(paths.len() as u64, Ordering::Relaxed);
        for p in &paths {
            if self.job.is_cancelled() {
                break;
            }
            if let Err(e) = self.trash_one(p) {
                self.report(p, e);
            }
            self.touch_parent(p);
            self.job.progress.done_items.fetch_add(1, Ordering::Relaxed);
            self.tick();
        }
    }

    /// Moves one item to the Trash and notes it as a step. The error is the message to show.
    fn trash_one(&mut self, p: &Path) -> Result<Trashed, String> {
        let t = trash::trash_in_batch(&self.trash, p, &mut self.mounts).map_err(|e| match e {
            TrashError::Io(e) => describe(&e),
            e => e.to_string(),
        })?;
        if let Some(at) = Stamp::of(&t.file) {
            self.steps.push(Step::Trashed {
                item: t.clone(),
                at,
            });
        }
        self.trashed.push(t.clone());
        Ok(t)
    }

    /// Saves a finished batch to disk, once for each Trash folder it went to. The items
    /// have already moved, so a failure is reported and they stay in the Trash.
    fn sync_trash(&mut self, done: &[Trashed]) {
        let mut folders: Vec<&Path> = Vec::new();
        for t in done {
            if let Some(folder) = t.info.parent()
                && !folders.contains(&folder)
            {
                folders.push(folder);
            }
        }
        for folder in folders {
            let synced = if self.force_sync_error {
                Err(Errno::IO.into())
            } else {
                File::open(folder).and_then(|d| syncfs(&d).map_err(io::Error::from))
            };
            if let Err(e) = synced {
                self.report(
                    folder,
                    format!(
                        "Moved to the Trash, but it may not be saved to disk yet: {}",
                        describe(&e)
                    ),
                );
            }
        }
    }

    /// Reverses each step, last first, checking first that the item is still the one the
    /// step left. The steps that reverse what this did go in `steps`, for a redo.
    fn reverse(&mut self, u: Undo) {
        let total = u.0.len();
        let mut done = 0;
        self.job
            .progress
            .total_items
            .store(total as u64, Ordering::Relaxed);
        for step in u.0.into_iter().rev() {
            if self.job.is_cancelled() {
                break;
            }
            let before = self.steps.len();
            if let Flow::Stop = self.reverse_step(step) {
                break;
            }
            done += usize::from(self.steps.len() > before);
            self.job.progress.done_items.fetch_add(1, Ordering::Relaxed);
            self.tick();
        }
        self.reversed = Some((done, total));
    }

    fn reverse_step(&mut self, step: Step) -> Flow {
        let stamp = match &step {
            Step::Moved { to, .. } => Some(to),
            Step::Made(at) | Step::NewFolder(at) | Step::Trashed { at, .. } => Some(at),
            Step::Removed(_) => None,
        };
        if let Some(stamp) = stamp
            && let Some(why) = stamp.changed()
        {
            self.report(&stamp.path, why.into());
            return Flow::Go;
        }
        match step {
            Step::Moved { from, to } => {
                self.last_target = None;
                let flow = self.place(&to.path, from.clone(), Mode::Move);
                let top = self.top(&to.path);
                let back_in = from.parent().unwrap_or(&from).to_path_buf();
                self.settle(
                    vec![top],
                    std::slice::from_ref(&to.path),
                    &back_in,
                    Mode::Move,
                );
                self.touch_parent(&from);
                self.touch_parent(&to.path);
                return flow;
            }
            Step::Made(at) => {
                if self
                    .trash_one(&at.path)
                    .map_err(|e| self.report(&at.path, e))
                    .is_ok()
                {
                    self.touch_parent(&at.path);
                }
            }
            Step::NewFolder(at) => match fs::remove_dir(&at.path) {
                Ok(()) => {
                    self.steps.push(Step::Removed(at.path.clone()));
                    self.touch_parent(&at.path);
                }
                // Something was put in it since, so it goes to the Trash with that.
                Err(e) if e.raw_os_error() == Some(Errno::NOTEMPTY.raw_os_error()) => {
                    if self
                        .trash_one(&at.path)
                        .map_err(|e| self.report(&at.path, e))
                        .is_ok()
                    {
                        self.touch_parent(&at.path);
                    }
                }
                Err(e) => self.fail(&at.path, &e),
            },
            Step::Removed(path) => match fs::create_dir(&path) {
                Ok(()) => {
                    if let Some(stamp) = Stamp::of(&path) {
                        self.steps.push(Step::NewFolder(stamp));
                    }
                    self.created.push(path.clone());
                    self.touch_parent(&path);
                }
                Err(e) => self.fail(&path, &e),
            },
            Step::Trashed { item, .. } => match trash::restore(&item) {
                Ok(()) => {
                    if let Some(stamp) = Stamp::of(&item.original) {
                        self.steps.push(Step::Made(stamp));
                    }
                    self.created.push(item.original.clone());
                    self.touch_parent(&item.original);
                    self.touch_parent(&item.file);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    self.report(
                        &item.original,
                        "Something else has this name now, so this stayed in the Trash".into(),
                    );
                }
                Err(e) => self.fail(&item.original, &e),
            },
        }
        Flow::Go
    }

    fn touch_parent(&mut self, p: &Path) {
        if let Some(parent) = p.parent()
            && !self.touched.iter().any(|t| t == parent)
        {
            self.touched.push(parent.to_path_buf());
        }
    }

    fn fail(&mut self, path: &Path, e: &io::Error) {
        self.fail_as(path, e, Side::Change);
    }

    fn fail_as(&mut self, path: &Path, e: &io::Error, side: Side) {
        let r = reason(e, path, side);
        self.note_failure(path, r);
    }

    /// Notes a failure, told when the job ends. An empty path is a message about no one item.
    fn report(&mut self, path: &Path, message: String) {
        self.note_failure(path, Reason::same(message));
    }

    fn note_failure(&mut self, path: &Path, reason: Reason) {
        self.errors += 1;
        if self.tell_each {
            (self.sink)(Event::Error {
                job: self.job.id,
                path: path.to_path_buf(),
                message: reason.one,
                paths: vec![path.to_path_buf()],
                count: 1,
            });
        } else {
            self.failures.add(path, reason);
        }
    }

    /// Tells the job's failures, one message for each reason, so a folder of files that all
    /// failed the same way gives one notice and one announcement, not one for each file.
    fn tell_failures(&mut self) {
        for t in std::mem::take(&mut self.failures).told() {
            (self.sink)(Event::Error {
                job: self.job.id,
                path: t.path,
                message: t.message,
                paths: t.paths,
                count: t.count,
            });
        }
    }

    /// A copy failed. A full destination stops the whole job, which is then undone, and says
    /// so once; anything else is reported and the job goes on.
    fn copy_failed(&mut self, item: &Path, e: &io::Error, side: Side) -> Flow {
        if is_full(e) {
            self.full = true;
            return Flow::Stop;
        }
        self.fail_as(item, e, side);
        Flow::Go
    }

    fn tick(&mut self) {
        if self.last_progress.elapsed() >= Duration::from_millis(50) {
            self.last_progress = Instant::now();
            (self.sink)(Event::Progress(self.job.id));
        }
    }

    fn set_current(&self, p: &Path) {
        if let Ok(mut c) = self.job.progress.current.lock() {
            *c = p
                .file_name()
                .unwrap_or(p.as_os_str())
                .to_string_lossy()
                .into_owned();
        }
    }

    /// Scans the sources for progress, and says which are on another device than `dest` and
    /// what they take: the blocks allocated to them on their own disk, so a sparse file counts
    /// only what it holds. Sources on the same device as `dest` aren't counted. A copy there
    /// shares blocks only on a filesystem with reflinks, but a disk that fills is caught as the
    /// copy goes, and the copy is taken back.
    fn measure(&mut self, sources: &[PathBuf], dest: &Path, mode: Mode) -> (u64, Vec<PathBuf>) {
        let dest_dev = fs::metadata(dest).map(|m| m.dev()).ok();
        let mut need = 0;
        let mut away = Vec::new();
        for src in sources {
            let before = self.need;
            // A move leaves a disk mounted inside a folder where it is, so it isn't counted.
            self.scan(std::slice::from_ref(src), mode == Mode::Move);
            if fs::symlink_metadata(src).is_ok_and(|m| Some(m.dev()) != dest_dev) {
                need += self.need - before;
                away.push(src.clone());
            }
        }
        (need, away)
    }

    /// Whether `dest` has room for `away`, the sources from other devices, which take `need`.
    /// If clearly not, says so and nothing starts. Anything that makes the need unclear skips
    /// the check, and a disk that fills anyway is caught as the copy goes:
    /// - something with a source's name is already in `dest`, to be merged into or asked about;
    /// - `dest` is on a network share or FUSE, where asking costs a round trip;
    /// - `dest` is on btrfs, zfs or bcachefs, which can compress, share blocks with other
    ///   subvolumes of one pool, or dedupe. See [`space::worth_checking`].
    fn room_for(&mut self, away: &[PathBuf], dest: &Path, need: u64) -> bool {
        if need == 0 || self.skip_space_check || self.job.is_cancelled() {
            return true;
        }
        // In this order, so nothing on a share is looked up.
        if !space::worth_checking(dest)
            || away.iter().any(|s| {
                s.file_name()
                    .is_some_and(|n| fs::symlink_metadata(dest.join(n)).is_ok())
            })
        {
            return true;
        }
        let Some(free) = space::free(dest) else {
            return true;
        };
        if need <= free {
            return true;
        }
        let what = match away {
            [one] => format!("{} needs", quoted(one)),
            many => format!("These {} items need", thousands(many.len())),
        };
        self.report(
            Path::new(""),
            format!(
                "{what} {}, but {} only has {} free",
                size(need),
                quoted(dest),
                size(free)
            ),
        );
        false
    }

    /// Adds up the bytes and items so progress has totals.
    /// With `stop_at_mounts`, as for a move or a delete, which leave another disk mounted inside
    /// a folder alone, what's on it isn't counted either.
    fn scan(&mut self, paths: &[PathBuf], stop_at_mounts: bool) {
        let progress = self.job.progress.clone();
        progress.scanning.store(true, Ordering::Relaxed);
        // Each with the device of the item it's inside, given, or None for one given.
        let mut stack: Vec<(PathBuf, Option<u64>)> =
            paths.iter().map(|p| (p.clone(), None)).collect();
        while let Some((p, top)) = stack.pop() {
            if self.job.is_cancelled() {
                break;
            }
            let Ok(m) = fs::symlink_metadata(&p) else {
                continue;
            };
            let top = top.unwrap_or(m.dev());
            if stop_at_mounts && m.is_dir() && is_mount_boundary(&p, &m, top) {
                continue;
            }
            progress.total_items.fetch_add(1, Ordering::Relaxed);
            // A folder others can see into but not enter keeps what's in it from them too.
            let open_to_others = if m.is_dir() { 0o005 } else { 0o004 };
            self.private_seen |= !m.is_symlink() && m.mode() & open_to_others != open_to_others;
            if m.is_dir() {
                if let Ok(rd) = fs::read_dir(&p) {
                    stack.extend(rd.flatten().map(|e| (e.path(), Some(top))));
                }
            } else {
                progress.total_bytes.fetch_add(m.len(), Ordering::Relaxed);
                // Allocated blocks count only what a sparse file holds, and the size rounded up
                // to whole blocks leaves out space a file has reserved but not used.
                self.need += (m.blocks() * 512).min(m.len().div_ceil(4096) * 4096);
            }
            self.tick();
        }
        progress.scanning.store(false, Ordering::Relaxed);
    }

    fn link_all(&mut self, sources: &[PathBuf], dest: &Path) {
        // First, so a job stopped partway still reports the folder its links are in.
        self.touched.push(dest.to_path_buf());
        for src in sources {
            if self.job.is_cancelled() {
                return;
            }
            self.set_current(src);
            if !self.link_one(src, dest) {
                return;
            }
            self.job.progress.done_items.fetch_add(1, Ordering::Relaxed);
            self.tick();
        }
    }

    /// Links one item. Returns false if the whole job should stop.
    fn link_one(&mut self, src: &Path, dest: &Path) -> bool {
        let (Some(name), Some(parent)) = (src.file_name(), src.parent()) else {
            self.report(src, "This can't be linked".into());
            return true;
        };
        // The folder is resolved and the item isn't, so a link to a symlink points at that symlink.
        let original = match fs::canonicalize(parent) {
            Ok(parent) => parent.join(name),
            Err(e) => {
                self.fail(src, &e);
                return true;
            }
        };
        let mut target = dest.join(name);
        if fs::symlink_metadata(&target).is_ok() {
            if same_location(src, &target) {
                target = unique_copy_name(&target);
            } else {
                match self.ask(src, &target, false, false) {
                    Choice::Cancel => {
                        self.job.cancel();
                        return false;
                    }
                    Choice::KeepBoth => target = unique_copy_name(&target),
                    // A link never replaces anything, so a stray Replace is a Skip too.
                    Choice::Skip | Choice::Replace => {
                        self.noted_leftovers += 1;
                        return true;
                    }
                }
            }
        }
        match std::os::unix::fs::symlink(&original, &target) {
            Ok(()) => {
                if let Some(stamp) = Stamp::of(&target) {
                    self.steps.push(Step::Made(stamp));
                }
                self.created.push(target);
            }
            Err(e) => self.fail(&target, &e),
        }
        true
    }

    fn place_all(&mut self, sources: &[PathBuf], dest: &Path, mode: Mode) {
        let mut tops = Vec::with_capacity(sources.len());
        for src in sources {
            if self.job.is_cancelled() {
                break;
            }
            let Some(name) = src.file_name() else {
                self.report(src, "This can't be copied or moved".into());
                continue;
            };
            if is_inside_itself(src, dest) {
                self.report(src, "A folder can't go inside itself".into());
                continue;
            }
            let target = dest.join(name);
            self.last_target = None;
            let flow = self.place(src, target, mode);
            tops.push(self.top(src));
            if mode == Mode::Move {
                self.touch_parent(src);
                self.job.progress.done_items.fetch_add(1, Ordering::Relaxed);
            }
            if !self.touched.iter().any(|t| t == dest) {
                self.touched.push(dest.to_path_buf());
            }
            self.tick();
            if let Flow::Stop = flow {
                break;
            }
        }
        self.settle(tops, sources, dest, mode);
    }

    /// How files where `src` is can be told apart. Its folder is resolved for the mount table;
    /// the item itself isn't followed.
    fn care_at(&mut self, src: &Path) -> Care {
        let real = src
            .parent()
            .and_then(|d| fs::canonicalize(d).ok())
            .map(|d| src.file_name().map_or(d.clone(), |n| d.join(n)));
        let table = self
            .mount_table
            .get_or_insert_with(crate::mounts::read_mounts);
        real.map_or(Care::Strict, |r| care_in(table, &r))
    }

    /// What `place` noted about the top-level item it just placed.
    fn top(&mut self, src: &Path) -> Top {
        Top {
            src: src.to_path_buf(),
            target: self.last_target.take(),
            merged: std::mem::take(&mut self.last_merged),
            replaced: self.last_replaced.take(),
        }
    }

    /// Ends a copy or move. If the destination filled up, everything the job made is taken away
    /// and the sources are left as they were. If not, the sources of what was copied to another
    /// disk are removed, now that all of it is there.
    fn settle(&mut self, tops: Vec<Top>, sources: &[PathBuf], dest: &Path, mode: Mode) {
        let full = std::mem::take(&mut self.full);
        // A move stopped partway across disks is taken back too, so nothing is half moved:
        // no original goes until all of it has arrived.
        // Only copies are taken back: what was renamed on its own disk is where it was asked to go.
        let copied = !self.made.is_empty()
            || self
                .to_delete
                .iter()
                .any(|m| matches!(m, Moved::File { .. }));
        let cancelled_before = self.job.is_cancelled();
        let stopped = mode == Mode::Move && cancelled_before && copied;
        if !full && !stopped {
            self.made.clear();
            self.delete_moved();
            // A stop that came while the originals were being removed is too late: every copy
            // had arrived, so the move is finished rather than left half done.
            self.finished_anyway = !cancelled_before && self.job.is_cancelled();
            self.renamed = 0;
            for top in tops {
                self.record_top_level(top, mode);
            }
            return;
        }
        self.undo_made();
        self.to_delete.clear();
        // Renamed on the same disk, so they took no room. They keep their undo and are selected.
        for top in tops {
            if mode == Mode::Move && (is_gone(&top.src) || top.merged) {
                self.record_top_level(top, mode);
            }
        }
        let moved = std::mem::take(&mut self.renamed);
        let what = match sources {
            [one] => quoted(one),
            many => format!("{} items", thousands(many.len())),
        };
        let (verb, done) = if mode == Mode::Copy {
            ("copy", "copied")
        } else {
            ("move", "moved")
        };
        let rest = match moved {
            0 => format!("Nothing was {done}"),
            1 => format!("1 on the same drive was {done}, and the rest were left where they were"),
            n => format!(
                "{} on the same drive were {done}, and the rest were left where they were",
                thousands(n)
            ),
        };
        if full {
            self.report(
                Path::new(""),
                format!(
                    "Couldn't {verb} {what}: there isn't enough space in {}. {rest}",
                    quoted(dest)
                ),
            );
        } else {
            self.stopped = Some(format!("Stopped moving {what}. {rest}"));
        }
    }

    /// Takes away what this copy or move made, newest first, and puts back what it replaced.
    fn undo_made(&mut self) {
        for m in std::mem::take(&mut self.made).into_iter().rev() {
            match m {
                Made::Item(p) => {
                    remove_partial(&p);
                    self.touch_parent(&p);
                }
                Made::Replaced(t) => {
                    self.steps
                        .retain(|s| !matches!(s, Step::Trashed { item, .. } if *item == t));
                    self.trashed.retain(|x| *x != t);
                    self.touch_parent(&t.original);
                    self.put_back(t);
                }
            }
        }
    }

    /// Removes the sources a move across disks copied, in the order they were noted: each
    /// folder after everything in it, so it's empty by the time it's reached. A file that changed
    /// since it was copied stays, as does anything that couldn't be checked or removed, and the
    /// folders holding them.
    fn delete_moved(&mut self) {
        let mut kept: Vec<PathBuf> = Vec::new();
        let pending = std::mem::take(&mut self.to_delete);
        // Removing them is part of the move, so the bar goes on until they're gone.
        let progress = self.job.progress.clone();
        progress
            .total_items
            .fetch_add(pending.len() as u64, Ordering::Relaxed);
        for m in pending {
            progress.done_items.fetch_add(1, Ordering::Relaxed);
            self.tick();
            match m {
                Moved::File {
                    src,
                    was,
                    reference,
                    care,
                } => match fs::symlink_metadata(&src) {
                    Ok(now) if was.unchanged(&Seen::of(&now), care, reference) => {
                        if let Err(e) = fs::remove_file(&src) {
                            self.fail(&src, &e);
                            kept.push(src);
                        }
                    }
                    Ok(_) => {
                        self.report(&src, "This changed while it was being moved, so the original was kept as well".into());
                        kept.push(src);
                    }
                    // Gone already, which is what was wanted.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        self.fail_as(&src, &e, Side::Read);
                        kept.push(src);
                    }
                },
                Moved::Folder { src, clean } => match fs::remove_dir(&src) {
                    Ok(()) => {}
                    // Expected if something in it stayed. If not, something new appeared while
                    // the move went on, and that deserves a mention.
                    Err(e) if e.raw_os_error() == Some(Errno::NOTEMPTY.raw_os_error()) => {
                        if clean && !kept.iter().any(|k| k.starts_with(&src)) {
                            self.report(&src, "Something new appeared here during the move, so the folder was kept".into());
                        }
                        kept.push(src);
                    }
                    Err(e) => {
                        self.fail(&src, &e);
                        kept.push(src);
                    }
                },
            }
        }
    }

    /// Notes where a top-level item ended up. Only top-level items are steps and things to
    /// select: undoing a folder's move or copy takes its contents with it.
    fn record_top_level(&mut self, top: Top, mode: Mode) {
        let Some(target) = top.target else { return };
        let Some(stamp) = Stamp::of(&target) else {
            return;
        };
        if top.replaced == Some(false) {
            return;
        }
        // Undoing a merge would also take what was in the destination before, so it has no undo.
        if !top.merged {
            match mode {
                // A move that left its source behind went only partway, and isn't undone as a whole.
                Mode::Move if is_gone(&top.src) => self.steps.push(Step::Moved {
                    from: top.src,
                    to: stamp,
                }),
                Mode::Move => {}
                Mode::Copy => self.steps.push(Step::Made(stamp)),
            }
        }
        self.created.push(target);
    }

    /// Puts `src` at `target`, asking about conflicts. `Stop` means the job was cancelled.
    fn place(&mut self, src: &Path, mut target: PathBuf, mode: Mode) -> Flow {
        if self.job.is_cancelled() {
            return Flow::Stop;
        }
        self.set_current(src);
        // Taken before the look, so a change right after it falls inside the window.
        self.looked_at = std::time::SystemTime::now();
        let smeta = match fs::symlink_metadata(src) {
            Ok(m) => m,
            Err(e) => {
                self.fail_as(src, &e, Side::Read);
                return Flow::Go;
            }
        };
        if self.depth == 0 {
            self.top_dev = smeta.dev();
            if mode == Mode::Move {
                // Worked out only once something of it is copied: a rename doesn't need it.
                self.care = None;
                self.moving_top = Some(src.to_path_buf());
            }
        } else if mode == Mode::Move
            && smeta.is_dir()
            && is_mount_boundary(src, &smeta, self.top_dev)
        {
            self.report(
                src,
                "This is a mount point, so it was left where it is".into(),
            );
            return Flow::Go;
        }
        let mut merge = false;
        let mut replace = false;
        if let Ok(tmeta) = fs::symlink_metadata(&target) {
            if same_location(src, &target) {
                // Pasted onto itself. A copy gets a new name; a move has nothing to do, and the
                // item didn't go anywhere, which whoever asked may need to know.
                if mode == Mode::Move {
                    self.noted_leftovers += 1;
                    return Flow::Go;
                }
                target = unique_copy_name(&target);
            } else {
                let both_dirs = smeta.is_dir() && tmeta.is_dir();
                let can_replace = smeta.is_dir() == tmeta.is_dir();
                match self.ask(src, &target, both_dirs, can_replace) {
                    Choice::Cancel => {
                        self.job.cancel();
                        return Flow::Stop;
                    }
                    Choice::Skip => {
                        self.noted_leftovers += 1;
                        self.count_skipped(&smeta);
                        return Flow::Go;
                    }
                    Choice::KeepBoth => target = unique_copy_name(&target),
                    Choice::Replace if both_dirs => merge = true,
                    Choice::Replace if can_replace => {
                        replace = true;
                        if self.depth == 0 {
                            self.last_replaced = Some(false);
                        }
                    }
                    // The UI doesn't offer this; treat a stray answer as Skip.
                    Choice::Replace => {
                        self.noted_leftovers += 1;
                        self.count_skipped(&smeta);
                        return Flow::Go;
                    }
                }
            }
        }
        if self.depth == 0 {
            self.last_target = Some(target.clone());
            self.last_merged = merge;
        }
        // To another disk, Replace has to wait until the copy is made, so the rename isn't tried.
        let other_disk = || {
            self.force_exdev
                || target
                    .parent()
                    .and_then(|p| fs::metadata(p).ok())
                    .is_some_and(|m| m.dev() != smeta.dev())
        };
        if mode == Mode::Move && !merge && !(replace && other_disk()) {
            let old = match replace {
                true => match self.trash_replaced(src, &target) {
                    Some(t) => Some(t),
                    None => return Flow::Go,
                },
                false => None,
            };
            match self.try_rename(src, &target) {
                Ok(()) => {
                    if let Some(t) = old {
                        self.kept_replaced(t);
                    }
                    self.renamed += usize::from(self.depth == 0);
                    self.job.progress.done_bytes.fetch_add(
                        if smeta.is_dir() { 0 } else { smeta.len() },
                        Ordering::Relaxed,
                    );
                    return Flow::Go;
                }
                Err(e) if e.raw_os_error() == Some(Errno::XDEV.raw_os_error()) => {
                    // The copy below replaces it again once it's made.
                    if let Some(t) = old {
                        self.put_back(t);
                    }
                    // Across disks: copy then remove, measuring what's about to move. The
                    // top item's scan covers everything below it.
                    if self.depth == 0 && !self.measured.contains(src) {
                        self.scan(&[src.to_path_buf()], true);
                    }
                }
                Err(e) => {
                    if let Some(t) = old {
                        self.put_back(t);
                    }
                    let into = parent_of(&target);
                    // Renaming can need room for the name, which is the destination's.
                    if is_full(&e) {
                        return self.copy_failed(src, &e, Side::Write(into));
                    }
                    // A move changes both folders, so name the one it can't write in.
                    let side = if rustix::fs::access(into, rustix::fs::Access::WRITE_OK).is_err() {
                        Side::Write(into)
                    } else {
                        Side::Change
                    };
                    self.fail_as(src, &e, side);
                    return Flow::Go;
                }
            }
        } else if mode == Mode::Move && !merge && self.depth == 0 && !self.measured.contains(src) {
            self.scan(&[src.to_path_buf()], true);
        }
        let ft = smeta.file_type();
        if ft.is_dir() {
            self.copy_dir(src, &target, &smeta, mode, merge)
        } else if ft.is_symlink() {
            self.copy_symlink(src, &target, &smeta, replace, mode)
        } else if ft.is_file() {
            self.copy_file(src, &target, &smeta, replace, mode)
        } else {
            self.report(
                src,
                "Special files like sockets and devices aren't copied".into(),
            );
            Flow::Go
        }
    }

    fn try_rename(&self, src: &Path, target: &Path) -> io::Result<()> {
        if self.force_exdev {
            return Err(Errno::XDEV.into());
        }
        rename_noreplace(src, target)
    }

    /// Replace's first half: the item at `target` goes to the Trash, never deleted. `None`
    /// if it couldn't, which has been reported, and then nothing has changed.
    fn trash_replaced(&mut self, src: &Path, target: &Path) -> Option<Trashed> {
        match trash::trash_in_batch(&self.trash, target, &mut self.mounts) {
            Ok(t) => Some(t),
            Err(e) => {
                let why = match e {
                    TrashError::Io(e) => describe(&e),
                    e => e.to_string(),
                };
                self.report(src, format!("The item it would replace couldn't go to the Trash, so both were left as they were. {why}"));
                None
            }
        }
    }

    /// Once the new item is in place, the one it replaced is a step, so undo brings it back.
    /// Inside a merge it isn't: a merge has no undo, and the item stays in the Trash.
    fn kept_replaced(&mut self, t: Trashed) {
        if self.depth == 0 {
            self.last_replaced = Some(true);
            if let Some(at) = Stamp::of(&t.file) {
                self.steps.push(Step::Trashed {
                    item: t.clone(),
                    at,
                });
            }
        }
        self.trashed.push(t);
    }

    /// The new item couldn't go in, so the one it would have replaced comes back.
    fn put_back(&mut self, t: Trashed) {
        if let Err(e) = trash::restore(&t) {
            self.report(
                &t.original,
                format!(
                    "This was moved to the Trash to be replaced, and couldn't be put back: {}",
                    describe(&e)
                ),
            );
        }
    }

    fn count_skipped(&self, m: &Metadata) {
        if !m.is_dir() {
            self.job
                .progress
                .done_bytes
                .fetch_add(m.len(), Ordering::Relaxed);
        }
    }

    fn ask(&mut self, src: &Path, target: &Path, both_folders: bool, can_replace: bool) -> Choice {
        let sticky = if both_folders {
            self.sticky_folders
        } else {
            self.sticky_files
        };
        if let Some(a) = sticky {
            // A sticky Replace can't apply where Replace isn't possible.
            if a.choice != Choice::Replace || can_replace {
                return a.choice;
            }
        }
        let (tx, rx) = mpsc::sync_channel(1);
        (self.sink)(Event::Conflict(Conflict {
            job: self.job.id,
            source: src.to_path_buf(),
            target: target.to_path_buf(),
            both_folders,
            can_replace,
            reply: tx,
        }));
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(a) => {
                    if a.apply_to_all {
                        if both_folders {
                            self.sticky_folders = Some(a);
                        } else {
                            self.sticky_files = Some(a);
                        }
                    }
                    return a.choice;
                }
                Err(mpsc::RecvTimeoutError::Timeout) if !self.job.is_cancelled() => {}
                // Cancelled, or the UI went away: stop rather than guess.
                Err(_) => return Choice::Cancel,
            }
        }
    }

    fn copy_dir(
        &mut self,
        src: &Path,
        target: &Path,
        smeta: &Metadata,
        mode: Mode,
        merging: bool,
    ) -> Flow {
        let mut created = false;
        if !merging {
            // Writable while we fill it; the real mode goes on at the end.
            let mut b = fs::DirBuilder::new();
            b.mode(smeta.permissions().mode() & 0o7777 | 0o700);
            if let Err(e) = b.create(target) {
                return self.copy_failed(target, &e, Side::Write(parent_of(target)));
            }
            created = true;
            if !self.inside_new {
                self.made.push(Made::Item(target.to_path_buf()));
            }
        }
        let entries = match fs::read_dir(src) {
            Ok(rd) => rd,
            Err(e) => {
                self.fail_as(src, &e, Side::Read);
                // Nothing went in, and an empty folder would look like a successful copy.
                if created {
                    let _ = fs::remove_dir(target);
                    if !self.inside_new {
                        self.made.pop();
                    }
                }
                return Flow::Go;
            }
        };
        let leftovers_before = self.errors + self.noted_leftovers;
        // What goes in a folder this job made goes with it, so it needn't be noted one by one.
        let outer = self.inside_new;
        self.inside_new |= created;
        let mut flow = Flow::Go;
        for e in entries {
            let e = match e {
                Ok(e) => e,
                Err(err) => {
                    self.fail_as(src, &err, Side::Read);
                    continue;
                }
            };
            self.depth += 1;
            flow = self.place(&e.path(), target.join(e.file_name()), mode);
            self.depth -= 1;
            if let Flow::Stop = flow {
                break;
            }
        }
        self.inside_new = outer;
        if created {
            finish_folder(target, smeta);
        }
        if let Flow::Stop = flow {
            return Flow::Stop;
        }
        if mode == Mode::Move {
            // Removed once the whole move has been copied. It stays if anything in it was
            // skipped or failed, which is right.
            self.to_delete.push(Moved::Folder {
                src: src.to_path_buf(),
                clean: self.errors + self.noted_leftovers == leftovers_before,
            });
        }
        self.job
            .progress
            .done_items
            .fetch_add(u64::from(mode == Mode::Copy), Ordering::Relaxed);
        self.tick();
        Flow::Go
    }

    fn copy_symlink(
        &mut self,
        src: &Path,
        target: &Path,
        smeta: &Metadata,
        replace: bool,
        mode: Mode,
    ) -> Flow {
        let points_to = match fs::read_link(src) {
            Ok(p) => p,
            Err(e) => {
                self.fail_as(src, &e, Side::Read);
                return Flow::Go;
            }
        };
        let tmp = temp_name(target);
        if let Err(e) = std::os::unix::fs::symlink(&points_to, &tmp) {
            return self.copy_failed(target, &e, Side::Write(parent_of(target)));
        }
        self.put_in_place(src, &tmp, target, smeta, replace, mode)
    }

    /// Renames a finished copy at `tmp` to `target`, first moving what's there to the Trash
    /// if it replaces it. Whatever goes wrong, the copy is removed and the rest is left as it was.
    fn put_in_place(
        &mut self,
        src: &Path,
        tmp: &Path,
        target: &Path,
        smeta: &Metadata,
        replace: bool,
        mode: Mode,
    ) -> Flow {
        let old = match replace {
            true => match self.trash_replaced(src, target) {
                Some(t) => Some(t),
                None => {
                    let _ = fs::remove_file(tmp);
                    return Flow::Go;
                }
            },
            false => None,
        };
        match rename_noreplace(tmp, target) {
            Ok(()) => {
                // Noted before the copy, so undoing them puts the copy away first.
                if let Some(t) = old {
                    self.made.push(Made::Replaced(t.clone()));
                    self.kept_replaced(t);
                }
                if !self.inside_new {
                    self.made.push(Made::Item(target.to_path_buf()));
                }
                self.finish_item(src, target, smeta, mode)
            }
            Err(e) => {
                let _ = fs::remove_file(tmp);
                if let Some(t) = old {
                    self.put_back(t);
                }
                self.copy_failed(target, &e, Side::Write(parent_of(target)))
            }
        }
    }

    /// Bookkeeping once something is fully in place.
    fn finish_item(&mut self, src: &Path, target: &Path, smeta: &Metadata, mode: Mode) -> Flow {
        if mode == Mode::Move {
            // The name must be on disk too before the only other copy goes away.
            let synced = target.parent().map_or(Ok(()), |p| {
                File::open(p).and_then(|d| self.sync_for_move(&d))
            });
            if let Err(e) = synced {
                if is_full(&e) {
                    self.full = true;
                    return Flow::Stop;
                }
                self.report(src, format!("Copied, but couldn't confirm it reached the disk, so the original stays: {}", describe(&e)));
                return Flow::Go;
            }
            let care = match self.care {
                Some(c) => c,
                None => {
                    let c = self
                        .moving_top
                        .clone()
                        .map_or(Care::Strict, |top| self.care_at(&top));
                    self.care = Some(c);
                    c
                }
            };
            let reference = reference_time(self.looked_at, self.started);
            self.to_delete.push(Moved::File {
                src: src.to_path_buf(),
                was: Seen::of(smeta),
                reference,
                care,
            });
        } else {
            self.job.progress.done_items.fetch_add(1, Ordering::Relaxed);
        }
        self.tick();
        Flow::Go
    }

    fn copy_file(
        &mut self,
        src: &Path,
        target: &Path,
        smeta: &Metadata,
        replace: bool,
        mode: Mode,
    ) -> Flow {
        let tmp = temp_name(target);
        match self.copy_contents(src, &tmp, smeta, mode) {
            Ok(true) => {}
            Ok(false) => {
                let _ = fs::remove_file(&tmp);
                return Flow::Stop;
            }
            Err((e, end)) => {
                // The part copied so far goes too, full destination or not.
                let _ = fs::remove_file(&tmp);
                let side = match end {
                    End::Source => Side::Read,
                    End::Copy => Side::Write(parent_of(target)),
                };
                return self.copy_failed(src, &e, side);
            }
        }
        self.put_in_place(src, &tmp, target, smeta, replace, mode)
    }

    /// Copies bytes and metadata to `tmp`. `Ok(false)` means cancelled. An error says which
    /// file it came from.
    fn copy_contents(
        &mut self,
        src: &Path,
        tmp: &Path,
        smeta: &Metadata,
        mode: Mode,
    ) -> Result<bool, (io::Error, End)> {
        let input = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(src)
            .map_err(|e| (e, End::Source))?;
        let output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(tmp)
            .map_err(|e| (e, End::Copy))?;
        let mut copied = 0u64;
        let mut fallback = false;
        const CHUNK: usize = 8 * 1024 * 1024;
        let progress = self.job.progress.clone();
        loop {
            if self.job.is_cancelled() {
                return Ok(false);
            }
            match copy_file_range(&input, None, &output, None, CHUNK) {
                Ok(0) => break,
                Ok(n) => {
                    copied += n as u64;
                    progress.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
                    self.tick();
                    if let Some(pause) = self.slow_copy.filter(|_| copied < smeta.len()) {
                        std::thread::sleep(pause);
                    }
                }
                Err(
                    Errno::XDEV
                    | Errno::INVAL
                    | Errno::NOSYS
                    | Errno::OPNOTSUPP
                    | Errno::BADF
                    | Errno::PERM,
                ) => {
                    fallback = true;
                    break;
                }
                Err(Errno::INTR) => continue,
                Err(e) => return Err((e.into(), End::Copy)),
            }
        }
        // Some pseudo filesystems report no bytes from copy_file_range but have data.
        if fallback || copied == 0 {
            let mut complete = false;
            if !self.force_no_sendfile {
                let sent = sendfile_rest(&input, &output, |n| {
                    progress.done_bytes.fetch_add(n, Ordering::Relaxed);
                    self.tick();
                    !self.job.is_cancelled()
                })
                .map_err(|e| (e, End::Copy))?;
                match sent {
                    Sent::Cancelled => return Ok(false),
                    Sent::Complete(n) => {
                        copied += n;
                        complete = true;
                    }
                    Sent::Unsupported(n) => copied += n,
                }
            }
            if !complete {
                let mut input = &input;
                let mut out = &output;
                let mut buf = vec![0u8; 1024 * 1024];
                loop {
                    if self.job.is_cancelled() {
                        return Ok(false);
                    }
                    let n = match input.read(&mut buf) {
                        Ok(n) => n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err((e, End::Source)),
                    };
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n]).map_err(|e| (e, End::Copy))?;
                    copied += n as u64;
                    progress.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
                    self.tick();
                }
            }
        }
        if copied < smeta.len() {
            return Err((
                io::Error::other("The file got shorter while it was being copied"),
                End::Source,
            ));
        }
        copy_xattrs(&input, &output);
        // Setuid and setgid are dropped: the copy belongs to whoever made it. Some
        // filesystems (FAT, some FUSE) refuse chmod, and that's no reason to fail.
        match output.set_permissions(fs::Permissions::from_mode(
            smeta.permissions().mode() & 0o777,
        )) {
            Err(e)
                if !matches!(
                    e.raw_os_error().map(Errno::from_raw_os_error),
                    Some(Errno::PERM | Errno::OPNOTSUPP)
                ) =>
            {
                return Err((e, End::Copy));
            }
            _ => {}
        }
        let _ = set_mtime(&output, smeta);
        if mode == Mode::Move {
            self.sync_for_move(&output).map_err(|e| (e, End::Copy))?;
        }
        close_checked(output).map_err(|e| (e, End::Copy))?;
        Ok(true)
    }

    fn sync_for_move(&self, f: &File) -> io::Result<()> {
        if self.force_sync_error {
            return Err(Errno::IO.into());
        }
        f.sync_all()
    }

    fn delete_tree(&mut self, path: &Path) {
        if self.job.is_cancelled() {
            return;
        }
        self.set_current(path);
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) => {
                self.fail_as(path, &e, Side::Read);
                return;
            }
        };
        if meta.is_dir() {
            if is_mount_boundary(path, &meta, self.top_dev) {
                self.report(
                    path,
                    "This is a mount point, so its contents were not deleted".into(),
                );
                return;
            }
            let errors_before = self.errors;
            match fs::read_dir(path) {
                Ok(rd) => {
                    for e in rd {
                        match e {
                            Ok(e) => self.delete_tree(&e.path()),
                            Err(err) => self.fail_as(path, &err, Side::Read),
                        }
                    }
                }
                Err(e) => {
                    self.fail_as(path, &e, Side::Read);
                    return;
                }
            }
            if self.job.is_cancelled() {
                return;
            }
            if let Err(e) = fs::remove_dir(path) {
                let not_empty = e.raw_os_error() == Some(Errno::NOTEMPTY.raw_os_error());
                if !not_empty {
                    self.fail(path, &e);
                } else if self.errors == errors_before {
                    self.report(
                        path,
                        "Something new appeared here during the delete, so the folder was kept"
                            .into(),
                    );
                }
            }
        } else {
            if let Err(e) = fs::remove_file(path) {
                self.fail(path, &e);
            }
            self.job
                .progress
                .done_bytes
                .fetch_add(meta.len(), Ordering::Relaxed);
        }
        self.job.progress.done_items.fetch_add(1, Ordering::Relaxed);
        self.tick();
    }
}

/// The time a source's later look is compared against: when it was looked at before being
/// copied, or the job's start if that's earlier. See [`Seen::unchanged`].
fn reference_time(looked_at: std::time::SystemTime, started: std::time::SystemTime) -> i64 {
    epoch_secs(looked_at.min(started))
}

/// Seconds since the epoch, as file times are kept.
fn epoch_secs(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Whether nothing is at `path` now. An error other than "not found", as from a folder that
/// can't be read, doesn't say it's gone.
fn is_gone(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

/// The folder `path` is in, for saying where something couldn't be written.
fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(path)
}

/// True if `path`, a folder below a top-level item on device `top_dev`, is a mount point.
/// The device check catches ordinary mounts and the attribute catches bind mounts.
fn is_mount_boundary(path: &Path, m: &Metadata, top_dev: u64) -> bool {
    if m.dev() != top_dev {
        return true;
    }
    statx(
        CWD,
        path,
        AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::BASIC_STATS,
    )
    .is_ok_and(|st| {
        st.stx_attributes_mask.contains(StatxAttributes::MOUNT_ROOT)
            && st.stx_attributes.contains(StatxAttributes::MOUNT_ROOT)
    })
}

/// True if both paths name the same directory entry. Two hard links are one file but
/// two entries, so comparing inodes would wrongly call them the same place.
fn same_location(a: &Path, b: &Path) -> bool {
    if a.file_name() != b.file_name() {
        return false;
    }
    let canon = |p: &Path| {
        p.parent()
            .filter(|d| !d.as_os_str().is_empty())
            .and_then(|d| fs::canonicalize(d).ok())
    };
    matches!((canon(a), canon(b)), (Some(x), Some(y)) if x == y)
}

/// Restores what a finished or interrupted folder copy should have.
fn finish_folder(target: &Path, smeta: &Metadata) {
    // Keep sticky on folders, drop setuid and setgid.
    let _ = fs::set_permissions(
        target,
        fs::Permissions::from_mode(smeta.permissions().mode() & 0o1777),
    );
    if let Ok(f) = File::open(target) {
        let _ = set_mtime(&f, smeta);
    }
}

/// Copies extended attributes, which also carry ACLs. Best effort: not every
/// filesystem takes them, and security labels often can't be set.
fn copy_xattrs(from: &File, to: &File) {
    let mut names = vec![0u8; 4096];
    let Ok(n) = flistxattr(from, &mut names) else {
        return;
    };
    let mut value = vec![0u8; 64 * 1024];
    for name in names[..n].split(|&b| b == 0).filter(|b| !b.is_empty()) {
        let Ok(name) = std::ffi::CString::new(name) else {
            continue;
        };
        if let Ok(len) = fgetxattr(from, name.as_c_str(), &mut value) {
            let _ = fsetxattr(to, name.as_c_str(), &value[..len], XattrFlags::empty());
        }
    }
}

/// Closes a file and reports the error, which network filesystems can save for now.
fn close_checked(f: File) -> io::Result<()> {
    let fd = f.into_raw_fd();
    // SAFETY: into_raw_fd gave us sole ownership of fd, and it's closed exactly once.
    if unsafe { libc::close(fd) } != 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(())
}

fn set_mtime(f: &File, m: &Metadata) -> io::Result<()> {
    let times = Timestamps {
        last_access: Timespec {
            tv_sec: m.atime(),
            tv_nsec: m.atime_nsec() as _,
        },
        last_modification: Timespec {
            tv_sec: m.mtime(),
            tv_nsec: m.mtime_nsec() as _,
        },
    };
    futimens(f.as_fd(), &times).map_err(Into::into)
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_name(target: &Path) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    target.with_file_name(format!(".gannet-partial-{}-{n}", std::process::id()))
}

/// Where an item waits, hidden, while items swap names. Renamed to without replacing, so a
/// name that happens to be taken fails the rename rather than losing anything.
fn rename_temp_name(item: &Path) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    item.with_file_name(format!("{RENAME_TEMP}{}-{n}", std::process::id()))
}

const RENAME_TEMP: &str = ".gannet-renaming-";

/// True if `dest` is `src` or anywhere below it. Follows symlinks on both sides, except
/// that a symlink source is only itself: copying a link never recurses into its target.
fn is_inside_itself(src: &Path, dest: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(src) else {
        return false;
    };
    if !m.is_dir() {
        return false;
    }
    match (fs::canonicalize(src), fs::canonicalize(dest)) {
        (Ok(a), Ok(b)) => b.starts_with(a),
        _ => false,
    }
}

/// The largest length up to `max` that doesn't cut a UTF-8 character in half.
pub(crate) fn char_boundary_at_most(b: &[u8], max: usize) -> usize {
    if b.len() <= max {
        return b.len();
    }
    let mut n = max;
    while n > 0 && b[n] & 0xc0 == 0x80 {
        n -= 1;
    }
    n
}

/// The one thing in `dir`, if it's a folder that isn't hidden.
fn only_folder(dir: &Path) -> Option<OsString> {
    let mut rd = fs::read_dir(dir).ok()?;
    let one = rd.next()?.ok()?;
    if rd.next().is_some()
        || one.file_name().as_bytes().starts_with(b".")
        || !one.file_type().ok()?.is_dir()
    {
        return None;
    }
    Some(one.file_name())
}

/// Removes what a failed or cancelled extract left, or a copy that filled its destination,
/// whatever the job's cancel says. It never follows a link, and stays on the disk it started on.
fn remove_partial(path: &Path) {
    fn go(path: &Path, dev: u64) {
        let Ok(m) = fs::symlink_metadata(path) else {
            return;
        };
        if m.is_dir() {
            if m.dev() != dev {
                return;
            }
            // An archive can make a folder read-only, which would keep what's in it.
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
            for e in fs::read_dir(path).into_iter().flatten().flatten() {
                go(&e.path(), dev);
            }
            let _ = fs::remove_dir(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
    if let Ok(m) = fs::symlink_metadata(path) {
        go(path, m.dev());
    }
}

/// `photos` in `dir`, or `photos (2)`, `photos (3)` and so on if that's taken.
pub fn numbered_name(dir: &Path, name: &[u8]) -> PathBuf {
    let first = dir.join(OsStr::from_bytes(name));
    if fs::symlink_metadata(&first).is_err() {
        return first;
    }
    for n in 2u32.. {
        let suffix = format!(" ({n})");
        let mut out = name[..char_boundary_at_most(name, 255 - suffix.len())].to_vec();
        out.extend_from_slice(suffix.as_bytes());
        let candidate = dir.join(OsString::from_vec(out));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    unreachable!()
}

/// Where a zip of some items goes, and what it holds.
#[derive(Debug, PartialEq)]
pub struct ZipPlace {
    /// The folder it's made in, which the items are inside.
    pub folder: PathBuf,
    /// Its name, before any number and the `.zip`.
    pub stem: Vec<u8>,
    /// Each item's path inside `folder`, which is also its path inside the zip.
    pub names: Vec<PathBuf>,
}

/// Where a zip of `items` goes. One item's zip goes beside it, named after it, without its
/// ending if it's a file: `report.pdf` makes `report.zip`. Several go in the folder they're in,
/// named after that folder. Items in different folders, as search results can be, go in the
/// deepest folder that holds them all, each with its path from there. An item inside another
/// that's also given is left to that one, so nothing is in the zip twice.
pub fn zip_place(items: &[PathBuf]) -> Option<ZipPlace> {
    let kept = outermost(
        items
            .iter()
            .filter(|p| p.parent().is_some_and(|d| !d.as_os_str().is_empty()))
            .cloned()
            .collect(),
    );
    let kept: Vec<&PathBuf> = kept.iter().collect();
    let mut folder = kept.first()?.parent()?.to_path_buf();
    for p in &kept[1..] {
        while !p.starts_with(&folder) {
            folder = folder.parent()?.to_path_buf();
        }
    }
    let names = kept
        .iter()
        .map(|p| p.strip_prefix(&folder).map(Path::to_path_buf))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let stem = match kept.as_slice() {
        [one] => {
            let name = one.file_name()?.as_bytes();
            let is_dir = fs::symlink_metadata(one).is_ok_and(|m| m.is_dir());
            match name.iter().rposition(|&c| c == b'.') {
                Some(dot) if dot > 0 && !is_dir => name[..dot].to_vec(),
                _ => name.to_vec(),
            }
        }
        _ => folder
            .file_name()
            .map_or_else(|| b"Archive".to_vec(), |n| n.as_bytes().to_vec()),
    };
    Some(ZipPlace {
        folder,
        stem,
        names,
    })
}

/// `paths` without repeats or any inside another. Sorted by parts, everything inside a path comes
/// right after it, so one pass drops it.
fn outermost(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    let mut kept: Vec<PathBuf> = Vec::with_capacity(paths.len());
    for p in paths {
        if !kept.last().is_some_and(|last| p.starts_with(last)) {
            kept.push(p);
        }
    }
    kept
}

/// The jail sees only the one folder the items meet in, as it really is, so a link on the way
/// from there to an item is followed here, and each name becomes the item's real path inside
/// it. The folder stays as it was reached, so the zip goes where the user is looking. When a
/// link leads out of it, as Recent's `~/Documents/a.txt` with `~/Documents` -> `/data/docs`
/// beside `~/b.txt`, the zip goes where the items really meet instead. An item that is a link
/// itself stays one, and goes in the zip as a link.
fn through_links(place: ZipPlace, items: &[PathBuf]) -> ZipPlace {
    let inside = || -> Option<Vec<PathBuf>> {
        let real = place.folder.canonicalize().ok()?;
        place
            .names
            .iter()
            .map(|n| match n.parent().filter(|d| !d.as_os_str().is_empty()) {
                None => Some(n.clone()),
                Some(d) => Some(
                    place
                        .folder
                        .join(d)
                        .canonicalize()
                        .ok()?
                        .strip_prefix(&real)
                        .ok()?
                        .join(n.file_name()?),
                ),
            })
            .collect()
    };
    if let Some(names) = inside() {
        // Two ways to one file, as `Documents/a.txt` beside `docs/a.txt`, meet here.
        return ZipPlace {
            names: outermost(names),
            ..place
        };
    }
    let real: Vec<PathBuf> = items
        .iter()
        .map(|p| {
            match (
                p.parent().and_then(|d| d.canonicalize().ok()),
                p.file_name(),
            ) {
                (Some(dir), Some(name)) => dir.join(name),
                _ => p.clone(),
            }
        })
        .collect();
    zip_place(&real).unwrap_or(place)
}

/// `stem` and `ending` in `dir`, or `stem (2)`, `stem (3)` and so on before the ending if
/// that's taken.
pub fn numbered_file_name(dir: &Path, stem: &[u8], ending: &[u8]) -> PathBuf {
    for n in 1u32.. {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!(" ({n})")
        };
        let mut out = stem
            [..char_boundary_at_most(stem, 255usize.saturating_sub(suffix.len() + ending.len()))]
            .to_vec();
        out.extend_from_slice(suffix.as_bytes());
        out.extend_from_slice(ending);
        let candidate = dir.join(OsString::from_vec(out));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    unreachable!()
}

/// `report.pdf` -> `report (copy).pdf`, then `report (copy 2).pdf`, and so on.
pub fn unique_copy_name(target: &Path) -> PathBuf {
    let name = target.file_name().map_or(&b""[..], |n| n.as_bytes());
    let dot = name.iter().rposition(|&c| c == b'.').filter(|&i| i > 0);
    // Folders and dotfiles don't have extensions to protect.
    let is_dir = fs::symlink_metadata(target).is_ok_and(|m| m.is_dir());
    let (stem, ext) = match dot {
        Some(i) if !is_dir => (&name[..i], &name[i..]),
        _ => (name, &b""[..]),
    };
    for n in 1u32.. {
        let suffix = if n == 1 {
            " (copy)".to_string()
        } else {
            format!(" (copy {n})")
        };
        let mut out = stem.to_vec();
        // Keep within the 255-byte limit by shortening the stem.
        let room = 255usize.saturating_sub(suffix.len() + ext.len());
        out.truncate(char_boundary_at_most(stem, room));
        out.extend_from_slice(suffix.as_bytes());
        out.extend_from_slice(ext);
        let candidate = target.with_file_name(OsString::from_vec(out));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc::{Receiver, channel};

    /// An engine whose events come out of a channel. Its Trash lives in the scratch
    /// folder and it sees no real mounts.
    fn engine(s: &Scratch) -> (Engine, Receiver<Event>) {
        let (tx, rx) = channel();
        let tx = Mutex::new(tx);
        let mut trash = TrashConfig::new(&s.path().join("data"), 1000);
        trash.mount_of = Arc::new(|_| None);
        (
            Engine::new(
                trash,
                Arc::new(move |e| {
                    let _ = tx.lock().unwrap().send(e);
                }),
            ),
            rx,
        )
    }

    struct Done {
        outcome: Outcome,
        errors: Vec<(PathBuf, String)>,
    }

    /// Waits for the job, answering conflicts from `answers` and failing the test on
    /// any conflict that wasn't expected.
    fn finish(rx: &Receiver<Event>, mut answers: Vec<Answer>) -> Done {
        let mut errors = Vec::new();
        loop {
            match rx
                .recv_timeout(Duration::from_secs(20))
                .expect("job should finish")
            {
                Event::Progress(_) => {}
                Event::Error { path, message, .. } => errors.push((path, message)),
                Event::Conflict(c) => {
                    assert!(!answers.is_empty(), "unexpected conflict on {:?}", c.target);
                    c.reply.send(answers.remove(0)).unwrap();
                }
                Event::Expands(q) => panic!("unexpected question about {:?}", q.archive),
                Event::Finished(outcome) => {
                    assert!(answers.is_empty(), "conflicts expected but never asked");
                    return Done { outcome, errors };
                }
            }
        }
    }

    /// Waits for the job, answering every conflict, if any come, with Replace for all.
    fn finish_replacing(rx: &Receiver<Event>) -> Done {
        let mut errors = Vec::new();
        loop {
            match rx
                .recv_timeout(Duration::from_secs(20))
                .expect("job should finish")
            {
                Event::Error { path, message, .. } => errors.push((path, message)),
                Event::Conflict(c) => c.reply.send(all(Choice::Replace)).unwrap(),
                Event::Expands(q) => panic!("unexpected question about {:?}", q.archive),
                Event::Progress(_) => {}
                Event::Finished(outcome) => return Done { outcome, errors },
            }
        }
    }

    fn answer(choice: Choice) -> Answer {
        Answer {
            choice,
            apply_to_all: false,
        }
    }

    fn all(choice: Choice) -> Answer {
        Answer {
            choice,
            apply_to_all: true,
        }
    }

    fn no_partials(dir: &Path) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            assert!(
                !e.file_name()
                    .to_string_lossy()
                    .starts_with(".gannet-partial"),
                "partial file left: {:?}",
                e.path()
            );
            if e.file_type().unwrap().is_dir() {
                no_partials(&e.path());
            }
        }
    }

    #[test]
    fn copies_a_file_with_mode_and_time() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("a.sh", b"#!/bin/sh\n");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o751)).unwrap();
        let old = File::open(&f).unwrap();
        futimens(
            old.as_fd(),
            &Timestamps {
                last_access: Timespec {
                    tv_sec: 1000,
                    tv_nsec: 0,
                },
                last_modification: Timespec {
                    tv_sec: 2000,
                    tv_nsec: 0,
                },
            },
        )
        .unwrap();
        let d = s.dir("dest");
        e.start(Request::Copy {
            sources: vec![f.clone()],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty());
        let m = fs::metadata(d.join("a.sh")).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o751);
        assert_eq!(m.mtime(), 2000);
        assert_eq!(fs::read(d.join("a.sh")).unwrap(), b"#!/bin/sh\n");
        assert!(f.exists());
        assert_eq!(done.outcome.created, vec![d.join("a.sh")]);
        no_partials(&d);
    }

    #[test]
    fn copies_a_tree_including_symlinks_and_empty_files() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/x/y/deep", b"deep");
        s.file("src/empty", b"");
        s.dir("src/emptydir");
        symlink("x/y/deep", s.path().join("src/link")).unwrap();
        symlink("/nonexistent/gannet", s.path().join("src/broken")).unwrap();
        let d = s.dir("dest");
        e.start(Request::Copy {
            sources: vec![s.path().join("src")],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(fs::read(d.join("src/x/y/deep")).unwrap(), b"deep");
        assert_eq!(fs::read(d.join("src/empty")).unwrap(), b"");
        assert!(d.join("src/emptydir").is_dir());
        assert_eq!(
            fs::read_link(d.join("src/link")).unwrap(),
            Path::new("x/y/deep")
        );
        assert_eq!(
            fs::read_link(d.join("src/broken")).unwrap(),
            Path::new("/nonexistent/gannet")
        );
        no_partials(&d);
    }

    #[test]
    fn folder_mode_is_restored_after_filling_it() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let src = s.dir("src");
        s.file("src/f", b"x");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o555)).unwrap();
        let d = s.dir("dest");
        e.start(Request::Copy {
            sources: vec![src.clone()],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(done.errors.is_empty());
        let mode = fs::metadata(d.join("src")).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(d.join("src"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(mode, 0o555);
    }

    #[test]
    fn copying_onto_itself_makes_a_named_copy() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("doc.txt", b"1");
        e.start(Request::Copy {
            sources: vec![f.clone()],
            dest: s.path().to_path_buf(),
        });
        finish(&rx, vec![]);
        assert!(s.path().join("doc (copy).txt").exists());
        e.start(Request::Copy {
            sources: vec![f],
            dest: s.path().to_path_buf(),
        });
        finish(&rx, vec![]);
        assert!(s.path().join("doc (copy 2).txt").exists());
    }

    #[test]
    fn moving_onto_itself_does_nothing() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("doc.txt", b"1");
        e.start(Request::Move {
            sources: vec![f.clone()],
            dest: s.path().to_path_buf(),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty());
        assert_eq!(fs::read(&f).unwrap(), b"1");
        assert_eq!(done.outcome.undo, None);
    }

    #[test]
    fn a_folder_cant_go_inside_itself() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let d = s.dir("top");
        let inner = s.dir("top/inner");
        for req in [
            Request::Copy {
                sources: vec![d.clone()],
                dest: inner.clone(),
            },
            Request::Move {
                sources: vec![d.clone()],
                dest: inner.clone(),
            },
        ] {
            e.start(req);
            let done = finish(&rx, vec![]);
            assert_eq!(done.errors.len(), 1);
        }
        assert!(d.is_dir());
        assert_eq!(fs::read_dir(&inner).unwrap().count(), 0);
    }

    fn conflict_setup(s: &Scratch) -> (PathBuf, PathBuf) {
        (s.file("src/a.txt", b"new"), s.file("dest/a.txt", b"old"))
    }

    #[test]
    fn conflict_replace_overwrites() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let (src, dst) = conflict_setup(&s);
        e.start(Request::Copy {
            sources: vec![src],
            dest: dst.parent().unwrap().into(),
        });
        finish(&rx, vec![answer(Choice::Replace)]);
        assert_eq!(fs::read(&dst).unwrap(), b"new");
        no_partials(dst.parent().unwrap());
    }

    #[test]
    fn conflict_skip_leaves_the_target_alone() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let (src, dst) = conflict_setup(&s);
        e.start(Request::Copy {
            sources: vec![src],
            dest: dst.parent().unwrap().into(),
        });
        finish(&rx, vec![answer(Choice::Skip)]);
        assert_eq!(fs::read(&dst).unwrap(), b"old");
    }

    #[test]
    fn conflict_keep_both_makes_a_copy_name() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let (src, dst) = conflict_setup(&s);
        e.start(Request::Copy {
            sources: vec![src],
            dest: dst.parent().unwrap().into(),
        });
        finish(&rx, vec![answer(Choice::KeepBoth)]);
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        assert_eq!(
            fs::read(s.path().join("dest/a (copy).txt")).unwrap(),
            b"new"
        );
    }

    #[test]
    fn conflict_cancel_stops_the_job() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let (src, dst) = conflict_setup(&s);
        let other = s.file("src/z.txt", b"z");
        e.start(Request::Copy {
            sources: vec![src, other],
            dest: dst.parent().unwrap().into(),
        });
        let done = finish(&rx, vec![answer(Choice::Cancel)]);
        assert!(done.outcome.cancelled);
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        assert!(!s.path().join("dest/z.txt").exists());
    }

    #[test]
    fn apply_to_all_asks_only_once() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let mut sources = Vec::new();
        for n in ["a", "b", "c"] {
            sources.push(s.file(&format!("src/{n}"), b"new"));
            s.file(&format!("dest/{n}"), b"old");
        }
        e.start(Request::Copy {
            sources,
            dest: s.path().join("dest"),
        });
        finish(&rx, vec![all(Choice::Replace)]);
        for n in ["a", "b", "c"] {
            assert_eq!(fs::read(s.path().join("dest").join(n)).unwrap(), b"new");
        }
    }

    #[test]
    fn two_folders_merge_on_replace_and_never_lose_files() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/d/only-src", b"s");
        s.file("src/d/both", b"new");
        s.file("dest/d/only-dest", b"d");
        s.file("dest/d/both", b"old");
        e.start(Request::Copy {
            sources: vec![s.path().join("src/d")],
            dest: s.path().join("dest"),
        });
        finish(&rx, vec![answer(Choice::Replace), answer(Choice::Skip)]);
        assert_eq!(fs::read(s.path().join("dest/d/only-dest")).unwrap(), b"d");
        assert_eq!(fs::read(s.path().join("dest/d/only-src")).unwrap(), b"s");
        assert_eq!(fs::read(s.path().join("dest/d/both")).unwrap(), b"old");
    }

    #[test]
    fn a_folder_never_replaces_a_file_or_the_reverse() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/x/inner", b"i");
        let target = s.file("dest/x", b"file");
        e.start(Request::Copy {
            sources: vec![s.path().join("src/x")],
            dest: s.path().join("dest"),
        });
        // A stray Replace (which the UI doesn't offer) must act as Skip.
        finish(&rx, vec![answer(Choice::Replace)]);
        assert_eq!(fs::read(&target).unwrap(), b"file");
        assert!(s.path().join("src/x/inner").exists());
    }

    #[test]
    fn a_sticky_replace_doesnt_apply_to_a_file_folder_clash() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f1 = s.file("src/a", b"new");
        s.file("dest/a", b"old");
        let f2 = s.file("src/b", b"new");
        s.file("dest/b/inner", b"keep");
        e.start(Request::Copy {
            sources: vec![f1, f2],
            dest: s.path().join("dest"),
        });
        finish(&rx, vec![all(Choice::Replace), answer(Choice::Skip)]);
        assert_eq!(fs::read(s.path().join("dest/b/inner")).unwrap(), b"keep");
    }

    #[test]
    fn unreadable_file_reports_and_the_rest_continue() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let bad = s.file("src/bad", b"x");
        let good = s.file("src/good", b"y");
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o000)).unwrap();
        e.start(Request::Copy {
            sources: vec![bad.clone(), good],
            dest: s.dir("dest"),
        });
        let done = finish(&rx, vec![]);
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert_eq!(
            done.errors[0],
            (
                bad.clone(),
                "You don't have permission to read it".to_string()
            )
        );
        assert!(s.path().join("dest/good").exists());
        assert!(!s.path().join("dest/bad").exists());
        no_partials(&s.path().join("dest"));
    }

    #[test]
    fn read_only_destination_reports_and_leaves_nothing() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("a", b"x");
        let d = s.dir("ro");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o500)).unwrap();
        e.start(Request::Copy {
            sources: vec![f.clone()],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(done.errors.len(), 1);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0);
        assert!(f.exists());
    }

    #[test]
    fn special_files_report_instead_of_hanging() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let fifo = s.path().join("pipe");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a valid C string; mkfifo reads it and returns.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        e.start(Request::Copy {
            sources: vec![fifo],
            dest: s.dir("dest"),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors.len(), 1);
    }

    #[test]
    fn cancel_leaves_no_partial_file() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        // Big enough that the cancel lands mid-copy on the read/write fallback path too.
        let f = s.path().join("big");
        File::create(&f).unwrap().set_len(1 << 33).unwrap();
        let d = s.dir("dest");
        let job = e.start(Request::Copy {
            sources: vec![f],
            dest: d.clone(),
        });
        job.cancel();
        let done = finish(&rx, vec![]);
        assert!(done.outcome.cancelled);
        assert!(!d.join("big").exists());
        no_partials(&d);
    }

    #[test]
    fn moves_within_a_disk_and_undo_puts_them_back() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("src/a", b"1");
        s.file("src/d/inner", b"2");
        let d = s.dir("dest");
        e.start(Request::Move {
            sources: vec![f.clone(), s.path().join("src/d")],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty());
        assert!(!f.exists());
        assert_eq!(fs::read(d.join("d/inner")).unwrap(), b"2");
        e.start(Request::Undo(done.outcome.undo.clone().unwrap()));
        let undone = finish(&rx, vec![]);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert_eq!(fs::read(&f).unwrap(), b"1");
        assert_eq!(fs::read(s.path().join("src/d/inner")).unwrap(), b"2");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0);
    }

    #[test]
    fn move_across_disks_copies_then_removes() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.force_exdev = true;
        s.file("src/d/inner", b"2");
        s.file("src/d/sub/deep", b"3");
        symlink("inner", s.path().join("src/d/lnk")).unwrap();
        let d = s.dir("dest");
        e.start(Request::Move {
            sources: vec![s.path().join("src/d")],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert!(!s.path().join("src/d").exists());
        assert_eq!(fs::read(d.join("d/sub/deep")).unwrap(), b"3");
        assert_eq!(fs::read_link(d.join("d/lnk")).unwrap(), Path::new("inner"));
    }

    #[test]
    fn move_across_disks_lists_only_the_top_item_and_undoes_cleanly() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.force_exdev = true;
        s.file("src/d/sub/deep", b"3");
        s.file("src/d/top", b"4");
        let d = s.dir("dest");
        e.start(Request::Move {
            sources: vec![s.path().join("src/d")],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.outcome.created, vec![d.join("d")]);
        let Some(Undo(steps)) = &done.outcome.undo else {
            panic!("no undo")
        };
        assert!(
            matches!(&steps[..], [Step::Moved { from, to }] if *from == s.path().join("src/d") && to.path == d.join("d")),
            "{steps:?}"
        );
        e.start(Request::Undo(done.outcome.undo.unwrap()));
        let undone = finish(&rx, vec![]);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert_eq!(fs::read(s.path().join("src/d/sub/deep")).unwrap(), b"3");
        assert!(!d.join("d").exists());
    }

    #[test]
    fn keep_both_on_a_move_undoes_from_the_new_name() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let (src, dst) = conflict_setup(&s);
        e.start(Request::Move {
            sources: vec![src.clone()],
            dest: dst.parent().unwrap().into(),
        });
        let done = finish(&rx, vec![answer(Choice::KeepBoth)]);
        assert_eq!(
            done.outcome.created,
            vec![s.path().join("dest/a (copy).txt")]
        );
        e.start(Request::Undo(done.outcome.undo.unwrap()));
        finish(&rx, vec![]);
        assert_eq!(fs::read(&src).unwrap(), b"new");
        assert_eq!(fs::read(&dst).unwrap(), b"old");
    }

    #[test]
    fn move_across_disks_keeps_sources_that_failed_to_copy() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.force_exdev = true;
        let bad = s.file("src/d/bad", b"x");
        s.file("src/d/good", b"y");
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o000)).unwrap();
        let d = s.dir("dest");
        e.start(Request::Move {
            sources: vec![s.path().join("src/d")],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert_eq!(
            fs::read(&bad).unwrap(),
            b"x",
            "source that failed must stay"
        );
        assert!(!s.path().join("src/d/good").exists());
        assert_eq!(fs::read(d.join("d/good")).unwrap(), b"y");
        assert_eq!(
            done.outcome.undo, None,
            "a partial move can't be undone as a whole"
        );
    }

    #[test]
    fn move_conflict_replace_keeps_a_single_copy() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let (src, dst) = conflict_setup(&s);
        e.start(Request::Move {
            sources: vec![src.clone()],
            dest: dst.parent().unwrap().into(),
        });
        finish(&rx, vec![answer(Choice::Replace)]);
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"new");
    }

    #[test]
    fn delete_removes_a_tree_without_following_links() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let keep = s.file("keep/precious", b"p");
        s.file("gone/sub/x", b"x");
        symlink(s.path().join("keep"), s.path().join("gone/link")).unwrap();
        e.start(Request::Delete {
            paths: vec![s.path().join("gone")],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty());
        assert!(!s.path().join("gone").exists());
        assert_eq!(fs::read(&keep).unwrap(), b"p");
    }

    #[test]
    fn delete_of_a_symlink_to_a_folder_keeps_the_target() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let keep = s.file("keep/precious", b"p");
        let link = s.path().join("lnk");
        symlink(s.path().join("keep"), &link).unwrap();
        e.start(Request::Delete {
            paths: vec![link.clone()],
        });
        finish(&rx, vec![]);
        assert!(fs::symlink_metadata(&link).is_err());
        assert!(keep.exists());
    }

    #[test]
    fn deleting_from_the_trash_takes_the_info_file_too() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("work/a", b"1");
        let t = trash::trash(&e.trash, &f).unwrap();
        e.start(Request::Delete {
            paths: vec![t.file.clone()],
        });
        finish(&rx, vec![]);
        assert!(!t.file.exists());
        assert!(!t.info.exists(), "the info file must not be orphaned");
    }

    #[test]
    fn trash_and_undo_through_the_engine() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = s.file("work/a", b"1");
        let b = s.file("work/b", b"2");
        e.start(Request::Trash {
            paths: vec![a.clone(), b.clone()],
        });
        let done = finish(&rx, vec![]);
        assert!(!a.exists() && !b.exists());
        assert!(s.path().join("data/Trash/files/a").exists());
        e.start(Request::Undo(done.outcome.undo.unwrap()));
        finish(&rx, vec![]);
        assert_eq!(fs::read(&a).unwrap(), b"1");
        assert_eq!(fs::read(&b).unwrap(), b"2");
        assert!(!s.path().join("data/Trash/files/a").exists());
    }

    #[test]
    fn trash_failure_is_reported_per_item() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let good = s.file("work/good", b"1");
        e.start(Request::Trash {
            paths: vec![s.path().join("work/missing"), good.clone()],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors.len(), 1);
        assert!(!good.exists());
    }

    #[test]
    fn the_drop_rule_follows_the_keys_then_the_disks() {
        use DropVerb::*;
        for (ctrl, shift, same, can_delete, want) in [
            (false, false, Some(true), true, Move),
            (false, false, Some(false), true, Copy),
            (false, false, None, true, Copy),
            (false, false, Some(true), false, Copy),
            (true, false, Some(true), true, Copy),
            (false, true, Some(false), true, Move),
            (false, true, None, false, Move),
            (true, true, Some(true), true, Link),
            (true, true, None, false, Link),
        ] {
            assert_eq!(
                drop_verb(ctrl, shift, same, can_delete),
                want,
                "{ctrl} {shift} {same:?} {can_delete}"
            );
        }
    }

    #[test]
    fn moving_something_onto_itself_counts_as_left_behind() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let here = s.file("work/here", b"1");
        let other = s.file("other/x", b"2");
        e.start(Request::Move {
            sources: vec![here.clone(), other],
            dest: s.path().join("work"),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(
            done.outcome.skipped, 1,
            "so a drop isn't reported as having all arrived"
        );
        assert_eq!(fs::read(&here).unwrap(), b"1");
        assert!(s.path().join("work/x").exists());
    }

    #[test]
    fn links_point_at_the_source_and_leave_it_alone() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("src/a", b"1");
        let inner = s.file("src/d/inner", b"2");
        let d = s.dir("dest");
        e.start(Request::Link {
            sources: vec![f.clone(), s.path().join("src/d")],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(
            fs::read_link(d.join("a")).unwrap(),
            fs::canonicalize(&f).unwrap()
        );
        assert_eq!(fs::read(d.join("d/inner")).unwrap(), b"2");
        assert!(f.exists() && inner.exists());
        assert_eq!(done.outcome.created, vec![d.join("a"), d.join("d")]);
        let Some(Undo(steps)) = &done.outcome.undo else {
            panic!("no undo")
        };
        assert!(
            matches!(&steps[..], [Step::Made(_), Step::Made(_)]),
            "{steps:?}"
        );
    }

    #[test]
    fn a_link_never_replaces_what_is_there() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("src/a", b"new");
        let kept = s.file("dest/a", b"old");
        let d = s.path().join("dest");
        e.start(Request::Link {
            sources: vec![f.clone()],
            dest: d.clone(),
        });
        finish(&rx, vec![answer(Choice::Replace)]);
        assert_eq!(fs::read(&kept).unwrap(), b"old");
        assert!(
            !fs::symlink_metadata(&kept)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        e.start(Request::Link {
            sources: vec![f.clone()],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![answer(Choice::KeepBoth)]);
        assert_eq!(fs::read(&kept).unwrap(), b"old");
        assert_eq!(done.outcome.created.len(), 1);
        assert_eq!(fs::read(&done.outcome.created[0]).unwrap(), b"new");
    }

    #[test]
    fn a_link_to_a_symlink_points_at_the_symlink() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let real = s.file("real", b"1");
        let lnk = s.path().join("lnk");
        symlink(&real, &lnk).unwrap();
        let d = s.dir("dest");
        e.start(Request::Link {
            sources: vec![lnk.clone()],
            dest: d.clone(),
        });
        finish(&rx, vec![]);
        assert_eq!(
            fs::read_link(d.join("lnk")).unwrap(),
            fs::canonicalize(s.path()).unwrap().join("lnk")
        );
    }

    #[test]
    fn a_trash_batch_reads_the_mount_table_once_per_folder() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        let lookups = Arc::new(AtomicU64::new(0));
        let counted = lookups.clone();
        e.trash.mount_of = Arc::new(move |_| {
            counted.fetch_add(1, Ordering::Relaxed);
            None
        });
        let paths = vec![
            s.file("work/a", b"1"),
            s.file("work/b", b"2"),
            s.file("work/c", b"3"),
            s.file("other/d", b"4"),
        ];
        e.start(Request::Trash { paths });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(lookups.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_failed_trash_sync_is_reported_once_and_the_items_stay_trashed() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.force_sync_error = true;
        let a = s.file("work/a", b"1");
        let b = s.file("work/b", b"2");
        e.start(Request::Trash {
            paths: vec![a.clone(), b.clone()],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert!(
            done.errors[0].1.contains("may not be saved"),
            "{:?}",
            done.errors
        );
        assert!(!a.exists() && !b.exists());
        assert!(
            s.path().join("data/Trash/files/a").exists()
                && s.path().join("data/Trash/info/a.trashinfo").exists()
        );
        e.start(Request::Undo(
            done.outcome.undo.expect("the batch can still be undone"),
        ));
        finish(&rx, vec![]);
        assert_eq!(fs::read(&a).unwrap(), b"1");
    }

    /// More than one 8 MiB chunk, with every position different.
    fn patterned(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn sendfile_copies_from_the_current_position_to_the_end() {
        let s = Scratch::new();
        let data = patterned(9 * 1024 * 1024);
        let src = s.file("src", &data);
        let mut input = File::open(&src).unwrap();
        input.read_exact(&mut [0u8; 10]).unwrap();
        let out = s.path().join("out");
        let output = File::create(&out).unwrap();
        let mut reported = 0;
        let sent = sendfile_rest(&input, &output, |n| {
            reported += n;
            true
        })
        .unwrap();
        assert_eq!(sent, Sent::Complete(data.len() as u64 - 10));
        assert_eq!(reported, data.len() as u64 - 10);
        assert_eq!(fs::read(&out).unwrap(), &data[10..]);
    }

    #[test]
    fn sendfile_stops_when_cancelled() {
        let s = Scratch::new();
        let src = s.file("src", &patterned(9 * 1024 * 1024));
        let output = File::create(s.path().join("out")).unwrap();
        assert_eq!(
            sendfile_rest(&File::open(&src).unwrap(), &output, |_| false).unwrap(),
            Sent::Cancelled
        );
    }

    #[test]
    fn sendfile_reports_an_empty_input_as_nothing_sent() {
        let s = Scratch::new();
        let src = s.file("src", b"");
        let output = File::create(s.path().join("out")).unwrap();
        assert_eq!(
            sendfile_rest(&File::open(&src).unwrap(), &output, |_| true).unwrap(),
            Sent::Unsupported(0)
        );
    }

    #[test]
    fn copies_to_another_filesystem_are_exact_with_and_without_sendfile() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        let data = patterned(9 * 1024 * 1024 + 123);
        let f = s.file("big", &data);
        fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
        let empty = s.file("empty", b"");
        let d = Path::new(TREE_WITH_MOUNT).join("mnt/copy-test");
        fs::create_dir_all(&d).unwrap();
        for no_sendfile in [false, true] {
            e.force_no_sendfile = no_sendfile;
            e.start(Request::Copy {
                sources: vec![f.clone(), empty.clone()],
                dest: d.clone(),
            });
            let done = finish(&rx, vec![]);
            assert!(done.errors.is_empty(), "{:?}", done.errors);
            assert_eq!(
                fs::read(d.join("big")).unwrap(),
                data,
                "no_sendfile={no_sendfile}"
            );
            assert_eq!(
                fs::metadata(d.join("big")).unwrap().permissions().mode() & 0o777,
                0o640
            );
            assert_eq!(fs::read(d.join("empty")).unwrap(), b"");
            no_partials(&d);
            fs::remove_file(d.join("big")).unwrap();
            fs::remove_file(d.join("empty")).unwrap();
        }
        fs::remove_dir(&d).unwrap();
    }

    #[test]
    fn pseudo_files_that_report_no_size_still_copy() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let d = s.dir("dest");
        e.start(Request::Copy {
            sources: vec!["/proc/version".into()],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let copied = fs::read(d.join("version")).unwrap();
        assert!(!copied.is_empty());
        assert_eq!(copied, fs::read("/proc/version").unwrap());
    }

    #[test]
    fn rename_refuses_to_overwrite_and_undo_works() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = s.file("a", b"1");
        let b = s.file("b", b"2");
        e.start(Request::Rename {
            from: a.clone(),
            to_name: "b".into(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors.len(), 1);
        assert_eq!(fs::read(&b).unwrap(), b"2");
        e.start(Request::Rename {
            from: a.clone(),
            to_name: "c".into(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(fs::read(s.path().join("c")).unwrap(), b"1");
        e.start(Request::Undo(done.outcome.undo.unwrap()));
        finish(&rx, vec![]);
        assert_eq!(fs::read(&a).unwrap(), b"1");
    }

    #[test]
    fn rename_rejects_bad_names_before_touching_anything() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = s.file("a", b"1");
        for bad in ["", ".", "..", "x/y", &"n".repeat(256)] {
            e.start(Request::Rename {
                from: a.clone(),
                to_name: bad.into(),
            });
            let done = finish(&rx, vec![]);
            assert_eq!(done.errors.len(), 1, "{bad}");
            assert!(a.exists());
        }
    }

    #[test]
    fn new_folder_and_its_failures() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        e.start(Request::NewFolder {
            parent: s.path().into(),
            name: "n".into(),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty());
        assert!(s.path().join("n").is_dir());
        assert_eq!(done.outcome.created, vec![s.path().join("n")]);
        e.start(Request::NewFolder {
            parent: s.path().into(),
            name: "n".into(),
        });
        assert_eq!(finish(&rx, vec![]).errors.len(), 1);
        e.start(Request::NewFolder {
            parent: s.path().into(),
            name: "../escape".into(),
        });
        assert_eq!(finish(&rx, vec![]).errors.len(), 1);
        assert!(!s.path().parent().unwrap().join("escape").exists());
    }

    #[test]
    fn a_failed_sync_keeps_the_source_of_a_cross_disk_move() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.force_exdev = true;
        e.force_sync_error = true;
        let f = s.file("src/a", b"only copy");
        let d = s.dir("dest");
        e.start(Request::Move {
            sources: vec![f.clone()],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert_eq!(fs::read(&f).unwrap(), b"only copy");
        assert_eq!(done.outcome.undo, None);
        no_partials(&d);
    }

    /// Scripts/sandbox-run.sh mounts a tmpfs at this path, inside bubblewrap.
    const TREE_WITH_MOUNT: &str = "/run/gannet-tree";

    #[test]
    fn delete_stops_at_a_mount_point_inside_the_folder() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let tree = Path::new(TREE_WITH_MOUNT);
        let precious = tree.join("mnt/precious");
        fs::write(&precious, b"on another disk").unwrap();
        fs::write(tree.join("ordinary"), b"x").unwrap();
        e.start(Request::Delete {
            paths: vec![tree.to_path_buf()],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(fs::read(&precious).unwrap(), b"on another disk");
        fs::remove_file(&precious).unwrap();
        assert!(!tree.join("ordinary").exists());
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert!(done.errors[0].1.contains("mount point"));
    }

    #[test]
    fn apply_to_all_on_a_folder_merge_doesnt_overwrite_files() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/d/f", b"incoming");
        s.file("dest/d/f", b"precious");
        e.start(Request::Copy {
            sources: vec![s.path().join("src/d")],
            dest: s.path().join("dest"),
        });
        finish(&rx, vec![all(Choice::Replace), answer(Choice::Skip)]);
        assert_eq!(fs::read(s.path().join("dest/d/f")).unwrap(), b"precious");
    }

    #[test]
    fn a_merged_move_has_no_undo_and_keeps_what_was_there() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/d/new", b"n");
        s.file("dest/d/preexisting", b"p");
        e.start(Request::Move {
            sources: vec![s.path().join("src/d")],
            dest: s.path().join("dest"),
        });
        let done = finish(&rx, vec![answer(Choice::Replace)]);
        assert_eq!(done.outcome.undo, None);
        assert_eq!(fs::read(s.path().join("dest/d/preexisting")).unwrap(), b"p");
        assert_eq!(fs::read(s.path().join("dest/d/new")).unwrap(), b"n");
    }

    #[test]
    fn a_trailing_slash_on_a_symlink_doesnt_follow_it() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let kept = s.file("real/kept", b"k");
        let link = s.path().join("lnk");
        symlink(s.path().join("real"), &link).unwrap();
        let mut slashed = link.clone().into_os_string();
        slashed.push("/");
        e.start(Request::Delete {
            paths: vec![PathBuf::from(slashed)],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(fs::read(&kept).unwrap(), b"k");
        assert!(fs::symlink_metadata(&link).is_err());
    }

    #[test]
    fn copies_drop_setuid_and_setgid() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("a", b"x");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o6755)).unwrap();
        let d = s.dir("dest");
        e.start(Request::Copy {
            sources: vec![f],
            dest: d.clone(),
        });
        finish(&rx, vec![]);
        assert_eq!(
            fs::metadata(d.join("a")).unwrap().permissions().mode() & 0o7777,
            0o755
        );
    }

    #[test]
    fn extended_attributes_are_copied() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("a", b"x");
        let c = std::ffi::CString::new(f.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid C strings and a valid buffer of the given length.
        let set = unsafe {
            libc::setxattr(
                c.as_ptr(),
                c"user.gannet".as_ptr(),
                b"v".as_ptr().cast(),
                1,
                0,
            )
        };
        assert_eq!(set, 0, "the sandbox's filesystem must support user xattrs");
        let d = s.dir("dest");
        e.start(Request::Copy {
            sources: vec![f],
            dest: d.clone(),
        });
        finish(&rx, vec![]);
        let c = std::ffi::CString::new(d.join("a").as_os_str().as_bytes()).unwrap();
        let mut buf = [0u8; 8];
        // SAFETY: as above.
        let got = unsafe {
            libc::getxattr(
                c.as_ptr(),
                c"user.gannet".as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        assert_eq!(got, 1);
        assert_eq!(buf[0], b'v');
    }

    #[test]
    fn cancel_ends_a_job_waiting_on_a_conflict() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let (src, dst) = conflict_setup(&s);
        let job = e.start(Request::Copy {
            sources: vec![src],
            dest: dst.parent().unwrap().into(),
        });
        let mut held = None;
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::Conflict(c) => held = Some(c),
                Event::Finished(o) => {
                    assert!(o.cancelled);
                    break;
                }
                _ => {}
            }
            if held.is_some() {
                job.cancel();
            }
        }
        assert_eq!(fs::read(&dst).unwrap(), b"old");
    }

    #[test]
    fn hard_links_are_a_conflict_not_the_same_place() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = s.file("src/a", b"x");
        let d = s.dir("dest");
        fs::hard_link(&a, d.join("a")).unwrap();
        e.start(Request::Move {
            sources: vec![a.clone()],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![answer(Choice::Replace)]);
        assert!(done.errors.is_empty());
        assert!(!a.exists());
        assert!(d.join("a").exists());
        // The new link is in place, and undo moves it back and brings the old one back, though
        // both are the same file.
        assert_eq!(done.outcome.created, vec![d.join("a")]);
        let back = reverse(&e, &rx, done.outcome.undo);
        assert!(back.errors.is_empty(), "{:?}", back.errors);
        assert!(a.exists() && d.join("a").exists());
        assert_eq!(back.outcome.reversed, Some((2, 2)));
    }

    #[test]
    fn an_unreadable_folder_leaves_no_empty_copy() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let src = s.dir("src");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o000)).unwrap();
        let d = s.dir("dest");
        e.start(Request::Copy {
            sources: vec![src.clone()],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(done.errors.len(), 1);
        assert!(!d.join("src").exists());
    }

    #[test]
    fn progress_isnt_inflated_by_a_cross_disk_folder_move() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.force_exdev = true;
        s.file("src/a/b/c/f", &[0; 1000]);
        let job = e.start(Request::Move {
            sources: vec![s.path().join("src/a")],
            dest: s.dir("dest"),
        });
        finish(&rx, vec![]);
        assert_eq!(job.progress.total_bytes.load(Ordering::Relaxed), 1000);
        assert_eq!(job.progress.done_bytes.load(Ordering::Relaxed), 1000);
    }

    #[test]
    fn undo_reports_only_what_it_restored() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("src/a", b"1");
        let d = s.dir("dest");
        e.start(Request::Move {
            sources: vec![f.clone()],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        fs::write(&f, b"took its place").unwrap();
        e.start(Request::Undo(done.outcome.undo.unwrap()));
        let undone = finish(&rx, vec![answer(Choice::Skip)]);
        assert!(
            undone.outcome.created.is_empty(),
            "{:?}",
            undone.outcome.created
        );
        assert_eq!(fs::read(&f).unwrap(), b"took its place");
        assert_eq!(fs::read(d.join("a")).unwrap(), b"1");
    }

    #[test]
    fn long_copy_names_dont_cut_a_character_in_half() {
        let s = Scratch::new();
        // 255 bytes, with the cut for " (copy)" landing inside a character.
        let name = format!("a{}", "é".repeat(127));
        let f = s.file(&name, b"");
        let n = unique_copy_name(&f);
        assert!(
            n.file_name().unwrap().to_str().is_some(),
            "still valid UTF-8"
        );
    }

    #[test]
    fn copy_names_keep_extensions_except_folders_and_dotfiles() {
        let s = Scratch::new();
        let f = s.file("archive.tar.gz", b"");
        assert_eq!(
            unique_copy_name(&f).file_name().unwrap(),
            "archive.tar (copy).gz"
        );
        let d = s.dir("v1.2");
        assert_eq!(unique_copy_name(&d).file_name().unwrap(), "v1.2 (copy)");
        let dot = s.file(".bashrc", b"");
        assert_eq!(
            unique_copy_name(&dot).file_name().unwrap(),
            ".bashrc (copy)"
        );
        let long = s.file(&"n".repeat(255), b"");
        assert!(unique_copy_name(&long).file_name().unwrap().len() <= 255);
    }

    #[test]
    fn progress_totals_add_up() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/a", &[0; 1000]);
        s.file("src/b", &[0; 2000]);
        let job = e.start(Request::Copy {
            sources: vec![s.path().join("src")],
            dest: s.dir("dest"),
        });
        finish(&rx, vec![]);
        assert_eq!(job.progress.total_bytes.load(Ordering::Relaxed), 3000);
        assert_eq!(job.progress.done_bytes.load(Ordering::Relaxed), 3000);
        assert_eq!(job.progress.total_items.load(Ordering::Relaxed), 3);
        assert_eq!(job.progress.done_items.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn restore_puts_items_back_and_leaves_a_clash_in_the_trash() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = trash::trash(&e.trash, &s.file("work/a", b"old a")).unwrap();
        let b = trash::trash(&e.trash, &s.file("work/gone/b", b"b")).unwrap();
        fs::remove_dir(s.path().join("work/gone")).unwrap();
        fs::write(s.path().join("work/a"), b"new a").unwrap();
        e.start(Request::Restore {
            items: vec![a.clone(), b.clone()],
        });
        let d = finish(&rx, Vec::new());
        assert_eq!(d.errors.len(), 1);
        assert!(
            d.errors[0].1.contains("stayed in the Trash"),
            "{}",
            d.errors[0].1
        );
        assert_eq!(fs::read(s.path().join("work/a")).unwrap(), b"new a");
        assert!(a.file.exists() && a.info.exists());
        assert_eq!(fs::read(&b.original).unwrap(), b"b");
        assert!(!b.file.exists() && !b.info.exists());
        assert!(
            d.outcome
                .touched
                .contains(&b.file.parent().unwrap().to_path_buf())
        );
    }

    /// Undoes or redoes `u`, failing the test if it asks about a conflict.
    fn reverse(e: &Engine, rx: &Receiver<Event>, u: Option<Undo>) -> Done {
        e.start(Request::Undo(u.expect("there should be something to undo")));
        finish(rx, vec![])
    }

    fn in_trash(s: &Scratch, name: &str) -> Option<Vec<u8>> {
        fs::read(s.path().join("data/Trash/files").join(name)).ok()
    }

    /// The contents of each file at the top of the Trash, sorted.
    fn trash_contents(s: &Scratch) -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = fs::read_dir(s.path().join("data/Trash/files"))
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| fs::read(e.path()).ok())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }

    #[test]
    fn replace_moves_the_old_file_to_the_trash_and_undo_and_redo_swap_them() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let (src, dst) = conflict_setup(&s);
        e.start(Request::Copy {
            sources: vec![src.clone()],
            dest: dst.parent().unwrap().into(),
        });
        let done = finish(&rx, vec![answer(Choice::Replace)]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(fs::read(&dst).unwrap(), b"new");
        assert_eq!(in_trash(&s, "a.txt").as_deref(), Some(&b"old"[..]));
        let info = fs::read_to_string(s.path().join("data/Trash/info/a.txt.trashinfo")).unwrap();
        assert!(
            info.contains("dest/a.txt"),
            "the Trash knows where it came from: {info}"
        );
        let undone = reverse(&e, &rx, done.outcome.undo);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert_eq!(
            fs::read(&dst).unwrap(),
            b"old",
            "undo brings the replaced file back"
        );
        assert_eq!(
            trash_contents(&s),
            [b"new"],
            "and the copy goes to the Trash"
        );
        assert_eq!(undone.outcome.reversed, Some((2, 2)));
        let redone = reverse(&e, &rx, undone.outcome.undo);
        assert!(redone.errors.is_empty(), "{:?}", redone.errors);
        assert_eq!(fs::read(&dst).unwrap(), b"new");
        assert_eq!(trash_contents(&s), [b"old"]);
        assert_eq!(fs::read(&src).unwrap(), b"new");
    }

    #[test]
    fn replace_on_a_move_keeps_the_old_file_in_the_trash_and_undo_restores_both() {
        for exdev in [false, true] {
            let s = Scratch::new();
            let (mut e, rx) = engine(&s);
            e.force_exdev = exdev;
            let (src, dst) = conflict_setup(&s);
            e.start(Request::Move {
                sources: vec![src.clone()],
                dest: dst.parent().unwrap().into(),
            });
            let done = finish(&rx, vec![answer(Choice::Replace)]);
            assert!(done.errors.is_empty(), "{:?}", done.errors);
            assert!(!src.exists());
            assert_eq!(fs::read(&dst).unwrap(), b"new");
            assert_eq!(
                in_trash(&s, "a.txt").as_deref(),
                Some(&b"old"[..]),
                "across disks: {exdev}"
            );
            no_partials(dst.parent().unwrap());
            let undone = reverse(&e, &rx, done.outcome.undo);
            assert!(undone.errors.is_empty(), "{:?}", undone.errors);
            assert_eq!(fs::read(&src).unwrap(), b"new");
            assert_eq!(fs::read(&dst).unwrap(), b"old");
            assert_eq!(in_trash(&s, "a.txt"), None);
        }
    }

    #[test]
    fn a_merge_moves_each_file_it_replaces_to_the_trash() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/d/f", b"incoming");
        s.file("src/d/g", b"g");
        s.file("dest/d/f", b"was here");
        e.start(Request::Copy {
            sources: vec![s.path().join("src/d")],
            dest: s.path().join("dest"),
        });
        let done = finish(&rx, vec![answer(Choice::Replace), answer(Choice::Replace)]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(fs::read(s.path().join("dest/d/f")).unwrap(), b"incoming");
        assert_eq!(fs::read(s.path().join("dest/d/g")).unwrap(), b"g");
        assert_eq!(in_trash(&s, "f").as_deref(), Some(&b"was here"[..]));
        assert_eq!(done.outcome.undo, None, "a merge still has no undo");
    }

    #[test]
    fn replace_leaves_both_alone_when_the_old_one_cant_go_to_the_trash() {
        for mode in ["copy", "move", "move across disks"] {
            let s = Scratch::new();
            let (mut e, rx) = engine(&s);
            e.force_exdev = mode == "move across disks";
            let (src, dst) = conflict_setup(&s);
            // No Trash folder can be made in here.
            fs::set_permissions(s.dir("data"), fs::Permissions::from_mode(0o500)).unwrap();
            let dest = dst.parent().unwrap().to_path_buf();
            e.start(if mode == "copy" {
                Request::Copy {
                    sources: vec![src.clone()],
                    dest,
                }
            } else {
                Request::Move {
                    sources: vec![src.clone()],
                    dest,
                }
            });
            let done = finish(&rx, vec![answer(Choice::Replace)]);
            fs::set_permissions(s.path().join("data"), fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(done.errors.len(), 1, "{mode}: {:?}", done.errors);
            assert!(
                done.errors[0].1.contains("couldn't go to the Trash"),
                "{:?}",
                done.errors
            );
            assert_eq!(fs::read(&dst).unwrap(), b"old", "{mode}: never overwritten");
            assert_eq!(fs::read(&src).unwrap(), b"new", "{mode}");
            assert_eq!(done.outcome.undo, None);
            no_partials(dst.parent().unwrap());
        }
    }

    #[test]
    fn a_copy_is_undone_to_the_trash_and_redone_from_it() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.file("src/a", b"1");
        s.file("src/d/inner", b"2");
        let d = s.dir("dest");
        e.start(Request::Copy {
            sources: vec![f.clone(), s.path().join("src/d")],
            dest: d.clone(),
        });
        let done = finish(&rx, vec![]);
        let undone = reverse(&e, &rx, done.outcome.undo);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0);
        assert_eq!(
            in_trash(&s, "a").as_deref(),
            Some(&b"1"[..]),
            "copies go to the Trash, never deleted"
        );
        assert_eq!(in_trash(&s, "d/inner").as_deref(), Some(&b"2"[..]));
        assert!(f.exists(), "the originals stay");
        let redone = reverse(&e, &rx, undone.outcome.undo);
        assert!(redone.errors.is_empty(), "{:?}", redone.errors);
        assert_eq!(fs::read(d.join("a")).unwrap(), b"1");
        assert_eq!(fs::read(d.join("d/inner")).unwrap(), b"2");
        let mut created = redone.outcome.created;
        created.sort();
        assert_eq!(created, [d.join("a"), d.join("d")]);
    }

    #[test]
    fn a_new_folder_is_removed_while_empty_and_trashed_once_used() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let f = s.path().join("new");
        e.start(Request::NewFolder {
            parent: s.path().to_path_buf(),
            name: "new".into(),
        });
        let done = finish(&rx, vec![]);
        let undone = reverse(&e, &rx, done.outcome.undo);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert!(!f.exists());
        assert!(
            !s.path().join("data/Trash/files/new").exists(),
            "an empty folder is just removed"
        );
        let redone = reverse(&e, &rx, undone.outcome.undo);
        assert!(f.is_dir());
        fs::write(f.join("put in later"), b"x").unwrap();
        let undone = reverse(&e, &rx, redone.outcome.undo);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert!(!f.exists());
        assert_eq!(in_trash(&s, "new/put in later").as_deref(), Some(&b"x"[..]));
        let redone = reverse(&e, &rx, undone.outcome.undo);
        assert_eq!(
            fs::read(f.join("put in later")).unwrap(),
            b"x",
            "redo brings it back with what's in it"
        );
        assert!(redone.errors.is_empty());
    }

    #[test]
    fn rename_move_and_trash_each_undo_and_redo() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = s.file("a", b"1");
        let d = s.dir("dest");
        let requests = [
            Request::Rename {
                from: a.clone(),
                to_name: "b".into(),
            },
            Request::Move {
                sources: vec![a.clone()],
                dest: d.clone(),
            },
            Request::Trash {
                paths: vec![a.clone()],
            },
        ];
        for r in requests {
            let what = format!("{r:?}");
            e.start(r);
            let done = finish(&rx, vec![]);
            assert!(!a.exists(), "{what}");
            let undone = reverse(&e, &rx, done.outcome.undo);
            assert!(undone.errors.is_empty(), "{what}: {:?}", undone.errors);
            assert_eq!(fs::read(&a).unwrap(), b"1", "{what}");
            let redone = reverse(&e, &rx, undone.outcome.undo);
            assert!(redone.errors.is_empty(), "{what}: {:?}", redone.errors);
            assert!(!a.exists(), "{what}");
            reverse(&e, &rx, redone.outcome.undo);
            assert_eq!(fs::read(&a).unwrap(), b"1", "{what}");
        }
    }

    #[test]
    fn an_item_is_the_same_only_if_every_part_both_sides_know_matches() {
        let id = Identity {
            dev: 1,
            ino: 2,
            born: Some((3, 4)),
            generation: Some(5),
        };
        assert!(id.same_item(&id));
        // A part one side doesn't know isn't compared.
        assert!(id.same_item(&Identity {
            generation: None,
            ..id
        }));
        assert!(Identity { born: None, ..id }.same_item(&id));
        // A part both know must match: ext4 reuses inode numbers, and its clock is coarse.
        assert!(!id.same_item(&Identity {
            generation: Some(6),
            ..id
        }));
        assert!(!id.same_item(&Identity {
            born: Some((3, 5)),
            ..id
        }));
        assert!(!id.same_item(&Identity { ino: 9, ..id }));
        assert!(!id.same_item(&Identity { dev: 9, ..id }));
    }

    #[test]
    fn undo_leaves_alone_an_item_that_has_taken_the_name_since() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = s.file("a", b"1");
        let c = s.path().join("c");
        e.start(Request::Rename {
            from: a.clone(),
            to_name: "c".into(),
        });
        let renamed = finish(&rx, vec![]);
        let d = s.dir("dest");
        e.start(Request::Copy {
            sources: vec![s.file("src/x", b"copied")],
            dest: d.clone(),
        });
        let copied = finish(&rx, vec![]);
        // Both are replaced by other items with the same names.
        fs::remove_file(&c).unwrap();
        fs::write(&c, b"someone else's").unwrap();
        fs::remove_file(d.join("x")).unwrap();
        fs::write(d.join("x"), b"someone else's").unwrap();
        for done in [renamed, copied] {
            let undone = reverse(&e, &rx, done.outcome.undo);
            assert_eq!(undone.errors.len(), 1, "{:?}", undone.errors);
            assert!(
                undone.errors[0]
                    .1
                    .contains("Something else has this name now"),
                "{:?}",
                undone.errors
            );
            assert_eq!(undone.outcome.reversed, Some((0, 1)));
            assert_eq!(
                undone.outcome.undo, None,
                "nothing was undone, so there's nothing to redo"
            );
        }
        assert_eq!(fs::read(&c).unwrap(), b"someone else's");
        assert_eq!(fs::read(d.join("x")).unwrap(), b"someone else's");
        assert!(!a.exists());
        assert!(
            !s.path().join("data/Trash/files").exists()
                || fs::read_dir(s.path().join("data/Trash/files"))
                    .unwrap()
                    .count()
                    == 0
        );
    }

    #[test]
    fn an_undo_that_stops_partway_says_how_far_it_got_and_can_redo_that_part() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = s.file("work/a", b"1");
        let b = s.file("work/b", b"2");
        e.start(Request::Trash {
            paths: vec![a.clone(), b.clone()],
        });
        let done = finish(&rx, vec![]);
        // Something new takes b's name, so b stays in the Trash.
        fs::write(&b, b"new b").unwrap();
        e.start(Request::Undo(done.outcome.undo.unwrap()));
        let undone = finish(&rx, vec![]);
        assert_eq!(undone.errors.len(), 1, "{:?}", undone.errors);
        assert!(
            undone.errors[0].1.contains("stayed in the Trash"),
            "{:?}",
            undone.errors
        );
        assert_eq!(undone.outcome.reversed, Some((1, 2)));
        assert_eq!(fs::read(&a).unwrap(), b"1");
        assert_eq!(fs::read(&b).unwrap(), b"new b");
        assert_eq!(
            in_trash(&s, "b").as_deref(),
            Some(&b"2"[..]),
            "still in the Trash, where it can be found"
        );
        let redone = reverse(&e, &rx, undone.outcome.undo);
        assert!(redone.errors.is_empty(), "{:?}", redone.errors);
        assert!(!a.exists(), "redo redoes only what undo undid");
        assert_eq!(fs::read(&b).unwrap(), b"new b");
    }

    /// Packs `names` (relative to `dir`) with bsdtar, its format chosen by `archive`'s ending.
    fn pack(dir: &Path, archive: &Path, names: &[&str]) {
        let ok = std::process::Command::new("bsdtar")
            .env("LC_ALL", "C.UTF-8")
            .arg("-a")
            .arg("-cf")
            .arg(archive)
            .arg("-C")
            .arg(dir)
            .args(names)
            .status()
            .unwrap()
            .success();
        assert!(ok, "bsdtar couldn't make {archive:?}");
    }

    /// A tar file written by hand, for entries no archiver would make: `(name, data, symlink to)`.
    fn crafted_tar(path: &Path, entries: &[(&str, &[u8], Option<&str>)]) {
        let with: Vec<_> = entries.iter().map(|&(n, d, l)| (n, d, l, 0o644)).collect();
        crafted_tar_with_modes(path, &with);
    }

    /// As `crafted_tar`, with each entry's mode. A name ending in `/` is a folder.
    fn crafted_tar_with_modes(path: &Path, entries: &[(&str, &[u8], Option<&str>, u32)]) {
        let mut out = Vec::new();
        for &(name, data, link, mode) in entries {
            out.extend_from_slice(&tar_header(name, data.len() as u64, link, mode));
            if link.is_none() {
                out.extend_from_slice(data);
                out.resize(out.len().div_ceil(512) * 512, 0);
            }
        }
        out.resize(out.len() + 1024, 0);
        fs::write(path, out).unwrap();
    }

    /// The header for one tar entry of `size` bytes, or a symlink to `link`.
    fn tar_header(name: &str, size: u64, link: Option<&str>, mode: u32) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(format!("{mode:07o}").as_bytes());
        h[108..115].copy_from_slice(b"0001750");
        h[116..123].copy_from_slice(b"0001750");
        let size = if link.is_some() { 0 } else { size };
        h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        h[136..147].copy_from_slice(b"00000000000");
        h[156] = if link.is_some() {
            b'2'
        } else if name.ends_with('/') {
            b'5'
        } else {
            b'0'
        };
        if let Some(l) = link {
            h[157..157 + l.len()].copy_from_slice(l.as_bytes());
        }
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        h
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn extract_makes_a_folder_beside_the_archive_and_undo_and_redo_work() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/a.txt", b"one");
        s.file("src/sub/b.txt", b"two");
        let work = s.dir("work");
        let zip = work.join("photos.zip");
        pack(&s.path().join("src"), &zip, &["a.txt", "sub"]);
        e.start(Request::Extract {
            archives: vec![zip.clone()],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let folder = work.join("photos");
        assert_eq!(done.outcome.created, vec![folder.clone()]);
        assert!(done.outcome.touched.contains(&work));
        assert_eq!(fs::read(folder.join("a.txt")).unwrap(), b"one");
        assert_eq!(fs::read(folder.join("sub/b.txt")).unwrap(), b"two");
        assert!(zip.exists(), "the archive stays");
        no_partials(&work);

        e.start(Request::Undo(done.outcome.undo.unwrap()));
        let undone = finish(&rx, vec![]);
        assert!(!folder.exists());
        assert!(
            s.path().join("data/Trash/files/photos/a.txt").exists(),
            "undo moves it to the Trash"
        );
        e.start(Request::Redo(undone.outcome.undo.unwrap()));
        finish(&rx, vec![]);
        assert_eq!(fs::read(folder.join("sub/b.txt")).unwrap(), b"two");
    }

    #[test]
    fn extract_keeps_names_that_arent_ascii() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/日本語 café.txt", b"one");
        s.file("src/Fotos ñ/ü.txt", b"two");
        let work = s.dir("work");
        for name in ["names.zip", "names.tar.gz"] {
            let archive = work.join(name);
            pack(
                &s.path().join("src"),
                &archive,
                &["日本語 café.txt", "Fotos ñ"],
            );
            e.start(Request::Extract {
                archives: vec![archive],
            });
            let done = finish(&rx, vec![]);
            assert!(done.errors.is_empty(), "{name}: {:?}", done.errors);
            let folder = work.join("names");
            assert_eq!(
                fs::read(folder.join("日本語 café.txt")).unwrap(),
                b"one",
                "{name}"
            );
            assert_eq!(
                fs::read(folder.join("Fotos ñ/ü.txt")).unwrap(),
                b"two",
                "{name}"
            );
            fs::remove_dir_all(&folder).unwrap();
        }
    }

    #[test]
    fn extract_doesnt_wrap_one_folder_in_another_or_reuse_a_name() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/project/readme", b"r");
        let work = s.dir("work");
        let tgz = work.join("project-1.0.tar.gz");
        pack(&s.path().join("src"), &tgz, &["project"]);
        for _ in 0..2 {
            e.start(Request::Extract {
                archives: vec![tgz.clone()],
            });
            let done = finish(&rx, vec![]);
            assert!(done.errors.is_empty(), "{:?}", done.errors);
        }
        assert_eq!(
            names_in(&work),
            ["project", "project (2)", "project-1.0.tar.gz"]
        );
        assert_eq!(fs::read(work.join("project (2)/readme")).unwrap(), b"r");

        // Loose files get a folder named after the archive, numbered the same way.
        let zip = work.join("loose.zip");
        pack(&s.path().join("src/project"), &zip, &["readme"]);
        s.dir("work/loose");
        e.start(Request::Extract {
            archives: vec![zip],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.outcome.created, vec![work.join("loose (2)")]);
        assert!(work.join("loose (2)/readme").exists());
    }

    #[test]
    fn extract_of_an_archive_reaching_outside_its_folder_leaves_nothing() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let work = s.dir("work");
        let evil = work.join("evil.tar");
        crafted_tar(
            &evil,
            &[("ok.txt", b"ok", None), ("../escaped.txt", b"bad", None)],
        );
        let links = work.join("links.tar");
        crafted_tar(
            &links,
            &[("ln", b"", Some("../..")), ("ln/through.txt", b"bad", None)],
        );
        e.start(Request::Extract {
            archives: vec![evil, links],
        });
        let done = finish(&rx, vec![]);
        // Told once for both.
        assert_eq!(done.errors, [(PathBuf::new(), "2 files: It holds items that would land outside its folder, so nothing was extracted".to_string())]);
        assert_eq!(done.outcome.errors, 2);
        assert!(done.outcome.created.is_empty() && done.outcome.undo.is_none());
        assert!(!s.path().join("escaped.txt").exists() && !s.path().join("through.txt").exists());
        assert_eq!(names_in(&work), ["evil.tar", "links.tar"]);
    }

    #[test]
    fn extract_refuses_symlinks_pointing_outside_but_keeps_those_inside() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let work = s.dir("work");
        let up = work.join("up.tar");
        crafted_tar(
            &up,
            &[("ok.txt", b"ok", None), ("ln", b"", Some("../../secret"))],
        );
        let absolute = work.join("absolute.tar");
        crafted_tar(&absolute, &[("ln", b"", Some("/etc"))]);
        // A link to `.` makes `x/..` the folder above, though it reads as the folder itself.
        let dot = work.join("dot.tar");
        crafted_tar(&dot, &[("x", b"", Some(".")), ("y", b"", Some("x/.."))]);
        e.start(Request::Extract {
            archives: vec![up, absolute, dot],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors, [(PathBuf::new(), "3 files: It holds items that would land outside its folder, so nothing was extracted".to_string())]);
        assert!(done.outcome.created.is_empty() && done.outcome.undo.is_none());
        assert_eq!(names_in(&work), ["absolute.tar", "dot.tar", "up.tar"]);

        let fine = work.join("fine.tar");
        crafted_tar(
            &fine,
            &[
                ("b", b"bee", None),
                ("a/ln", b"", Some("../b")),
                ("a/here", b"", Some(".")),
            ],
        );
        e.start(Request::Extract {
            archives: vec![fine],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(fs::read(work.join("fine/a/ln")).unwrap(), b"bee");
        assert_eq!(
            fs::read_link(work.join("fine/a/here")).unwrap(),
            Path::new(".")
        );
    }

    #[test]
    fn extract_checks_links_against_the_folder_that_is_put_in_place() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let work = s.dir("work");
        // Each holds one folder, which is put in place on its own, so `..` from inside it is
        // the folder the archive is in.
        let up = work.join("up.tar");
        crafted_tar(
            &up,
            &[("proj/a.txt", b"a", None), ("proj/docs", b"", Some(".."))],
        );
        let sib = work.join("sib.tar");
        crafted_tar(
            &sib,
            &[
                ("proj/a.txt", b"a", None),
                ("proj/sib", b"", Some("../sib")),
            ],
        );
        e.start(Request::Extract {
            archives: vec![up, sib],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors, [(PathBuf::new(), "2 files: It holds items that would land outside its folder, so nothing was extracted".to_string())]);
        assert_eq!(names_in(&work), ["sib.tar", "up.tar"]);

        let fine = work.join("fine.tar");
        crafted_tar(
            &fine,
            &[("proj/b", b"bee", None), ("proj/a", b"", Some("b"))],
        );
        e.start(Request::Extract {
            archives: vec![fine],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(fs::read(work.join("proj/a")).unwrap(), b"bee");
    }

    #[test]
    fn extract_of_links_that_each_lead_to_two_more_ends_quickly() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let work = s.dir("work");
        // l0 -> l1/l1, l1 -> l2/l2 … l30 -> . doubles the hops at each level. The kernel gives up
        // after 40 in all and can't open l0 either, so it's refused, and it must not take long.
        let names: Vec<String> = (0..=30).map(|i| format!("l{i}")).collect();
        let targets: Vec<String> = (0..30)
            .map(|i| format!("l{0}/l{0}", i + 1))
            .chain([".".to_string()])
            .collect();
        let entries: Vec<_> = names
            .iter()
            .zip(&targets)
            .map(|(n, t)| (n.as_str(), &b""[..], Some(t.as_str())))
            .collect();
        let chain = work.join("chain.tar");
        crafted_tar(&chain, &entries);
        let started = Instant::now();
        e.start(Request::Extract {
            archives: vec![chain],
        });
        let done = finish(&rx, vec![]);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert_eq!(names_in(&work), ["chain.tar"]);
    }

    #[test]
    fn extract_reads_folders_the_archive_made_unreadable_and_keeps_their_modes() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let work = s.dir("work");
        let tar = work.join("backup.tar");
        crafted_tar_with_modes(
            &tar,
            &[
                ("notes.txt", b"n", None, 0o644),
                ("private/", b"", None, 0o300),
                ("private/key.txt", b"k", None, 0o600),
            ],
        );
        e.start(Request::Extract {
            archives: vec![tar],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let private = work.join("backup/private");
        assert_eq!(
            fs::symlink_metadata(&private).unwrap().permissions().mode() & 0o7777,
            0o300
        );
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(fs::read(private.join("key.txt")).unwrap(), b"k");
    }

    #[test]
    fn extract_moves_a_single_folder_it_cant_write_and_undo_can_move_it_again() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let work = s.dir("work");
        let tar = work.join("release.tar");
        crafted_tar_with_modes(
            &tar,
            &[
                ("proj/", b"", None, 0o555),
                ("proj/sub/", b"", None, 0o555),
                ("proj/readme.txt", b"r", None, 0o644),
            ],
        );
        e.start(Request::Extract {
            archives: vec![tar],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let proj = work.join("proj");
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
        // The top folder keeps write for its owner, or it couldn't be moved to the Trash again.
        assert_eq!(mode(&proj), 0o755);
        assert_eq!(
            mode(&proj.join("sub")),
            0o555,
            "folders inside keep the archive's modes"
        );
        assert_eq!(fs::read(proj.join("readme.txt")).unwrap(), b"r");
        e.start(Request::Undo(done.outcome.undo.unwrap()));
        let undone = finish(&rx, vec![]);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert!(!proj.exists(), "undo moves it to the Trash");
        let trashed = s.path().join("data/Trash/files/proj");
        fs::set_permissions(trashed.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn extract_of_a_damaged_or_locked_archive_leaves_nothing() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let work = s.dir("work");
        let garbage = s.file("work/broken.zip", b"this was never a zip file");
        // Data that doesn't compress, so cutting the archive in half cuts the file short.
        let mut x = 0x2545_f491_u32;
        let noise: Vec<u8> = (0..65536)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        s.file("src/a.txt", &noise);
        let whole = s.path().join("whole.zip");
        pack(&s.path().join("src"), &whole, &["a.txt"]);
        let bytes = fs::read(&whole).unwrap();
        let truncated = s.file("work/truncated.zip", &bytes[..bytes.len() / 2]);
        let locked = work.join("locked.zip");
        let ok = std::process::Command::new("bsdtar")
            .args([
                "--format",
                "zip",
                "--options",
                "zip:encryption=zipcrypt",
                "--passphrase",
                "secret",
                "-cf",
            ])
            .arg(&locked)
            .arg("-C")
            .arg(s.path().join("src"))
            .arg("a.txt")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        e.start(Request::Extract {
            archives: vec![garbage, truncated, locked],
        });
        let done = finish(&rx, vec![]);
        let messages: Vec<&str> = done.errors.iter().map(|(_, m)| m.as_str()).collect();
        // The two damaged ones are told together.
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages[0].starts_with("2 files: ") && messages[0].contains("damaged"),
            "{messages:?}"
        );
        assert!(messages[1].contains("password"), "{messages:?}");
        assert!(done.outcome.created.is_empty());
        assert_eq!(
            names_in(&work),
            ["broken.zip", "locked.zip", "truncated.zip"]
        );
    }

    #[test]
    fn extract_without_bsdtar_says_so() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.extractor = s.path().join("no-such-bsdtar").into_os_string();
        let zip = s.file("work/a.zip", b"PK");
        e.start(Request::Extract {
            archives: vec![zip],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors[0].1.contains("libarchive"), "{:?}", done.errors);
        assert_eq!(names_in(&s.path().join("work")), ["a.zip"]);
    }

    /// An engine whose extracts ask once more than a MiB is unpacked at over 100 times the
    /// archive's size, rather than a GiB.
    fn engine_asking_early(s: &Scratch) -> (Engine, Receiver<Event>) {
        let (mut e, rx) = engine(s);
        e.extract_limits.ask_after = 1 << 20;
        (e, rx)
    }

    /// A stand-in bsdtar that reads the archive, then writes `pieces` of 64 KiB to `big` with the
    /// shell's own printf, so the writes are its own, waiting `pause` seconds after each. Asked
    /// to list the archive, it can't.
    fn writing_tool(s: &Scratch, pieces: u32, pause: &str) -> OsString {
        writing_tool_listing(s, pieces, pause, None)
    }

    /// As `writing_tool`, but asked to list the archive it says `big` is `listed` bytes.
    fn writing_tool_listing(
        s: &Scratch,
        pieces: u32,
        pause: &str,
        listed: Option<u64>,
    ) -> OsString {
        let list = match listed {
            Some(n) => format!(
                "cat >/dev/null; echo '-rw-r--r--  0 0      0     {n} Dec 10 22:15 big'; exit 0"
            ),
            None => "exit 1".into(),
        };
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = -t ]; then {list}; fi\nwhile [ \"$1\" != -C ]; do shift; done\ncat >/dev/null\ni=0\nwhile [ $i -lt {pieces} ]; do printf '%065536d' 0 >> \"$2/big\"; i=$((i+1)); sleep {pause}; done\n"
        );
        let tool = s.file("bin/bsdtar", script.as_bytes());
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        tool.into_os_string()
    }

    /// The size of the file `big` the stand-in is writing, wherever it is under `dir`.
    fn big_written(dir: &Path) -> u64 {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|d| d.path())
            .map(|p| {
                if p.is_dir() {
                    big_written(&p)
                } else if p.ends_with("big") {
                    fs::metadata(&p).map_or(0, |m| m.len())
                } else {
                    0
                }
            })
            .sum()
    }

    /// A tar.zst of one file of `bytes` zeros, made without ever holding it: a zip bomb.
    fn bomb(path: &Path, bytes: u64) {
        let mut zstd = std::process::Command::new("zstd")
            .args(["-q", "-1", "-c"])
            .stdin(std::process::Stdio::piped())
            .stdout(fs::File::create(path).unwrap())
            .spawn()
            .unwrap();
        let mut input = zstd.stdin.take().unwrap();
        input
            .write_all(&tar_header("zeros", bytes, None, 0o644))
            .unwrap();
        let zeros = vec![0; 1 << 20];
        let mut left = bytes.div_ceil(512) * 512 + 1024;
        while left > 0 {
            let n = left.min(zeros.len() as u64);
            input.write_all(&zeros[..n as usize]).unwrap();
            left -= n;
        }
        drop(input);
        assert!(zstd.wait().unwrap().success());
    }

    /// Waits for the job, answering the question about unpacking far more with `keep_going`, and
    /// calling `asked` first. Fails on a clash. Gives back the job's end, and how often it asked.
    fn finish_asked(
        rx: &Receiver<Event>,
        mut asked: impl FnMut(&Expands),
        keep_going: bool,
    ) -> (Done, usize) {
        let (mut errors, mut times) = (Vec::new(), 0);
        loop {
            match rx
                .recv_timeout(Duration::from_secs(20))
                .expect("job should finish")
            {
                Event::Progress(_) => {}
                Event::Error { path, message, .. } => errors.push((path, message)),
                Event::Conflict(c) => panic!("unexpected conflict on {:?}", c.target),
                Event::Expands(q) => {
                    times += 1;
                    asked(&q);
                    let _ = q.reply.send(keep_going);
                }
                Event::Finished(outcome) => return (Done { outcome, errors }, times),
            }
        }
    }

    #[test]
    fn a_bomb_pauses_to_ask_once_and_keep_going_finishes() {
        let s = Scratch::new();
        let (mut e, rx) = engine_asking_early(&s);
        e.extractor = writing_tool(&s, 64, "0.01");
        let work = s.dir("work");
        let zip = s.file("work/bomb.zip", b"PK");
        e.start(Request::Extract {
            archives: vec![zip.clone()],
        });
        let (done, asked) = finish_asked(
            &rx,
            |q| {
                assert_eq!((q.archive.as_path(), q.size), (zip.as_path(), 2));
                assert!(q.written > 1 << 20, "{}", q.written);
                // Paused while it asks: nothing more is written.
                let before = big_written(&work);
                std::thread::sleep(Duration::from_millis(300));
                assert_eq!(
                    big_written(&work),
                    before,
                    "bsdtar kept writing while it asked"
                );
            },
            true,
        );
        assert_eq!(asked, 1, "asks once");
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert!(!done.outcome.cancelled);
        assert_eq!(
            fs::metadata(work.join("bomb/big")).unwrap().len(),
            64 << 16,
            "kept going to the end"
        );
    }

    #[test]
    fn keep_going_covers_the_jobs_other_archives() {
        let s = Scratch::new();
        let (mut e, rx) = engine_asking_early(&s);
        e.extractor = writing_tool(&s, 64, "0.01");
        let work = s.dir("work");
        let (one, two) = (s.file("work/one.zip", b"PK"), s.file("work/two.zip", b"PK"));
        e.start(Request::Extract {
            archives: vec![one, two],
        });
        let (done, asked) = finish_asked(&rx, |_| {}, true);
        assert_eq!(asked, 1, "asks once for the whole job");
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        for name in ["one", "two"] {
            assert_eq!(
                fs::metadata(work.join(name).join("big")).unwrap().len(),
                64 << 16,
                "{name} unpacked in full"
            );
        }
    }

    #[test]
    fn stopping_a_bomb_leaves_nothing_as_cancel_does() {
        let s = Scratch::new();
        let (e, rx) = engine_asking_early(&s);
        let work = s.dir("work");
        let tar = work.join("bomb.tar.zst");
        bomb(&tar, 2 << 30);
        assert!(fs::metadata(&tar).unwrap().len() < 1 << 20);
        e.start(Request::Extract {
            archives: vec![tar],
        });
        let (done, asked) = finish_asked(&rx, |_| {}, false);
        assert_eq!(asked, 1);
        assert!(done.outcome.cancelled, "Stop is Cancel");
        assert!(
            done.errors.is_empty(),
            "nothing to report: {:?}",
            done.errors
        );
        assert_eq!(names_in(&work), ["bomb.tar.zst"]);
    }

    #[test]
    fn cancel_while_it_asks_leaves_nothing() {
        let s = Scratch::new();
        let (e, rx) = engine_asking_early(&s);
        let work = s.dir("work");
        let tar = work.join("bomb.tar.zst");
        bomb(&tar, 2 << 30);
        let job = e.start(Request::Extract {
            archives: vec![tar],
        });
        let mut errors = Vec::new();
        let outcome = loop {
            match rx
                .recv_timeout(Duration::from_secs(20))
                .expect("job should finish")
            {
                // Never answered: the job's Cancel ends it, with bsdtar still paused.
                Event::Expands(q) => {
                    job.cancel();
                    std::mem::forget(q.reply);
                }
                Event::Error { path, message, .. } => errors.push((path, message)),
                Event::Finished(o) => break o,
                _ => {}
            }
        };
        assert!(outcome.cancelled);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(names_in(&work), ["bomb.tar.zst"]);
    }

    #[test]
    fn unpacking_less_than_the_limits_never_asks() {
        let s = Scratch::new();
        // 4 MiB from a 1 MiB archive is only 4 times its size.
        let (mut e, rx) = engine_asking_early(&s);
        e.extractor = writing_tool(&s, 64, "0.002");
        let big = s.file("work/big.zip", &vec![b'x'; 1 << 20]);
        e.start(Request::Extract {
            archives: vec![big],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        // From 2 bytes, but less than it waits for.
        let (mut e, rx) = engine(&s);
        e.extract_limits.ask_after = 16 << 20;
        e.extractor = writing_tool(&s, 64, "0.002");
        let small = s.file("work/small.zip", b"PK");
        e.start(Request::Extract {
            archives: vec![small],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(
            fs::metadata(s.path().join("work/small/big")).unwrap().len(),
            64 << 16
        );
    }

    /// What's free on the disk `dir` is on.
    fn free_space(dir: &Path) -> u64 {
        let s = rustix::fs::statvfs(dir).unwrap();
        s.f_bavail * s.f_frsize
    }

    #[test]
    fn extract_stops_before_the_disk_is_nearly_full_and_leaves_nothing() {
        let s = Scratch::new();
        let work = s.dir("work");
        let zip = s.file("work/a.zip", b"PK");
        // Already less free than it keeps: it doesn't start.
        let (mut e, rx) = engine(&s);
        e.extract_limits.keep_free = u64::MAX / 4;
        e.extractor = writing_tool(&s, 16, "0");
        e.start(Request::Extract {
            archives: vec![zip.clone()],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert!(
            done.errors[0].1.starts_with("Extracting keeps ")
                && done.errors[0].1.ends_with(
                    " free on this disk, and there's less than that, so nothing was extracted"
                ),
            "{:?}",
            done.errors
        );
        assert_eq!(names_in(&work), ["a.zip"]);
        // Room to start, but not for all it writes. Zeros on a disk that compresses, as btrfs
        // can, take little room, and btrfs counts them only later, so it's the 1 GiB bsdtar
        // writes that counts.
        let (mut e, rx) = engine(&s);
        e.extract_limits.keep_free = free_space(&work) - (32 << 20);
        e.extract_limits.keep_free_percent = 0;
        e.extractor = writing_tool(&s, 16384, "0");
        e.start(Request::Extract {
            archives: vec![zip],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert!(
            done.errors[0]
                .1
                .starts_with("Stopped: unpacking would leave less than ")
                && done.errors[0]
                    .1
                    .ends_with(" free on this disk, so nothing was extracted"),
            "{:?}",
            done.errors
        );
        assert!(!done.outcome.cancelled);
        assert_eq!(names_in(&work), ["a.zip"]);
    }

    #[test]
    fn extract_beyond_its_memory_says_so_and_leaves_nothing() {
        let s = Scratch::new();
        let work = s.dir("work");
        // 200 bytes, made with a 512 MiB dictionary, which xz needs to unpack it.
        let tar = s.file(
            "work/dict.tar.xz",
            include_bytes!("../tests/data/needs-512-mib.tar.xz"),
        );
        let (mut e, rx) = engine(&s);
        e.extract_limits.memory = 128 << 20;
        e.start(Request::Extract {
            archives: vec![tar.clone()],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(
            done.errors
                .iter()
                .map(|(_, m)| m.as_str())
                .collect::<Vec<_>>(),
            ["Unpacking it needs more than 134 MB of memory, so nothing was extracted"]
        );
        assert_eq!(names_in(&work), ["dict.tar.xz"]);
        // Within the 2 GiB it has by default.
        let (e, rx) = engine(&s);
        e.start(Request::Extract {
            archives: vec![tar],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(fs::read(work.join("dict/h.txt")).unwrap(), b"hello\n");
    }

    #[test]
    fn every_kind_extracts_within_the_limits() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("src/a.txt", b"one");
        let work = s.dir("work");
        let kinds = ["zip", "tar.gz", "tar.xz", "tar.zst", "7z", "tar.bz2"];
        let archives: Vec<PathBuf> = kinds
            .iter()
            .map(|k| work.join(format!("k-{}.{k}", k.replace('.', "-"))))
            .collect();
        for a in &archives {
            pack(&s.path().join("src"), a, &["a.txt"]);
        }
        e.start(Request::Extract {
            archives: archives.clone(),
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        for k in kinds {
            assert_eq!(
                fs::read(work.join(format!("k-{}/a.txt", k.replace('.', "-")))).unwrap(),
                b"one",
                "{k}"
            );
        }
    }

    /// What a zip holds, by name, sorted.
    fn zip_names(zip: &Path) -> Vec<String> {
        let out = std::process::Command::new("bsdtar")
            .env("LC_ALL", "C.UTF-8")
            .arg("-tf")
            .arg(zip)
            .output()
            .unwrap();
        assert!(out.status.success(), "{zip:?} isn't a zip bsdtar reads");
        let mut v: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        v.sort();
        v
    }

    fn zip_file(zip: &Path, name: &str) -> Vec<u8> {
        let out = std::process::Command::new("bsdtar")
            .env("LC_ALL", "C.UTF-8")
            .arg("-xOf")
            .arg(zip)
            .arg(name)
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    }

    #[test]
    fn compress_makes_a_zip_beside_one_item_and_undo_and_redo_work() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let report = s.file("work/report.pdf", b"%PDF one");
        e.start(Request::Compress {
            items: vec![report.clone()],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let work = s.path().join("work");
        let zip = work.join("report.zip");
        assert_eq!(done.outcome.created, vec![zip.clone()]);
        assert!(done.outcome.touched.contains(&work));
        assert_eq!(zip_names(&zip), ["report.pdf"]);
        assert_eq!(zip_file(&zip, "report.pdf"), b"%PDF one");
        assert!(report.exists(), "the item stays");
        no_partials(&work);

        e.start(Request::Undo(done.outcome.undo.unwrap()));
        let undone = finish(&rx, vec![]);
        assert!(!zip.exists());
        assert!(
            s.path().join("data/Trash/files/report.zip").exists(),
            "undo moves it to the Trash"
        );
        e.start(Request::Redo(undone.outcome.undo.unwrap()));
        finish(&rx, vec![]);
        assert_eq!(zip_names(&zip), ["report.pdf"]);
    }

    #[test]
    fn compress_of_a_folder_keeps_its_name_and_everything_in_it() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("work/photos.v2/a.jpg", b"a");
        s.file("work/photos.v2/sub/b.jpg", b"b");
        symlink("a.jpg", s.path().join("work/photos.v2/link")).unwrap();
        symlink("./a.jpg", s.path().join("work/photos.v2/dotlink")).unwrap();
        e.start(Request::Compress {
            items: vec![s.path().join("work/photos.v2")],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let zip = s.path().join("work/photos.v2.zip");
        assert_eq!(
            zip_names(&zip),
            [
                "photos.v2/",
                "photos.v2/a.jpg",
                "photos.v2/dotlink",
                "photos.v2/link",
                "photos.v2/sub/",
                "photos.v2/sub/b.jpg"
            ]
        );
        // Links go in as links, with their targets as they were.
        let out = s.dir("out");
        assert!(
            std::process::Command::new("bsdtar")
                .arg("-xf")
                .arg(&zip)
                .arg("-C")
                .arg(&out)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            fs::read_link(out.join("photos.v2/link")).unwrap(),
            Path::new("a.jpg")
        );
        assert_eq!(
            fs::read_link(out.join("photos.v2/dotlink")).unwrap(),
            Path::new("./a.jpg")
        );
    }

    #[test]
    fn compress_of_items_reached_through_a_link_finds_them_in_the_jail() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        // As Recent can give them: one item through a linked folder, one not.
        s.file("data/docs/a.txt", b"a");
        let home = s.dir("home");
        s.file("home/b.txt", b"b");
        symlink(s.path().join("data/docs"), home.join("Documents")).unwrap();
        e.start(Request::Compress {
            items: vec![home.join("Documents/a.txt"), home.join("b.txt")],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let zip = done.outcome.created.first().expect("a zip").clone();
        assert_eq!(
            zip_names(&zip),
            ["data/docs/a.txt", "home/b.txt"],
            "where they really are, from where they meet"
        );
    }

    #[test]
    fn a_link_inside_the_folder_is_followed_and_the_zip_stays_where_it_was_asked() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("proj/docs/a.txt", b"a");
        let b = s.file("proj/b.txt", b"b");
        // An absolute link, which the jail couldn't follow, as it sees the folder at another path.
        symlink(s.path().join("proj/docs"), s.path().join("proj/Documents")).unwrap();
        e.start(Request::Compress {
            items: vec![s.path().join("proj/Documents/a.txt"), b],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(done.outcome.created, vec![s.path().join("proj/proj.zip")]);
        assert_eq!(
            zip_names(&s.path().join("proj/proj.zip")),
            ["b.txt", "docs/a.txt"]
        );
        // The same file two ways goes in once.
        e.start(Request::Compress {
            items: vec![
                s.path().join("proj/Documents/a.txt"),
                s.path().join("proj/docs/a.txt"),
                s.path().join("proj/b.txt"),
            ],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(zip_names(&done.outcome.created[0]), ["b.txt", "docs/a.txt"]);
    }

    #[test]
    fn compress_works_through_a_folder_reached_by_a_link_and_pads_nothing() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        s.file("real/docs/a.txt", b"a");
        symlink(s.path().join("real/docs"), s.path().join("Documents")).unwrap();
        e.start(Request::Compress {
            items: vec![s.path().join("Documents/a.txt")],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let zip = s.path().join("Documents/a.zip");
        assert_eq!(
            done.outcome.created,
            vec![zip.clone()],
            "where it was reached, so the window on it selects it"
        );
        assert!(done.outcome.touched.contains(&s.path().join("Documents")));
        assert_eq!(zip_names(&zip), ["a.txt"]);
        // Written to stdout, bsdtar would pad the zip out to 10 KiB.
        assert!(
            fs::metadata(&zip).unwrap().len() < 1024,
            "{} bytes",
            fs::metadata(&zip).unwrap().len()
        );
    }

    #[test]
    fn a_zip_of_anything_private_is_private_too() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let open = s.file("work/open.txt", b"o");
        fs::set_permissions(&open, fs::Permissions::from_mode(0o644)).unwrap();
        let secret = s.file("work/inner/secret.txt", b"s");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        e.start(Request::Compress { items: vec![open] });
        finish(&rx, vec![]);
        let mode = |p: &str| fs::metadata(s.path().join(p)).unwrap().permissions().mode() & 0o777;
        assert_ne!(
            mode("work/open.zip") & 0o044,
            0,
            "readable as a new file is: {:o}",
            mode("work/open.zip")
        );
        e.start(Request::Compress {
            items: vec![s.path().join("work/inner")],
        });
        finish(&rx, vec![]);
        assert_eq!(mode("work/inner.zip"), 0o600, "a private file inside");
        // Items from different folders, as search results give, one behind a folder other users
        // can't enter.
        let a = s.file("proj/a/open.txt", b"a");
        let b = s.file("proj/shut/also-open.txt", b"b");
        for f in [&a, &b] {
            fs::set_permissions(f, fs::Permissions::from_mode(0o644)).unwrap();
        }
        fs::set_permissions(
            s.path().join("proj/shut"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        e.start(Request::Compress { items: vec![a, b] });
        finish(&rx, vec![]);
        assert_eq!(
            mode("proj/proj.zip"),
            0o600,
            "a folder on the way is private"
        );
        // A folder others can list but not enter keeps its files from them too.
        let c = s.file("listed/inner/c.txt", b"c");
        fs::set_permissions(&c, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(
            s.path().join("listed/inner"),
            fs::Permissions::from_mode(0o744),
        )
        .unwrap();
        e.start(Request::Compress {
            items: vec![s.path().join("listed/inner")],
        });
        finish(&rx, vec![]);
        assert_eq!(
            mode("listed/inner.zip"),
            0o600,
            "a folder others can't enter"
        );
    }

    #[test]
    fn compress_of_several_is_named_after_their_folder_and_numbered_when_taken() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = s.file("Downloads/a.txt", b"a");
        let b = s.file("Downloads/b.txt", b"b");
        s.file("Downloads/c.txt", b"not chosen");
        s.file("Downloads/Downloads.zip", b"already here");
        for expected in ["Downloads (2).zip", "Downloads (3).zip"] {
            e.start(Request::Compress {
                items: vec![a.clone(), b.clone()],
            });
            let done = finish(&rx, vec![]);
            assert!(done.errors.is_empty(), "{:?}", done.errors);
            let zip = s.path().join("Downloads").join(expected);
            assert_eq!(done.outcome.created, vec![zip.clone()]);
            assert_eq!(zip_names(&zip), ["a.txt", "b.txt"]);
        }
        assert_eq!(
            fs::read(s.path().join("Downloads/Downloads.zip")).unwrap(),
            b"already here"
        );
    }

    #[test]
    fn compress_keeps_names_that_could_read_as_options_or_arent_ascii() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let names = ["-C", "@list", "--help", "Ünïcödé ✓", "new\nline"];
        let mut items: Vec<PathBuf> = names
            .iter()
            .map(|n| s.file(&format!("work/{n}"), n.as_bytes()))
            .collect();
        // Zip names separate folders with `/`, and bsdtar writes a `\` as one too, as Windows
        // would read it. bsdtar still prints it escaped, which progress has to undo.
        items.push(s.file("work/back\\slash", b"b"));
        let job = e.start(Request::Compress { items });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let zip = s.path().join("work/work.zip");
        let out = s.dir("out");
        assert!(
            std::process::Command::new("bsdtar")
                .env("LC_ALL", "C.UTF-8")
                .arg("-xf")
                .arg(&zip)
                .arg("-C")
                .arg(&out)
                .status()
                .unwrap()
                .success()
        );
        let mut want: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        want.push("back".into());
        want.sort();
        assert_eq!(names_in(&out), want);
        for n in names {
            assert_eq!(fs::read(out.join(n)).unwrap(), n.as_bytes(), "{n:?}");
        }
        assert_eq!(fs::read(out.join("back/slash")).unwrap(), b"b");
        // Every entry was counted, and its bytes, those with escaped names too.
        let p = &job.progress;
        assert_eq!(
            p.done_items.load(Ordering::Relaxed),
            p.total_items.load(Ordering::Relaxed)
        );
        assert_eq!(
            p.done_bytes.load(Ordering::Relaxed),
            p.total_bytes.load(Ordering::Relaxed)
        );
        assert!(p.total_bytes.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn compress_of_items_from_different_folders_goes_where_they_meet() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let x = s.file("proj/a/x.txt", b"x");
        let y = s.file("proj/b/deep/y.txt", b"y");
        let b = s.path().join("proj/b");
        // y is inside b, so it goes in once, as part of b.
        e.start(Request::Compress {
            items: vec![x, y, b],
        });
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        let zip = s.path().join("proj/proj.zip");
        assert_eq!(done.outcome.created, vec![zip.clone()]);
        assert_eq!(
            zip_names(&zip),
            ["a/x.txt", "b/", "b/deep/", "b/deep/y.txt"]
        );
    }

    #[test]
    fn compress_of_something_it_cant_read_leaves_nothing() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let fine = s.file("work/fine.txt", b"fine");
        let locked = s.file("work/locked.txt", b"secret");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        e.start(Request::Compress {
            items: vec![fine, locked.clone()],
        });
        let done = finish(&rx, vec![]);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert_eq!(
            done.errors[0].1,
            "Gannet couldn't read “locked.txt”, so nothing was compressed"
        );
        assert!(done.outcome.created.is_empty() && done.outcome.undo.is_none());
        assert_eq!(names_in(&s.path().join("work")), ["fine.txt", "locked.txt"]);
    }

    #[test]
    fn compress_where_the_zip_cant_go_says_which_folder() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let a = s.file("shut/a.txt", b"a");
        let shut = s.path().join("shut");
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o555)).unwrap();
        e.start(Request::Compress { items: vec![a] });
        let done = finish(&rx, vec![]);
        fs::set_permissions(&shut, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert_eq!(
            done.errors[0].0,
            PathBuf::new(),
            "about the folder, not an item"
        );
        assert!(
            done.errors[0]
                .1
                .starts_with("Gannet couldn't make the ZIP in “shut”: "),
            "{:?}",
            done.errors
        );
        assert_eq!(names_in(&shut), ["a.txt"]);
    }

    #[test]
    fn compress_without_bsdtar_says_so() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.extractor = s.path().join("no-such-bsdtar").into_os_string();
        let a = s.file("work/a.txt", b"a");
        e.start(Request::Compress { items: vec![a] });
        let done = finish(&rx, vec![]);
        assert_eq!(
            done.errors[0].1,
            "Compressing needs bsdtar, from the libarchive package, which isn't installed"
        );
        assert_eq!(names_in(&s.path().join("work")), ["a.txt"]);
    }

    #[test]
    fn cancelling_a_compress_removes_the_half_made_zip() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        // A stand-in that writes some of the zip, then takes its time.
        let tool = s.file("slow-bsdtar", b"#!/bin/sh\nwhile [ \"$1\" != -f ]; do shift; done\necho PK-half > \"$2\"\nexec sleep 30\n");
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        e.extractor = tool.into_os_string();
        let a = s.file("work/a.txt", b"a");
        let job = e.start(Request::Compress { items: vec![a] });
        let work = s.path().join("work");
        let started = Instant::now();
        while !fs::read_dir(&work).unwrap().flatten().any(|d| {
            d.file_name()
                .to_string_lossy()
                .starts_with(".gannet-partial")
                && d.metadata().is_ok_and(|m| m.len() > 0)
        }) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the stand-in never started"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        job.cancel();
        let done = finish(&rx, vec![]);
        assert!(done.outcome.cancelled);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(names_in(&work), ["a.txt"]);
    }

    #[test]
    fn a_zip_is_named_after_what_it_holds() {
        let s = Scratch::new();
        let place = |items: &[&str]| {
            zip_place(&items.iter().map(|i| s.path().join(i)).collect::<Vec<_>>()).map(|p| {
                (
                    p.folder.strip_prefix(s.path()).unwrap().to_path_buf(),
                    String::from_utf8(p.stem).unwrap(),
                    p.names,
                )
            })
        };
        s.dir("d/folder.name");
        s.file("d/archive.tar.gz", b"");
        assert_eq!(
            place(&["d/report.pdf"]),
            Some(("d".into(), "report".into(), vec!["report.pdf".into()]))
        );
        assert_eq!(
            place(&["d/folder.name"]),
            Some(("d".into(), "folder.name".into(), vec!["folder.name".into()]))
        );
        assert_eq!(
            place(&["d/archive.tar.gz"]),
            Some((
                "d".into(),
                "archive.tar".into(),
                vec!["archive.tar.gz".into()]
            ))
        );
        assert_eq!(
            place(&["d/.bashrc"]),
            Some(("d".into(), ".bashrc".into(), vec![".bashrc".into()]))
        );
        assert_eq!(
            place(&["d/a", "d/b", "d/a"]),
            Some(("d".into(), "d".into(), vec!["a".into(), "b".into()]))
        );
        assert_eq!(
            place(&["d/x/1", "d/y/z/2"]),
            Some(("d".into(), "d".into(), vec!["x/1".into(), "y/z/2".into()]))
        );
        assert_eq!(
            place(&["d/x", "d/x/inside"]),
            Some(("d".into(), "x".into(), vec!["x".into()]))
        );
        // `a b` sorts after `a/in`, so the item inside `a` is still the one dropped.
        assert_eq!(
            place(&["d/a b", "d/a/in", "d/a"]),
            Some(("d".into(), "d".into(), vec!["a".into(), "a b".into()]))
        );
        assert_eq!(place(&[]), None);
        assert_eq!(zip_place(&[PathBuf::from("/")]), None);
        assert_eq!(
            zip_place(&[PathBuf::from("/a"), PathBuf::from("/b")]).map(|p| p.stem),
            Some(b"Archive".to_vec())
        );
    }

    #[test]
    fn cancelling_an_extract_removes_what_it_unpacked() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        // A stand-in that writes something, then takes its time.
        let tool = s.file("slow-bsdtar", b"#!/bin/sh\n[ \"$1\" = -t ] && exit 1\nwhile [ \"$1\" != -C ]; do shift; done\nmkdir -p \"$2/half\" && echo x > \"$2/half/file\"\nexec sleep 30\n");
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        e.extractor = tool.into_os_string();
        let zip = s.file("work/big.zip", b"PK");
        let job = e.start(Request::Extract {
            archives: vec![zip],
        });
        let work = s.path().join("work");
        let started = Instant::now();
        while !fs::read_dir(&work)
            .unwrap()
            .flatten()
            .any(|d| d.path().join("half/file").exists())
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the stand-in never started"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        job.cancel();
        let done = finish(&rx, vec![]);
        assert!(done.outcome.cancelled);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(names_in(&work), ["big.zip"]);
    }

    /// Each file in `dir` as name=contents, sorted.
    fn contents_in(dir: &Path) -> Vec<String> {
        names_in(dir)
            .into_iter()
            .map(|n| {
                format!(
                    "{n}={}",
                    fs::read_to_string(dir.join(&n)).unwrap_or_else(|_| "/".into())
                )
            })
            .collect()
    }

    fn renames(dir: &Path, pairs: &[(&str, &str)]) -> Request {
        Request::RenameMany {
            renames: pairs
                .iter()
                .map(|(from, to)| (dir.join(from), OsString::from(to)))
                .collect(),
        }
    }

    #[test]
    fn rename_many_swaps_loops_and_chains_and_one_undo_puts_every_name_back() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let w = s.dir("w");
        for n in ["a", "b", "c", "d", "e", "f", "g", "x", "same"] {
            fs::write(w.join(n), n).unwrap();
        }
        fs::create_dir(w.join("folder")).unwrap();
        let before = contents_in(&w);
        // a and b swap, c, d and e go round a loop, f moves along a chain onto g's name as g
        // leaves it, a folder is renamed, and `same` keeps its name.
        e.start(renames(
            &w,
            &[
                ("a", "b"),
                ("b", "a"),
                ("c", "d"),
                ("d", "e"),
                ("e", "c"),
                ("f", "g"),
                ("g", "h"),
                ("folder", "dir"),
                ("same", "same"),
            ],
        ));
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(
            contents_in(&w),
            [
                "a=b",
                "b=a",
                "c=e",
                "d=c",
                "dir=/",
                "e=d",
                "g=f",
                "h=g",
                "same=same",
                "x=x"
            ]
        );
        let mut created: Vec<_> = done
            .outcome
            .created
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        created.sort();
        assert_eq!(
            created,
            ["a", "b", "c", "d", "dir", "e", "g", "h"],
            "each renamed item, for selecting"
        );
        assert!(done.outcome.touched.contains(&w));
        let undone = reverse(&e, &rx, done.outcome.undo);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert_eq!(contents_in(&w), before, "one undo puts every name back");
        let redone = reverse(&e, &rx, undone.outcome.undo);
        assert!(redone.errors.is_empty(), "{:?}", redone.errors);
        assert_eq!(
            contents_in(&w),
            [
                "a=b",
                "b=a",
                "c=e",
                "d=c",
                "dir=/",
                "e=d",
                "g=f",
                "h=g",
                "same=same",
                "x=x"
            ]
        );
    }

    #[test]
    fn rename_many_changes_only_the_case_by_way_of_a_temporary_name() {
        // On a disk that ignores case, `a.jpg` already finds `a.JPG`, so going straight there
        // would be refused. This disk doesn't ignore case, but the same steps run.
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let w = s.dir("w");
        fs::write(w.join("a.JPG"), "a").unwrap();
        fs::write(w.join("b.JPG"), "b").unwrap();
        e.start(renames(&w, &[("a.JPG", "a.jpg"), ("b.JPG", "a.JPG")]));
        let done = finish(&rx, vec![]);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(contents_in(&w), ["a.JPG=b", "a.jpg=a"]);
        let undone = reverse(&e, &rx, done.outcome.undo);
        assert!(undone.errors.is_empty(), "{:?}", undone.errors);
        assert_eq!(contents_in(&w), ["a.JPG=a", "b.JPG=b"]);
    }

    #[test]
    fn rename_many_refuses_any_clash_before_renaming_anything() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let w = s.dir("w");
        for n in ["a", "b", "c", "taken"] {
            fs::write(w.join(n), n).unwrap();
        }
        // Another name for the same file is still another name.
        fs::hard_link(w.join("c"), w.join("c-link")).unwrap();
        let before = contents_in(&w);
        let cases: [(&[(&str, &str)], &str); 6] = [
            (
                &[("a", "x"), ("b", "taken")],
                "Something already has this name",
            ),
            (
                &[("c", "c-link"), ("b", "x")],
                "Something already has this name",
            ),
            (&[("a", "x"), ("b", "x")], "Two items would get this name"),
            // b keeps its name, so a can't have it.
            (&[("a", "b"), ("b", "b")], "Two items would get this name"),
            (&[("a", "x"), ("b", "y/z")], "can't contain"),
            (&[("a", "x"), ("gone", "y")], "isn't here any more"),
        ];
        for (pairs, why) in cases {
            e.start(renames(&w, pairs));
            let done = finish(&rx, vec![]);
            assert_eq!(done.errors.len(), 1, "{pairs:?}: {:?}", done.errors);
            assert!(
                done.errors[0].1.contains(why) && done.errors[0].1.contains("nothing was renamed"),
                "{pairs:?}: {:?}",
                done.errors
            );
            assert_eq!(done.outcome.undo, None);
            assert_eq!(contents_in(&w), before, "{pairs:?}");
        }
    }

    #[test]
    fn rename_many_puts_back_what_it_renamed_when_one_fails() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        // Items can be in different folders. The second folder can't be changed, so its swap
        // fails after the first folder's rename and swap have gone through.
        let (one, two) = (s.dir("one"), s.dir("two"));
        for n in ["a", "b", "c"] {
            fs::write(one.join(n), n).unwrap();
        }
        for n in ["c", "d"] {
            fs::write(two.join(n), n).unwrap();
        }
        fs::set_permissions(&two, fs::Permissions::from_mode(0o555)).unwrap();
        let pairs = [
            (&one, "a", "x"),
            (&one, "b", "c"),
            (&one, "c", "b"),
            (&two, "c", "d"),
            (&two, "d", "c"),
        ];
        e.start(Request::RenameMany {
            renames: pairs
                .iter()
                .map(|(d, from, to)| (d.join(from), OsString::from(to)))
                .collect(),
        });
        let done = finish(&rx, vec![]);
        fs::set_permissions(&two, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert_eq!(done.errors[0].0, two.join("c"));
        assert!(
            done.errors[0].1.ends_with(", so nothing was renamed"),
            "{:?}",
            done.errors
        );
        assert_eq!(
            contents_in(&one),
            ["a=a", "b=b", "c=c"],
            "the rename and the swap were put back"
        );
        assert_eq!(contents_in(&two), ["c=c", "d=d"]);
        assert_eq!(done.outcome.undo, None, "nothing is left to undo");
        assert!(done.outcome.created.is_empty());
    }

    fn errno(e: Errno) -> io::Error {
        io::Error::from_raw_os_error(e.raw_os_error())
    }

    #[test]
    fn each_kind_of_failure_has_plain_words() {
        let s = Scratch::new();
        let folder = s.dir("Backups");
        let item = folder.join("photo.jpg");
        let one = |e: Errno, side: Side| reason(&errno(e), &item, side).one;
        let many = |e: Errno, side: Side| reason(&errno(e), &item, side).many;
        let w = Side::Write(&folder);
        for full in [Errno::NOSPC, Errno::DQUOT] {
            let said = one(full, w);
            assert!(
                said.starts_with("There isn't enough space in “Backups”, which has ")
                    && said.ends_with(" free"),
                "{said}"
            );
        }
        assert_eq!(
            one(Errno::ACCESS, w),
            "You don't have permission to change “Backups”"
        );
        assert_eq!(
            one(Errno::PERM, w),
            "You don't have permission to change “Backups”"
        );
        assert_eq!(
            one(Errno::ACCESS, Side::Read),
            "You don't have permission to read it"
        );
        assert_eq!(
            many(Errno::PERM, Side::Read),
            "You don't have permission to read them"
        );
        assert_eq!(one(Errno::ROFS, w), "“Backups” is on a read-only drive");
        assert_eq!(
            one(Errno::NAMETOOLONG, w),
            "The name is too long for “Backups”"
        );
        assert_eq!(
            many(Errno::NAMETOOLONG, w),
            "The names are too long for “Backups”"
        );
        assert_eq!(
            one(Errno::IO, w),
            "The drive couldn't read or write it. It may be failing or have been unplugged"
        );
        assert_eq!(
            many(Errno::IO, Side::Read),
            "The drive couldn't read or write them. It may be failing or have been unplugged"
        );
        assert_eq!(one(Errno::NOENT, Side::Read), "It's no longer there");
        assert_eq!(many(Errno::NOENT, Side::Read), "They're no longer there");
        assert_eq!(
            one(Errno::NOENT, w),
            "“Backups” is no longer there",
            "the folder being written in went"
        );
        // Changing an item where it is names its folder.
        assert_eq!(
            one(Errno::ACCESS, Side::Change),
            "You don't have permission to change “Backups”"
        );
        assert_eq!(one(Errno::NOENT, Side::Change), "It's no longer there");
        // Anything else keeps the system's words.
        assert_eq!(one(Errno::BUSY, w), "Device or resource busy");
    }

    fn told_of(failures: &[(&str, Reason)]) -> Vec<Told> {
        let mut f = Failures::default();
        for (path, r) in failures {
            f.add(
                Path::new(path),
                Reason {
                    key: r.key.clone(),
                    one: r.one.clone(),
                    many: r.many.clone(),
                },
            );
        }
        f.told()
    }

    fn because(path: &str, e: Errno, side: Side) -> Reason {
        reason(&errno(e), Path::new(path), side)
    }

    #[test]
    fn one_failure_keeps_its_name_and_repeats_are_counted() {
        let one = told_of(&[("/x/a.txt", because("/x/a.txt", Errno::ACCESS, Side::Read))]);
        assert_eq!(
            one,
            [Told {
                path: "/x/a.txt".into(),
                message: "You don't have permission to read it".into(),
                paths: vec!["/x/a.txt".into()],
                count: 1
            }]
        );
        let names: Vec<String> = (0..12).map(|i| format!("/x/{i}.txt")).collect();
        let mut many: Vec<(&str, Reason)> = names
            .iter()
            .map(|n| (n.as_str(), because(n, Errno::ACCESS, Side::Read)))
            .collect();
        many.insert(
            3,
            (
                "/x/gone.txt",
                because("/x/gone.txt", Errno::NOENT, Side::Read),
            ),
        );
        let told = told_of(&many);
        assert_eq!(told.len(), 2, "a group is told where its first failure was");
        assert_eq!(
            (
                told[0].path.as_os_str(),
                told[0].message.as_str(),
                told[0].count
            ),
            (
                "".as_ref(),
                "12 files: You don't have permission to read them",
                12
            )
        );
        // Only the first few names are kept, however many failed.
        assert_eq!(
            told[0].paths,
            names[..NAMED].iter().map(PathBuf::from).collect::<Vec<_>>()
        );
        assert_eq!(
            (told[1].path.as_os_str(), told[1].message.as_str()),
            ("/x/gone.txt".as_ref(), "It's no longer there")
        );
        let same = Reason::same("Special files like sockets and devices aren't copied".into());
        assert_eq!(
            told_of(&[("/x/0", Reason::same(same.one.clone())), ("/x/1", same)])[0].message,
            "2 files: Special files like sockets and devices aren't copied"
        );
        assert_eq!(thousands(20000), "20,000");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn a_hundred_thousand_failures_keep_five_names() {
        let mut f = Failures::default();
        for i in 0..100_000 {
            f.add(Path::new(&format!("/x/{i}")), Reason::same("x".into()));
        }
        assert_eq!(f.groups.len(), 1);
        assert_eq!(f.groups[0].paths.len(), NAMED);
        assert_eq!(f.told()[0].message, "100,000 files: x");
    }

    #[test]
    fn no_space_in_two_folders_with_one_name_is_told_apart() {
        let s = Scratch::new();
        let (a, b) = (s.dir("a/Backups"), s.dir("b/Backups"));
        let ra = reason(&errno(Errno::NOSPC), &a.join("f"), Side::Write(&a));
        let rb = reason(&errno(Errno::NOSPC), &b.join("f"), Side::Write(&b));
        assert_ne!(ra.key, rb.key);
        assert!(
            ra.one.starts_with("There isn't enough space in “Backups”"),
            "{}",
            ra.one
        );
    }

    #[test]
    fn a_folder_among_the_failures_counts_them_as_items() {
        let s = Scratch::new();
        let d = s.dir("d");
        let f = s.file("f", b"");
        let mut all = Failures::default();
        all.add(&d, Reason::same("x".into()));
        all.add(&f, Reason::same("x".into()));
        assert_eq!(all.told()[0].message, "2 items: x");
    }

    #[test]
    fn a_job_with_many_unreadable_files_tells_them_once() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        for i in 0..5 {
            let f = s.file(&format!("src/locked{i}"), b"x");
            fs::set_permissions(&f, fs::Permissions::from_mode(0o000)).unwrap();
        }
        s.file("src/fine", b"y");
        e.start(Request::Copy {
            sources: vec![s.path().join("src")],
            dest: s.dir("dest"),
        });
        let done = finish(&rx, vec![]);
        for i in 0..5 {
            fs::set_permissions(
                s.path().join(format!("src/locked{i}")),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        assert_eq!(
            done.errors,
            [(
                PathBuf::new(),
                "5 files: You don't have permission to read them".to_string()
            )]
        );
        assert_eq!(done.outcome.errors, 5);
        assert!(s.path().join("dest/src/fine").exists());
    }

    /// A tiny disk of its own, 4 MiB, that scripts/sandbox-run.sh mounts for this test alone.
    fn small_disk(name: &str) -> PathBuf {
        let d = Path::new("/run/gannet-small").join(name);
        assert!(fs::metadata(&d).is_ok(), "run tests with scripts/test.sh");
        d
    }

    /// `n` files of 1 MiB in `dir`, more than a small disk holds.
    fn megabytes(s: &Scratch, dir: &str, n: usize) {
        for i in 0..n {
            s.file(&format!("{dir}/part{i}.bin"), &patterned(1 << 20));
        }
    }

    fn contents(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_copy_that_wont_fit_doesnt_start() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        megabytes(&s, "Big Folder", 6);
        let disk = small_disk("refuse");
        e.start(Request::Copy {
            sources: vec![s.path().join("Big Folder")],
            dest: disk.clone(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        let (path, said) = &done.errors[0];
        assert_eq!(path, Path::new(""));
        assert!(
            said.starts_with("“Big Folder” needs 6.3 MB, but “refuse” only has ")
                && said.ends_with(" free"),
            "{said}"
        );
        assert!(contents(&disk).is_empty(), "nothing was started");
        assert_eq!(done.outcome.undo, None);
    }

    /// An engine whose extracts keep `keep` bytes free, rather than at least a GiB.
    fn engine_keeping(s: &Scratch, keep: u64) -> (Engine, Receiver<Event>) {
        let (mut e, rx) = engine(s);
        e.extract_limits.keep_free = keep;
        e.extract_limits.keep_free_percent = 0;
        (e, rx)
    }

    #[test]
    fn an_archive_whose_index_says_it_wont_fit_is_refused_at_once() {
        let s = Scratch::new();
        let disk = small_disk("unzip");
        let src = s.path().join("src");
        for (name, size) in [("zeros", 8 << 20), ("three", 3 << 20), ("one", 1 << 20)] {
            s.file(&format!("src/{name}"), &vec![0; size]);
            pack(&src, &disk.join(format!("{name}.zip")), &[name]);
        }
        let said = |keep: u64, zip: &str| {
            let (e, rx) = engine_keeping(&s, keep);
            let started = Instant::now();
            e.start(Request::Extract {
                archives: vec![disk.join(zip)],
            });
            let done = finish(&rx, vec![]);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "took {:?}",
                started.elapsed()
            );
            done.errors
        };
        let errors = said(0, "zeros.zip");
        assert_eq!(errors.len(), 1, "{errors:?}");
        let (path, said_) = &errors[0];
        assert_eq!(path, Path::new(""));
        assert!(
            said_.starts_with("Extracting “zeros.zip” needs 8.4 MB, but “unzip” only has ")
                && said_.ends_with(" free"),
            "{said_}"
        );
        // It would fit, but not with what's kept free, so that's said too.
        let errors = said(1 << 20, "three.zip");
        assert!(errors.len() == 1 && errors[0].1.starts_with("Extracting “three.zip” needs 3.1 MB plus 1.0 MB kept free, but “unzip” only has "), "{errors:?}");
        assert_eq!(
            contents(&disk),
            ["one.zip", "three.zip", "zeros.zip"],
            "nothing was started"
        );
        // One that fits extracts as ever.
        assert!(said(1 << 20, "one.zip").is_empty());
        assert_eq!(fs::metadata(disk.join("one/one")).unwrap().len(), 1 << 20);
    }

    #[test]
    fn an_archive_whose_index_lies_is_still_stopped_as_it_unpacks() {
        let s = Scratch::new();
        let disk = small_disk("unziplie");
        let (mut e, rx) = engine_keeping(&s, 1 << 20);
        // It says it holds 1 KiB, then writes 8 MiB.
        e.extractor = writing_tool_listing(&s, 128, "0.01", Some(1024));
        let zip = disk.join("small.zip");
        fs::write(&zip, b"PK").unwrap();
        e.start(Request::Extract {
            archives: vec![zip],
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
        assert!(
            done.errors[0]
                .1
                .starts_with("Stopped: unpacking would leave less than 1.0 MB free"),
            "{:?}",
            done.errors
        );
        assert_eq!(contents(&disk), ["small.zip"]);
    }

    #[test]
    fn a_copy_that_fills_its_disk_partway_is_taken_away() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.skip_space_check = true;
        megabytes(&s, "Big Folder/inner", 6);
        let disk = small_disk("fill");
        let job = e.start(Request::Copy {
            sources: vec![s.path().join("Big Folder")],
            dest: disk.clone(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors, [(PathBuf::new(), "Couldn't copy “Big Folder”: there isn't enough space in “fill”. Nothing was copied".to_string())]);
        assert!(contents(&disk).is_empty(), "{:?}", contents(&disk));
        assert_eq!(done.outcome.undo, None);
        assert!(done.outcome.created.is_empty());
        assert!(
            job.progress.done_bytes.load(Ordering::Relaxed) > 0,
            "it did start"
        );
    }

    #[test]
    fn a_full_merge_takes_away_only_what_it_added() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.skip_space_check = true;
        let disk = small_disk("merge");
        let top = disk.clone();
        // Replace sends what it replaces to that disk's own Trash.
        e.trash.mount_of = Arc::new(move |p| p.starts_with(&top).then(|| top.clone()));
        fs::create_dir_all(disk.join("data/kept")).unwrap();
        fs::write(disk.join("data/old.txt"), b"was here").unwrap();
        fs::write(disk.join("data/kept/inside"), b"also here").unwrap();
        fs::write(disk.join("data/a.bin"), b"old a").unwrap();
        s.file("data/a.bin", b"new a");
        megabytes(&s, "data", 3);
        megabytes(&s, "data/kept", 1);
        megabytes(&s, "data/new folder", 2);
        e.start(Request::Copy {
            sources: vec![s.path().join("data")],
            dest: disk.clone(),
        });
        // Replace merges the folders, and applies to the files as well. Which clashes come up
        // before the disk fills depends on the order the folder lists its names in, so every
        // one is answered, however many there are.
        let done = finish_replacing(&rx);
        assert_eq!(
            done.errors,
            [(
                PathBuf::new(),
                "Couldn't copy “data”: there isn't enough space in “merge”. Nothing was copied"
                    .to_string()
            )]
        );
        assert_eq!(contents(&disk.join("data")), ["a.bin", "kept", "old.txt"]);
        assert_eq!(contents(&disk.join("data/kept")), ["inside"]);
        assert_eq!(fs::read(disk.join("data/old.txt")).unwrap(), b"was here");
        assert_eq!(
            fs::read(disk.join("data/a.bin")).unwrap(),
            b"old a",
            "what a Replace sent to the Trash is back"
        );
        no_partials(&disk);
    }

    #[test]
    fn a_move_to_a_disk_that_fills_leaves_the_originals() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.skip_space_check = true;
        megabytes(&s, "src/Life/maps", 3);
        megabytes(&s, "src/Life", 3);
        s.file("src/notes.txt", b"small");
        let before = contents(&s.path().join("src/Life"));
        let disk = small_disk("move");
        e.start(Request::Move {
            sources: vec![s.path().join("src/notes.txt"), s.path().join("src/Life")],
            dest: disk.clone(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(
            done.errors,
            [(
                PathBuf::new(),
                "Couldn't move 2 items: there isn't enough space in “move”. Nothing was moved"
                    .to_string()
            )]
        );
        assert!(contents(&disk).is_empty(), "{:?}", contents(&disk));
        assert_eq!(contents(&s.path().join("src/Life")), before);
        assert_eq!(contents(&s.path().join("src/Life/maps")).len(), 3);
        assert_eq!(
            fs::read(s.path().join("src/notes.txt")).unwrap(),
            b"small",
            "moved first, and still kept"
        );
        assert_eq!(done.outcome.undo, None);
    }

    #[test]
    fn a_move_across_disks_keeps_a_file_changed_while_it_was_copied() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.force_exdev = true;
        // Two chunks, with a pause between them.
        e.slow_copy = Some(Duration::from_millis(500));
        let f = s.file("src/d/a", &patterned(CHUNK_FOR_TESTS));
        let d = s.dir("dest");
        e.start(Request::Move {
            sources: vec![s.path().join("src/d")],
            dest: d.clone(),
        });
        std::thread::sleep(Duration::from_millis(150));
        fs::OpenOptions::new()
            .append(true)
            .open(&f)
            .unwrap()
            .write_all(b"more")
            .unwrap();
        let done = finish(&rx, vec![]);
        assert_eq!(
            done.errors,
            [(
                f.clone(),
                "This changed while it was being moved, so the original was kept as well"
                    .to_string()
            )]
        );
        assert_eq!(fs::read(&f).unwrap().len(), CHUNK_FOR_TESTS + 4);
        assert_eq!(done.outcome.undo, None);
    }

    #[test]
    fn a_name_already_there_skips_the_check_and_a_full_disk_still_takes_it_back() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        megabytes(&s, "Big Folder", 6);
        let disk = small_disk("named");
        fs::create_dir(disk.join("Big Folder")).unwrap();
        fs::write(disk.join("Big Folder/mine.txt"), b"mine").unwrap();
        e.start(Request::Copy {
            sources: vec![s.path().join("Big Folder")],
            dest: disk.clone(),
        });
        // Merged, so the check can't tell what it will take, and the copy starts.
        let done = finish(&rx, vec![answer(Choice::Replace)]);
        assert_eq!(done.errors, [(PathBuf::new(), "Couldn't copy “Big Folder”: there isn't enough space in “named”. Nothing was copied".to_string())]);
        assert_eq!(contents(&disk.join("Big Folder")), ["mine.txt"]);
    }

    #[test]
    fn a_sparse_file_counts_only_what_it_holds() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        // 8 MiB long, nothing written: the check lets it start, and the copy writes the zeros.
        let f = s.path().join("sparse.img");
        File::create(&f).unwrap().set_len(8 << 20).unwrap();
        let disk = small_disk("sparse");
        e.start(Request::Copy {
            sources: vec![f],
            dest: disk.clone(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors, [(PathBuf::new(), "Couldn't copy “sparse.img”: there isn't enough space in “sparse”. Nothing was copied".to_string())]);
        assert!(contents(&disk).is_empty());
    }

    /// A bind mount shows the same device at another path, as a folder on one disk does, and
    /// what's on one device isn't measured: it fills as it goes, and is taken back.
    #[test]
    fn a_copy_within_one_device_isnt_checked() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        let disk = small_disk("one");
        fs::create_dir(disk.join("src")).unwrap();
        for i in 0..3 {
            fs::write(disk.join(format!("src/part{i}.bin")), patterned(1 << 20)).unwrap();
        }
        let other = disk.join("other");
        fs::create_dir(&other).unwrap();
        e.start(Request::Copy {
            sources: vec![disk.join("src")],
            dest: other.clone(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(
            done.errors,
            [(
                PathBuf::new(),
                "Couldn't copy “src”: there isn't enough space in “other”. Nothing was copied"
                    .to_string()
            )]
        );
        assert!(contents(&other).is_empty());
        assert_eq!(contents(&disk.join("src")).len(), 3);
    }

    #[test]
    fn a_move_that_fills_says_what_was_renamed_on_the_same_drive() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.skip_space_check = true;
        let disk = small_disk("mixed");
        fs::write(disk.join("here.txt"), b"same drive").unwrap();
        let dest = disk.join("dest");
        fs::create_dir(&dest).unwrap();
        megabytes(&s, "Big", 6);
        e.start(Request::Move {
            sources: vec![disk.join("here.txt"), s.path().join("Big")],
            dest: dest.clone(),
        });
        let done = finish(&rx, vec![]);
        assert_eq!(done.errors, [(PathBuf::new(), "Couldn't move 2 items: there isn't enough space in “dest”. 1 on the same drive was moved, and the rest were left where they were".to_string())]);
        assert_eq!(contents(&dest), ["here.txt"]);
        assert_eq!(contents(&s.path().join("Big")).len(), 6);
        let Some(Undo(steps)) = &done.outcome.undo else {
            panic!("the rename can be undone")
        };
        assert!(matches!(&steps[..], [Step::Moved { .. }]), "{steps:?}");
    }

    #[test]
    fn stopping_a_move_across_disks_takes_it_back() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.force_exdev = true;
        // Each file copies in two chunks with a pause between, so the stop lands partway.
        e.slow_copy = Some(Duration::from_millis(20));
        let sources: Vec<PathBuf> = (0..50)
            .map(|i| {
                let f = s.path().join(format!("src/f{i:02}"));
                fs::create_dir_all(f.parent().unwrap()).unwrap();
                File::create(&f)
                    .unwrap()
                    .set_len(CHUNK_FOR_TESTS as u64)
                    .unwrap();
                f
            })
            .collect();
        let d = s.dir("dest");
        let job = e.start(Request::Move {
            sources: sources.clone(),
            dest: d.clone(),
        });
        let started = Instant::now();
        while job.progress.done_items.load(Ordering::Relaxed) < 30 {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the move never got to 30"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        job.cancel();
        let done = finish(&rx, vec![]);
        assert!(done.outcome.cancelled);
        assert!(done.errors.is_empty(), "{:?}", done.errors);
        assert_eq!(
            done.outcome.stopped.as_deref(),
            Some("Stopped moving 50 items. Nothing was moved")
        );
        assert!(
            sources.iter().all(|f| f.exists()),
            "every original is there"
        );
        assert!(
            contents(&d).is_empty(),
            "no copy is left: {:?}",
            contents(&d)
        );
        assert_eq!(done.outcome.undo, None);
    }

    #[test]
    fn a_source_that_cant_be_checked_after_its_copy_stays() {
        let s = Scratch::new();
        let (mut e, rx) = engine(&s);
        e.force_exdev = true;
        e.slow_copy = Some(Duration::from_millis(500));
        let f = s.file("src/d/a", &patterned(CHUNK_FOR_TESTS));
        let d = s.dir("dest");
        e.start(Request::Move {
            sources: vec![s.path().join("src/d")],
            dest: d.clone(),
        });
        std::thread::sleep(Duration::from_millis(150));
        // Its folder can't be searched any more, so whether it's still the file copied can't be told.
        fs::set_permissions(s.path().join("src/d"), fs::Permissions::from_mode(0o600)).unwrap();
        let done = finish(&rx, vec![]);
        fs::set_permissions(s.path().join("src/d"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            done.errors,
            [(
                f.clone(),
                "You don't have permission to read it".to_string()
            )]
        );
        assert_eq!(fs::read(&f).unwrap().len(), CHUNK_FOR_TESTS);
        assert_eq!(
            done.outcome.undo, None,
            "not moved, as the original is still there"
        );
    }

    #[test]
    fn a_file_on_a_share_is_known_by_its_size_and_times_not_its_inode() {
        let reference = 1_000_000;
        let was = Seen {
            ino: 10,
            len: 5,
            mtime: (900_000, 7),
            ctime: (900_000, 9),
        };
        let same = |now: Seen, care| was.unchanged(&now, care, reference);
        let renumbered = Seen { ino: 99, ..was };
        assert!(
            !same(renumbered, Care::Strict),
            "on a local disk a new inode is another file"
        );
        assert!(!same(renumbered, Care::Coarse));
        assert!(
            same(renumbered, Care::Loose),
            "on a share the number can change by itself"
        );
        assert!(!same(
            Seen {
                len: 6,
                ..renumbered
            },
            Care::Loose
        ));
        assert!(!same(
            Seen {
                mtime: (900_001, 7),
                ..was
            },
            Care::Loose
        ));
        // A rewrite of the same size that kept the time shows in the change time.
        assert!(!same(
            Seen {
                ctime: (900_050, 0),
                ..renumbered
            },
            Care::Loose
        ));
        assert!(!same(
            Seen {
                ctime: (900_050, 0),
                ..was
            },
            Care::Coarse
        ));
        assert!(
            same(
                Seen {
                    ctime: (900_050, 0),
                    ..was
                },
                Care::Strict
            ),
            "fine times need no change time"
        );
        // Where the filesystem doesn't keep a change time, it isn't compared.
        assert!(
            Seen {
                ctime: (0, 0),
                ..was
            }
            .unchanged(
                &Seen {
                    ctime: (5, 0),
                    ..renumbered
                },
                Care::Loose,
                reference
            )
        );
    }

    #[test]
    fn a_file_with_a_time_near_the_copy_is_kept_where_times_are_coarse_or_from_a_server() {
        let reference = 1_000_000;
        // Within 10 s either side of the reference, or after it, as a server running ahead stamps.
        for t in [
            reference - 10,
            reference - 3,
            reference,
            reference + 3,
            reference + 10,
            reference + 3600,
        ] {
            let w = Seen {
                ino: 1,
                len: 5,
                mtime: (t, 0),
                ctime: (t, 0),
            };
            assert!(!w.unchanged(&w, Care::Loose, reference), "{t}");
            assert!(!w.unchanged(&w, Care::Coarse, reference), "{t}");
            assert!(
                w.unchanged(&w, Care::Strict, reference),
                "a disk with fine times needs no window: {t}"
            );
        }
        let old = Seen {
            ino: 1,
            len: 5,
            mtime: (reference - 11, 0),
            ctime: (reference - 11, 0),
        };
        assert!(old.unchanged(&old, Care::Loose, reference));
        assert!(old.unchanged(&old, Care::Coarse, reference));
    }

    #[test]
    fn the_reference_is_the_look_before_the_copy_or_the_job_start_if_earlier() {
        let t = |secs| std::time::UNIX_EPOCH + Duration::from_secs(secs);
        assert_eq!(
            reference_time(t(1_000_100), t(1_000_000)),
            1_000_000,
            "the job started first"
        );
        assert_eq!(
            reference_time(t(999_000), t(1_000_000)),
            999_000,
            "the clock went back since the start"
        );
        // A file changed just after its look, but stamped before the copy ended, is still kept.
        let looked: i64 = 1_000_100;
        let r = reference_time(t(looked as u64), t(1_000_090));
        let w = Seen {
            ino: 1,
            len: 5,
            mtime: (looked + 1, 0),
            ctime: (looked + 1, 0),
        };
        assert!(!w.unchanged(&w, Care::Loose, r));
    }

    #[test]
    fn only_shares_that_renumber_inodes_are_loose() {
        let m = |point: &str, fs_type: &str| crate::mounts::Mount {
            point: point.into(),
            fs_type: fs_type.into(),
            source: String::new(),
        };
        let all = [
            m("/", "ext4"),
            m("/mnt/nas", "cifs"),
            m("/mnt/smb", "smb3"),
            m("/srv", "nfs4"),
            m("/home/me/remote", "fuse.sshfs"),
            m("/run/user/1000/gvfs", "fuse.gvfsd-fuse"),
            m("/mnt/vm", "9p"),
            m("/run/media/me/USB", "fuseblk"),
            m("/mnt/exfat", "fuse.exfat"),
            m("/home/me/vault", "fuse.gocryptfs"),
        ];
        for loose in [
            "/mnt/nas/a",
            "/mnt/smb/a",
            "/srv/d",
            "/home/me/remote/b",
            "/run/user/1000/gvfs/x",
            "/mnt/vm/y",
        ] {
            assert_eq!(care_in(&all, Path::new(loose)), Care::Loose, "{loose}");
        }
        for stable in [
            "/home/me/e",
            "/run/media/me/USB/c",
            "/mnt/exfat/f",
            "/home/me/vault/g",
        ] {
            assert_eq!(care_in(&all, Path::new(stable)), Care::Strict, "{stable}");
        }
        let coarse = [
            m("/", "ext4"),
            m("/a", "vfat"),
            m("/b", "exfat"),
            m("/c", "msdos"),
            m("/d", "ext3"),
        ];
        for c in ["/a/x", "/b/x", "/c/x", "/d/x"] {
            assert_eq!(care_in(&coarse, Path::new(c)), Care::Coarse, "{c}");
        }
    }

    #[test]
    fn stopping_a_merge_on_one_disk_keeps_what_it_renamed() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        // Each folder holds one thing, and the sources go in the order given, so the questions
        // come in this order on any disk: d, d/sub, then e, where the move is stopped.
        s.file("src/d/sub/b", b"b");
        s.file("src/e", b"new e");
        s.file("dest/d/sub/old", b"old");
        s.file("dest/e", b"old e");
        e.start(Request::Move {
            sources: vec![s.path().join("src/d"), s.path().join("src/e")],
            dest: s.path().join("dest"),
        });
        let done = finish(
            &rx,
            vec![
                answer(Choice::Replace),
                answer(Choice::Replace),
                answer(Choice::Cancel),
            ],
        );
        assert!(done.outcome.cancelled);
        assert_eq!(
            done.outcome.stopped, None,
            "something was moved, so it isn't \"Nothing was moved\""
        );
        assert_eq!(fs::read(s.path().join("dest/d/sub/b")).unwrap(), b"b");
        assert_eq!(fs::read(s.path().join("dest/d/sub/old")).unwrap(), b"old");
        assert!(
            !s.path().join("src/d").exists(),
            "the folders it emptied went"
        );
        assert_eq!(fs::read(s.path().join("src/e")).unwrap(), b"new e");
        assert_eq!(fs::read(s.path().join("dest/e")).unwrap(), b"old e");
        assert_eq!(
            done.outcome.created,
            [s.path().join("dest/d")],
            "the folder merged into is selected"
        );
    }

    #[test]
    fn a_move_doesnt_count_a_disk_mounted_inside_it() {
        let s = Scratch::new();
        let (e, rx) = engine(&s);
        // scripts/sandbox-run.sh mounts an 8 MiB disk at tree/mnt, inside a 4 MiB one.
        let tree = Path::new("/run/gannet-small/nest/tree");
        fs::write(tree.join("a.bin"), patterned(1 << 20)).unwrap();
        fs::write(tree.join("mnt/big.bin"), patterned(5 << 20)).unwrap();
        let dest = small_disk("nestdest");
        e.start(Request::Move {
            sources: vec![tree.to_path_buf()],
            dest: dest.clone(),
        });
        let done = finish(&rx, vec![]);
        // Counting the 5 MiB on the other disk would refuse it; that disk stays where it is.
        assert_eq!(
            done.errors,
            [(
                tree.join("mnt"),
                "This is a mount point, so it was left where it is".to_string()
            )]
        );
        assert_eq!(fs::read(dest.join("tree/a.bin")).unwrap().len(), 1 << 20);
        assert_eq!(
            fs::metadata(tree.join("mnt/big.bin")).unwrap().len(),
            5 << 20
        );
    }

    const CHUNK_FOR_TESTS: usize = 8 * 1024 * 1024 + 1;
}
