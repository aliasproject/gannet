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
    /// Each folder watched, its watch, and what it's watched for.
    current: Mutex<Vec<(PathBuf, i32, WatchFlags)>>,
    /// The watches that count only some events: a folder going, and a name in it, if one's given.
    named: Mutex<Vec<(i32, Option<OsString>)>>,
    /// What the kernel holds for each watch, as far as this process has told it: a mask added
    /// to is the union, one set again is the new one. `current` says what each should be.
    applied: Mutex<std::collections::HashMap<i32, WatchFlags>>,
}

/// Everything that changes what a folder lists.
const FULL: WatchFlags = WatchFlags::CREATE
    .union(WatchFlags::DELETE)
    .union(WatchFlags::MOVED_FROM)
    .union(WatchFlags::MOVED_TO)
    .union(WatchFlags::CLOSE_WRITE)
    .union(WatchFlags::ATTRIB)
    .union(WatchFlags::DELETE_SELF)
    .union(WatchFlags::MOVE_SELF)
    .union(WatchFlags::ONLYDIR);

/// What a folder is watched for, other than everything in it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Role {
    /// A folder above: only it being moved, renamed or moved to a Trash, or deleted. Nothing
    /// beside it reaches the window, so changes in busy folders like /tmp or ~/.cache cost
    /// nothing.
    Above,
    /// The folder's parent, also for the folder deleted or replaced. A folder held open, as a
    /// listing's is, is told nothing when it's deleted, nor are the folders above it while it's
    /// open: their inodes stay until it's closed. Deleting any of them deletes it first, which
    /// shows here as its name deleted. Its own watch sees it moved.
    Parent,
    /// The folder holding a link on the way to the folder, for the link deleted or replaced.
    LinkParent,
    /// The nearest folder there, above one that's gone, for the next name down appearing.
    Awaiting,
}

impl Role {
    fn mask(self) -> WatchFlags {
        let own = WatchFlags::DELETE_SELF | WatchFlags::MOVE_SELF | WatchFlags::ONLYDIR;
        match self {
            Role::Above => own,
            Role::Parent => own | WatchFlags::DELETE | WatchFlags::MOVED_TO,
            Role::LinkParent => own | WatchFlags::DELETE | WatchFlags::MOVED_FROM | WatchFlags::MOVED_TO,
            Role::Awaiting => own | WatchFlags::CREATE | WatchFlags::MOVED_TO,
        }
    }
}

type Extra = (PathBuf, Role, Option<OsString>);

impl Watch {
    pub fn new() -> rustix::io::Result<Self> {
        Ok(Self { fd: inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?, current: Mutex::new(Vec::new()), named: Mutex::new(Vec::new()), applied: Mutex::new(std::collections::HashMap::new()) })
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
        self.set(dirs, Vec::new(), stale);
    }

    /// Watches one folder, as `set_dirs_unless` does, and also notices it going, or any folder
    /// above it going, up to the top of its disk: each folder above for itself being moved or
    /// deleted, and the parent also for the folder's name being deleted or replaced. The
    /// folders above are where the folder really is, with links resolved, so a real folder
    /// renamed behind a link is noticed. A link on the path as typed is watched for too, in the
    /// folder that holds it, with the folders above that.
    pub fn set_folder_unless(&self, dir: &Path, stale: impl Fn() -> bool) {
        let real = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let mut extra = Self::above(&real, true);
        for link in dir.ancestors().filter(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())) {
            let (Some(holder), Some(name)) = (link.parent(), link.file_name()) else { continue };
            let holder = std::fs::canonicalize(holder).unwrap_or_else(|_| holder.to_path_buf());
            extra.push((holder.clone(), Role::LinkParent, Some(name.to_os_string())));
            extra.extend(Self::above(&holder, false));
        }
        self.set(&[dir], extra, stale);
    }

    /// While a folder is gone, watches the nearest folder there above it, `up`, for the next
    /// name down appearing, and for `up` itself going, and nothing else.
    pub fn set_awaiting_unless(&self, up: &Path, name: &OsStr, stale: impl Fn() -> bool) {
        self.set::<&Path>(&[], vec![(up.to_path_buf(), Role::Awaiting, Some(name.to_os_string()))], stale);
    }

    /// Each folder above `dir` on the same disk. With `parent`, the first is watched as the
    /// parent of `dir`, for its name.
    fn above(dir: &Path, parent: bool) -> Vec<Extra> {
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
        let Some(disk) = dev(dir) else { return Vec::new() };
        let mut out = Vec::new();
        for a in dir.ancestors().skip(1) {
            if dev(a) != Some(disk) {
                break;
            }
            let role = if parent && out.is_empty() { Role::Parent } else { Role::Above };
            out.push((a.to_path_buf(), role, if role == Role::Parent { dir.file_name().map(OsStr::to_os_string) } else { None }));
        }
        out
    }

    /// Adds a watch, or adds to one, and notes what the kernel now holds for it.
    fn add(&self, p: &Path, mask: WatchFlags, add_to: bool) -> Option<i32> {
        let wd = inotify::add_watch(&self.fd, p, if add_to { mask | WatchFlags::MASK_ADD } else { mask }).ok()?;
        if let Ok(mut applied) = self.applied.lock() {
            let held = applied.entry(wd).or_insert(WatchFlags::empty());
            *held = if add_to { *held | mask } else { mask };
        }
        Some(wd)
    }

    fn remove(&self, wd: i32) {
        let _ = inotify::remove_watch(&self.fd, wd);
        if let Ok(mut applied) = self.applied.lock() {
            applied.remove(&wd);
        }
    }

    fn set<P: AsRef<Path>>(&self, dirs: &[P], extra: Vec<Extra>, stale: impl Fn() -> bool) {
        // Adding is idempotent: the same inode gets the same watch back, and a replaced
        // folder gets a new one. Adds come before removes so nothing goes unwatched.
        let mut next: Vec<(PathBuf, i32, WatchFlags)> = Vec::with_capacity(dirs.len() + extra.len());
        let note = |next: &mut Vec<(PathBuf, i32, WatchFlags)>, p: &Path, wd: i32, mask: WatchFlags| match next.iter_mut().find(|e| e.1 == wd) {
            // One folder in two roles, as a link's folder can be a folder above too.
            Some(e) => e.2 |= mask,
            None => next.push((p.to_path_buf(), wd, mask)),
        };
        for d in dirs {
            let d = d.as_ref();
            if let Some(wd) = self.add(d, FULL, false) {
                note(&mut next, d, wd, FULL);
            }
        }
        // Added to whatever a folder is already watched for, never in place of it, as the
        // folder showing can be one of these and a load overtaken while it ran mustn't narrow
        // it. Whatever ends up wider than the latest request wants is narrowed after.
        let mut named = Vec::with_capacity(extra.len());
        for (p, role, name) in extra {
            if let Some(wd) = self.add(&p, role.mask(), true) {
                note(&mut next, &p, wd, role.mask());
                named.push((wd, name));
            }
        }
        {
            let (Ok(mut current), Ok(mut was_named)) = (self.current.lock(), self.named.lock()) else { return };
            if stale() {
                // A newer request owns the list now. Anything only this one added has to go.
                for (_, wd, _) in &next {
                    if !current.iter().any(|(_, w, _)| w == wd) {
                        self.remove(*wd);
                    }
                }
            } else {
                let old = std::mem::replace(&mut *current, next);
                *was_named = named;
                for (_, wd, _) in old {
                    if !current.iter().any(|(_, w, _)| *w == wd) {
                        self.remove(wd);
                    }
                }
            }
        }
        self.reconcile();
    }

    /// Sets each watch the kernel holds for more, or less, than the latest request wants for it,
    /// as after a folder's role narrows, the parent becoming a folder above on going one level
    /// deeper, or a request overtaken while it ran added to one, back to what's wanted. Run
    /// after every request, overtaken or not, so the last change to any watch is followed by
    /// this. It goes by path: a path that's another folder by now gets a watch of its own,
    /// which is let go of at once unless it's one wanted anyway. The old one's folder moved,
    /// which its own watch hears.
    fn reconcile(&self) {
        let off: Vec<(PathBuf, i32, WatchFlags)> = {
            let (Ok(current), Ok(applied)) = (self.current.lock(), self.applied.lock()) else { return };
            current.iter().filter(|(_, wd, want)| applied.get(wd) != Some(want)).cloned().collect()
        };
        for (p, wd, want) in off {
            if let Some(got) = self.add(&p, want, false)
                && got != wd
                && !self.current.lock().is_ok_and(|c| c.iter().any(|(_, w, _)| *w == got))
            {
                self.remove(got);
            }
        }
    }

    /// The folders being watched, the folders above a folder watched for it going among them.
    pub fn watched(&self) -> Vec<PathBuf> {
        self.current.lock().map(|c| c.iter().map(|(p, ..)| p.clone()).collect()).unwrap_or_default()
    }

    /// Reads everything pending; true if anything changed. Removing a watch queues an
    /// "ignored" event, which isn't a change and doesn't count, and nor does anything in a
    /// folder watched for less than everything but it going or the name it's watched for, or
    /// anything a watch let go of had queued.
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
            match current.iter().find(|(_, wd, _)| *wd == ev.wd()) {
                // Queued by a watch since let go of, which isn't about anything showing now.
                None => false,
                Some((_, _, mask)) if mask.contains(FULL) => true,
                Some(_) => {
                    ev.events().intersects(ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF)
                        || named.iter().filter(|(wd, _)| *wd == ev.wd()).any(|(_, name)| name.as_ref().is_some_and(|name| ev.file_name().is_some_and(|n| n.to_bytes() == name.as_bytes())))
                }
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
        assert_eq!(current.iter().find(|(p, ..)| p == a.path()).unwrap().1, before);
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

    /// Whether the kernel has queued anything, which would wake the window, counted or not.
    fn queued(w: &Watch) -> bool {
        use rustix::event::{PollFd, PollFlags, poll};
        let mut fds = [PollFd::new(&w.fd, PollFlags::IN)];
        poll(&mut fds, Some(&rustix::time::Timespec { tv_sec: 0, tv_nsec: 0 })).unwrap() > 0
    }

    #[test]
    fn changes_beside_the_folders_above_dont_wake_the_window_at_all() {
        let s = Scratch::new();
        let d = s.dir("a/b/c");
        let held = std::fs::File::open(&d).unwrap();
        let w = Watch::new().unwrap();
        w.set_folder_unless(&d, || false);
        w.drain();
        // Beside a folder two above, and at the top of the scratch folder.
        s.file("a/x", b"");
        std::fs::rename(s.path().join("a/x"), s.path().join("a/y")).unwrap();
        std::fs::remove_file(s.path().join("a/y")).unwrap();
        s.dir("top");
        std::fs::remove_dir(s.path().join("top")).unwrap();
        assert!(!queued(&w), "a change beside a folder above woke the window");
        // Opening a folder below the one showing narrows the one showing to what its parent's
        // watch needs: a file made and written there no longer counts.
        let e = s.dir("a/b/c/e");
        w.set_folder_unless(&e, || false);
        w.drain();
        s.file("a/b/c/new", b"written");
        assert!(!queued(&w), "the folder above, once the one showing, still wakes the window");
        drop(held);
    }

    #[test]
    fn walking_three_folders_down_leaves_nothing_above_waking_the_window() {
        let s = Scratch::new();
        let w = Watch::new().unwrap();
        let mut held = Vec::new();
        for d in ["a", "a/b", "a/b/c"] {
            let d = s.dir(d);
            held.push(std::fs::File::open(&d).unwrap());
            w.set_folder_unless(&d, || false);
        }
        w.drain();
        // In every folder above: the top, a, and b, the parent, beside the way down.
        for at in ["", "a", "a/b"] {
            let f = s.path().join(at).join("unrelated");
            std::fs::write(&f, b"x").unwrap();
            std::fs::rename(&f, s.path().join(at).join("renamed")).unwrap();
            std::fs::remove_file(s.path().join(at).join("renamed")).unwrap();
            std::fs::create_dir(&f).unwrap();
            std::fs::remove_dir(&f).unwrap();
            // The parent hears a delete or a move beside the folder, but drops it.
            if at == "a/b" {
                assert!(!w.drain(), "a change beside the folder in its parent counted");
            } else {
                assert!(!queued(&w), "a change in {at:?}, above the parent, woke the window");
            }
        }
    }

    #[test]
    fn a_load_overtaken_after_the_latest_set_its_watches_leaves_nothing_wider() {
        let s = Scratch::new();
        let w = Watch::new().unwrap();
        let mut held = Vec::new();
        for d in ["a", "a/b", "a/b/c"] {
            held.push(std::fs::File::open(s.dir(d)).unwrap());
        }
        // The latest, a/b/c, has a as a folder above. Then one overtaken, for a/b, which adds
        // a as its parent and a/b in full, after the latest is in place.
        w.set_folder_unless(&s.path().join("a/b/c"), || false);
        w.set_folder_unless(&s.path().join("a/b"), || true);
        w.drain();
        s.file("a/unrelated", b"x");
        std::fs::remove_file(s.path().join("a/unrelated")).unwrap();
        s.file("a/b/new", b"written");
        assert!(!queued(&w), "the overtaken load left a folder above watched for more");
    }

    #[test]
    fn a_gone_folders_nearest_folder_wakes_the_window_only_for_its_name() {
        let s = Scratch::new();
        let w = Watch::new().unwrap();
        w.set_awaiting_unless(s.path(), OsStr::new("Projects"), || false);
        s.file("other", b"x");
        std::fs::rename(s.path().join("other"), s.path().join("moved")).unwrap();
        std::fs::remove_file(s.path().join("moved")).unwrap();
        assert!(!w.drain(), "an unrelated change counted");
        s.dir("Projects");
        assert!(w.drain(), "the folder made again");
        let (a, b) = (Scratch::new(), Scratch::new());
        let x = b.dir("x");
        let w = Watch::new().unwrap();
        w.set_awaiting_unless(a.path(), OsStr::new("Projects"), || false);
        std::fs::rename(&x, a.path().join("Projects")).unwrap();
        assert!(w.drain(), "a folder moved in under the name");
        // Only the folder's own name and it going wake it at all: creating a file there does.
        let w = Watch::new().unwrap();
        w.set_awaiting_unless(a.path(), OsStr::new("Other"), || false);
        a.file("new", b"x");
        assert!(queued(&w), "a create beside it does wake the window: it's watched for CREATE");
    }

    #[test]
    fn a_link_on_the_path_as_typed_deleted_is_noticed() {
        let s = Scratch::new();
        s.dir("real/inside");
        let link = s.path().join("home/link");
        std::fs::create_dir(s.path().join("home")).unwrap();
        std::os::unix::fs::symlink(s.path().join("real"), &link).unwrap();
        let shown = link.join("inside");
        let held = std::fs::File::open(&shown).unwrap();
        let w = Watch::new().unwrap();
        w.set_folder_unless(&shown, || false);
        w.drain();
        s.file("home/beside", b"x");
        std::fs::remove_file(s.path().join("home/beside")).unwrap();
        assert!(!w.drain(), "a change beside the link counted");
        std::fs::remove_file(&link).unwrap();
        assert!(w.drain(), "the link deleted");
        drop(held);
    }

    #[test]
    fn the_folder_showing_or_one_above_deleted_moved_or_replaced_is_noticed() {
        let s = Scratch::new();
        let watch = |p: &Path| {
            let w = Watch::new().unwrap();
            w.set_folder_unless(p, || false);
            w.drain();
            w
        };
        // Removed with rm -r three folders up, while held open and empty.
        let d = s.dir("r/a/b/c");
        let held = std::fs::File::open(&d).unwrap();
        let w = watch(&d);
        std::fs::remove_dir_all(s.path().join("r/a")).unwrap();
        assert!(w.drain(), "rm -r above");
        drop(held);
        // Renamed, three folders up and two.
        for up in ["m/a", "m/a/b"] {
            let d = s.dir("m/a/b/c");
            let held = std::fs::File::open(&d).unwrap();
            let w = watch(&d);
            std::fs::rename(s.path().join(up), s.path().join("m/gone")).unwrap();
            assert!(w.drain(), "{up} renamed");
            drop(held);
            std::fs::remove_dir_all(s.path().join("m")).unwrap();
        }
        // The folder showing, empty, replaced by another moved over it.
        let d = s.dir("p/shown");
        let held = std::fs::File::open(&d).unwrap();
        let w = watch(&d);
        let other = s.dir("p/other");
        std::fs::rename(&other, &d).unwrap();
        assert!(w.drain(), "replaced");
        drop(held);
    }

    fn dev(p: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(p).unwrap().dev()
    }
}
