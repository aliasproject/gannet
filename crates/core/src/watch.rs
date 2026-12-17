//! A thin inotify wrapper. The fd goes in the app's poll set, and `drain` never blocks.
//!
//! Every change to what's watched is made in one place: the caller's thread for a watch only
//! one thread uses (`Watch::new`), or a thread of the watch's own, `gannet-watch`, for one many
//! loads ask of at once (`Watch::threaded`). That thread owns every add and remove and what
//! the kernel holds for each watch, takes the newest request waiting, and applies it against
//! what it holds, so no two requests can interleave.
//!
//! Every path lookup, which can hang on a dead mount, is made by the thread asking, before it
//! asks: it opens each folder to watch with O_PATH and sends those. The watch thread adds each
//! watch through the folder's `/proc/self/fd` link, which goes straight to the open folder
//! with no name looked up on its disk. That narrows, but doesn't close, the chance of the watch
//! thread waiting on a disk: adding still checks the folder may be read, which on NFS can ask
//! the server if what it knows of the folder has expired since the load opened it moments
//! before. A load stuck looking up never asks, and the watch thread goes on serving the others.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

/// What a load wants watched.
#[derive(Clone, Debug, PartialEq)]
pub enum Want {
    /// These folders, each for everything in it.
    Dirs(Vec<PathBuf>),
    /// A folder for everything in it, and for it or anything above it going.
    Folder(PathBuf),
    /// A folder that's gone: the nearest folder there, for the next name down appearing.
    Awaiting(PathBuf, OsString),
}

/// What each watch is for, as `drain` filters by: its folder, its watch, its mask, and the
/// names that count in it, for a watch that counts only some events.
#[derive(Default)]
struct Published {
    watches: Vec<(PathBuf, i32, WatchFlags)>,
    named: Vec<(i32, OsString)>,
}

/// The one owner of the watches: what the kernel holds for each, and the newest request
/// applied.
struct Owner {
    fd: Arc<OwnedFd>,
    published: Arc<Mutex<Published>>,
    /// What the kernel holds: each watch's folder and mask, set exactly, never added to.
    held: HashMap<i32, (PathBuf, WatchFlags)>,
    applied: u64,
}

/// One folder to watch, already looked up and held open with O_PATH, and what for: the union
/// of its roles, and the names that count in it if it's watched for less than everything.
struct Resolved {
    path: PathBuf,
    folder: OwnedFd,
    mask: WatchFlags,
    names: Vec<OsString>,
}

enum Cmd {
    Want {
        generation: u64,
        folders: Vec<Resolved>,
        done: Option<mpsc::Sender<()>>,
    },
    /// Watches the kernel has ended, as for a folder deleted, to forget.
    Ended(Vec<i32>),
}

/// How long a load waits for its folder to be watched before reading it, so a change between
/// the two isn't missed. A watch stuck on a dead mount can't keep a folder from showing
/// longer than this.
const WAIT_FOR_WATCH: Duration = Duration::from_millis(250);

/// Shareable between threads.
pub struct Watch {
    fd: Arc<OwnedFd>,
    published: Arc<Mutex<Published>>,
    /// The watch's own thread, for one made with `threaded`; else changes are made here.
    tx: Option<Mutex<mpsc::Sender<Cmd>>>,
    inline: Option<Mutex<Owner>>,
    /// The newest generation asked for, so `set_dirs` can ask for a newer one.
    newest: AtomicU64,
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
    Full,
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
            Role::Full => FULL,
            Role::Above => own,
            Role::Parent => own | WatchFlags::DELETE | WatchFlags::MOVED_TO,
            Role::LinkParent => {
                own | WatchFlags::DELETE | WatchFlags::MOVED_FROM | WatchFlags::MOVED_TO
            }
            Role::Awaiting => own | WatchFlags::CREATE | WatchFlags::MOVED_TO,
        }
    }
}

type Entry = (PathBuf, Role, Option<OsString>);

impl Want {
    /// Each folder to watch, opened, with the union of what it's watched for: a folder can be in
    /// two roles, as a link's folder can also be a folder above. This looks up paths, which can
    /// hang, so it runs on the thread asking.
    fn resolve(&self) -> Vec<Resolved> {
        use rustix::fs::{Mode, OFlags};
        let mut out: Vec<((u64, u64), Resolved)> = Vec::new();
        for (path, role, name) in self.entries() {
            #[cfg(test)]
            tests::resolving(&path);
            let Ok(folder) = rustix::fs::open(
                &path,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            ) else {
                continue;
            };
            let Ok(st) = rustix::fs::fstat(&folder) else {
                continue;
            };
            let key = (st.st_dev, st.st_ino);
            match out.iter_mut().find(|(k, _)| *k == key) {
                Some((_, r)) => {
                    r.mask |= role.mask();
                    r.names.extend(name);
                }
                None => out.push((
                    key,
                    Resolved {
                        path,
                        folder,
                        mask: role.mask(),
                        names: name.into_iter().collect(),
                    },
                )),
            }
        }
        out.into_iter().map(|(_, r)| r).collect()
    }

    /// Each folder to watch, what for, and the name that counts in it, if only one does.
    fn entries(&self) -> Vec<Entry> {
        match self {
            Want::Dirs(dirs) => dirs.iter().map(|d| (d.clone(), Role::Full, None)).collect(),
            Want::Awaiting(up, name) => vec![(up.clone(), Role::Awaiting, Some(name.clone()))],
            Want::Folder(dir) => {
                // The folders above are where the folder really is, with links resolved, so a
                // real folder renamed behind a link is noticed. A link on the path as typed is
                // watched for too, in the folder that holds it, with the folders above that.
                let real = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
                let mut out = vec![(dir.clone(), Role::Full, None)];
                out.extend(above(&real, true));
                for link in dir.ancestors().filter(|a| {
                    std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())
                }) {
                    let (Some(holder), Some(name)) = (link.parent(), link.file_name()) else {
                        continue;
                    };
                    let holder =
                        std::fs::canonicalize(holder).unwrap_or_else(|_| holder.to_path_buf());
                    out.push((holder.clone(), Role::LinkParent, Some(name.to_os_string())));
                    out.extend(above(&holder, false));
                }
                out
            }
        }
    }
}

/// Each folder above `dir` on the same disk. With `parent`, the first is watched as the
/// parent of `dir`, for its name.
fn above(dir: &Path, parent: bool) -> Vec<Entry> {
    use std::os::unix::fs::MetadataExt;
    let dev = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
    let Some(disk) = dev(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for a in dir.ancestors().skip(1) {
        if dev(a) != Some(disk) {
            break;
        }
        let role = if parent && out.is_empty() {
            Role::Parent
        } else {
            Role::Above
        };
        out.push((
            a.to_path_buf(),
            role,
            if role == Role::Parent {
                dir.file_name().map(OsStr::to_os_string)
            } else {
                None
            },
        ));
    }
    out
}

impl Owner {
    /// Makes the kernel hold exactly what was asked for. Each watch is added through the
    /// folder's `/proc/self/fd` link, set to its mask outright, and published as it's added,
    /// so `drain` counts what it hears at once. Adds come before removes, so nothing goes
    /// unwatched. The folders are let go of here, used.
    fn apply(&mut self, folders: Vec<Resolved>) {
        use std::os::fd::AsRawFd;
        let mut next: Vec<(PathBuf, i32, WatchFlags)> = Vec::with_capacity(folders.len());
        let mut named: Vec<(i32, OsString)> = Vec::new();
        for r in folders {
            // Without /proc, as in a container that doesn't mount it, by path, as before.
            let added = match inotify::add_watch(
                &*self.fd,
                format!("{}/self/fd/{}", proc_root(), r.folder.as_raw_fd()),
                r.mask,
            ) {
                Err(Errno::NOENT) => inotify::add_watch(&*self.fd, &r.path, r.mask),
                other => other,
            };
            let Ok(wd) = added else { continue };
            if let Ok(mut p) = self.published.lock() {
                p.watches.retain(|e| e.1 != wd);
                p.watches.push((r.path.clone(), wd, r.mask));
                p.named.retain(|e| e.0 != wd);
                p.named.extend(r.names.iter().map(|n| (wd, n.clone())));
            }
            named.extend(r.names.into_iter().map(|n| (wd, n)));
            next.push((r.path, wd, r.mask));
        }
        let old = std::mem::take(&mut self.held);
        self.held = next
            .iter()
            .map(|(p, wd, mask)| (*wd, (p.clone(), *mask)))
            .collect();
        for wd in old.keys().filter(|wd| !self.held.contains_key(wd)) {
            let _ = inotify::remove_watch(&*self.fd, *wd);
        }
        if let Ok(mut p) = self.published.lock() {
            *p = Published {
                watches: next,
                named,
            };
        }
    }

    fn handle(&mut self, cmd: Cmd) -> Option<mpsc::Sender<()>> {
        match cmd {
            Cmd::Want {
                generation,
                folders,
                done,
            } => {
                // One overtaken by a newer request already applied is dropped, and its folders
                // let go of.
                if generation >= self.applied {
                    self.applied = generation;
                    self.apply(folders);
                }
                done
            }
            Cmd::Ended(wds) => {
                for wd in wds {
                    self.held.remove(&wd);
                }
                None
            }
        }
    }
}

/// Where /proc is. A test can say it isn't there, on its own thread.
fn proc_root() -> &'static str {
    #[cfg(test)]
    if tests::NO_PROC.with(|n| n.get()) {
        return "/nonexistent-proc";
    }
    "/proc"
}

impl Watch {
    /// A watch changed only from one thread at a time, as a config folder's is: each change is
    /// made at once, on the caller's thread.
    pub fn new() -> rustix::io::Result<Self> {
        let fd = Arc::new(inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?);
        let published = Arc::new(Mutex::new(Published::default()));
        let owner = Owner {
            fd: fd.clone(),
            published: published.clone(),
            held: HashMap::new(),
            applied: 0,
        };
        Ok(Self {
            fd,
            published,
            tx: None,
            inline: Some(Mutex::new(owner)),
            newest: AtomicU64::new(0),
        })
    }

    /// A watch many loads ask of at once, with a thread of its own, `gannet-watch`, that makes
    /// every change. It ends when the watch is dropped.
    pub fn threaded() -> rustix::io::Result<Self> {
        let fd = Arc::new(inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?);
        let published = Arc::new(Mutex::new(Published::default()));
        let mut owner = Owner {
            fd: fd.clone(),
            published: published.clone(),
            held: HashMap::new(),
            applied: 0,
        };
        let (tx, rx) = mpsc::channel::<Cmd>();
        std::thread::Builder::new()
            .name("gannet-watch".into())
            .spawn(move || {
                while let Ok(first) = rx.recv() {
                    // Everything waiting, of which only the newest request is applied; the
                    // others' loads are told at once that theirs won't be.
                    let mut cmds = vec![first];
                    cmds.extend(rx.try_iter());
                    let newest = cmds
                        .iter()
                        .filter_map(|c| {
                            if let Cmd::Want { generation, .. } = c {
                                Some(*generation)
                            } else {
                                None
                            }
                        })
                        .max();
                    let mut done = Vec::new();
                    for cmd in cmds {
                        match cmd {
                            Cmd::Want { generation, .. } if Some(generation) != newest => {}
                            cmd => done.extend(owner.handle(cmd)),
                        }
                    }
                    for d in done {
                        let _ = d.send(());
                    }
                }
            })
            .map_err(|_| Errno::AGAIN)?;
        Ok(Self {
            fd,
            published,
            tx: Some(Mutex::new(tx)),
            inline: None,
            newest: AtomicU64::new(0),
        })
    }

    /// Watches what `want` asks for, in place of what was watched, unless a request with a
    /// newer `generation` came first. On a threaded watch, waits until it's in place, but no
    /// longer than `WAIT_FOR_WATCH`.
    pub fn want(&self, generation: u64, want: Want) {
        self.newest.fetch_max(generation, Ordering::Relaxed);
        // Looked up here, where a hang holds up only this request.
        let folders = want.resolve();
        if let Some(inline) = &self.inline {
            if let Ok(mut owner) = inline.lock() {
                owner.handle(Cmd::Want {
                    generation,
                    folders,
                    done: None,
                });
            }
            return;
        }
        let (done, wait) = mpsc::channel();
        let sent = self
            .tx
            .as_ref()
            .and_then(|tx| tx.lock().ok())
            .is_some_and(|tx| {
                tx.send(Cmd::Want {
                    generation,
                    folders,
                    done: Some(done),
                })
                .is_ok()
            });
        if sent {
            let _ = wait.recv_timeout(WAIT_FOR_WATCH);
        }
    }

    /// Watches these folders for entries changing, in place of what was watched. Folders
    /// already watched keep their watch, so no change there can slip by, and a path whose
    /// folder got replaced moves to the new one. One that can't be watched is skipped: the app
    /// still works, it just needs a manual reload.
    pub fn set_dirs<P: AsRef<Path>>(&self, dirs: &[P]) {
        let generation = self.newest.fetch_add(1, Ordering::Relaxed) + 1;
        self.want(
            generation,
            Want::Dirs(dirs.iter().map(|d| d.as_ref().to_path_buf()).collect()),
        );
    }

    /// The folders being watched, the folders above a folder watched for it going among them.
    pub fn watched(&self) -> Vec<PathBuf> {
        self.published
            .lock()
            .map(|p| p.watches.iter().map(|(path, ..)| path.clone()).collect())
            .unwrap_or_default()
    }

    /// Reads everything pending; true if anything changed. Removing a watch queues an
    /// "ignored" event, which isn't a change and doesn't count, and nor does anything in a
    /// folder watched for less than everything but it going or the name it's watched for. A
    /// watch the kernel ended itself is forgotten.
    pub fn drain(&self) -> bool {
        let mut ended = Vec::new();
        let any = {
            let Ok(published) = self.published.lock() else {
                return false;
            };
            let mut counts = |ev: &inotify::Event<'_>| {
                if ev.events().contains(ReadFlags::IGNORED) {
                    ended.push(ev.wd());
                    return false;
                }
                // Events were lost: one reload for all of them, as this returns once.
                if ev.events().contains(ReadFlags::QUEUE_OVERFLOW) {
                    return true;
                }
                match published.watches.iter().find(|(_, wd, _)| *wd == ev.wd()) {
                    // A watch not known here: one let go of since, or one being added. Counted,
                    // at the cost of a reload at worst, so nothing a new watch hears is lost.
                    None => true,
                    Some((_, _, mask)) if mask.contains(FULL) => true,
                    Some(_) => {
                        ev.events()
                            .intersects(ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF)
                            || published.named.iter().filter(|(wd, _)| *wd == ev.wd()).any(
                                |(_, name)| {
                                    ev.file_name()
                                        .is_some_and(|n| n.to_bytes() == name.as_bytes())
                                },
                            )
                    }
                }
            };
            let mut any = false;
            let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
            'read: loop {
                let mut reader = inotify::Reader::new(&*self.fd, &mut buf);
                match reader.next() {
                    Ok(ev) => {
                        any |= counts(&ev);
                        while let Ok(ev) = reader.next() {
                            any |= counts(&ev);
                        }
                    }
                    Err(Errno::INTR) => continue,
                    Err(_) => break 'read,
                }
            }
            any
        };
        if !ended.is_empty() {
            if let Some(inline) = &self.inline {
                if let Ok(mut owner) = inline.lock() {
                    owner.handle(Cmd::Ended(ended));
                }
            } else if let Some(tx) = self.tx.as_ref().and_then(|tx| tx.lock().ok()) {
                let _ = tx.send(Cmd::Ended(ended));
            }
        }
        any
    }

    /// What the kernel holds for each watch, read back from it, for tests: each watch's inode
    /// and its event mask.
    #[cfg(test)]
    fn kernel(&self) -> Vec<(u64, u32)> {
        use std::os::fd::AsRawFd;
        let text =
            std::fs::read_to_string(format!("/proc/self/fdinfo/{}", self.fd.as_raw_fd())).unwrap();
        let field = |line: &str, key: &str| {
            line.split_whitespace()
                .find_map(|f| f.strip_prefix(key))
                .map(str::to_string)
        };
        let mut out: Vec<(u64, u32)> = text
            .lines()
            .filter(|l| l.starts_with("inotify "))
            .filter_map(|l| {
                Some((
                    u64::from_str_radix(&field(l, "ino:")?, 16).ok()?,
                    u32::from_str_radix(&field(l, "mask:")?, 16).ok()?,
                ))
            })
            .collect();
        out.sort();
        out
    }
}

impl AsFd for Watch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_ref().as_fd()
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
        let w = Self {
            watch: Watch::new()?,
            config_home,
            folder,
        };
        w.rearm();
        Ok(w)
    }

    fn dir(&self) -> PathBuf {
        let dir = self.config_home.join(self.folder);
        if dir.is_dir() {
            dir
        } else {
            self.config_home.clone()
        }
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

    /// A folder whose lookup stands still until the test lets it go, as one on a dead mount
    /// does: the folder, and the gate, opened by sending to it.
    type Gate = Arc<Mutex<mpsc::Receiver<()>>>;
    static HANG: Mutex<Option<(PathBuf, Gate)>> = Mutex::new(None);

    pub(super) fn resolving(path: &Path) {
        let gate = HANG
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(p, _)| p == path)
            .map(|(_, g)| g.clone());
        if let Some(gate) = gate {
            let _ = gate.lock().unwrap().recv();
        }
    }

    #[test]
    fn a_load_stuck_looking_up_its_folder_holds_up_no_other() {
        let s = Scratch::new();
        let stuck = s.dir("dead-mount/folder");
        let other = s.dir("elsewhere");
        let (open, gate) = mpsc::channel();
        *HANG.lock().unwrap() = Some((stuck.clone(), Arc::new(Mutex::new(gate))));
        let w = Arc::new(Watch::threaded().unwrap());
        let w2 = w.clone();
        let stuck2 = stuck.clone();
        let hung = std::thread::spawn(move || w2.want(1, Want::Folder(stuck2)));
        std::thread::sleep(Duration::from_millis(50));
        // A later load of another folder is watched at once.
        let started = std::time::Instant::now();
        w.want(2, Want::Folder(other.clone()));
        let took = started.elapsed();
        let kernel = events_only(w.kernel());
        let _ = open.send(());
        hung.join().unwrap();
        *HANG.lock().unwrap() = None;
        // Well under the 250 ms it waited before, with room for a busy machine.
        assert!(
            took < Duration::from_millis(200),
            "the later load waited {took:?}"
        );
        assert_eq!(kernel, expected(&Want::Folder(other.clone())));
        // The stuck one, older, is dropped when it finally asks.
        assert_eq!(events_only(w.kernel()), expected(&Want::Folder(other)));
    }

    thread_local! {
        pub(super) static NO_PROC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn without_proc_a_folder_is_watched_by_its_path() {
        let s = Scratch::new();
        let d = s.dir("a/d");
        // An inline watch applies on this thread, where /proc is said to be missing.
        let w = Watch::new().unwrap();
        NO_PROC.with(|n| n.set(true));
        w.want(1, Want::Folder(d.clone()));
        NO_PROC.with(|n| n.set(false));
        assert_eq!(events_only(w.kernel()), expected(&Want::Folder(d)));
        s.file("a/d/new", b"");
        assert!(w.drain());
    }

    /// Watches a folder, as a load of it newer than any before does.
    fn folder(w: &Watch, p: &Path) {
        w.want(
            w.newest.load(Ordering::Relaxed) + 1,
            Want::Folder(p.to_path_buf()),
        );
    }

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
        let before = w.published.lock().unwrap().watches[0].1;
        w.set_dirs(&[a.path(), b.path()]);
        let current = w.published.lock().unwrap();
        let current = &current.watches;
        assert_eq!(
            current.iter().find(|(p, ..)| p == a.path()).unwrap().1,
            before
        );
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
        w.want(0, Want::Dirs(vec![b.path().to_path_buf()]));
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
        folder(&w, &d);
        s.file("beside", b"");
        std::fs::remove_file(s.path().join("beside")).unwrap();
        s.dir("other");
        std::fs::remove_dir(s.path().join("other")).unwrap();
        assert!(!w.drain(), "a change beside it isn't one");
        std::fs::remove_dir(&d).unwrap();
        assert!(
            w.drain(),
            "deleted while held open, so the folder itself heard nothing"
        );
        drop(held);
        // Moving it away is noticed too.
        let d = s.dir("again");
        folder(&w, &d);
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
        folder(&w, &d);
        // Every folder above it on the same disk, up to the top of the disk.
        let above: Vec<PathBuf> = d
            .ancestors()
            .skip(1)
            .take_while(|a| dev(a) == dev(&d))
            .map(Path::to_path_buf)
            .collect();
        assert!(above.len() >= 3, "{above:?}");
        assert_eq!(
            w.watched(),
            std::iter::once(d.clone()).chain(above).collect::<Vec<_>>()
        );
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
        folder(&w, &shown);
        // A load of the folder below, overtaken while it set its watches, which would have
        // watched the folder showing only for the way down.
        w.want(0, Want::Folder(PathBuf::from(&below)));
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
        folder(&w, &shown);
        w.drain();
        std::fs::rename(s.path().join("real"), s.path().join("renamed")).unwrap();
        assert!(w.drain());
        drop(held);
    }

    /// Whether the kernel has queued anything, which would wake the window, counted or not.
    fn queued(w: &Watch) -> bool {
        use rustix::event::{PollFd, PollFlags, poll};
        let mut fds = [PollFd::new(&*w.fd, PollFlags::IN)];
        poll(
            &mut fds,
            Some(&rustix::time::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            }),
        )
        .unwrap()
            > 0
    }

    #[test]
    fn changes_beside_the_folders_above_dont_wake_the_window_at_all() {
        let s = Scratch::new();
        let d = s.dir("a/b/c");
        let held = std::fs::File::open(&d).unwrap();
        let w = Watch::new().unwrap();
        folder(&w, &d);
        w.drain();
        // Beside a folder two above, and at the top of the scratch folder.
        s.file("a/x", b"");
        std::fs::rename(s.path().join("a/x"), s.path().join("a/y")).unwrap();
        std::fs::remove_file(s.path().join("a/y")).unwrap();
        s.dir("top");
        std::fs::remove_dir(s.path().join("top")).unwrap();
        assert!(
            !queued(&w),
            "a change beside a folder above woke the window"
        );
        // Opening a folder below the one showing narrows the one showing to what its parent's
        // watch needs: a file made and written there no longer counts.
        let e = s.dir("a/b/c/e");
        folder(&w, &e);
        w.drain();
        s.file("a/b/c/new", b"written");
        assert!(
            !queued(&w),
            "the folder above, once the one showing, still wakes the window"
        );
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
            folder(&w, &d);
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
                assert!(
                    !w.drain(),
                    "a change beside the folder in its parent counted"
                );
            } else {
                assert!(
                    !queued(&w),
                    "a change in {at:?}, above the parent, woke the window"
                );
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
        folder(&w, &s.path().join("a/b/c"));
        w.want(0, Want::Folder(PathBuf::from(&s.path().join("a/b"))));
        w.drain();
        s.file("a/unrelated", b"x");
        std::fs::remove_file(s.path().join("a/unrelated")).unwrap();
        s.file("a/b/new", b"written");
        assert!(
            !queued(&w),
            "the overtaken load left a folder above watched for more"
        );
    }

    #[test]
    fn a_gone_folders_nearest_folder_wakes_the_window_only_for_its_name() {
        let s = Scratch::new();
        let w = Watch::new().unwrap();
        w.want(
            w.newest.load(Ordering::Relaxed) + 1,
            Want::Awaiting(s.path().to_path_buf(), "Projects".into()),
        );
        s.file("other", b"x");
        std::fs::rename(s.path().join("other"), s.path().join("moved")).unwrap();
        std::fs::remove_file(s.path().join("moved")).unwrap();
        assert!(!w.drain(), "an unrelated change counted");
        s.dir("Projects");
        assert!(w.drain(), "the folder made again");
        let (a, b) = (Scratch::new(), Scratch::new());
        let x = b.dir("x");
        let w = Watch::new().unwrap();
        w.want(
            w.newest.load(Ordering::Relaxed) + 1,
            Want::Awaiting(a.path().to_path_buf(), "Projects".into()),
        );
        std::fs::rename(&x, a.path().join("Projects")).unwrap();
        assert!(w.drain(), "a folder moved in under the name");
        // Only the folder's own name and it going wake it at all: creating a file there does.
        let w = Watch::new().unwrap();
        w.want(
            w.newest.load(Ordering::Relaxed) + 1,
            Want::Awaiting(a.path().to_path_buf(), "Other".into()),
        );
        a.file("new", b"x");
        assert!(
            queued(&w),
            "a create beside it does wake the window: it's watched for CREATE"
        );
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
        folder(&w, &shown);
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
            folder(&w, p);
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

    /// What the kernel should hold for `want`: each folder's inode and event mask.
    fn expected(want: &Want) -> Vec<(u64, u32)> {
        use std::os::unix::fs::MetadataExt;
        let mut out: Vec<(u64, u32)> = Vec::new();
        for (p, role, _) in want.entries() {
            let ino = std::fs::metadata(&p).unwrap().ino();
            let bits = (role.mask() - WatchFlags::ONLYDIR).bits();
            match out.iter_mut().find(|e| e.0 == ino) {
                Some(e) => e.1 |= bits,
                None => out.push((ino, bits)),
            }
        }
        out.sort();
        out
    }

    fn events_only(k: Vec<(u64, u32)>) -> Vec<(u64, u32)> {
        k.into_iter()
            .map(|(ino, m)| (ino, m & WatchFlags::ALL_EVENTS.bits()))
            .collect()
    }

    #[test]
    fn the_watch_thread_ends_up_with_exactly_the_newest_request() {
        let s = Scratch::new();
        let d = s.dir("a/d");
        let e = s.dir("a/d/e");
        let w = Arc::new(Watch::threaded().unwrap());
        for round in 0..50u64 {
            // The newest widens d to everything, while an older one, sent at the same moment
            // from another thread, wanted d only as a folder above e.
            let (newer, older) = (round * 2 + 2, round * 2 + 1);
            let w2 = w.clone();
            let e2 = e.clone();
            let t = std::thread::spawn(move || w2.want(older, Want::Folder(e2)));
            w.want(newer, Want::Folder(d.clone()));
            t.join().unwrap();
            w.want(newer, Want::Folder(d.clone()));
            assert_eq!(
                events_only(w.kernel()),
                expected(&Want::Folder(d.clone())),
                "round {round}"
            );
        }
    }

    #[test]
    fn a_folder_made_again_between_two_requests_is_watched_and_the_old_watch_forgotten() {
        let s = Scratch::new();
        let x = s.dir("x");
        let w = Watch::threaded().unwrap();
        w.want(1, Want::Folder(x.clone()));
        std::fs::remove_dir(&x).unwrap();
        std::fs::create_dir(&x).unwrap();
        w.want(2, Want::Folder(x.clone()));
        // The kernel ended the old folder's watch; reading says so, and it's forgotten.
        assert!(w.drain());
        w.want(3, Want::Folder(x.clone()));
        assert_eq!(events_only(w.kernel()), expected(&Want::Folder(x.clone())));
        s.file("x/new", b"");
        assert!(w.drain(), "the folder made again is watched");
    }

    #[test]
    fn an_inline_watch_ends_up_with_exactly_the_newest_request_too() {
        let s = Scratch::new();
        let d = s.dir("a/d");
        let e = s.dir("a/d/e");
        let w = Watch::new().unwrap();
        w.want(2, Want::Folder(d.clone()));
        w.want(1, Want::Folder(e));
        assert_eq!(events_only(w.kernel()), expected(&Want::Folder(d)));
    }
}
