//! The order each folder was last sorted in, kept between runs in
//! `$XDG_STATE_HOME/gannet/sorts`.
//!
//! A folder with no order of its own takes the nearest folder above it that has one, so sorting
//! a folder sorts everything inside it too. Downloads, Pictures and Videos start newest first,
//! as if that had been chosen for them. Choosing the order a folder would get anyway forgets its
//! own, so a later change above it reaches it again.
//!
//! The file is one folder per line: the key, the direction, then the path, with `\` and newlines
//! escaped so any path fits on one line. Lines are oldest first; past [`LIMIT`] the folders
//! sorted longest ago are dropped.

use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use crate::listing::{SortKey, SortSpec};

/// The most folders remembered.
pub const LIMIT: usize = 1000;

/// How long a sort keypress waits for another window to finish saving before it leaves the save
/// to a thread of its own. Missing it loses nothing, so it's short.
const LOCK_WAIT: Duration = Duration::from_millis(100);

/// How long dropping waits for saves still queued behind the lock, so closing a window just after
/// sorting keeps the sort unless the lock is stuck.
const DROP_WAIT: Duration = Duration::from_secs(1);

const HEADER: &[u8] = b"# Gannet folder sorts, oldest first: key, direction, folder\n";

pub struct FolderSorts {
    /// Where they're kept, or `None` to keep them only while running.
    file: Option<PathBuf>,
    /// Folders that start newest first.
    newest_first: Vec<PathBuf>,
    /// Oldest first, with the queued saves applied.
    saved: Vec<(PathBuf, SortSpec)>,
    /// The file's inode, modification time and length when it was last read, to notice another
    /// window's changes. Every save renames a new file into place, so the inode usually changes
    /// even when two saves land within one tick of the clock with the same length. An inode can
    /// be reused, so this is a best effort: a missed change shows at the next one.
    seen: Option<(u64, SystemTime, u64)>,
    /// Saves that found the lock busy, shared with the thread that makes them once it's free.
    queue: Arc<(Mutex<Queue>, Condvar)>,
    /// Whether that thread has been started.
    saver: bool,
}

#[derive(Default)]
struct Queue {
    /// Oldest first.
    sets: Vec<(PathBuf, SortSpec)>,
    /// How many times the thread has saved, so a read that overlaps one can be told.
    saves: u64,
    /// Set when the `FolderSorts` is dropped, so the thread stops once the queue is empty.
    closed: bool,
}

enum Lock {
    Held(std::fs::File),
    /// Another window has it.
    Busy,
    /// Locking doesn't work here, perhaps because the folder can't be written.
    Unavailable,
}

impl FolderSorts {
    /// Remembers sorts only while running, with no folders newest first.
    pub fn in_memory() -> Self {
        Self {
            file: None,
            newest_first: Vec::new(),
            saved: Vec::new(),
            seen: None,
            queue: Arc::default(),
            saver: false,
        }
    }

    pub fn new(file: PathBuf, newest_first: Vec<PathBuf>) -> Self {
        let mut s = Self {
            file: Some(file),
            newest_first,
            saved: Vec::new(),
            seen: None,
            queue: Arc::default(),
            saver: false,
        };
        s.refresh();
        s
    }

    /// The order to show `dir` in.
    pub fn for_dir(&mut self, dir: &Path) -> SortSpec {
        self.refresh();
        lookup(&self.saved, &self.newest_first, dir)
    }

    /// Remembers that `dir` was sorted in `spec`. Errors are ignored: the sort still applies,
    /// it just won't be there next time.
    ///
    /// This runs on a keypress, so it waits for the lock only for [`LOCK_WAIT`]. If another
    /// window still has it, a thread waits for it instead and saves then, re-reading the file
    /// first so the other window's folders are kept. Until then this window shows the sort as
    /// if it were saved.
    pub fn set(&mut self, dir: &Path, spec: SortSpec) {
        // Saves already queued go first, so this one can't land before them.
        let lock = if self.file.is_some() && !queue(&self.queue).sets.is_empty() {
            Lock::Busy
        } else {
            self.lock()
        };
        // Another window may have saved since this one last looked.
        self.refresh();
        set(&mut self.saved, &self.newest_first, dir, spec);
        match lock {
            Lock::Held(_lock) => self.save(),
            Lock::Unavailable => self.save(),
            Lock::Busy => self.queue_save(dir, spec),
        }
    }

    /// An exclusive lock on a file beside the sorts, released when it's dropped, if it can be had
    /// within [`LOCK_WAIT`].
    fn lock(&self) -> Lock {
        let Some(f) = self.file.as_deref().and_then(lock_file) else {
            return Lock::Unavailable;
        };
        let give_up = Instant::now() + LOCK_WAIT;
        // SAFETY: the descriptor is open for as long as `f` lives.
        while unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if e.kind() != std::io::ErrorKind::WouldBlock {
                return Lock::Unavailable;
            }
            if Instant::now() >= give_up {
                return Lock::Busy;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Lock::Held(f)
    }

    /// Leaves saving `dir` to the thread, starting it if need be.
    fn queue_save(&mut self, dir: &Path, spec: SortSpec) {
        let Some(file) = &self.file else { return };
        if !self.saver {
            let (file, newest_first, q) =
                (file.clone(), self.newest_first.clone(), self.queue.clone());
            if std::thread::Builder::new()
                .name("folder-sorts".into())
                .spawn(move || save_when_free(&file, &newest_first, &q))
                .is_err()
            {
                // No thread: save without the lock rather than not at all.
                self.save();
                return;
            }
            self.saver = true;
        }
        queue(&self.queue).sets.push((dir.to_path_buf(), spec));
        self.queue.1.notify_all();
    }

    /// Reads the file again if another window has changed it, keeping the queued saves on top.
    fn refresh(&mut self) {
        let Some(file) = self.file.clone() else {
            return;
        };
        loop {
            let saves = queue(&self.queue).saves;
            let stamp = self.stamp();
            // Unchanged, or still missing: what's in memory is all there is.
            if stamp == self.seen {
                return;
            }
            let mut saved = match std::fs::read(&file) {
                Ok(b) => parse(&b),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                // A read that fails for another reason says nothing about what's saved, so keep
                // what's known and try again next time; clearing it would make the next save
                // forget the rest.
                Err(_) => return,
            };
            let q = queue(&self.queue);
            // The thread saved while this read, and may have taken its sorts off the queue after
            // the read missed them, so read again.
            if q.saves != saves {
                continue;
            }
            for (dir, spec) in &q.sets {
                set(&mut saved, &self.newest_first, dir, *spec);
            }
            drop(q);
            self.saved = saved;
            self.seen = stamp;
            return;
        }
    }

    fn stamp(&self) -> Option<(u64, SystemTime, u64)> {
        let m = std::fs::metadata(self.file.as_ref()?).ok()?;
        Some((m.ino(), m.modified().ok()?, m.len()))
    }

    fn save(&mut self) {
        let Some(file) = &self.file else { return };
        write(file, &self.saved);
        self.seen = self.stamp();
    }

    /// Waits up to `limit` for the queued saves, and says whether they're all done.
    fn wait_for_saves(&self, limit: Duration) -> bool {
        let (q, cv) = &*self.queue;
        let q = cv
            .wait_timeout_while(
                q.lock().unwrap_or_else(PoisonError::into_inner),
                limit,
                |q| !q.sets.is_empty(),
            )
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        q.sets.is_empty()
    }
}

impl Drop for FolderSorts {
    fn drop(&mut self) {
        queue(&self.queue).closed = true;
        self.queue.1.notify_all();
        // A lock that's stuck keeps the thread waiting after this gives up; the process may end
        // first, and then those sorts aren't saved.
        self.wait_for_saves(DROP_WAIT);
    }
}

fn queue(q: &(Mutex<Queue>, Condvar)) -> MutexGuard<'_, Queue> {
    q.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The file beside the sorts that saving locks, opened.
fn lock_file(file: &Path) -> Option<std::fs::File> {
    let dir = file.parent()?;
    let _ = std::fs::create_dir_all(dir);
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".sorts.lock"))
        .ok()
}

/// The thread that saves the sorts queued behind a busy lock. It waits for the lock as long as it
/// takes, then saves everything queued so far on top of the file as it is then.
fn save_when_free(file: &Path, newest_first: &[PathBuf], q: &(Mutex<Queue>, Condvar)) {
    loop {
        {
            let guard =
                q.1.wait_while(queue(q), |q| q.sets.is_empty() && !q.closed)
                    .unwrap_or_else(PoisonError::into_inner);
            if guard.sets.is_empty() {
                return;
            }
        }
        let lock = lock_file(file);
        if let Some(f) = &lock {
            // SAFETY: the descriptor is open for as long as `f` lives.
            while unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
            }
        }
        // Taken once the lock is held, so any queued while waiting go in this save too.
        let sets = queue(q).sets.clone();
        let saved = match std::fs::read(file) {
            Ok(b) => Some(parse(&b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
            // Saving without knowing what's there could drop other windows' folders, so these
            // sorts aren't saved, as when writing fails.
            Err(_) => None,
        };
        if let Some(mut saved) = saved {
            for (dir, spec) in &sets {
                set(&mut saved, newest_first, dir, *spec);
            }
            write(file, &saved);
        }
        let mut guard = queue(q);
        guard.sets.drain(..sets.len());
        guard.saves += 1;
        drop(guard);
        drop(lock);
        q.1.notify_all();
    }
}

/// Records that `dir` was sorted in `spec`, forgetting its own order if that's what it would get
/// anyway.
fn set(saved: &mut Vec<(PathBuf, SortSpec)>, newest_first: &[PathBuf], dir: &Path, spec: SortSpec) {
    saved.retain(|(p, _)| p != dir);
    if lookup(saved, newest_first, dir) != spec {
        saved.push((dir.to_path_buf(), spec));
        let over = saved.len().saturating_sub(LIMIT);
        saved.drain(..over);
    }
}

/// The nearest order at or above `dir`.
fn lookup(saved: &[(PathBuf, SortSpec)], newest_first: &[PathBuf], dir: &Path) -> SortSpec {
    for d in dir.ancestors() {
        if let Some((_, s)) = saved.iter().rev().find(|(p, _)| p == d) {
            return *s;
        }
        if newest_first.iter().any(|p| p == d) {
            return SortSpec {
                key: SortKey::Modified,
                descending: true,
            };
        }
    }
    SortSpec::default()
}

/// Writes the sorts to `file`. Errors are ignored, as for [`FolderSorts::set`].
fn write(file: &Path, saved: &[(PathBuf, SortSpec)]) {
    let Some(dir) = file.parent() else { return };
    let _ = std::fs::create_dir_all(dir);
    // Written beside it and renamed over it, so a reader never sees half a file. Flushed to the
    // disk first, or a power cut after the rename could leave it empty. With the lock held only
    // one save runs at a time, so the name only differs between processes; two saves made
    // without it, where locking doesn't work, can still trip over each other.
    let tmp = dir.join(format!(".sorts.{}", std::process::id()));
    let ok = std::fs::File::create(&tmp)
        .and_then(|mut f| f.write_all(&format(saved)).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::rename(&tmp, file));
    if ok.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn key_word(k: SortKey) -> &'static str {
    match k {
        SortKey::Name => "name",
        SortKey::Size => "size",
        SortKey::Modified => "modified",
    }
}

fn format(saved: &[(PathBuf, SortSpec)]) -> Vec<u8> {
    let mut out = HEADER.to_vec();
    for (path, spec) in saved {
        out.extend_from_slice(key_word(spec.key).as_bytes());
        out.extend_from_slice(if spec.descending { b" desc " } else { b" asc " });
        for &b in path.as_os_str().as_bytes() {
            match b {
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\n' => out.extend_from_slice(b"\\n"),
                _ => out.push(b),
            }
        }
        out.push(b'\n');
    }
    out
}

/// Reads the file. Lines it doesn't understand, perhaps from a newer Gannet, are skipped.
fn parse(text: &[u8]) -> Vec<(PathBuf, SortSpec)> {
    let mut out: Vec<(PathBuf, SortSpec)> = Vec::new();
    for line in text.split(|&b| b == b'\n') {
        let mut parts = line.splitn(3, |&b| b == b' ');
        let (Some(key), Some(dir), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let key = match key {
            b"name" => SortKey::Name,
            b"size" => SortKey::Size,
            b"modified" => SortKey::Modified,
            _ => continue,
        };
        let descending = match dir {
            b"asc" => false,
            b"desc" => true,
            _ => continue,
        };
        let Some(path) = unescape(path) else { continue };
        if !path.is_absolute() {
            continue;
        }
        out.retain(|(p, _)| *p != path);
        out.push((path, SortSpec { key, descending }));
    }
    let over = out.len().saturating_sub(LIMIT);
    out.drain(..over);
    out
}

fn unescape(s: &[u8]) -> Option<PathBuf> {
    let mut out = Vec::with_capacity(s.len());
    let mut it = s.iter();
    while let Some(&b) = it.next() {
        if b == b'\\' {
            match it.next()? {
                b'\\' => out.push(b'\\'),
                b'n' => out.push(b'\n'),
                _ => return None,
            }
        } else {
            out.push(b);
        }
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    const NAME: SortSpec = SortSpec {
        key: SortKey::Name,
        descending: false,
    };
    const NEWEST: SortSpec = SortSpec {
        key: SortKey::Modified,
        descending: true,
    };
    const BIGGEST: SortSpec = SortSpec {
        key: SortKey::Size,
        descending: true,
    };

    #[test]
    fn folders_take_the_nearest_order_above_them() {
        let s = Scratch::new();
        let file = s.path().join("state/gannet/sorts");
        let mut f = FolderSorts::new(file.clone(), Vec::new());
        assert_eq!(f.for_dir(Path::new("/a/b")), NAME);
        f.set(Path::new("/a"), BIGGEST);
        assert_eq!(f.for_dir(Path::new("/a/b/c")), BIGGEST);
        f.set(Path::new("/a/b"), NAME);
        f.set(Path::new("/a"), NEWEST);
        assert_eq!(f.for_dir(Path::new("/a/b")), NAME);
        assert_eq!(f.for_dir(Path::new("/a/x")), NEWEST);
        // And again from the file, as the next run would.
        let mut again = FolderSorts::new(file, Vec::new());
        assert_eq!(again.for_dir(Path::new("/a/b/c")), NAME);
        assert_eq!(again.for_dir(Path::new("/a/x")), NEWEST);
    }

    #[test]
    fn choosing_what_a_folder_would_get_anyway_forgets_it() {
        let s = Scratch::new();
        let file = s.path().join("sorts");
        let mut f = FolderSorts::new(file.clone(), Vec::new());
        f.set(Path::new("/a"), BIGGEST);
        f.set(Path::new("/a/b"), NEWEST);
        f.set(Path::new("/a/b"), BIGGEST);
        f.set(Path::new("/c"), NAME);
        assert_eq!(f.saved, vec![(PathBuf::from("/a"), BIGGEST)]);
        f.set(Path::new("/a"), NEWEST);
        assert_eq!(f.for_dir(Path::new("/a/b")), NEWEST);
        assert_eq!(parse(&std::fs::read(file).unwrap()).len(), 1);
    }

    #[test]
    fn downloads_starts_newest_first_until_sorted() {
        let s = Scratch::new();
        let mut f = FolderSorts::new(s.path().join("sorts"), vec![PathBuf::from("/h/Downloads")]);
        assert_eq!(f.for_dir(Path::new("/h/Downloads")), NEWEST);
        assert_eq!(f.for_dir(Path::new("/h/Downloads/sub")), NEWEST);
        assert_eq!(f.for_dir(Path::new("/h/Documents")), NAME);
        // A sort chosen higher up doesn't reach past it.
        f.set(Path::new("/h"), BIGGEST);
        assert_eq!(f.for_dir(Path::new("/h/Downloads")), NEWEST);
        f.set(Path::new("/h/Downloads"), NAME);
        assert_eq!(f.for_dir(Path::new("/h/Downloads/sub")), NAME);
        f.set(Path::new("/h/Downloads"), NEWEST);
        assert_eq!(f.saved, vec![(PathBuf::from("/h"), BIGGEST)]);
    }

    #[test]
    fn odd_paths_round_trip() {
        let odd = PathBuf::from(std::ffi::OsString::from_vec(
            b"/x/new\nline \\back\\n \xff\xfe".to_vec(),
        ));
        let saved = vec![(odd.clone(), BIGGEST), (PathBuf::from("/plain"), NEWEST)];
        assert_eq!(parse(&format(&saved)), saved);
        assert_eq!(format(&saved).iter().filter(|&&b| b == b'\n').count(), 3);
    }

    #[test]
    fn unknown_lines_are_skipped() {
        let text = b"# note\nkind asc /a\nsize sideways /b\nsize desc relative\nsize desc /bad\\q\nmodified desc /ok\n\n";
        assert_eq!(parse(text), vec![(PathBuf::from("/ok"), NEWEST)]);
    }

    #[test]
    fn the_folders_sorted_longest_ago_go_first() {
        let mut f = FolderSorts::in_memory();
        for i in 0..LIMIT + 5 {
            f.set(&PathBuf::from(format!("/d{i}")), BIGGEST);
        }
        f.set(Path::new("/d5"), NEWEST);
        assert_eq!(f.saved.len(), LIMIT);
        assert_eq!(f.for_dir(Path::new("/d4")), NAME);
        assert_eq!(f.for_dir(Path::new("/d6")), BIGGEST);
        assert_eq!(f.saved.last().unwrap(), &(PathBuf::from("/d5"), NEWEST));
    }

    #[test]
    fn another_windows_change_is_seen() {
        let s = Scratch::new();
        let file = s.path().join("sorts");
        let mut one = FolderSorts::new(file.clone(), Vec::new());
        let mut two = FolderSorts::new(file, Vec::new());
        one.set(Path::new("/a"), BIGGEST);
        assert_eq!(two.for_dir(Path::new("/a")), BIGGEST);
        // Saving keeps the other window's folders.
        two.set(Path::new("/b"), NEWEST);
        assert_eq!(one.for_dir(Path::new("/a")), BIGGEST);
        assert_eq!(one.for_dir(Path::new("/b")), NEWEST);
    }

    #[test]
    fn a_failed_read_keeps_what_was_saved() {
        let s = Scratch::new();
        let file = s.path().join("sorts");
        let mut f = FolderSorts::new(file.clone(), Vec::new());
        f.set(Path::new("/a"), BIGGEST);
        // Something that can't be read where the file was: reading it fails, but not as missing.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_eq!(f.for_dir(Path::new("/a")), BIGGEST);
        // Once it reads again, the file is what counts.
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, format(&[(PathBuf::from("/a"), NEWEST)])).unwrap();
        assert_eq!(f.for_dir(Path::new("/a")), NEWEST);
    }

    #[test]
    fn windows_saving_at_once_keep_each_others_folders() {
        let s = Scratch::new();
        let file = s.path().join("sorts");
        let threads: Vec<_> = (0..2)
            .map(|t| {
                let file = file.clone();
                std::thread::spawn(move || {
                    let mut f = FolderSorts::new(file, Vec::new());
                    for i in 0..60 {
                        f.set(&PathBuf::from(format!("/t{t}/d{i}")), BIGGEST);
                    }
                    // A save that found the lock busy is made by a thread; wait for it however
                    // slow the machine is.
                    assert!(f.wait_for_saves(Duration::from_secs(60)));
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(parse(&std::fs::read(&file).unwrap()).len(), 120);
    }

    #[test]
    fn a_stuck_lock_does_not_hold_up_sorting_or_lose_the_sort() {
        let s = Scratch::new();
        let file = s.path().join("sorts");
        let mut f = FolderSorts::new(file.clone(), Vec::new());
        // Another window holding the lock and not letting go.
        let other = lock_file(&file).unwrap();
        // SAFETY: the descriptor is open for as long as `other` lives.
        assert_eq!(unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX) }, 0);
        let start = Instant::now();
        f.set(Path::new("/a"), BIGGEST);
        f.set(Path::new("/b"), NEWEST);
        // Each keypress waits only for LOCK_WAIT, and the second doesn't wait at all. The bound is
        // loose for a busy machine, but still under the 2 s the two took when each waited 1 s.
        assert!(
            start.elapsed() < Duration::from_millis(1500),
            "sorting took {:?}",
            start.elapsed()
        );
        assert_eq!(f.for_dir(Path::new("/a")), BIGGEST);
        assert!(!file.exists());
        // The other window saves its own folder, then lets go.
        std::fs::write(
            &file,
            format(&[(PathBuf::from("/c"), NAME), (PathBuf::from("/d"), BIGGEST)]),
        )
        .unwrap();
        assert_eq!(f.for_dir(Path::new("/b")), NEWEST);
        assert_eq!(f.for_dir(Path::new("/d")), BIGGEST);
        drop(other);
        assert!(f.wait_for_saves(Duration::from_secs(60)));
        assert_eq!(
            parse(&std::fs::read(&file).unwrap()),
            vec![
                (PathBuf::from("/c"), NAME),
                (PathBuf::from("/d"), BIGGEST),
                (PathBuf::from("/a"), BIGGEST),
                (PathBuf::from("/b"), NEWEST)
            ]
        );
        // And the next sort saves straight away again.
        f.set(Path::new("/e"), BIGGEST);
        assert_eq!(parse(&std::fs::read(&file).unwrap()).len(), 5);
    }

    #[test]
    fn a_queued_save_that_cant_read_the_file_leaves_it_alone() {
        use std::os::unix::fs::PermissionsExt;
        let s = Scratch::new();
        let file = s.path().join("sorts");
        let mut f = FolderSorts::new(file.clone(), Vec::new());
        f.set(Path::new("/a"), BIGGEST);
        let other = lock_file(&file).unwrap();
        // SAFETY: the descriptor is open for as long as `other` lives.
        assert_eq!(unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX) }, 0);
        f.set(Path::new("/b"), NEWEST);
        // Another window saves, and the file can't be read when the lock is let go.
        std::fs::write(&file, format(&[(PathBuf::from("/x"), BIGGEST)])).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root can read it anyway.
        let unreadable = std::fs::File::open(&file).is_err();
        drop(other);
        assert!(f.wait_for_saves(Duration::from_secs(60)));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        if unreadable {
            assert_eq!(
                parse(&std::fs::read(&file).unwrap()),
                vec![(PathBuf::from("/x"), BIGGEST)]
            );
        }
    }

    #[test]
    fn an_unwritable_file_still_sorts_while_running() {
        let s = Scratch::new();
        s.file("blocker", b"");
        let mut f = FolderSorts::new(s.path().join("blocker/sorts"), Vec::new());
        f.set(Path::new("/a"), BIGGEST);
        assert_eq!(f.for_dir(Path::new("/a")), BIGGEST);
    }
}
