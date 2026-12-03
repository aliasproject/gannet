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
    /// A folder's own parent, watched only for that folder going: its watch, and the name.
    named: Mutex<Option<(i32, OsString)>>,
}

impl Watch {
    pub fn new() -> rustix::io::Result<Self> {
        Ok(Self { fd: inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?, current: Mutex::new(Vec::new()), named: Mutex::new(None) })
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
        self.set(dirs, None, stale);
    }

    /// Watches one folder, as `set_dirs_unless` does, and also notices it going. A folder held
    /// open, as a listing's is, hears nothing of being deleted until it's closed, so its parent
    /// is watched too, for that one name being deleted or moved away, and nothing else there.
    pub fn set_folder_unless(&self, dir: &Path, stale: impl Fn() -> bool) {
        self.set(&[dir], dir.parent().zip(dir.file_name()), stale);
    }

    fn set<P: AsRef<Path>>(&self, dirs: &[P], parent: Option<(&Path, &OsStr)>, stale: impl Fn() -> bool) {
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
        let mut next: Vec<(PathBuf, i32)> = Vec::with_capacity(dirs.len() + 1);
        for d in dirs {
            let d = d.as_ref();
            if let Ok(wd) = inotify::add_watch(&self.fd, d, flags) {
                next.push((d.to_path_buf(), wd));
            }
        }
        // Only the folder going, or another put in its place, wakes the window, not every change
        // beside it.
        let named = parent.and_then(|(p, name)| {
            let wd = inotify::add_watch(&self.fd, p, WatchFlags::DELETE | WatchFlags::MOVED_FROM | WatchFlags::MOVED_TO | WatchFlags::ONLYDIR).ok()?;
            next.push((p.to_path_buf(), wd));
            Some((wd, name.to_os_string()))
        });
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

    /// The folders being watched, a folder's parent watched for it going among them.
    pub fn watched(&self) -> Vec<PathBuf> {
        self.current.lock().map(|c| c.iter().map(|(p, _)| p.clone()).collect()).unwrap_or_default()
    }

    /// Reads everything pending; true if anything changed. Removing a watch queues an
    /// "ignored" event, which isn't a change and doesn't count, and nor does anything in a
    /// folder's parent but that folder going.
    pub fn drain(&self) -> bool {
        let named = self.named.lock().ok().and_then(|n| n.clone());
        let counts = |ev: &inotify::Event<'_>| {
            if ev.events().contains(ReadFlags::IGNORED) {
                return false;
            }
            match &named {
                Some((wd, name)) if ev.wd() == *wd => ev.file_name().is_some_and(|n| n.to_bytes() == name.as_bytes()),
                _ => true,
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
}
