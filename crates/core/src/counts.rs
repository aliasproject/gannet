//! How many items a folder holds, for a folder's Size cell, and the watches that keep those
//! counts up to date.
//!
//! A count is one listing of the folder, stopped at `CAP`, so a huge folder costs no more than
//! a small one. Counting happens only for rows on screen, on the listing's stat thread, and
//! never on network places, where each count would be a round trip. Each folder counted is
//! watched, in one inotify set the window polls, so a change in it counts it again; nothing is
//! read while nothing changes.

use std::collections::HashMap;
use std::ffi::{CStr, OsStr, OsString};
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use rustix::fs::{Mode, OFlags, RawDir};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

use crate::mounts::Mount;

/// Past this many, a folder says "10,000+ items", and counting it stops.
pub const CAP: u32 = 10_000;

/// How many items a folder holds, each capped at `CAP + 1`: all of them, and those that
/// aren't hidden.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Count {
    pub all: u32,
    pub shown: u32,
}

impl Count {
    /// The count the list shows, by the show-hidden setting.
    pub fn items(self, show_hidden: bool) -> u32 {
        if show_hidden { self.all } else { self.shown }
    }
}

/// The most entries a count reads. A folder of this many hidden ones isn't read to the end:
/// it says "10,000+ items" either way.
pub const READ_CEILING: u32 = 100_000;

/// What `count_in` did with an open folder.
pub enum Opened {
    /// Counted it.
    Counted(Count),
    /// Didn't read it, as `opened` said the count it had was still right.
    Kept,
}

/// What a folder was when it was counted: its inode and modified time, which change with any
/// entry added, removed or renamed in it. A folder whose stamp is the same needn't be read again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub ino: u64,
    pub sec: i64,
    pub nsec: u32,
}

impl Stamp {
    pub fn of(fd: BorrowedFd<'_>) -> Option<Self> {
        let st = rustix::fs::fstat(fd).ok()?;
        Some(Self { ino: st.st_ino as u64, sec: st.st_mtime as i64, nsec: st.st_mtime_nsec as u32 })
    }
}

/// Counts the folder `name` in `dir`, with `buf` to read into. The folder is opened first and
/// handed to `opened`, to be watched before it's read, so a change during the count isn't
/// missed; it returns false when the folder needn't be read after all. Reading stops once more
/// than `CAP` items that aren't hidden are found, or `READ_CEILING` entries are read.
pub fn count_in(dir: BorrowedFd<'_>, name: &CStr, buf: &mut [MaybeUninit<u8>], opened: impl FnOnce(BorrowedFd<'_>) -> bool) -> Option<Opened> {
    // O_NONBLOCK and O_DIRECTORY: anything that isn't a folder fails at once, and nothing hangs
    // opening it. NOFOLLOW isn't set, as a link to a folder is counted as the folder.
    let fd = rustix::fs::openat(dir, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()).ok()?;
    if !opened(fd.as_fd()) {
        return Some(Opened::Kept);
    }
    count_open(&fd, buf, READ_CEILING).map(Opened::Counted)
}

fn count_open(fd: &OwnedFd, buf: &mut [MaybeUninit<u8>], ceiling: u32) -> Option<Count> {
    let mut c = Count { all: 0, shown: 0 };
    let mut read = 0;
    let mut iter = RawDir::new(fd, buf);
    while let Some(e) = iter.next() {
        let e = e.ok()?;
        let n = e.file_name().to_bytes();
        if n == b"." || n == b".." {
            continue;
        }
        read += 1;
        c.all = c.all.saturating_add(1);
        if n.first() != Some(&b'.') {
            c.shown += 1;
            if c.shown > CAP {
                break;
            }
        }
        // So many hidden entries that what shows can't be told without reading on: over the
        // cap, as far as the count goes.
        if read >= ceiling {
            return Some(Count { all: CAP + 1, shown: CAP + 1 });
        }
    }
    c.all = c.all.min(CAP + 1);
    Some(c)
}

/// Whether folders on this kind of filesystem go uncounted: network shares, where each count
/// is a round trip, and anything through FUSE but a local disk's (`fuseblk`, as ntfs-3g is),
/// as GVfs, sshfs and rclone are all FUSE. An automount point that isn't mounted yet is
/// `autofs`, and counting it would mount it.
pub fn uncounted(fs_type: &str) -> bool {
    fs_type == "autofs" || (crate::mounts::inodes_may_change(fs_type) && fs_type != "fuseblk")
}

/// Where a folder's rows may be counted: the folder's real path and what's mounted, read once
/// for each listing from the kernel's memory, which touches no disk.
pub struct Policy {
    /// `None` when the folder itself is on a network place: nothing in it is counted.
    real: Option<PathBuf>,
    mounts: Vec<Mount>,
}

impl Policy {
    pub fn new(real: Option<PathBuf>, mounts: Vec<Mount>) -> Self {
        let real = real.filter(|r| fs_type_of(&mounts, r).is_none_or(|t| !uncounted(t)));
        Self { real, mounts }
    }

    /// Whether a row may be counted: not a network place mounted there, nor one a link leads
    /// into, through any number of links. A link is followed a step at a time, by reading it, and
    /// each path on the way is checked against the mount table before anything is looked up in
    /// it, so nothing here touches a network place, and a dead one can't hang the check.
    pub fn allows(&self, name: &[u8]) -> bool {
        let Some(real) = &self.real else { return false };
        self.resolve(real.clone(), Path::new(OsStr::from_bytes(name))).is_some()
    }

    fn counted(&self, path: &Path) -> bool {
        fs_type_of(&self.mounts, path).is_none_or(|t| !uncounted(t))
    }

    /// Where `rest` leads from the folder `base`, links followed, or `None` if the way passes
    /// through a place that isn't counted, there are more than `MAX_LINKS` links, or a step
    /// can't be read.
    fn resolve(&self, mut base: PathBuf, rest: &Path) -> Option<PathBuf> {
        // What's left to walk, last component first.
        let mut todo: Vec<OsString> = Vec::new();
        push_components(&mut todo, &mut base, rest);
        let mut links = 0;
        while let Some(c) = todo.pop() {
            if c == ".." {
                base.pop();
                continue;
            }
            let next = base.join(&c);
            if !self.counted(&next) {
                return None;
            }
            match std::fs::read_link(&next) {
                Ok(target) => {
                    links += 1;
                    if links > MAX_LINKS {
                        return None;
                    }
                    push_components(&mut todo, &mut base, &target);
                }
                // Not a link (EINVAL): a real step.
                Err(e) if e.raw_os_error() == Some(rustix::io::Errno::INVAL.raw_os_error()) => base = next,
                Err(_) => return None,
            }
        }
        self.counted(&base).then_some(base)
    }
}

/// As the kernel allows (ELOOP after this many).
const MAX_LINKS: usize = 40;

/// Puts `path`'s components on the stack to walk, first on top; an absolute path starts again
/// from the root.
fn push_components(todo: &mut Vec<OsString>, base: &mut PathBuf, path: &Path) {
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::RootDir => {
                *base = PathBuf::from("/");
                parts.clear();
            }
            Component::Normal(n) => parts.push(n.to_os_string()),
            Component::ParentDir => parts.push(OsString::from("..")),
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    todo.extend(parts.into_iter().rev());
}

fn fs_type_of<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a str> {
    mounts.iter().filter(|m| path.starts_with(&m.point)).max_by_key(|m| m.point.as_os_str().len()).map(|m| m.fs_type.as_str())
}

/// How many folders one listing watches at most. Scrolling through a folder of more folders
/// than this still counts each, but those past it aren't kept up to date until they're on screen
/// again with room for a watch, or the folder is read again.
pub const MAX_WATCHES: usize = 1024;

/// What a change in a counted folder looks like. A watch goes after its first event, as
/// `ONESHOT`, and counting the folder again watches it again, so a busy folder wakes the
/// window at most once each time it's counted.
const MASK: WatchFlags = WatchFlags::CREATE.union(WatchFlags::DELETE).union(WatchFlags::MOVED_FROM).union(WatchFlags::MOVED_TO).union(WatchFlags::ONLYDIR).union(WatchFlags::ONESHOT);

/// The watches on counted folders. The window polls `as_fd`, and `drain` says which rows'
/// folders changed. Each listing starts a new generation, which lets go of the last one's
/// watches; a stat thread still counting for an old listing can't add to the new one.
pub struct Watches {
    fd: OwnedFd,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    generation: u64,
    /// Each watch, and the rows it's for: two rows can be one folder, as a link to it is.
    rows: HashMap<i32, Vec<u32>>,
}

impl Watches {
    pub fn new() -> rustix::io::Result<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        Ok(Self { fd, inner: Mutex::new(Inner::default()) })
    }

    /// Lets go of every watch, for a new listing, and returns its generation.
    pub fn begin(&self) -> u64 {
        let Ok(mut inner) = self.inner.lock() else { return 0 };
        for wd in std::mem::take(&mut inner.rows).into_keys() {
            let _ = inotify::remove_watch(&self.fd, wd);
        }
        inner.generation += 1;
        inner.generation
    }

    /// Watches an open folder for a row of the listing of `generation`, unless a newer listing
    /// has started. Added through `/proc/self/fd`, so no name is looked up. False if it isn't
    /// watched: past `MAX_WATCHES`, or the system's limit (ENOSPC), or for an old listing.
    pub fn add(&self, generation: u64, folder: BorrowedFd<'_>, row: u32) -> bool {
        let Ok(mut inner) = self.inner.lock() else { return false };
        if inner.generation != generation || inner.rows.len() >= MAX_WATCHES {
            return false;
        }
        let Ok(wd) = inotify::add_watch(&self.fd, format!("/proc/self/fd/{}", folder.as_raw_fd()), MASK) else { return false };
        let rows = inner.rows.entry(wd).or_default();
        if !rows.contains(&row) {
            rows.push(row);
        }
        true
    }

    /// Whether another folder could be watched now.
    pub fn has_room(&self) -> bool {
        self.inner.lock().is_ok_and(|i| i.rows.len() < MAX_WATCHES)
    }

    /// The rows whose folders changed since last asked, from everything pending. Never blocks.
    pub fn drain(&self) -> Vec<u32> {
        let mut wds = Vec::new();
        let mut buf = [MaybeUninit::<u8>::uninit(); 4096];
        loop {
            let mut reader = inotify::Reader::new(&self.fd, &mut buf);
            match reader.next() {
                Ok(ev) => {
                    let mut take = |ev: &inotify::Event<'_>| {
                        if ev.events().contains(ReadFlags::QUEUE_OVERFLOW) {
                            wds.push(-1);
                        } else if !ev.events().contains(ReadFlags::IGNORED) {
                            wds.push(ev.wd());
                        }
                    };
                    take(&ev);
                    while let Ok(ev) = reader.next() {
                        take(&ev);
                    }
                }
                Err(Errno::INTR) => continue,
                Err(_) => break,
            }
        }
        let Ok(mut inner) = self.inner.lock() else { return Vec::new() };
        let mut out = Vec::new();
        // Events were lost: every folder watched counts again.
        if wds.contains(&-1) {
            wds = inner.rows.keys().copied().collect();
        }
        for wd in wds {
            // A watch fires once, so it's gone; counting again watches it again.
            if let Some(rows) = inner.rows.remove(&wd) {
                out.extend(rows);
            }
        }
        out
    }

    /// How many folders are watched, for tests.
    pub fn len(&self) -> usize {
        self.inner.lock().map_or(0, |i| i.rows.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl AsFd for Watches {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn count(dir: &Path, name: &str) -> Option<Count> {
        let d = fs::File::open(dir).unwrap();
        let mut buf = vec![MaybeUninit::uninit(); 32 * 1024];
        match count_in(d.as_fd(), &std::ffi::CString::new(name).unwrap(), &mut buf, |_| true)? {
            Opened::Counted(c) => Some(c),
            Opened::Kept => None,
        }
    }

    #[test]
    fn counts_items_hidden_ones_apart() {
        let s = Scratch::new();
        s.file("f/a", b"");
        s.file("f/.b", b"");
        s.dir("f/sub");
        s.dir("empty");
        assert_eq!(count(s.path(), "f"), Some(Count { all: 3, shown: 2 }));
        assert_eq!(count(s.path(), "empty"), Some(Count { all: 0, shown: 0 }));
        assert_eq!(count(s.path(), "f").unwrap().items(false), 2);
        assert_eq!(count(s.path(), "f").unwrap().items(true), 3);
    }

    #[test]
    fn a_file_or_a_missing_folder_isnt_counted() {
        let s = Scratch::new();
        s.file("plain", b"x");
        assert_eq!(count(s.path(), "plain"), None);
        assert_eq!(count(s.path(), "nothing"), None);
    }

    #[test]
    fn counting_stops_past_the_cap() {
        let s = Scratch::new();
        let big = s.dir("big");
        for i in 0..CAP + 5 {
            fs::File::create(big.join(i.to_string())).unwrap();
        }
        assert_eq!(count(s.path(), "big"), Some(Count { all: CAP + 1, shown: CAP + 1 }));
    }

    #[test]
    fn a_link_to_a_folder_is_counted_as_the_folder() {
        let s = Scratch::new();
        s.file("real/x", b"");
        std::os::unix::fs::symlink(s.path().join("real"), s.path().join("link")).unwrap();
        assert_eq!(count(s.path(), "link"), Some(Count { all: 1, shown: 1 }));
    }

    fn mount(point: &str, fs_type: &str) -> Mount {
        Mount { point: point.into(), fs_type: fs_type.into(), source: String::new() }
    }

    #[test]
    fn network_places_and_what_points_into_them_arent_counted() {
        let s = Scratch::new();
        let root = s.path().to_path_buf();
        let p = |rel: &str| root.join(rel).to_string_lossy().into_owned();
        s.dir("home/Documents");
        s.dir("home/nas/films");
        s.dir("gvfs/share/photos");
        s.dir("win/x");
        s.dir("auto");
        let mounts = vec![mount("/", "ext4"), mount(&p("home/nas"), "nfs4"), mount(&p("gvfs"), "fuse.gvfsd-fuse"), mount(&p("win"), "fuseblk"), mount(&p("auto"), "autofs")];
        let link = |target: &str, at: &str| symlink(target, root.join(at)).unwrap();
        let home = Policy::new(Some(root.join("home")), mounts.clone());
        assert!(home.allows(b"Documents"));
        assert!(!home.allows(b"nas"), "a share mounted in the folder");
        link("nas/films", "home/films");
        assert!(!home.allows(b"films"), "a link into a share");
        link("../home/nas", "home/up");
        assert!(!home.allows(b"up"), "a link into a share, by way of ..");
        link(&p("home/Documents"), "home/docs");
        assert!(home.allows(b"docs"), "an absolute link to a local folder");
        assert!(!Policy::new(Some(root.join("gvfs/share")), mounts.clone()).allows(b"photos"), "inside a GVfs share");
        assert!(!Policy::new(Some(root.join("home/nas/films")), mounts.clone()).allows(b"x"), "inside an NFS share");
        assert!(Policy::new(Some(root.join("win")), mounts.clone()).allows(b"x"), "a local disk through FUSE");
        assert!(!Policy::new(Some(root.clone()), mounts.clone()).allows(b"auto"), "an automount that isn't mounted yet");
        assert!(!Policy::new(None, mounts).allows(b"x"), "a folder with no real path");
    }

    #[test]
    fn links_are_followed_a_step_at_a_time_and_never_into_a_share() {
        let s = Scratch::new();
        let root = s.path().to_path_buf();
        s.dir("here");
        s.dir("nas/films");
        s.dir("local/stuff");
        let mounts = vec![mount("/", "ext4"), mount(&root.join("nas").to_string_lossy(), "nfs4")];
        let link = |target: &str, at: &str| symlink(target, root.join(at)).unwrap();
        let here = Policy::new(Some(root.join("here")), mounts);
        // A link to a link to the share.
        link("../hop", "here/chain");
        link("nas/films", "hop");
        assert!(!here.allows(b"chain"), "a link to a link into a share");
        // A link through a linked folder that's the share.
        link("nas", "via");
        link("../via/films", "here/through");
        assert!(!here.allows(b"through"), "a link through a linked folder into a share");
        // Links that stay local are followed to the end.
        link("local", "loc");
        link("../loc/stuff", "here/fine");
        assert!(here.allows(b"fine"));
        // A loop ends, as the kernel's ELOOP would.
        link("loop-b", "here/loop-a");
        link("loop-a", "here/loop-b");
        assert!(!here.allows(b"loop-a"));
        // A link to nothing isn't counted.
        link("gone", "here/dangling");
        assert!(!here.allows(b"dangling"));
    }

    #[test]
    fn a_huge_folder_of_hidden_entries_stops_at_the_ceiling() {
        let s = Scratch::new();
        let d = s.dir("hidden");
        for i in 0..30 {
            fs::File::create(d.join(format!(".{i}"))).unwrap();
        }
        fs::File::create(d.join("shown")).unwrap();
        let f = fs::File::open(&d).unwrap();
        let mut buf = vec![MaybeUninit::uninit(); 4096];
        let fd: OwnedFd = f.into();
        assert_eq!(count_open(&fd, &mut buf, 10), Some(Count { all: CAP + 1, shown: CAP + 1 }), "past the ceiling, it says the cap");
        let fd: OwnedFd = fs::File::open(&d).unwrap().into();
        assert_eq!(count_open(&fd, &mut buf, 100), Some(Count { all: 31, shown: 1 }));
    }

    #[test]
    fn a_change_in_a_watched_folder_names_its_rows_once() {
        let s = Scratch::new();
        let sub = s.dir("sub");
        let w = Watches::new().unwrap();
        let g = w.begin();
        let d = fs::File::open(s.path()).unwrap();
        let mut buf = vec![MaybeUninit::uninit(); 4096];
        count_in(d.as_fd(), c"sub", &mut buf, |f| w.add(g, f, 7)).unwrap();
        assert_eq!(w.drain(), Vec::<u32>::new(), "counting isn't a change");
        fs::File::create(sub.join("new")).unwrap();
        assert_eq!(w.drain(), [7]);
        fs::File::create(sub.join("newer")).unwrap();
        assert_eq!(w.drain(), Vec::<u32>::new(), "a watch fires once, until counted again");
    }

    #[test]
    fn a_new_listing_lets_go_of_the_old_ones_watches() {
        let s = Scratch::new();
        let sub = s.dir("sub");
        let w = Watches::new().unwrap();
        let old = w.begin();
        let d = fs::File::open(s.path()).unwrap();
        let mut buf = vec![MaybeUninit::uninit(); 4096];
        count_in(d.as_fd(), c"sub", &mut buf, |f| { w.add(old, f, 1); true }).unwrap();
        assert_eq!(w.len(), 1);
        let new = w.begin();
        assert!(w.is_empty());
        count_in(d.as_fd(), c"sub", &mut buf, |f| { w.add(old, f, 1); true }).unwrap();
        assert!(w.is_empty(), "an old listing's thread can't add to the new one");
        count_in(d.as_fd(), c"sub", &mut buf, |f| w.add(new, f, 2)).unwrap();
        fs::File::create(sub.join("x")).unwrap();
        assert_eq!(w.drain(), [2]);
    }
}
