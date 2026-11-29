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

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek};
use std::path::{Component, Path, PathBuf};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// The endings of the archives Gannet unpacks, longest first so `.tar.gz` wins over `.gz`.
/// Plain `.gz` or `.xz` files hold one compressed file rather than a folder of them, and
/// zip-based documents (`.docx`, `.jar`, `.apk`) belong to their own apps, so neither is here.
/// Disk images and packages aren't either: those are usually written to a drive or installed.
const ENDINGS: &[&str] = &[
    ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz", ".tar.lzma", ".tar.z", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst", ".tlz", ".tar", ".zip", ".7z", ".rar", ".cpio",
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

fn ending(name: &[u8]) -> Option<usize> {
    ENDINGS.iter().find(|e| name.len() > e.len() && name[name.len() - e.len()..].eq_ignore_ascii_case(e.as_bytes())).map(|e| e.len())
}

/// Whether a file called `name` is an archive Gannet unpacks when it's opened.
pub fn is_archive(name: &[u8]) -> bool {
    ending(name).is_some()
}

/// What the folder an archive unpacks into is called: its name without the archive ending.
pub fn folder_name(name: &[u8]) -> Vec<u8> {
    let stem = &name[..name.len() - ending(name).unwrap_or(0)];
    // Only dots would make a hidden folder, or `.` or `..`.
    if stem.iter().all(|&c| c == b'.') { b"Archive".to_vec() } else { stem.to_vec() }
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
            Failed::Unreadable => "It's damaged, or not a kind of archive Gannet can read, so nothing was extracted".into(),
            Failed::CantRead(name) => format!("Gannet couldn't read “{name}”, so nothing was extracted"),
            Failed::Io(e) => crate::listing::describe(e),
        }
    }

    /// What to tell the user when making a zip failed.
    pub fn compress_message(&self) -> String {
        match self {
            Failed::Cancelled => "Stopped".into(),
            Failed::NoTool => "Compressing needs bsdtar, from the libarchive package, which isn't installed".into(),
            Failed::NoJail => "Compressing needs bubblewrap, which isn't installed".into(),
            Failed::JailFailed => "Gannet couldn't start bsdtar in its jail, so nothing was compressed".into(),
            Failed::CantRead(name) => format!("Gannet couldn't read “{name}”, so nothing was compressed"),
            Failed::NoSpace => "There isn't enough space on the disk, so nothing was compressed".into(),
            Failed::Password | Failed::Unsafe | Failed::Unreadable => "bsdtar couldn't make the ZIP, so nothing was compressed".into(),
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
            let Some(l) = l.strip_prefix("bsdtar: ") else { continue };
            let name = if let Some(rest) = l.strip_prefix("Can't open `") {
                rest.rsplit_once("': ").map(|(n, _)| n)
            } else {
                [": Couldn't visit directory", ": Cannot stat", ": Couldn't open", ": Can't read"].iter().find_map(|m| l.find(m).map(|i| &l[..i]))
            };
            if let Some(name) = name {
                let name = unescape(name.strip_prefix("./").unwrap_or(name));
                let last = Path::new(OsStr::from_bytes(&name)).file_name().map_or_else(|| String::from_utf8_lossy(&name).into_owned(), |n| n.to_string_lossy().into_owned());
                return Failed::CantRead(last);
            }
        }
        Failed::Unreadable
    }

    /// Sorts out what `bsdtar` said on a failure, in the C.UTF-8 locale.
    fn from_messages(lines: &[String]) -> Failed {
        let said = |s: &str| lines.iter().any(|l| l.contains(s));
        // Only bubblewrap's own messages start like this: bsdtar's start with "bsdtar:" or "x ".
        if lines.iter().any(|l| l.starts_with("bwrap: ")) {
            Failed::JailFailed
        } else if said("passphrase") || said("Passphrase") || said("Encrypted") || said("encrypted") {
            Failed::Password
        } else if said("Path contains '..'") || said("through symlink") || said("Hard-link target") {
            Failed::Unsafe
        } else if said("No space left") || said("Disk quota") {
            Failed::NoSpace
        } else {
            Failed::Unreadable
        }
    }
}

/// Unpacks `archive` into the folder `into`, with the program `tool` (`BSDTAR`, but for tests),
/// in the jail. `on_entry` hears each entry's name as it's written. `keep_going` hears how far
/// into the archive it has read, about every 50ms, and stops it by answering false.
pub fn unpack(tool: &OsStr, archive: &File, into: &Path, mut on_entry: impl FnMut(&str), mut keep_going: impl FnMut(u64) -> bool) -> Result<(), Failed> {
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
    let args = ["-x", "-v", "--no-same-owner", "--no-same-permissions", "--passphrase", "gannet", "-f", "-", "-C", JAILED_OUT];
    let jailed = Jailed { tool, folder: (out, false), file: None, args: &args, stdin: Stdio::from(input), feed: None };
    let problems = jailed.run(
        // An entry that failed is listed with its reason after a colon.
        |line| match line.strip_prefix("x ") {
            Some(name) if !name.contains(": ") => {
                on_entry(name);
                None
            }
            _ => Some(line),
        },
        || keep_going(reading.stream_position().unwrap_or(0)),
    )?;
    let Some(problems) = problems else { return Ok(()) };
    Err(match Failed::from_messages(&problems) {
        // A zip's old ZipCrypto lock checks a password against one byte, so about one archive
        // in 256 takes the made-up passphrase above, then fails to decompress, which reads as
        // damage. The zip itself says whether it's locked (ALI-2187). A locked zip that's also
        // damaged reads as locked too: the two can't be told apart, and it can't be opened either way.
        Failed::Unreadable if zip_is_locked(archive) => Failed::Password,
        failed => failed,
    })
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
pub fn pack(tool: &OsStr, from: &Path, names: &[PathBuf], out: &File, mut on_entry: impl FnMut(&Path), keep_going: impl FnMut() -> bool) -> Result<(), Failed> {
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
    let args = ["-c", "-v", "--format", "zip", "-f", JAILED_ZIP, "-C", JAILED_OUT, "-s", ",^\\./,,S", "--null", "-T", "-"];
    let jailed = Jailed { tool, folder: (folder, true), file: Some(zip), args: &args, stdin: Stdio::piped(), feed: Some(feed) };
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
        keep_going,
    )?;
    match problems {
        None => Ok(()),
        // A full disk reads only as a write error: bsdtar doesn't say why. The half-made zip is
        // still there, so the disk it's on is as full as it got.
        Some(problems) => Err(match Failed::from_pack_messages(&problems) {
            Failed::Unreadable if problems.iter().any(|l| l.contains("Write error")) && nearly_full(out) => Failed::NoSpace,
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
    let flags = if follow { libc::O_DIRECTORY } else { libc::O_DIRECTORY | libc::O_NOFOLLOW };
    let folder = std::fs::OpenOptions::new().read(true).custom_flags(flags).open(path).map_err(Failed::Io)?;
    crate::jail::high(&folder).map_err(Failed::Io)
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
}

impl Jailed<'_> {
    /// Runs it to the end. Each line it says on stderr goes to `line`, which hands back the ones
    /// that are problems. `keep_going` is asked about every 50ms, and stops it by answering false.
    /// Gives back None if it succeeded, or the problems it reported if not.
    fn run(self, mut line: impl FnMut(String) -> Option<String>, mut keep_going: impl FnMut() -> bool) -> Result<Option<Vec<String>>, Failed> {
        let (folder, read_only) = self.folder;
        let file = self.file;
        let mut command = Command::new("bwrap");
        for (option, values) in crate::jail::RULES {
            command.arg(option).args(*values);
        }
        command.args([if read_only { "--ro-bind-fd" } else { "--bind-fd" }, &FD_OUT.to_string(), JAILED_OUT]);
        if file.is_some() {
            command.args(["--bind-fd", &FD_ZIP.to_string(), JAILED_ZIP]);
        }
        let first_free = if file.is_some() { FD_ZIP + 1 } else { FD_OUT + 1 };
        command
            .arg("--ro-bind")
            .arg(self.tool)
            // UTF-8, or names that aren't ASCII fail to convert; C.UTF-8 keeps its messages in English.
            .args([JAILED_TOOL, "--setenv", "LC_ALL", "C.UTF-8", "--", JAILED_TOOL])
            .args(self.args)
            .stdin(self.stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // If Gannet is killed, bsdtar goes with it rather than writing on into a hidden file or
        // folder. That follows the thread that started it, which is this one, waiting below until
        // it ends. The jail's --die-with-parent passes it on from bubblewrap to bsdtar.
        // SAFETY: only async-signal-safe calls, on integers and descriptors this process owns. The
        // closure owns the copies of the folder and file, so they're open until the command is
        // spawned and dropped. Both copies are at 64 or above, so neither dup2 closes the other.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(folder.as_raw_fd(), FD_OUT) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if let Some(f) = &file
                    && libc::dup2(f.as_raw_fd(), FD_ZIP) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                if libc::close_range(first_free as libc::c_uint, libc::c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC as libc::c_int) != 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .map_err(|e| if e.kind() == io::ErrorKind::NotFound { Failed::NoJail } else { Failed::Io(e) })?;
        // Written from its own thread, so a long list can't fill the pipe while this one waits.
        // A write that fails because bsdtar has gone is fine: its exit says why.
        let stop = |child: &mut std::process::Child| {
            let _ = child.kill();
            let _ = child.wait();
        };
        // A thread that can't start ends the run: without the names, bsdtar would make an empty
        // zip and succeed.
        let writer = match (self.feed, child.stdin.take()) {
            (Some(feed), Some(mut stdin)) => match std::thread::Builder::new().name("gannet-pack-names".into()).spawn(move || {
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
        let reader = match std::thread::Builder::new().name("gannet-bsdtar".into()).spawn(move || {
            for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
                if tx.send(String::from_utf8_lossy(&line).into_owned()).is_err() {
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
            if !keep_going() {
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
    let Ok(len) = archive.metadata().map(|m| m.len()) else { return false };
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
        let end = tail.windows(4).rposition(|w| w == b"PK\x05\x06").filter(|&i| i + 22 <= tail.len())?;
        let (size, offset) = (u64::from(u32_at(&tail, end + 12)), u64::from(u32_at(&tail, end + 16)));
        if size > LIMIT || offset.checked_add(size).is_none_or(|e| e > len) {
            return None;
        }
        let dir = read(offset, size)?;
        let mut at = 0;
        while at + 46 <= dir.len() && &dir[at..at + 4] == b"PK\x01\x02" {
            if u16_at(&dir, at + 8) & 1 == 1 {
                return Some(true);
            }
            at += 46 + usize::from(u16_at(&dir, at + 28)) + usize::from(u16_at(&dir, at + 30)) + usize::from(u16_at(&dir, at + 32));
        }
        Some(false)
    };
    if directory_says_locked() == Some(true) {
        return true;
    }
    read(0, 30.min(len)).is_some_and(|head| head.len() == 30 && &head[..4] == b"PK\x03\x04" && u16_at(&head, 6) & 1 == 1)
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
    let checked = open_up(&root, &root, cancel, &mut opened).and_then(|()| links_inside(&root, &root, cancel));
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
        let mode = if rel.as_os_str().is_empty() { mode | 0o200 } else { *mode };
        let _ = std::fs::set_permissions(root.join(rel), std::fs::Permissions::from_mode(mode));
    }
}

fn open_up(root: &Path, dir: &Path, cancel: &AtomicBool, opened: &mut Opened) -> Result<(), Failed> {
    let mode = std::fs::symlink_metadata(dir).map_err(Failed::Io)?.permissions().mode() & 0o7777;
    if mode & 0o700 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700)).map_err(Failed::Io)?;
        opened.push((dir.strip_prefix(root).unwrap_or(Path::new("")).to_path_buf(), mode));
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
        for n in ["a.zip", "a.ZIP", "a.tar.gz", "b.tgz", "c.tar.zst", "d.7z", "e.rar", "f.tar", "g.Tar.Xz"] {
            assert!(is_archive(n.as_bytes()), "{n}");
        }
        for n in ["a.gz", "report.docx", "app.jar", "disk.iso", "pkg.deb", "zip", ".zip", "a.zip.txt", "notes"] {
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
            std::os::unix::fs::symlink(format!("l{0}/l{0}", i + 1), root.join(format!("l{i}"))).unwrap();
        }
        std::os::unix::fs::symlink(".", root.join("l30")).unwrap();
        let started = std::time::Instant::now();
        let at = |name: &str| resolve(&root, root.clone(), Path::new(name), &mut 40);
        assert_eq!(at("l26"), Some(root.clone()));
        assert_eq!(at("l25"), None);
        assert_eq!(at("l0"), None);
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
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
            std::fs::set_permissions(root.join("d"), std::fs::Permissions::from_mode(0o000)).unwrap();
            let found = check_links(&root, &AtomicBool::new(false));
            let mode = std::fs::symlink_metadata(root.join("d")).unwrap().permissions().mode() & 0o7777;
            std::fs::set_permissions(root.join("d"), std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(matches!(found, Err(Failed::Unsafe)), "{name}, link first {link_first}: {found:?}");
            assert_eq!(mode, 0o000, "d gets its mode back");
        }
    }

    /// A ZipCrypto zip whose one check byte happens to take the passphrase `unpack` tries, so
    /// bsdtar gets as far as decompressing and says only that that failed (ALI-2187). About one
    /// newly made locked zip in 256 is like this, which made a test flaky. Its password is
    /// "secret".
    const LOCKED_BUT_CHECK_BYTE_PASSES: &[u8] = include_bytes!("../tests/data/locked-check-byte-passes.zip");

    fn unpack_bytes(bytes: &[u8]) -> Result<(), Failed> {
        let s = crate::testutil::Scratch::new();
        let archive = File::open(s.file("a.zip", bytes)).unwrap();
        unpack(OsStr::new(BSDTAR), &archive, &s.dir("out"), |_| {}, |_| true)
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
        assert!(locked(&LOCKED_BUT_CHECK_BYTE_PASSES[..LOCKED_BUT_CHECK_BYTE_PASSES.len() / 2]));
        s.file("src/a.txt", b"plain");
        let plain = s.path().join("plain.zip");
        let made = Command::new("bsdtar").args(["--format", "zip", "-cf"]).arg(&plain).arg("-C").arg(s.path().join("src")).arg("a.txt").status().unwrap();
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
        assert!(std::env::var_os("GANNET_TEST_SANDBOX").is_some(), "run tests with scripts/test.sh");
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
        let got = unpack(tool.as_os_str(), &File::open(&archive).unwrap(), &out, |_| {}, |_| true);
        assert!(got.is_ok(), "the stand-in could reach more than it should: {got:?}");
        assert_eq!(std::fs::read_to_string(out.join("made")).unwrap(), "made\n");
    }

    #[test]
    fn making_a_zip_bsdtar_reads_only_the_folder_and_writes_only_the_zip() {
        assert!(std::env::var_os("GANNET_TEST_SANDBOX").is_some(), "run tests with scripts/test.sh");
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
        let got = pack(tool.as_os_str(), &from, &[PathBuf::from("a.txt")], &out, |n| entries.push(n.to_path_buf()), || true);
        assert!(got.is_ok(), "the stand-in could reach more than it should: {got:?}");
        assert_eq!(std::fs::read_to_string(&zip).unwrap(), "zipped\n");
        assert_eq!(entries, [PathBuf::from("a.txt")]);
        assert_eq!(names_in(&from), ["a.txt"]);
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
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
        let got = pack(tool.as_os_str(), &from, &[PathBuf::from("small"), PathBuf::from("big")], &out, |n| entries.push(n.to_path_buf()), || true);
        assert_eq!(entries, [PathBuf::from("small")]);
        assert!(matches!(&got, Err(Failed::CantRead(n)) if n == "big"), "{got:?}");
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
        assert_eq!(one("bsdtar: Can't open `./sub/locked.txt': Permission denied"), "Gannet couldn't read “locked.txt”, so nothing was compressed");
        assert_eq!(one("bsdtar: ./shut: Couldn't visit directory: Permission denied"), "Gannet couldn't read “shut”, so nothing was compressed");
        assert_eq!(one("bsdtar: ./gone: Cannot stat: No such file or directory"), "Gannet couldn't read “gone”, so nothing was compressed");
        assert_eq!(one("bsdtar: Can't open `./a: b\\nc': Permission denied"), "Gannet couldn't read “a: b\nc”, so nothing was compressed");
        assert_eq!(one("bsdtar: Write error: No space left on device"), "There isn't enough space on the disk, so nothing was compressed");
        assert_eq!(one("bwrap: Creating new namespace failed: Operation not permitted"), "Gannet couldn't start bsdtar in its jail, so nothing was compressed");
        assert_eq!(one("bsdtar: Something else"), "bsdtar couldn't make the ZIP, so nothing was compressed");
    }

    #[test]
    fn without_bsdtar_it_says_so() {
        let s = crate::testutil::Scratch::new();
        let archive = File::open(s.file("a.zip", b"PK")).unwrap();
        let got = unpack(s.path().join("no-such-bsdtar").as_os_str(), &archive, &s.dir("out"), |_| {}, |_| true);
        assert!(matches!(got, Err(Failed::NoTool)), "{got:?}");
    }

    #[test]
    fn what_bsdtar_says_is_sorted_into_reasons() {
        let one = |s: &str| Failed::from_messages(&[s.to_string()]);
        assert!(matches!(one("x a.txt: Incorrect passphrase: Unknown error -1"), Failed::Password));
        assert!(matches!(one("x ../evil: Path contains '..': Unknown error -1"), Failed::Unsafe));
        assert!(matches!(one("x ln/x: Cannot extract through symlink ln/x"), Failed::Unsafe));
        assert!(matches!(one("x big: Write failed: No space left on device"), Failed::NoSpace));
        assert!(matches!(one("bsdtar: Missing type keyword in mtree specification"), Failed::Unreadable));
        assert!(matches!(one("bwrap: Creating new namespace failed: Operation not permitted"), Failed::JailFailed));
        assert!(matches!(one("x bwrap: No space left on device"), Failed::NoSpace), "an entry's name isn't bubblewrap");
    }
}
