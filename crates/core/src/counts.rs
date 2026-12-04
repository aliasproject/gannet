//! How many items a folder holds, for a folder's Size cell, and the watches that keep those
//! counts up to date.
//!
//! A count is one listing of the folder, stopped at `CAP`, so a huge folder costs no more than
//! a small one. Counting happens only for rows on screen, on the listing's stat thread, and
//! never on network places, where each count would be a round trip. Each folder counted is
//! watched, in one inotify set the window polls, so a change in it counts it again; nothing is
//! read while nothing changes.

use std::collections::HashMap;
use std::ffi::CStr;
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

/// Counts the folder `name` in `dir`, with `buf` to read into. The folder is opened first and
/// handed to `opened`, to be watched before it's read, so a change during the count isn't
/// missed. Reading stops once more than `CAP` items that aren't hidden are found.
pub fn count_in(dir: BorrowedFd<'_>, name: &CStr, buf: &mut [MaybeUninit<u8>], opened: impl FnOnce(BorrowedFd<'_>)) -> Option<Count> {
    // O_NONBLOCK and O_DIRECTORY: anything that isn't a folder fails at once, and nothing hangs
    // opening it. NOFOLLOW isn't set, as a link to a folder is counted as the folder.
    let fd = rustix::fs::openat(dir, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()).ok()?;
    opened(fd.as_fd());
    count_open(&fd, buf)
}

fn count_open(fd: &OwnedFd, buf: &mut [MaybeUninit<u8>]) -> Option<Count> {
    let mut c = Count { all: 0, shown: 0 };
    let mut iter = RawDir::new(fd, buf);
    while let Some(e) = iter.next() {
        let e = e.ok()?;
        let n = e.file_name().to_bytes();
        if n == b"." || n == b".." {
            continue;
        }
        c.all = c.all.saturating_add(1);
        if n.first() != Some(&b'.') {
            c.shown += 1;
            if c.shown > CAP {
                break;
            }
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

    /// Whether a row may be counted: a folder, or a link to one, and not a network place
    /// mounted there or one a link points into. A link is resolved by its text alone, so
    /// checking it can't hang on the place it points to.
    pub fn allows(&self, name: &[u8], link: Option<&Path>) -> bool {
        let Some(real) = &self.real else { return false };
        let path = match link {
            Some(target) => lexical(&real.join(target)),
            None => real.join(std::ffi::OsStr::from_bytes(name)),
        };
        fs_type_of(&self.mounts, &path).is_none_or(|t| !uncounted(t))
    }
}

fn fs_type_of<'a>(mounts: &'a [Mount], path: &Path) -> Option<&'a str> {
    mounts.iter().filter(|m| path.starts_with(&m.point)).max_by_key(|m| m.point.as_os_str().len()).map(|m| m.fs_type.as_str())
}

/// `..` and `.` taken out of a path, by its text.
fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// How many folders one listing watches at most. Scrolling through a folder of more folders
/// than this still counts each, but only these many are kept up to date until it's read again.
const MAX_WATCHES: usize = 1024;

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
    /// has started. Added through `/proc/self/fd`, so no name is looked up.
    pub fn add(&self, generation: u64, folder: BorrowedFd<'_>, row: u32) {
        let Ok(mut inner) = self.inner.lock() else { return };
        if inner.generation != generation || inner.rows.len() >= MAX_WATCHES {
            return;
        }
        let Ok(wd) = inotify::add_watch(&self.fd, format!("/proc/self/fd/{}", folder.as_raw_fd()), MASK) else { return };
        let rows = inner.rows.entry(wd).or_default();
        if !rows.contains(&row) {
            rows.push(row);
        }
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

    fn count(dir: &Path, name: &str) -> Option<Count> {
        let d = fs::File::open(dir).unwrap();
        let mut buf = vec![MaybeUninit::uninit(); 32 * 1024];
        count_in(d.as_fd(), &std::ffi::CString::new(name).unwrap(), &mut buf, |_| {})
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
        let mounts = vec![mount("/", "ext4"), mount("/home/me/nas", "nfs4"), mount("/run/user/1000/gvfs", "fuse.gvfsd-fuse"), mount("/mnt/win", "fuseblk"), mount("/mnt/auto", "autofs")];
        let home = Policy::new(Some("/home/me".into()), mounts.clone());
        assert!(home.allows(b"Documents", None));
        assert!(!home.allows(b"nas", None), "a share mounted in the folder");
        assert!(!home.allows(b"films", Some(Path::new("nas/films"))), "a link into a share");
        assert!(!home.allows(b"up", Some(Path::new("../me/nas"))), "a link into a share, by way of ..");
        assert!(home.allows(b"docs", Some(Path::new("/home/me/Documents"))));
        assert!(!Policy::new(Some("/run/user/1000/gvfs/smb-share:server=nas".into()), mounts.clone()).allows(b"photos", None), "inside a GVfs share");
        assert!(!Policy::new(Some("/home/me/nas/films".into()), mounts.clone()).allows(b"x", None), "inside an NFS share");
        assert!(Policy::new(Some("/mnt/win".into()), mounts.clone()).allows(b"x", None), "a local disk through FUSE");
        assert!(!Policy::new(Some("/mnt".into()), mounts.clone()).allows(b"auto", None), "an automount that isn't mounted yet");
        assert!(!Policy::new(None, mounts).allows(b"x", None), "a folder with no real path");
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
        count_in(d.as_fd(), c"sub", &mut buf, |f| w.add(old, f, 1)).unwrap();
        assert_eq!(w.len(), 1);
        let new = w.begin();
        assert!(w.is_empty());
        count_in(d.as_fd(), c"sub", &mut buf, |f| w.add(old, f, 1)).unwrap();
        assert!(w.is_empty(), "an old listing's thread can't add to the new one");
        count_in(d.as_fd(), c"sub", &mut buf, |f| w.add(new, f, 2)).unwrap();
        fs::File::create(sub.join("x")).unwrap();
        assert_eq!(w.drain(), [2]);
    }
}
