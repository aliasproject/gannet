//! Archives: which files Gannet unpacks itself rather than handing to another app, what the
//! folder they unpack into is called, and running `bsdtar` (from libarchive, which pacman
//! itself needs) to unpack one, or to make a zip.
//!
//! `bsdtar` runs in the jail Gannet uses for outside programs (see `jail`). It reads the
//! archive on stdin and writes only to the one folder it unpacks into, which is bound in
//! already open, and to scratch space that exists only inside the jail. It sees no other file
//! of the user's, and no network.
//!
//! `bsdtar` refuses, by default, any entry whose path has a `..` in it, and any entry that
//! would be written through a symlink, so nothing lands outside the folder it's given. It takes
//! a leading `/` off an absolute path, which keeps that inside the folder too. It does make
//! symlinks that point outside, so once it's done every symlink in the folder that will be put in
//! place is checked, and one that points anywhere but inside it is refused too. Any refusal makes the whole archive fail, and
//! the caller removes what was unpacked.
//!
//! Making a zip, `bsdtar` sees the folder the items are in, read-only, and writes the zip to a
//! hidden file Gannet opened for it, bound in at `/zip` as the one file it can write.
//!
//! A small archive can unpack to far more than it holds: a zip bomb. So unpacking has
//! [`Limits`]. bsdtar may use only so much memory, it stops before the disk is nearly full, and
//! once it has written far more than the archive's size, it pauses while the user is asked
//! whether to keep going. There's no limit on time: a real archive can take a long time.
//!
//! Before that, a zip, 7z or rar, which has an index of its sizes, is listed by `bsdtar` in the
//! same jail, with no folder of the user's bound in. If what it says it holds won't fit, it
//! doesn't start, and says so at once rather than partway through.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// The endings of the archives Gannet unpacks, longest first so `.tar.gz` wins over `.gz`.
/// Plain `.gz` or `.xz` files hold one compressed file rather than a folder of them, and
/// zip-based documents (`.docx`, `.jar`, `.apk`) belong to their own apps, so neither is here.
/// Disk images and packages aren't either: those are usually written to a drive or installed.
const ENDINGS: &[&str] = &[
    ".tar.gz",
    ".tar.bz2",
    ".tar.xz",
    ".tar.zst",
    ".tar.lz",
    ".tar.lzma",
    ".tar.z",
    ".tgz",
    ".tbz2",
    ".tbz",
    ".txz",
    ".tzst",
    ".tlz",
    ".tar",
    ".zip",
    ".7z",
    ".rar",
    ".cpio",
];

/// Where `bsdtar` is installed.
pub const BSDTAR: &str = "/usr/bin/bsdtar";
/// Where the program is inside the jail, as it's bound there from wherever it is outside.
const JAILED_TOOL: &str = "/tool/bsdtar";
/// Where the folder it unpacks into, or makes a zip from, is inside the jail.
const JAILED_OUT: &str = "/out";
/// The descriptor that folder is on when bubblewrap binds it.
const FD_OUT: libc::c_int = 3;
/// Where the zip it makes is inside the jail, and the descriptor it's on when bubblewrap binds it.
const JAILED_ZIP: &str = "/zip";
const FD_ZIP: libc::c_int = 4;

/// What unpacking lets bsdtar do. Tests lower them, to make a bomb of a few MiB.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The free space it keeps on the disk it unpacks to: `keep_free_percent` of the disk, but no
    /// more than `keep_free_most` and no less than `keep_free`. The cap is for big disks, where 5%
    /// would turn every extract away with hundreds of GB still free.
    pub keep_free: u64,
    pub keep_free_percent: u64,
    pub keep_free_most: u64,
    /// Once it has written more than `ask_after`, and that's more than `ask_ratio` times as much
    /// as it has read, it asks whether to keep going. A job asks once: its caller answers for the
    /// archives after.
    pub ask_after: u64,
    pub ask_ratio: u64,
    /// The address space bsdtar may have, in the jail. bsdtar streams, and decompresses on one
    /// thread, so a real archive stays far below it: xz's largest dictionary is 1.5 GiB.
    pub memory: u64,
}

impl Limits {
    /// The free space to keep on a disk of `size` bytes.
    fn keep_for(&self, size: u64) -> u64 {
        (size / 100)
            .saturating_mul(self.keep_free_percent)
            .min(self.keep_free_most)
            .max(self.keep_free)
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            keep_free: 1 << 30,
            keep_free_percent: 5,
            keep_free_most: 10 << 30,
            ask_after: 1 << 30,
            ask_ratio: 100,
            memory: 2 << 30,
        }
    }
}

fn ending(name: &[u8]) -> Option<usize> {
    ENDINGS
        .iter()
        .find(|e| {
            name.len() > e.len() && name[name.len() - e.len()..].eq_ignore_ascii_case(e.as_bytes())
        })
        .map(|e| e.len())
}

/// The archives whose sizes can be read from an index without unpacking them: zip, 7z and rar.
/// A compressed tar has to be decompressed to the end to list it, as long as unpacking it.
const INDEXED: &[&str] = &[".zip", ".7z", ".rar"];

/// How long reading an archive's index may take before it's given up and the archive unpacks
/// without the check, as it would if it had none.
pub const INDEX_TIME: Duration = Duration::from_secs(2);

/// Whether a file called `name` is an archive with an index of its sizes that's quick to read.
pub fn has_index(name: &[u8]) -> bool {
    INDEXED.iter().any(|e| {
        name.len() > e.len() && name[name.len() - e.len()..].eq_ignore_ascii_case(e.as_bytes())
    })
}

/// Whether a file called `name` is an archive Gannet unpacks when it's opened.
pub fn is_archive(name: &[u8]) -> bool {
    ending(name).is_some()
}

/// What the folder an archive unpacks into is called: its name without the archive ending.
pub fn folder_name(name: &[u8]) -> Vec<u8> {
    let stem = &name[..name.len() - ending(name).unwrap_or(0)];
    // Only dots would make a hidden folder, or `.` or `..`.
    if stem.iter().all(|&c| c == b'.') {
        b"Archive".to_vec()
    } else {
        stem.to_vec()
    }
}

/// Why an archive didn't unpack.
#[derive(Debug)]
pub enum Failed {
    Cancelled,
    /// `bsdtar` isn't installed.
    NoTool,
    /// `bubblewrap`, which it runs in, isn't installed.
    NoJail,
    /// The jail couldn't be set up.
    JailFailed,
    /// It needs a password, which there's no way to give yet.
    Password,
    /// It has entries that would land outside its folder.
    Unsafe,
    NoSpace,
    /// Its index says it unpacks to `needs`, and with `keep` kept free that's more than the
    /// `free` there is on the disk, so it didn't start.
    WontFit {
        needs: u64,
        keep: u64,
        free: u64,
    },
    /// Unpacking would leave less than `keep` free on the disk. `started` is false when there
    /// was less than that before it began.
    Full {
        keep: u64,
        started: bool,
    },
    /// It needed more memory than bsdtar may have, which is this much.
    Memory(u64),
    /// Damaged, or not a kind `bsdtar` reads.
    Unreadable,
    /// An item to compress, by its name, couldn't be read.
    CantRead(String),
    Io(io::Error),
}

impl Failed {
    /// What to tell the user.
    pub fn message(&self) -> String {
        match self {
            Failed::Cancelled => "Stopped".into(),
            Failed::NoTool => "Extracting needs bsdtar, from the libarchive package, which isn't installed".into(),
            Failed::NoJail => "Extracting needs bubblewrap, which isn't installed".into(),
            Failed::JailFailed => "Gannet couldn't start bsdtar in its jail, so nothing was extracted".into(),
            Failed::Password => "It's protected with a password, which Gannet can't open yet, so nothing was extracted".into(),
            Failed::Unsafe => "It holds items that would land outside its folder, so nothing was extracted".into(),
            Failed::NoSpace => "There isn't enough space on the disk, so nothing was extracted".into(),
            Failed::WontFit { needs, keep, free } => {
                let (needs, keep, free) = (crate::listing::size(*needs), crate::listing::size(*keep), crate::listing::size(*free));
                format!("It needs {needs}, and {keep} more kept free, but this disk only has {free} free, so nothing was extracted")
            }
            Failed::Full { keep, started: true } => format!("Stopped: unpacking would leave less than {} free on this disk, so nothing was extracted", crate::listing::size(*keep)),
            Failed::Full { keep, started: false } => format!("Extracting keeps {} free on this disk, and there's less than that, so nothing was extracted", crate::listing::size(*keep)),
            Failed::Memory(cap) => format!("Unpacking it needs more than {} of memory, so nothing was extracted", crate::listing::size(*cap)),
            Failed::Unreadable => "It's damaged, or not a kind of archive Gannet can read, so nothing was extracted".into(),
            Failed::CantRead(name) => format!("Gannet couldn't read “{name}”, so nothing was extracted"),
            Failed::Io(e) => crate::listing::describe(e),
        }
    }

    /// What to tell the user when making a zip failed.
    pub fn compress_message(&self) -> String {
        match self {
            Failed::Cancelled => "Stopped".into(),
            Failed::NoTool => {
                "Compressing needs bsdtar, from the libarchive package, which isn't installed"
                    .into()
            }
            Failed::NoJail => "Compressing needs bubblewrap, which isn't installed".into(),
            Failed::JailFailed => {
                "Gannet couldn't start bsdtar in its jail, so nothing was compressed".into()
            }
            Failed::CantRead(name) => {
                format!("Gannet couldn't read “{name}”, so nothing was compressed")
            }
            Failed::NoSpace => {
                "There isn't enough space on the disk, so nothing was compressed".into()
            }
            Failed::Password
            | Failed::Unsafe
            | Failed::Unreadable
            | Failed::WontFit { .. }
            | Failed::Full { .. }
            | Failed::Memory(_) => "bsdtar couldn't make the ZIP, so nothing was compressed".into(),
            Failed::Io(e) => crate::listing::describe(e),
        }
    }

    /// Sorts out what `bsdtar` said when making a zip failed.
    fn from_pack_messages(lines: &[String]) -> Failed {
        let said = |s: &str| lines.iter().any(|l| l.contains(s));
        if lines.iter().any(|l| l.starts_with("bwrap: ")) {
            return Failed::JailFailed;
        }
        if said("No space left") || said("Disk quota") {
            return Failed::NoSpace;
        }
        // `Can't open `./a': …` for a file, `./d: Couldn't visit directory: …` or
        // `./x: Cannot stat: …` for the rest. The name keeps the `./` it was given.
        for l in lines {
            let Some(l) = l.strip_prefix("bsdtar: ") else {
                continue;
            };
            let name = if let Some(rest) = l.strip_prefix("Can't open `") {
                rest.rsplit_once("': ").map(|(n, _)| n)
            } else {
                [
                    ": Couldn't visit directory",
                    ": Cannot stat",
                    ": Couldn't open",
                    ": Can't read",
                ]
                .iter()
                .find_map(|m| l.find(m).map(|i| &l[..i]))
            };
            if let Some(name) = name {
                let name = unescape(name.strip_prefix("./").unwrap_or(name));
                let last = Path::new(OsStr::from_bytes(&name)).file_name().map_or_else(
                    || String::from_utf8_lossy(&name).into_owned(),
                    |n| n.to_string_lossy().into_owned(),
                );
                return Failed::CantRead(last);
            }
        }
        Failed::Unreadable
    }

    /// Sorts out what `bsdtar` said on a failure, in the C.UTF-8 locale. `memory` is what it
    /// was allowed.
    fn from_messages(lines: &[String], memory: u64) -> Failed {
        // An entry that failed is listed as "x name: why", and only the why is bsdtar's: a file
        // called "Out of memory.txt" or "Encrypted notes" that failed for another reason isn't
        // short of memory or locked.
        let said = |s: &str| {
            lines.iter().any(|l| match l.strip_prefix("x ") {
                Some(entry) => entry
                    .split_once(": ")
                    .is_some_and(|(_, why)| why.contains(s)),
                None => l.contains(s),
            })
        };
        // Only bubblewrap's own messages start like this: bsdtar's start with "bsdtar:" or "x ".
        if lines.iter().any(|l| l.starts_with("bwrap: ")) {
            Failed::JailFailed
        } else if said("passphrase") || said("Passphrase") || said("Encrypted") || said("encrypted")
        {
            Failed::Password
        } else if said("Path contains '..'") || said("through symlink") || said("Hard-link target")
        {
            Failed::Unsafe
        } else if said("No space left") || said("Disk quota") {
            Failed::NoSpace
        } else if OUT_OF_MEMORY.iter().any(|m| said(m)) {
            Failed::Memory(memory)
        } else {
            Failed::Unreadable
        }
    }
}

/// What libarchive and bsdtar say when an allocation fails, as they do once bsdtar reaches
/// `Limits::memory`: libarchive's own words, `strerror(ENOMEM)` after a library's, and the
/// loader's when there isn't room to load bsdtar at all. Read from libarchive 3.8's strings;
/// xz says "Lzma library error: Cannot allocate memory".
const OUT_OF_MEMORY: &[&str] = &[
    "Cannot allocate memory",
    "Can't allocate",
    "Couldn't allocate",
    "Coludn't allocate",
    "Unable to allocate",
    "Could not allocate",
    "Out of memory",
    "out of memory",
    "Out  of memory",
    "No memory",
    "Not enough memory",
    "failed to map segment",
];

/// Unpacks `archive` into the folder `into`, with the program `tool` (`BSDTAR`, but for tests),
/// in the jail, within `limits`. When `indexed`, its index is read first, and if that says it
/// plainly won't fit on the disk it doesn't start: see [`listed_size`]. `on_entry` hears each
/// entry's name as it's written. `keep_going` hears how far into the archive it has read, about
/// every 50ms, and stops it by answering false.
/// `expands` is asked, with bsdtar paused, once it has written far more than the archive holds:
/// it hears how much, and stops it by answering false, which then reads as `Cancelled`.
///
/// What it has written and the space left are checked on the same 50ms tick, never for each
/// file or write, so unpacking runs as fast as it did without them.
#[allow(clippy::too_many_arguments)]
pub fn unpack(
    tool: &OsStr,
    archive: &File,
    into: &Path,
    limits: &Limits,
    indexed: bool,
    mut on_entry: impl FnMut(&str),
    mut keep_going: impl FnMut(u64) -> bool,
    mut expands: impl FnMut(u64) -> bool,
) -> Result<(), Failed> {
    // Inside the jail, a missing program would read as a failure like any other.
    if !Path::new(tool).is_file() {
        return Err(Failed::NoTool);
    }
    // The archive is its input, so the two share one read position, and that is the progress.
    // It's a regular file, so bsdtar can still seek in it, as zip and 7z need.
    let input = archive.try_clone().map_err(Failed::Io)?;
    let mut reading = archive.try_clone().map_err(Failed::Io)?;
    reading.rewind().map_err(Failed::Io)?;
    let out = open_folder(into, false)?;
    // Asked of the folder itself, so it's the disk bsdtar writes to. One that can't say how big
    // it is, as GVfs's folders for network shares say 0, isn't held to a reserve: nothing could
    // be extracted onto it otherwise.
    let disk = rustix::fs::fstatvfs(&out).ok().filter(|d| d.f_blocks > 0);
    let keep = disk.as_ref().map_or(0, |d| {
        limits.keep_for(d.f_blocks.saturating_mul(d.f_frsize))
    });
    let free_at_start = disk
        .as_ref()
        .map_or(u64::MAX, |d| d.f_bavail.saturating_mul(d.f_frsize));
    let sized = disk.is_some();
    if free_at_start < keep {
        return Err(Failed::Full {
            keep,
            started: false,
        });
    }
    // Only a hint: an archive can say anything about itself. The checks while it unpacks still
    // hold one that lies; this only says no sooner, and more clearly, to one that doesn't.
    if sized && indexed {
        let needs = listed_size(tool, archive, limits.memory, INDEX_TIME, || keep_going(0));
        if !keep_going(0) {
            return Err(Failed::Cancelled);
        }
        if let Some(needs) = needs
            && needs.saturating_add(keep) > free_at_start
        {
            return Err(Failed::WontFit {
                needs,
                keep,
                free: free_at_start,
            });
        }
        // bsdtar reads from where the listing left off otherwise: the two share a position.
        reading.rewind().map_err(Failed::Io)?;
    }
    let watched = out.try_clone().map_err(Failed::Io)?;
    let args = [
        "-x",
        "-v",
        "--no-same-owner",
        "--no-same-permissions",
        "--passphrase",
        "gannet",
        "-f",
        "-",
        "-C",
        JAILED_OUT,
    ];
    let jailed = Jailed {
        tool,
        folder: (out, false),
        file: None,
        args: &args,
        stdin: Stdio::from(input),
        feed: None,
        memory: Some(limits.memory),
    };
    let mut writer: Option<Writer> = None;
    // bsdtar is there within a tick or two of starting. If it can't be found by then, it isn't
    // looked for on every tick after: the ratio goes unchecked, and the space left still counts.
    let mut looks = 0;
    let mut asked = false;
    let mut furthest = 0;
    // Why it was stopped, when it wasn't Cancel.
    let mut stopped: Option<Failed> = None;
    let ran = jailed.run(
        // An entry that failed is listed with its reason after a colon.
        |line| match line.strip_prefix("x ") {
            Some(name) if !name.contains(": ") => {
                on_entry(name);
                None
            }
            _ => Some(line),
        },
        |jail| {
            let at = reading.stream_position().unwrap_or(0);
            if !keep_going(at) {
                return false;
            }
            furthest = furthest.max(at);
            if writer.is_none() && looks < 40 {
                looks += 1;
                writer = Writer::find(jail);
            }
            let written = writer.as_ref().and_then(Writer::written);
            // btrfs counts what's written only once it's committed, up to 30 seconds later, and a
            // disk that compresses takes less than was written. So what was free at the start,
            // less what bsdtar has written, counts too, whichever is less.
            let free = if !sized {
                u64::MAX
            } else {
                rustix::fs::fstatvfs(&watched)
                    .map_or(u64::MAX, |s| s.f_bavail.saturating_mul(s.f_frsize))
            };
            if free.min(free_at_start.saturating_sub(written.unwrap_or(0))) < keep {
                stopped = Some(Failed::Full {
                    keep,
                    started: true,
                });
                return false;
            }
            let (Some(w), Some(written)) = (&writer, written) else {
                return true;
            };
            // Zip and 7z read their tables at the end first, so the furthest it has read can be
            // the whole archive from the start. That only makes it slower to ask.
            if !asked
                && written > limits.ask_after
                && written > furthest.saturating_mul(limits.ask_ratio)
            {
                asked = true;
                w.signal(rustix::process::Signal::STOP);
                if !expands(written) {
                    // Killed as it is: a stopped process still dies of SIGKILL.
                    return false;
                }
                w.signal(rustix::process::Signal::CONT);
            }
            true
        },
    );
    let problems = match ran {
        Err(Failed::Cancelled) => return Err(stopped.unwrap_or(Failed::Cancelled)),
        ran => ran?,
    };
    let Some(problems) = problems else {
        return Ok(());
    };
    Err(match Failed::from_messages(&problems, limits.memory) {
        // A zip's old ZipCrypto lock checks a password against one byte, so about one archive
        // in 256 takes the made-up passphrase above, then fails to decompress, which reads as
        // damage. The zip itself says whether it's locked (ALI-2187). A locked zip that's also
        // damaged reads as locked too: the two can't be told apart, and it can't be opened either way.
        Failed::Unreadable if zip_is_locked(archive) => Failed::Password,
        failed => failed,
    })
}

/// What `archive`'s index says it unpacks to, read by bsdtar in the jail within `memory`: every
/// entry's size, with a path listed more than once, as appending to a zip can, counted at its
/// largest. None if it couldn't be listed, or that took longer than `within`, or `keep_going`,
/// asked about every 50ms, answered false: then bsdtar is stopped. It's only worth asking of an archive [`has_index`] says has one.
///
/// bsdtar reads the archive on stdin as `unpack` has it, seeking to the index and from there to
/// each entry's header, never decompressing one. `archive`'s read position is left wherever
/// bsdtar left it.
pub fn listed_size(
    tool: &OsStr,
    archive: &File,
    memory: u64,
    within: Duration,
    mut keep_going: impl FnMut() -> bool,
) -> Option<u64> {
    use std::hash::{BuildHasher, RandomState};
    let started = std::time::Instant::now();
    let mut input = archive.try_clone().ok()?;
    input.rewind().ok()?;
    let args = ["-t", "-v", "-f", "-"];
    let mut child = spawn_jailed(
        tool,
        None,
        None,
        &args,
        Stdio::from(input),
        Stdio::piped(),
        Stdio::null(),
        Some(memory),
    )
    .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    // Read on a thread of its own, so it can be given up on when it takes too long. Each path is
    // kept by its hash, not its name: a few bytes for each entry, however long the names are.
    // The hash's keys are random, so an archive can't be made with paths that collide on purpose
    // to hide what they hold.
    let reader = std::thread::Builder::new()
        .name("gannet-bsdtar-index".into())
        .spawn(move || {
            let hashes = RandomState::new();
            let mut largest: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
            for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
                // A line that can't be read means the sizes can't be trusted, so there's no answer.
                let Some((name, size)) = listed_entry(&line) else {
                    return;
                };
                let at = largest.entry(hashes.hash_one(name)).or_default();
                *at = (*at).max(size);
            }
            let _ = tx.send(largest.values().fold(0u64, |a, b| a.saturating_add(*b)));
        });
    let Ok(reader) = reader else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    // Its output ends when bsdtar does, so this waits for no longer than it takes.
    let total = loop {
        let left = within.saturating_sub(started.elapsed());
        match rx.recv_timeout(left.min(Duration::from_millis(50))) {
            Ok(total) => break Some(total),
            Err(mpsc::RecvTimeoutError::Timeout) if !left.is_zero() && keep_going() => {}
            // Out of time, stopped, or a line it couldn't read.
            Err(_) => break None,
        }
    };
    if total.is_none() {
        let _ = child.kill();
    }
    let status = child.wait().ok();
    let _ = reader.join();
    total.filter(|_| status.is_some_and(|s| s.success()))
}

/// The path and size of one line of `bsdtar -tv`, which lists an entry as `ls -l` would: mode,
/// links, owner, group, size, three parts of date, then the name. None if the line isn't laid out
/// that way, as when an owner or group has a space in its name and every part after it moves
/// along one: the size read then would be the wrong one.
fn listed_entry(line: &[u8]) -> Option<(&[u8], u64)> {
    const MONTHS: [&[u8]; 12] = [
        b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun", b"Jul", b"Aug", b"Sep", b"Oct", b"Nov",
        b"Dec",
    ];
    let mut rest = line;
    let mut parts = [&b""[..]; 8];
    for part in &mut parts {
        rest = rest.trim_ascii_start();
        let end = rest.iter().position(u8::is_ascii_whitespace)?;
        *part = &rest[..end];
        rest = &rest[end..];
    }
    if !MONTHS.contains(&parts[5]) {
        return None;
    }
    // A device lists its numbers where the size goes, as `8,1`, and takes no space.
    let size = if matches!(parts[0].first(), Some(b'c' | b'b')) {
        0
    } else {
        std::str::from_utf8(parts[4]).ok()?.parse().ok()?
    };
    Some((rest.strip_prefix(b" ").unwrap_or(rest), size))
}

/// Makes a zip of `names`, paths inside the folder `from`, written to `out`, with the program
/// `tool` (`BSDTAR`, but for tests), in the jail. It streams: bsdtar reads each file a piece at
/// a time and writes the zip as it goes, so neither it nor Gannet holds a file in memory.
/// `on_entry` hears each entry's path inside `from` as it starts. `keep_going` is asked about
/// every 50ms, and stops it by answering false.
///
/// The jail sees `from` read-only, `out` bound in as the one file it writes, and nothing else of
/// the user's. The names go in on stdin,
/// NUL-separated, each with `./` in front so none can read as an option or as bsdtar's
/// `@archive`, which the zip's own names don't keep.
pub fn pack(
    tool: &OsStr,
    from: &Path,
    names: &[PathBuf],
    out: &File,
    mut on_entry: impl FnMut(&Path),
    mut keep_going: impl FnMut() -> bool,
) -> Result<(), Failed> {
    if !Path::new(tool).is_file() {
        return Err(Failed::NoTool);
    }
    let folder = open_folder(from, true)?;
    let mut feed = Vec::new();
    for name in names {
        feed.extend_from_slice(b"./");
        feed.extend_from_slice(name.as_os_str().as_bytes());
        feed.push(0);
    }
    // The zip is bound in as a file of its own rather than handed over as stdout: written to
    // stdout, bsdtar pads the end out to a whole 10 KiB block.
    let zip = crate::jail::high(out).map_err(Failed::Io)?;
    // `S` leaves link targets as they are; only the names lose their `./`.
    let args = [
        "-c",
        "-v",
        "--format",
        "zip",
        "-f",
        JAILED_ZIP,
        "-C",
        JAILED_OUT,
        "-s",
        ",^\\./,,S",
        "--null",
        "-T",
        "-",
    ];
    let jailed = Jailed {
        tool,
        folder: (folder, true),
        file: Some(zip),
        args: &args,
        stdin: Stdio::piped(),
        feed: Some(feed),
        memory: None,
    };
    let problems = jailed.run(
        // bsdtar ends an entry's line only as the next one starts, so an entry heard is done. A
        // failure partway through one is written straight after its name, on the same line.
        |line| match line.strip_prefix("a ") {
            Some(rest) => match rest.find("bsdtar: ") {
                Some(at) => Some(rest[at..].to_string()),
                None => {
                    on_entry(Path::new(OsStr::from_bytes(&unescape(rest))));
                    None
                }
            },
            None => Some(line),
        },
        |_| keep_going(),
    )?;
    match problems {
        None => Ok(()),
        // A full disk reads only as a write error: bsdtar doesn't say why. The half-made zip is
        // still there, so the disk it's on is as full as it got.
        Some(problems) => Err(match Failed::from_pack_messages(&problems) {
            Failed::Unreadable
                if problems.iter().any(|l| l.contains("Write error")) && nearly_full(out) =>
            {
                Failed::NoSpace
            }
            failed => failed,
        }),
    }
}

/// Whether the disk `file` is on has less than a MiB left for the user.
fn nearly_full(file: &File) -> bool {
    rustix::fs::fstatvfs(file).is_ok_and(|s| s.f_bavail.saturating_mul(s.f_frsize) < 1 << 20)
}

/// A name as bsdtar printed it, with its escapes for unprintable bytes undone: `\n`-style
/// letters, `\\`, and three octal digits for anything else.
fn unescape(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 == b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let letter = match b[i + 1] {
            b'a' => Some(7),
            b'b' => Some(8),
            b'f' => Some(12),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'v' => Some(11),
            b'\\' => Some(b'\\'),
            _ => None,
        };
        if let Some(c) = letter {
            out.push(c);
            i += 2;
        } else if i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push(((b[i + 1] - b'0') << 6) | ((b[i + 2] - b'0') << 3) | (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b'\\');
            i += 1;
        }
    }
    out
}

/// An open folder rather than its path, so it can't be swapped for another on the way in. The
/// folder extract makes is never a link, so a link there is refused. The folder a zip is made
/// from is the one on screen, which can be reached through a link, as `~/Documents` -> `/data/docs`.
fn open_folder(path: &Path, follow: bool) -> Result<OwnedFd, Failed> {
    let flags = if follow {
        libc::O_DIRECTORY
    } else {
        libc::O_DIRECTORY | libc::O_NOFOLLOW
    };
    let folder = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(Failed::Io)?;
    crate::jail::high(&folder).map_err(Failed::Io)
}

/// bsdtar running in the jail, as `unpack` watches it: how much it has written, from the
/// kernel's count of what it has handed to `write`. That's what it unpacked, whatever the disk
/// does with it, and nothing else writing to the disk counts. Its lines on stderr count too, but
/// they're a few bytes for each entry.
struct Writer {
    /// Held so a signal can only ever reach bsdtar, even once it's gone.
    pidfd: OwnedFd,
    /// Its `/proc/<pid>/io`, open, read again from the start each time.
    io: File,
}

impl Writer {
    /// bsdtar, once bubblewrap, the process `jail`, has started it. bubblewrap's child is
    /// bsdtar itself, or, where bubblewrap runs inside another sandbox, as the tests do, a
    /// bubblewrap that waits on it. Until it has started bsdtar, the child is a copy of bubblewrap.
    fn find(jail: u32) -> Option<Writer> {
        let mut pid = jail;
        for _ in 0..2 {
            let children =
                std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).ok()?;
            pid = children.split_whitespace().next()?.parse().ok()?;
            let pidfd = rustix::process::pidfd_open(
                rustix::process::Pid::from_raw(pid as i32)?,
                rustix::process::PidfdFlags::empty(),
            )
            .ok()?;
            if std::fs::read(format!("/proc/{pid}/comm"))
                .ok()?
                .trim_ascii()
                == b"bsdtar"
            {
                let io = File::open(format!("/proc/{pid}/io")).ok()?;
                return Some(Writer { pidfd, io });
            }
        }
        None
    }

    /// How many bytes it has handed to `write`.
    fn written(&self) -> Option<u64> {
        let mut buf = [0; 256];
        let n = self.io.read_at(&mut buf, 0).ok()?;
        let text = std::str::from_utf8(&buf[..n]).ok()?;
        text.lines()
            .find_map(|l| l.strip_prefix("wchar: "))?
            .trim()
            .parse()
            .ok()
    }

    fn signal(&self, signal: rustix::process::Signal) {
        let _ = rustix::process::pidfd_send_signal(&self.pidfd, signal);
    }
}

/// One run of bsdtar in the jail, with one folder of the user's bound in at `JAILED_OUT`, and
/// maybe one file at `JAILED_ZIP`.
struct Jailed<'a> {
    tool: &'a OsStr,
    /// The folder, open, and whether the jail may only read it.
    folder: (OwnedFd, bool),
    /// A file, open, that the jail may write.
    file: Option<OwnedFd>,
    args: &'a [&'a str],
    stdin: Stdio,
    /// What to write to its stdin, which must then be piped, from a thread of its own.
    feed: Option<Vec<u8>>,
    /// The address space bubblewrap, and bsdtar after it, may have.
    memory: Option<u64>,
}

/// Starts `tool` in the jail with `args`, and with `folder` bound in at `JAILED_OUT` and `file` at
/// `JAILED_ZIP` when given, which needs a folder too. `memory` caps the address space bubblewrap,
/// and bsdtar after it, may have.
#[allow(clippy::too_many_arguments)]
fn spawn_jailed(
    tool: &OsStr,
    folder: Option<(OwnedFd, bool)>,
    file: Option<OwnedFd>,
    args: &[&str],
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
    memory: Option<u64>,
) -> Result<std::process::Child, Failed> {
    let mut command = Command::new("bwrap");
    for (option, values) in crate::jail::RULES {
        command.arg(option).args(*values);
    }
    if let Some((_, read_only)) = &folder {
        command.args([
            if *read_only {
                "--ro-bind-fd"
            } else {
                "--bind-fd"
            },
            &FD_OUT.to_string(),
            JAILED_OUT,
        ]);
    }
    if file.is_some() {
        command.args(["--bind-fd", &FD_ZIP.to_string(), JAILED_ZIP]);
    }
    let first_free = if file.is_some() {
        FD_ZIP + 1
    } else if folder.is_some() {
        FD_OUT + 1
    } else {
        FD_OUT
    };
    command
        .arg("--ro-bind")
        .arg(tool)
        // UTF-8, or names that aren't ASCII fail to convert; C.UTF-8 keeps its messages in English.
        .args([
            JAILED_TOOL,
            "--setenv",
            "LC_ALL",
            "C.UTF-8",
            "--",
            JAILED_TOOL,
        ])
        .args(args)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    // If Gannet is killed, bsdtar goes with it rather than writing on into a hidden file or
    // folder. That follows the thread that started it, which is this one, waiting until it
    // ends. The jail's --die-with-parent passes it on from bubblewrap to bsdtar.
    // SAFETY: only async-signal-safe calls, on integers and descriptors this process owns. The
    // closure owns the copies of the folder and file, so they're open until the command is
    // spawned and dropped. Both copies are at 64 or above, so neither dup2 closes the other.
    unsafe {
        command.pre_exec(move || {
            if let Some((f, _)) = &folder
                && libc::dup2(f.as_raw_fd(), FD_OUT) < 0
            {
                return Err(io::Error::last_os_error());
            }
            if let Some(f) = &file
                && libc::dup2(f.as_raw_fd(), FD_ZIP) < 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::close_range(
                first_free as libc::c_uint,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC as libc::c_int,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            // Set here, for bubblewrap, so bsdtar inherits it, and Gannet never has it.
            if let Some(memory) = memory {
                let mut l = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_AS, &mut l) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let value = (memory as libc::rlim_t).min(l.rlim_cur).min(l.rlim_max);
                l = libc::rlimit {
                    rlim_cur: value,
                    rlim_max: value,
                };
                if libc::setrlimit(libc::RLIMIT_AS, &l) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    command.spawn().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            Failed::NoJail
        } else {
            Failed::Io(e)
        }
    })
}

impl Jailed<'_> {
    /// Runs it to the end. Each line it says on stderr goes to `line`, which hands back the ones
    /// that are problems. `keep_going` is asked about every 50ms, with bubblewrap's process ID,
    /// and stops it by answering false. Gives back None if it succeeded, or the problems it
    /// reported if not.
    fn run(
        self,
        mut line: impl FnMut(String) -> Option<String>,
        mut keep_going: impl FnMut(u32) -> bool,
    ) -> Result<Option<Vec<String>>, Failed> {
        let mut child = spawn_jailed(
            self.tool,
            Some(self.folder),
            self.file,
            self.args,
            self.stdin,
            Stdio::null(),
            Stdio::piped(),
            self.memory,
        )?;
        // Written from its own thread, so a long list can't fill the pipe while this one waits.
        // A write that fails because bsdtar has gone is fine: its exit says why.
        let stop = |child: &mut std::process::Child| {
            let _ = child.kill();
            let _ = child.wait();
        };
        // A thread that can't start ends the run: without the names, bsdtar would make an empty
        // zip and succeed.
        let writer = match (self.feed, child.stdin.take()) {
            (Some(feed), Some(mut stdin)) => match std::thread::Builder::new()
                .name("gannet-pack-names".into())
                .spawn(move || {
                    use std::io::Write;
                    let _ = stdin.write_all(&feed);
                }) {
                Ok(w) => Some(w),
                Err(e) => {
                    stop(&mut child);
                    return Err(Failed::Io(e));
                }
            },
            _ => None,
        };
        // Read on its own thread, so a long list of names can never fill the pipe and stall it.
        let (tx, rx) = mpsc::channel();
        let stderr = child.stderr.take().expect("stderr is piped");
        let reader = match std::thread::Builder::new()
            .name("gannet-bsdtar".into())
            .spawn(move || {
                for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                    if tx
                        .send(String::from_utf8_lossy(&line).into_owned())
                        .is_err()
                    {
                        break;
                    }
                }
            }) {
            Ok(r) => r,
            Err(e) => {
                stop(&mut child);
                if let Some(w) = writer {
                    let _ = w.join();
                }
                return Err(Failed::Io(e));
            }
        };
        let mut problems = Vec::new();
        let status = loop {
            while let Ok(l) = rx.try_recv() {
                problems.extend(line(l));
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(e) => {
                    stop(&mut child);
                    break Err(Failed::Io(e));
                }
            }
            if !keep_going(child.id()) {
                stop(&mut child);
                break Err(Failed::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // The reader sees the end only once every process holding the pipe is gone, bsdtar too,
        // so after this nothing in the jail is still writing.
        let _ = reader.join();
        if let Some(w) = writer {
            let _ = w.join();
        }
        let status = status?;
        while let Ok(l) = rx.try_recv() {
            problems.extend(line(l));
        }
        Ok((!status.success()).then_some(problems))
    }
}

/// Whether `archive` is a zip that says any of its entries is encrypted: bit 0 of an entry's
/// flags, set for ZipCrypto and for WinZip's AES alike. Reads the central directory at the end
/// of the file; a zip cut short has none, so then the first entry's own header decides.
fn zip_is_locked(archive: &File) -> bool {
    const LIMIT: u64 = 64 << 20;
    let Ok(len) = archive.metadata().map(|m| m.len()) else {
        return false;
    };
    let read = |at: u64, n: u64| -> Option<Vec<u8>> {
        let mut buf = vec![0; usize::try_from(n).ok()?];
        archive.read_exact_at(&mut buf, at).ok().map(|()| buf)
    };
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);

    // The end record is the last 22 bytes, or up to 64 KiB earlier with a comment after it.
    let directory_says_locked = || -> Option<bool> {
        let tail_len = len.min(22 + 0xffff);
        let tail = read(len - tail_len, tail_len)?;
        let end = tail
            .windows(4)
            .rposition(|w| w == b"PK\x05\x06")
            .filter(|&i| i + 22 <= tail.len())?;
        let (size, offset) = (
            u64::from(u32_at(&tail, end + 12)),
            u64::from(u32_at(&tail, end + 16)),
        );
        if size > LIMIT || offset.checked_add(size).is_none_or(|e| e > len) {
            return None;
        }
        let dir = read(offset, size)?;
        let mut at = 0;
        while at + 46 <= dir.len() && &dir[at..at + 4] == b"PK\x01\x02" {
            if u16_at(&dir, at + 8) & 1 == 1 {
                return Some(true);
            }
            at += 46
                + usize::from(u16_at(&dir, at + 28))
                + usize::from(u16_at(&dir, at + 30))
                + usize::from(u16_at(&dir, at + 32));
        }
        Some(false)
    };
    if directory_says_locked() == Some(true) {
        return true;
    }
    read(0, 30.min(len)).is_some_and(|head| {
        head.len() == 30 && &head[..4] == b"PK\x03\x04" && u16_at(&head, 6) & 1 == 1
    })
}

/// The folders `check_links` had to open up, each with the mode it had, from the top down.
/// `restore_modes` puts them back, once the folder is where it's staying.
pub type Opened = Vec<(PathBuf, u32)>;

/// Checks that every symlink under `root`, the folder that will be put in place, points
/// somewhere inside it. Stops if `cancel` is set.
///
/// It works in two passes. The first gives every folder its owner's read, write and search
/// bits, listing each one it changed so its mode can be put back: a link's lookup must never
/// meet a folder it can't see into, and the folder put in place has to be writable to be moved
/// to another. The second resolves every link. Neither follows a link while walking.
pub fn check_links(root: &Path, cancel: &AtomicBool) -> Result<Opened, Failed> {
    let root = root.canonicalize().map_err(Failed::Io)?;
    let mut opened = Vec::new();
    let checked = open_up(&root, &root, cancel, &mut opened)
        .and_then(|()| links_inside(&root, &root, cancel));
    match checked {
        Ok(true) => Ok(opened),
        Ok(false) => {
            restore_modes(&root, &opened);
            Err(Failed::Unsafe)
        }
        Err(e) => {
            restore_modes(&root, &opened);
            Err(e)
        }
    }
}

/// Puts back the modes `check_links` changed, now under `root`, deepest first so each folder
/// can still be reached while it's done.
/// The folder at `root` keeps write for its owner: without it, it couldn't be moved again, so
/// undo couldn't put it in the Trash.
pub fn restore_modes(root: &Path, opened: &Opened) {
    for (rel, mode) in opened.iter().rev() {
        let mode = if rel.as_os_str().is_empty() {
            mode | 0o200
        } else {
            *mode
        };
        let _ = std::fs::set_permissions(root.join(rel), std::fs::Permissions::from_mode(mode));
    }
}

fn open_up(
    root: &Path,
    dir: &Path,
    cancel: &AtomicBool,
    opened: &mut Opened,
) -> Result<(), Failed> {
    let mode = std::fs::symlink_metadata(dir)
        .map_err(Failed::Io)?
        .permissions()
        .mode()
        & 0o7777;
    if mode & 0o700 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700))
            .map_err(Failed::Io)?;
        opened.push((
            dir.strip_prefix(root)
                .unwrap_or(Path::new(""))
                .to_path_buf(),
            mode,
        ));
    }
    for entry in std::fs::read_dir(dir).map_err(Failed::Io)? {
        if cancel.load(Ordering::Relaxed) {
            return Err(Failed::Cancelled);
        }
        let entry = entry.map_err(Failed::Io)?;
        // The entry's own type, so a link to a folder is never walked into or changed.
        if entry.file_type().map_err(Failed::Io)?.is_dir() {
            open_up(root, &entry.path(), cancel, opened)?;
        }
    }
    Ok(())
}

fn links_inside(root: &Path, dir: &Path, cancel: &AtomicBool) -> Result<bool, Failed> {
    for entry in std::fs::read_dir(dir).map_err(Failed::Io)? {
        if cancel.load(Ordering::Relaxed) {
            return Err(Failed::Cancelled);
        }
        let entry = entry.map_err(Failed::Io)?;
        let kind = entry.file_type().map_err(Failed::Io)?;
        let inside = if kind.is_symlink() {
            let target = std::fs::read_link(entry.path()).map_err(Failed::Io)?;
            // One budget for the whole lookup, as the kernel keeps, so links that each lead to
            // two more can't make it take forever.
            let mut hops = 40;
            resolve(root, dir.to_path_buf(), &target, &mut hops).is_some()
        } else if kind.is_dir() {
            links_inside(root, &entry.path(), cancel)?
        } else {
            true
        };
        if !inside {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Where `target`, read as a link in the folder `at`, leads, or None if it leaves `root` at any
/// step. Links on the way are followed, as the kernel would, until `hops` runs out, so a link to
/// `.` can't make a later `..` look shallower than it is. A part that doesn't exist is taken as
/// written. Any other failure to look at a part refuses it, since what it hides could be a link.
/// An absolute target is refused outright, even one that names a place inside.
fn resolve(root: &Path, mut at: PathBuf, target: &Path, hops: &mut u32) -> Option<PathBuf> {
    for part in target.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if at == root {
                    return None;
                }
                at.pop();
            }
            Component::Normal(name) => {
                let next = at.join(name);
                match std::fs::symlink_metadata(&next) {
                    Ok(m) if m.file_type().is_symlink() => {
                        *hops = hops.checked_sub(1)?;
                        let further = std::fs::read_link(&next).ok()?;
                        at = resolve(root, at, &further, hops)?;
                    }
                    Ok(_) => at = next,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => at = next,
                    Err(_) => return None,
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_are_known_by_their_endings_in_any_case() {
        for n in [
            "a.zip",
            "a.ZIP",
            "a.tar.gz",
            "b.tgz",
            "c.tar.zst",
            "d.7z",
            "e.rar",
            "f.tar",
            "g.Tar.Xz",
        ] {
            assert!(is_archive(n.as_bytes()), "{n}");
        }
        for n in [
            "a.gz",
            "report.docx",
            "app.jar",
            "disk.iso",
            "pkg.deb",
            "zip",
            ".zip",
            "a.zip.txt",
            "notes",
        ] {
            assert!(!is_archive(n.as_bytes()), "{n}");
        }
    }

    #[test]
    fn the_folder_is_named_after_the_archive() {
        assert_eq!(folder_name(b"photos.zip"), b"photos");
        assert_eq!(folder_name(b"src-1.2.tar.gz"), b"src-1.2");
        assert_eq!(folder_name(b"Backup.TGZ"), b"Backup");
        assert_eq!(folder_name(b"...zip"), b"Archive");
    }

    #[test]
    fn one_budget_of_hops_covers_a_whole_lookup() {
        let s = crate::testutil::Scratch::new();
        let root = s.path().canonicalize().unwrap();
        // l0 -> l1/l1, l1 -> l2/l2 … l30 -> . takes twice the hops at each level: over 40 in all
        // from l25 down, as it would for the kernel, so l0 is refused, and quickly.
        for i in 0..30 {
            std::os::unix::fs::symlink(format!("l{0}/l{0}", i + 1), root.join(format!("l{i}")))
                .unwrap();
        }
        std::os::unix::fs::symlink(".", root.join("l30")).unwrap();
        let started = std::time::Instant::now();
        let at = |name: &str| resolve(&root, root.clone(), Path::new(name), &mut 40);
        assert_eq!(at("l26"), Some(root.clone()));
        assert_eq!(at("l25"), None);
        assert_eq!(at("l0"), None);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_link_through_a_folder_not_yet_opened_is_still_followed() {
        use std::os::unix::fs::symlink;
        // proj/d/x -> .. stays inside, but a link -> d/x/.. leads out of proj. With d shut, a
        // lookup that can't see into it takes x as a plain name. The link is made before and
        // after d, and named to sort either side of it, so whatever order the folder lists them
        // in, some case checks the link before d is reached.
        for (name, link_first) in [("a", true), ("a", false), ("zz", true), ("zz", false)] {
            let s = crate::testutil::Scratch::new();
            let root = s.path().join("proj");
            std::fs::create_dir(&root).unwrap();
            let link = || symlink("d/x/..", root.join(name)).unwrap();
            if link_first {
                link();
            }
            std::fs::create_dir(root.join("d")).unwrap();
            symlink("..", root.join("d/x")).unwrap();
            if !link_first {
                link();
            }
            std::fs::set_permissions(root.join("d"), std::fs::Permissions::from_mode(0o000))
                .unwrap();
            let found = check_links(&root, &AtomicBool::new(false));
            let mode = std::fs::symlink_metadata(root.join("d"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            std::fs::set_permissions(root.join("d"), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            assert!(
                matches!(found, Err(Failed::Unsafe)),
                "{name}, link first {link_first}: {found:?}"
            );
            assert_eq!(mode, 0o000, "d gets its mode back");
        }
    }

    /// A ZipCrypto zip whose one check byte happens to take the passphrase `unpack` tries, so
    /// bsdtar gets as far as decompressing and says only that that failed (ALI-2187). About one
    /// newly made locked zip in 256 is like this, which made a test flaky. Its password is
    /// "secret".
    const LOCKED_BUT_CHECK_BYTE_PASSES: &[u8] =
        include_bytes!("../tests/data/locked-check-byte-passes.zip");

    fn unpack_bytes(bytes: &[u8]) -> Result<(), Failed> {
        let s = crate::testutil::Scratch::new();
        let archive = File::open(s.file("a.zip", bytes)).unwrap();
        unpack(
            OsStr::new(BSDTAR),
            &archive,
            &s.dir("out"),
            &Limits::default(),
            false,
            |_| {},
            |_| true,
            |_| true,
        )
    }

    #[test]
    fn a_locked_zip_says_password_even_when_its_check_byte_takes_the_wrong_one() {
        let got = unpack_bytes(LOCKED_BUT_CHECK_BYTE_PASSES);
        assert!(matches!(got, Err(Failed::Password)), "{got:?}");
    }

    #[test]
    fn a_zip_tells_whether_it_is_locked() {
        let s = crate::testutil::Scratch::new();
        let locked = |bytes: &[u8]| zip_is_locked(&File::open(s.file("z.zip", bytes)).unwrap());
        assert!(locked(LOCKED_BUT_CHECK_BYTE_PASSES));
        // Cut short, so there's no central directory: the first entry's header says so.
        assert!(locked(
            &LOCKED_BUT_CHECK_BYTE_PASSES[..LOCKED_BUT_CHECK_BYTE_PASSES.len() / 2]
        ));
        s.file("src/a.txt", b"plain");
        let plain = s.path().join("plain.zip");
        let made = Command::new("bsdtar")
            .args(["--format", "zip", "-cf"])
            .arg(&plain)
            .arg("-C")
            .arg(s.path().join("src"))
            .arg("a.txt")
            .status()
            .unwrap();
        assert!(made.success());
        assert!(!locked(&std::fs::read(&plain).unwrap()));
        assert!(!locked(b"this was never a zip file"));
        assert!(!locked(b""));
    }

    #[test]
    fn a_damaged_zip_that_isnt_locked_still_says_damaged() {
        let got = unpack_bytes(b"PK\x03\x04 not really a zip");
        assert!(matches!(got, Err(Failed::Unreadable)), "{got:?}");
    }

    #[test]
    fn bsdtar_sees_only_the_archive_on_stdin_and_the_folder_it_writes_to() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let s = crate::testutil::Scratch::new();
        let archive = s.file("a.tar", b"the archive");
        let out = s.dir("out");
        let home = std::env::var("HOME").unwrap();
        // A stand-in that writes to its folder only if everything else of the user's is out of
        // reach, and says which check failed otherwise.
        let script = format!(
            "#!/bin/sh\nwhile [ \"$1\" != -C ]; do shift; done\n\
             [ \"$(cat)\" = 'the archive' ] || {{ echo 'no archive on stdin' >&2; exit 1; }}\n\
             [ \"$LC_ALL\" = C.UTF-8 ] || {{ echo \"LC_ALL is $LC_ALL\" >&2; exit 1; }}\n\
             for p in '{home}' '{}' '{}' /etc/passwd /proc/self; do [ -e \"$p\" ] && {{ echo \"sees $p\" >&2; exit 1; }}; done\n\
             touch /usr/gannet-was-here 2>/dev/null && {{ echo 'writes /usr' >&2; exit 1; }}\n\
             echo made > \"$2/made\"\n",
            archive.display(),
            s.path().display(),
        );
        let tool = s.file("bin/bsdtar", script.as_bytes());
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let got = unpack(
            tool.as_os_str(),
            &File::open(&archive).unwrap(),
            &out,
            &Limits::default(),
            false,
            |_| {},
            |_| true,
            |_| true,
        );
        assert!(
            got.is_ok(),
            "the stand-in could reach more than it should: {got:?}"
        );
        assert_eq!(std::fs::read_to_string(out.join("made")).unwrap(), "made\n");
    }

    #[test]
    fn making_a_zip_bsdtar_reads_only_the_folder_and_writes_only_the_zip() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let s = crate::testutil::Scratch::new();
        let from = s.dir("from");
        s.file("from/a.txt", b"one");
        s.file("elsewhere.txt", b"not this");
        let zip = s.path().join(".partial");
        let home = std::env::var("HOME").unwrap();
        // A stand-in that writes the zip only if it gets the names on stdin, can read the folder
        // but not change it, and can't reach anything else of the user's.
        let script = format!(
            "#!/bin/sh\nwhile [ \"$1\" != -f ]; do shift; done\nzip=$2; shift 2\n\
             [ \"$(tr '\\0' '|')\" = './a.txt|' ] || {{ echo 'no names on stdin' >&2; exit 1; }}\n\
             [ \"$LC_ALL\" = C.UTF-8 ] || {{ echo \"LC_ALL is $LC_ALL\" >&2; exit 1; }}\n\
             [ \"$(cat \"$2/a.txt\")\" = one ] || {{ echo 'cannot read the folder' >&2; exit 1; }}\n\
             touch \"$2/new\" 2>/dev/null && {{ echo 'writes the folder' >&2; exit 1; }}\n\
             for p in '{home}' '{}' '{}' /etc/passwd /proc/self; do [ -e \"$p\" ] && {{ echo \"sees $p\" >&2; exit 1; }}; done\n\
             echo 'a a.txt' >&2\necho zipped > \"$zip\"\n",
            zip.display(),
            s.path().join("elsewhere.txt").display(),
        );
        let tool = s.file("bin/bsdtar", script.as_bytes());
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = File::create(&zip).unwrap();
        let mut entries = Vec::new();
        let got = pack(
            tool.as_os_str(),
            &from,
            &[PathBuf::from("a.txt")],
            &out,
            |n| entries.push(n.to_path_buf()),
            || true,
        );
        assert!(
            got.is_ok(),
            "the stand-in could reach more than it should: {got:?}"
        );
        assert_eq!(std::fs::read_to_string(&zip).unwrap(), "zipped\n");
        assert_eq!(entries, [PathBuf::from("a.txt")]);
        assert_eq!(names_in(&from), ["a.txt"]);
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_failure_partway_through_an_entry_is_heard_and_the_entry_isnt_counted() {
        let s = crate::testutil::Scratch::new();
        let from = s.dir("from");
        // As bsdtar writes it: an entry's line ends only when the next starts, so an error
        // partway through one follows its name on the same line.
        let tool = s.file("bin/bsdtar", b"#!/bin/sh\ncat >/dev/null\nprintf 'a small\\na bigbsdtar: Can'\\''t open `./big'\\'': Permission denied\\n' >&2\nexit 1\n");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = File::create(s.path().join(".partial")).unwrap();
        let mut entries = Vec::new();
        let got = pack(
            tool.as_os_str(),
            &from,
            &[PathBuf::from("small"), PathBuf::from("big")],
            &out,
            |n| entries.push(n.to_path_buf()),
            || true,
        );
        assert_eq!(entries, [PathBuf::from("small")]);
        assert!(
            matches!(&got, Err(Failed::CantRead(n)) if n == "big"),
            "{got:?}"
        );
    }

    #[test]
    fn names_bsdtar_escaped_are_read_back() {
        assert_eq!(unescape("plain"), b"plain");
        assert_eq!(unescape("new\\nline\\ttab"), b"new\nline\ttab");
        assert_eq!(unescape("back\\\\slash"), b"back\\slash");
        assert_eq!(unescape("bell\\007x"), b"bell\x07x");
        assert_eq!(unescape("trailing\\"), b"trailing\\");
        assert_eq!(unescape("\\q"), b"\\q");
    }

    #[test]
    fn what_bsdtar_says_making_a_zip_is_sorted_into_reasons() {
        let one = |s: &str| Failed::from_pack_messages(&[s.to_string()]).compress_message();
        assert_eq!(
            one("bsdtar: Can't open `./sub/locked.txt': Permission denied"),
            "Gannet couldn't read “locked.txt”, so nothing was compressed"
        );
        assert_eq!(
            one("bsdtar: ./shut: Couldn't visit directory: Permission denied"),
            "Gannet couldn't read “shut”, so nothing was compressed"
        );
        assert_eq!(
            one("bsdtar: ./gone: Cannot stat: No such file or directory"),
            "Gannet couldn't read “gone”, so nothing was compressed"
        );
        assert_eq!(
            one("bsdtar: Can't open `./a: b\\nc': Permission denied"),
            "Gannet couldn't read “a: b\nc”, so nothing was compressed"
        );
        assert_eq!(
            one("bsdtar: Write error: No space left on device"),
            "There isn't enough space on the disk, so nothing was compressed"
        );
        assert_eq!(
            one("bwrap: Creating new namespace failed: Operation not permitted"),
            "Gannet couldn't start bsdtar in its jail, so nothing was compressed"
        );
        assert_eq!(
            one("bsdtar: Something else"),
            "bsdtar couldn't make the ZIP, so nothing was compressed"
        );
    }

    #[test]
    fn without_bsdtar_it_says_so() {
        let s = crate::testutil::Scratch::new();
        let archive = File::open(s.file("a.zip", b"PK")).unwrap();
        let got = unpack(
            s.path().join("no-such-bsdtar").as_os_str(),
            &archive,
            &s.dir("out"),
            &Limits::default(),
            false,
            |_| {},
            |_| true,
            |_| true,
        );
        assert!(matches!(got, Err(Failed::NoTool)), "{got:?}");
    }

    #[test]
    fn only_zip_7z_and_rar_have_an_index_worth_reading() {
        for n in ["a.zip", "B.ZIP", "c.7z", "d.rar"] {
            assert!(has_index(n.as_bytes()), "{n}");
        }
        for n in [
            "a.tar.gz",
            "a.tar.zst",
            "a.tar",
            "a.cpio",
            "zip",
            ".7z",
            "notes",
        ] {
            assert!(!has_index(n.as_bytes()), "{n}");
        }
    }

    #[test]
    fn a_listed_line_gives_its_path_and_size() {
        assert_eq!(
            listed_entry(b"-rw-r--r--  0 1000   1000     5000 Dec 10 22:12 ./a b/x y.txt"),
            Some((&b"./a b/x y.txt"[..], 5000))
        );
        assert_eq!(
            listed_entry(b"drwxr-xr-x  0 0      0           0 Dec  1  2025 d/"),
            Some((&b"d/"[..], 0))
        );
        assert_eq!(
            listed_entry(b"-rw-r--r--  0 0      0          12 Dec 10 22:12  leading space"),
            Some((&b" leading space"[..], 12))
        );
        assert_eq!(
            listed_entry(b"crw-r--r--  0 0      0         8,1 Dec 10 22:12 dev"),
            Some((&b"dev"[..], 0))
        );
        // An owner or group with a space moves every part after it along one, so nothing in the
        // line can be trusted, even when what lands in the size's place is a number.
        assert_eq!(
            listed_entry(b"-rw-r--r--  0 alice  Domain Users  5000 Dec 10 22:12 a.txt"),
            None
        );
        assert_eq!(
            listed_entry(b"-rw-r--r--  0 alice  Group 42   5000 Dec 10 22:12 a.txt"),
            None
        );
        assert_eq!(
            listed_entry(b"-rw-r--r--  0 0      0      lots Dec 10 22:12 a.txt"),
            None
        );
        assert_eq!(listed_entry(b"bsdtar: Error opening archive"), None);
        assert_eq!(listed_entry(b""), None);
    }

    fn bsdtar(args: &[&std::ffi::OsStr]) {
        assert!(
            Command::new("bsdtar")
                .env("LC_ALL", "C.UTF-8")
                .args(args)
                .status()
                .unwrap()
                .success(),
            "bsdtar {args:?}"
        );
    }

    fn listed(tool: &OsStr, archive: &Path) -> Option<u64> {
        listed_size(
            tool,
            &File::open(archive).unwrap(),
            Limits::default().memory,
            INDEX_TIME,
            || true,
        )
    }

    #[test]
    fn the_index_gives_what_an_archive_unpacks_to() {
        let s = crate::testutil::Scratch::new();
        s.file("src/zeros", &vec![0; 8 << 20]);
        s.file("src/sub/small.txt", b"small");
        let zip = s.path().join("a.zip");
        bsdtar(&[
            "-a".as_ref(),
            "-cf".as_ref(),
            zip.as_os_str(),
            "-C".as_ref(),
            s.path().join("src").as_os_str(),
            "zeros".as_ref(),
            "sub".as_ref(),
        ]);
        assert!(
            std::fs::metadata(&zip).unwrap().len() < 64 << 10,
            "it's the listed size, not the zip's"
        );
        assert_eq!(listed(OsStr::new(BSDTAR), &zip), Some((8 << 20) + 5));
        // Not an archive, or not one bsdtar reads: no answer, so no check.
        assert_eq!(
            listed(
                OsStr::new(BSDTAR),
                &s.file("b.zip", b"PK\x03\x04 not really a zip")
            ),
            None
        );
    }

    #[test]
    fn a_path_listed_twice_counts_once_at_its_largest() {
        let s = crate::testutil::Scratch::new();
        s.file("src/a.txt", &[b'x'; 3000]);
        s.file("src/b.txt", &[b'y'; 500]);
        let tar = s.path().join("t.tar");
        let src = s.path().join("src");
        bsdtar(&[
            "-cf".as_ref(),
            tar.as_os_str(),
            "-C".as_ref(),
            src.as_os_str(),
            "a.txt".as_ref(),
            "b.txt".as_ref(),
        ]);
        // A smaller a.txt added after it, as a newer version is added to an archive.
        s.file("src/a.txt", &[b'z'; 100]);
        bsdtar(&[
            "-rf".as_ref(),
            tar.as_os_str(),
            "-C".as_ref(),
            src.as_os_str(),
            "a.txt".as_ref(),
        ]);
        assert_eq!(listed(OsStr::new(BSDTAR), &tar), Some(3500));
    }

    #[test]
    fn an_index_that_takes_too_long_is_given_up_on() {
        let s = crate::testutil::Scratch::new();
        let tool = s.file(
            "bin/bsdtar",
            b"#!/bin/sh\necho '-rw-r--r--  0 0 0 99 Dec 10 22:12 a'\nexec sleep 30\n",
        );
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let archive = File::open(s.file("a.zip", b"PK")).unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            listed_size(
                tool.as_os_str(),
                &archive,
                Limits::default().memory,
                Duration::from_millis(300),
                || true
            ),
            None
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
        // Nor does it wait out the time once told to stop.
        let started = std::time::Instant::now();
        assert_eq!(
            listed_size(
                tool.as_os_str(),
                &archive,
                Limits::default().memory,
                Duration::from_secs(20),
                || false
            ),
            None
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_space_kept_free_is_5_percent_between_1_and_10_gib() {
        let l = Limits::default();
        let gib = 1u64 << 30;
        assert_eq!(l.keep_for(8 * gib), gib, "a small disk keeps 1 GiB");
        assert_eq!(l.keep_for(100 * gib), 5 * gib, "in between, 5%");
        assert_eq!(
            l.keep_for(3_200_000_000_000),
            10 * gib,
            "a 3.2 TB disk keeps 10 GiB, not 160 GB"
        );
        assert_eq!(l.keep_for(u64::MAX), 10 * gib);
    }

    #[test]
    fn what_bsdtar_says_is_sorted_into_reasons() {
        let one = |s: &str| Failed::from_messages(&[s.to_string()], 2 << 30);
        assert!(matches!(
            one("x a.txt: Incorrect passphrase: Unknown error -1"),
            Failed::Password
        ));
        assert!(matches!(
            one("x ../evil: Path contains '..': Unknown error -1"),
            Failed::Unsafe
        ));
        assert!(matches!(
            one("x ln/x: Cannot extract through symlink ln/x"),
            Failed::Unsafe
        ));
        assert!(matches!(
            one("x big: Write failed: No space left on device"),
            Failed::NoSpace
        ));
        assert!(matches!(
            one("bsdtar: Missing type keyword in mtree specification"),
            Failed::Unreadable
        ));
        assert!(matches!(
            one("bwrap: Creating new namespace failed: Operation not permitted"),
            Failed::JailFailed
        ));
        assert!(
            matches!(one("x bwrap: No space left on device"), Failed::NoSpace),
            "an entry's name isn't bubblewrap"
        );
        assert!(
            matches!(one("bsdtar: Error opening archive: Lzma library error: Cannot allocate memory"), Failed::Memory(m) if m == 2 << 30)
        );
        assert!(matches!(
            one("x r.bin: Lzma library error: Cannot allocate memory: Cannot allocate memory"),
            Failed::Memory(_)
        ));
        assert!(matches!(
            one("bsdtar: Can't allocate data for gzip decompression"),
            Failed::Memory(_)
        ));
        assert!(
            matches!(
                one("x Out of memory.txt: Damaged tar archive"),
                Failed::Unreadable
            ),
            "an entry's name isn't why it failed"
        );
        assert!(matches!(
            one("x Encrypted notes.txt: Damaged tar archive"),
            Failed::Unreadable
        ));
        assert!(matches!(
            one("x No space left.txt: Damaged tar archive"),
            Failed::Unreadable
        ));
        assert!(matches!(
            one(
                "bsdtar: error while loading shared libraries: libicudata.so.78: failed to map segment from shared object"
            ),
            Failed::Memory(_)
        ));
        assert_eq!(
            Failed::Memory(2 << 30).message(),
            "Unpacking it needs more than 2.1 GB of memory, so nothing was extracted"
        );
        assert_eq!(
            Failed::Full {
                keep: 1 << 30,
                started: true
            }
            .message(),
            "Stopped: unpacking would leave less than 1.1 GB free on this disk, so nothing was extracted"
        );
        assert_eq!(
            Failed::WontFit {
                needs: 48 << 30,
                keep: 1 << 30,
                free: 12 << 30
            }
            .message(),
            "It needs 51.5 GB, and 1.1 GB more kept free, but this disk only has 12.9 GB free, so nothing was extracted"
        );
        assert_eq!(
            Failed::Full {
                keep: 10 << 30,
                started: false
            }
            .message(),
            "Extracting keeps 10.7 GB free on this disk, and there's less than that, so nothing was extracted"
        );
    }
}
