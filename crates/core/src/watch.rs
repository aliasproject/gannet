//! A thin inotify wrapper. The fd goes in the app's poll set; nothing here blocks.

use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

/// Shareable between threads. Adding a watch looks up a path, which can hang on a dead
/// mount, so that happens with no lock held; `drain` only reads the fd.
pub struct Watch {
    fd: OwnedFd,
    current: Mutex<Vec<(PathBuf, i32)>>,
    /// The folders above a folder, each watched only for the way down to it going: its watch,
    /// and the name of the next folder down.
    named: Mutex<Vec<(i32, OsString)>>,
}

impl Watch {
    pub fn new() -> rustix::io::Result<Self> {
        Ok(Self { fd: inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?, current: Mutex::new(Vec::new()), named: Mutex::new(Vec::new()) })
    }

    /// Watches these folders for entries changing. Folders already watched keep their
    /// watch, so no change there can slip by, and a path whose folder got replaced moves
    /// to the new one. One that can't be watched is skipped: the app still works, it
    /// just needs a manual reload.
    pub fn set_dirs<P: AsRef<Path>>(&self, dirs: &[P]) {
        self.set_dirs_unless(dirs, || false);
    }

    /// As `set_dirs`, but does nothing further if `stale` says this request has been
    /// overtaken while the lookups ran.
    pub fn set_dirs_unless<P: AsRef<Path>>(&self, dirs: &[P], stale: impl Fn() -> bool) {
        self.set(dirs, &[], stale);
    }

    /// Watches one folder, as `set_dirs_unless` does, and also notices it going, or any folder
    /// above it going, up to the top of its disk. A folder held open, as a listing's is, hears
    /// nothing of being deleted until it's closed, and nothing at all of a folder above it
    /// being moved, so each folder above is watched too: for itself being deleted or moved, and
    /// for the next folder down being deleted, moved away, or replaced, and nothing else there.
    /// The folders above are where the folder really is, with links resolved, so a real folder
    /// renamed behind a link is noticed too.
    pub fn set_folder_unless(&self, dir: &Path, stale: impl Fn() -> bool) {
        let real = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        self.set(&[dir], &Self::above(&real), stale);
    }

    /// Each folder above `dir` on the same disk, with the name of the next one down.
    fn above(dir: &Path) -> Vec<(&Path, &OsStr)> {
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
        let Some(disk) = dev(dir) else { return Vec::new() };
        let mut out = Vec::new();
        let mut child = dir;
        for a in dir.ancestors().skip(1) {
            let Some(name) = child.file_name() else { break };
            if dev(a) != Some(disk) {
                break;
            }
            out.push((a, name));
            child = a;
        }
        out
    }

    fn set<P: AsRef<Path>>(&self, dirs: &[P], above: &[(&Path, &OsStr)], stale: impl Fn() -> bool) {
        let flags = WatchFlags::CREATE
            | WatchFlags::DELETE
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::ATTRIB
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::ONLYDIR;
        // Adding is idempotent: the same inode gets the same watch back, and a replaced
        // folder gets a new one. Adds come before removes so nothing goes unwatched.
        let mut next: Vec<(PathBuf, i32)> = Vec::with_capacity(dirs.len() + above.len());
        for d in dirs {
            let d = d.as_ref();
            if let Ok(wd) = inotify::add_watch(&self.fd, d, flags) {
                next.push((d.to_path_buf(), wd));
            }
        }
        // Only the way down going, or another folder put in its place, counts, not every change
        // beside it. Added to whatever the folder is already watched for, never in place of it:
        // a load overtaken while it ran mustn't narrow the watch of the folder showing, which
        // can be one of these. A folder whose watch is wider than this keeps it, and `drain`
        // still counts only the way down there.
        let way_down = WatchFlags::DELETE | WatchFlags::MOVED_FROM | WatchFlags::MOVED_TO | WatchFlags::DELETE_SELF | WatchFlags::MOVE_SELF | WatchFlags::ONLYDIR | WatchFlags::MASK_ADD;
        let mut named = Vec::with_capacity(above.len());
        for (p, name) in above {
            if let Ok(wd) = inotify::add_watch(&self.fd, *p, way_down) {
                next.push((p.to_path_buf(), wd));
                named.push((wd, name.to_os_string()));
            }
        }
        let (Ok(mut current), Ok(mut was_named)) = (self.current.lock(), self.named.lock()) else { return };
        if stale() {
            // A newer request owns the list now. Anything only this one added has to go.
            for (_, wd) in &next {
                if !current.iter().any(|(_, w)| w == wd) {
                    let _ = inotify::remove_watch(&self.fd, *wd);
                }
            }
            return;
        }
        let old = std::mem::replace(&mut *current, next);
        *was_named = named;
        for (_, wd) in old {
            if !current.iter().any(|(_, w)| *w == wd) {
                let _ = inotify::remove_watch(&self.fd, wd);
            }
        }
    }

    /// The folders being watched, the folders above a folder watched for it going among them.
    pub fn watched(&self) -> Vec<PathBuf> {
        self.current.lock().map(|c| c.iter().map(|(p, _)| p.clone()).collect()).unwrap_or_default()
    }

    /// Reads everything pending; true if anything changed. Removing a watch queues an
    /// "ignored" event, which isn't a change and doesn't count, and nor does anything in a
    /// folder above a folder but the way down to it going, or anything a watch let go of had
    /// queued.
    pub fn drain(&self) -> bool {
        let (Ok(current), Ok(named)) = (self.current.lock(), self.named.lock()) else { return false };
        let counts = |ev: &inotify::Event<'_>| {
            if ev.events().contains(ReadFlags::IGNORED) {
                return false;
            }
            // Events were lost: one reload for all of them, as this returns once.
            if ev.events().contains(ReadFlags::QUEUE_OVERFLOW) {
                return true;
            }
            match named.iter().find(|(wd, _)| *wd == ev.wd()) {
                Some((_, name)) => ev.events().intersects(ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF) || ev.file_name().is_some_and(|n| n.to_bytes() == name.as_bytes()),
                // Queued by a watch since let go of, which isn't about anything showing now.
                None => current.iter().any(|(_, wd)| *wd == ev.wd()),
            }
        };
        let mut any = false;
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
        loop {
            let mut reader = inotify::Reader::new(&self.fd, &mut buf);
            match reader.next() {
                Ok(ev) => {
                    any |= counts(&ev);
                    while let Ok(ev) = reader.next() {
                        any |= counts(&ev);
                    }
                }
                Err(Errno::INTR) => continue,
                Err(_) => return any,
            }
        }
    }
}

impl AsFd for Watch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Notices a file in a folder of `$XDG_CONFIG_HOME` changing, whoever changes it. It watches
/// the folder the file is in, as programs replace the file rather than write into it, or
/// `$XDG_CONFIG_HOME` until that folder exists.
pub struct ConfigWatch {
    pub watch: Watch,
    config_home: PathBuf,
    folder: &'static str,
}

impl ConfigWatch {
    pub fn new(config_home: PathBuf, folder: &'static str) -> rustix::io::Result<Self> {
        let w = Self { watch: Watch::new()?, config_home, folder };
        w.rearm();
        Ok(w)
    }

    fn dir(&self) -> PathBuf {
        let dir = self.config_home.join(self.folder);
        if dir.is_dir() { dir } else { self.config_home.clone() }
    }

    fn rearm(&self) {
        // Set, then looked at again: the folder can appear or go in between.
        for _ in 0..4 {
            let dir = self.dir();
            self.watch.set_dirs(std::slice::from_ref(&dir));
            if self.dir() == dir {
                break;
            }
        }
    }

    /// Call when the watch's fd is readable. True if the file should be read again, which is
    /// done after this, so a file written while the folder was being watched anew isn't missed.
    pub fn changed(&mut self) -> bool {
        let any = self.watch.drain();
        if any {
            self.rearm();
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    #[test]
    fn notices_create_and_delete() {
        let s = Scratch::new();
        let w = Watch::new().unwrap();
        w.set_dirs(&[s.path()]);
        assert!(!w.drain());
        let f = s.file("a", b"x");
        assert!(w.drain());
        assert!(!w.drain());
        std::fs::remove_file(f).unwrap();
        assert!(w.drain());
    }

    #[test]
    fn a_folder_in_both_sets_keeps_its_watch() {
        let (a, b) = (Scratch::new(), Scratch::new());
        let w = Watch::new().unwrap();
        w.set_dirs(&[a.path()]);
        let before = w.current.lock().unwrap()[0].1;
        w.set_dirs(&[a.path(), b.path()]);
        let current = w.current.lock().unwrap();
        assert_eq!(current.iter().find(|(p, _)| p == a.path()).unwrap().1, before);
        assert_eq!(current.len(), 2);
    }

    #[test]
    fn a_replaced_folder_at_the_same_path_gets_a_new_watch() {
        let s = Scratch::new();
        let d = s.dir("x");
        let w = Watch::new().unwrap();
        w.set_dirs(&[&d]);
        std::fs::remove_dir(&d).unwrap();
        std::fs::create_dir(&d).unwrap();
        w.drain();
        w.set_dirs(&[&d]);
        w.drain();
        std::fs::write(d.join("f"), b"").unwrap();
        assert!(w.drain());
    }

    #[test]
    fn a_stale_request_leaves_the_current_watch_alone() {
        let (a, b) = (Scratch::new(), Scratch::new());
        let w = Watch::new().unwrap();
        w.set_dirs(&[a.path()]);
        w.set_dirs_unless(&[b.path()], || true);
        w.drain();
        b.file("y", b"");
        assert!(!w.drain(), "the stale folder's watch must be gone");
        a.file("x", b"");
        assert!(w.drain(), "the current one must still work");
    }

    #[test]
    fn replacing_dirs_stops_watching_the_old_one() {
        let (a, b) = (Scratch::new(), Scratch::new());
        let w = Watch::new().unwrap();
        w.set_dirs(&[a.path()]);
        w.set_dirs(&[b.path()]);
        assert!(!w.drain(), "changing watches is not a change");
        a.file("x", b"");
        assert!(!w.drain());
        b.file("y", b"");
        assert!(w.drain());
    }

    #[test]
    fn a_folder_held_open_is_noticed_going_but_not_what_changes_beside_it() {
        let s = Scratch::new();
        let d = s.dir("shown");
        let held = std::fs::File::open(&d).unwrap();
        let w = Watch::new().unwrap();
        w.set_folder_unless(&d, || false);
        s.file("beside", b"");
        std::fs::remove_file(s.path().join("beside")).unwrap();
        s.dir("other");
        std::fs::remove_dir(s.path().join("other")).unwrap();
        assert!(!w.drain(), "a change beside it isn't one");
        std::fs::remove_dir(&d).unwrap();
        assert!(w.drain(), "deleted while held open, so the folder itself heard nothing");
        drop(held);
        // Moving it away is noticed too.
        let d = s.dir("again");
        w.set_folder_unless(&d, || false);
        w.drain();
        std::fs::rename(&d, s.path().join("moved")).unwrap();
        assert!(w.drain());
    }

    #[test]
    fn a_folder_above_going_is_noticed_and_changes_beside_the_way_down_arent() {
        let s = Scratch::new();
        let d = s.dir("a/b/c");
        let held = std::fs::File::open(&d).unwrap();
        let w = Watch::new().unwrap();
        w.set_folder_unless(&d, || false);
        // Every folder above it on the same disk, up to the top of the disk.
        let above: Vec<PathBuf> = d.ancestors().skip(1).take_while(|a| dev(a) == dev(&d)).map(Path::to_path_buf).collect();
        assert!(above.len() >= 3, "{above:?}");
        assert_eq!(w.watched(), std::iter::once(d.clone()).chain(above).collect::<Vec<_>>());
        s.dir("a/beside");
        std::fs::remove_dir(s.path().join("a/beside")).unwrap();
        s.file("a/b/file", b"");
        assert!(!w.drain(), "changes beside the way down aren't one");
        // A folder two above moved away tells only itself and its parent.
        std::fs::rename(s.path().join("a/b"), s.path().join("moved")).unwrap();
        assert!(w.drain());
        drop(held);
        // Watching somewhere else lets go of all of it.
        let e = s.dir("elsewhere");
        w.set_dirs(&[&e]);
        assert_eq!(w.watched(), [e]);
        std::fs::rename(s.path().join("moved"), s.path().join("a/b")).unwrap();
        assert!(!w.drain());
    }

    #[test]
    fn an_overtaken_load_below_leaves_the_folder_showing_watched_for_everything() {
        let s = Scratch::new();
        let shown = s.dir("shown");
        let below = s.dir("shown/below");
        let w = Watch::new().unwrap();
        w.set_folder_unless(&shown, || false);
        // A load of the folder below, overtaken while it set its watches, which would have
        // watched the folder showing only for the way down.
        w.set_folder_unless(&below, || true);
        w.drain();
        s.file("shown/new.txt", b"");
        assert!(w.drain(), "a new file in the folder showing went unnoticed");
    }

    #[test]
    fn a_real_folder_renamed_behind_a_link_is_noticed() {
        let s = Scratch::new();
        s.dir("real/inside");
        std::os::unix::fs::symlink(s.path().join("real"), s.path().join("link")).unwrap();
        let shown = s.path().join("link/inside");
        let held = std::fs::File::open(&shown).unwrap();
        let w = Watch::new().unwrap();
        w.set_folder_unless(&shown, || false);
        w.drain();
        std::fs::rename(s.path().join("real"), s.path().join("renamed")).unwrap();
        assert!(w.drain());
        drop(held);
    }

    fn dev(p: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(p).unwrap().dev()
    }
}
