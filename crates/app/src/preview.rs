//! The preview: what's showing, the background work that fetches it, and drawing it. It runs in a
//! window of its own, in a process of its own (`gannet --preview`), which is an `App` with
//! `viewer` set: its folder listing is what the arrows walk through. The file manager's side of
//! it is at the end: opening and closing that process, and following each other's cursor.
//! The preview pane beside the list (see `pane`) is the same component, in the list's own window.
//! Nothing here decodes. That happens in yet another process (see `decode`), and this thread
//! only ever draws pixels that are ready.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gannet_core::foldersize::{self, Tally};
use gannet_core::history::Stop;
use gannet_core::listing::{SortKey, SortSpec, Stat};
use gannet_core::mime::{self, MimeDb};
use gannet_core::thumbcache;
use gannet_core::thumbnailers::Thumbnailers;
use gannet_core::tokens::{motion, radius, size, spacing};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, fstat, memfd_create};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use rustix::pipe::{PipeFlags, pipe_with};
use xkbcommon::xkb::keysyms as k;

use crate::app::{App, BTN_EXTRA, BTN_LEFT, BTN_SIDE, Cmd, HAIRLINE, Hit, Hub, Msg};
use crate::canvas::{Canvas, Rect};
use crate::decode;
use crate::doc::{self, Doc};
use crate::docview;
use crate::format;
use crate::icons::{self, Icon};
use crate::media::{self, Ending, Frames, PlayState, Remote, Said, StartError};
use crate::tools;
use crate::tooltip::Spot;
use crate::wl::Mods;

pub mod pane;

/// A file arriving this fast never shows its thumbnail, or a flash of one.
const THUMBNAIL_AFTER: Duration = motion::THUMBNAIL_AFTER;
/// Words on screen for a blink look like a glitch, so they wait.
const LOADING_AFTER: Duration = motion::LOADING_AFTER;
/// Holding an arrow runs through files. Only stopping on one is worth a process.
const MOVE_SETTLE: Duration = motion::MOVE_SETTLE;
/// Steps closer together than this are a key being held.
const HELD: Duration = Duration::from_millis(100);
/// The biggest file worth reading before anyone's asked for it.
const AHEAD_MAX: u64 = 64 << 20;
const THUMBNAIL_LIMIT: Duration = Duration::from_secs(2);
/// Longer than the decoder's CPU limit, for a file on a stalled disk.
const DECODE_LIMIT: Duration = Duration::from_secs(30);
/// A smooth copy this many times the popup's own size is mostly memory nobody can see.
const SMOOTH_MAX_AREAS: i64 = 4;
const ZOOM_STEP: f64 = 1.25;
const ZOOM_MAX: f64 = 16.0;
const REPORTS_CATCH_UP: Duration = Duration::from_millis(250);
const SEEK_STEP: f64 = 5.0;
const VOLUME_STEP: f64 = 5.0;
const TITLE_H: f32 = size::PREVIEW_TITLE;
const FOOT_H: f32 = size::PREVIEW_FOOT;

const DAMAGED: &str = "This image can't be read. It may be damaged.";
const DAMAGED_TEXT: &str = "This file can't be read as text";
const TEXT_TOO_LARGE: &str = "This file took too much work to show as text";
const TOO_LARGE: &str = "This image is too large to preview";
const NO_BUBBLEWRAP: &str = "Playing video and sound needs bubblewrap, which isn't installed";
const NO_MPV: &str = "Playing video and sound needs mpv, which isn't installed";
const PLAYER_FAILED: &str = "The player couldn't start";
const NO_JAIL: &str = "The player couldn't start its sandbox";
const CANT_PLAY: &str = "This can't be played. It may be damaged.";
const SANDBOX_STOPPED: &str = "The preview was stopped by its sandbox";
const NO_SANDBOX: &str = "Previews are off: this system can't run the previewer safely";

/// Pixels in memory another process wrote, so dropping this hands them straight back.
pub struct ImageBuf {
    ptr: *mut std::ffi::c_void,
    len: usize,
    /// The pixels here, which are fewer than the file's if the decoder shrank it to fit.
    pub w: u32,
    pub h: u32,
    /// The size the picture has in its file.
    pub full: (u32, u32),
    header: usize,
    /// How long each frame shows, for an image that moves. Empty for a still one.
    pub delays: Vec<Duration>,
}

// SAFETY: the mapping is read-only and sealed against shrinking, and only `Drop` unmaps it.
unsafe impl Send for ImageBuf {}
// SAFETY: as above; shared reads of it are fine.
unsafe impl Sync for ImageBuf {}

impl ImageBuf {
    /// Checks what the decoder wrote, as it may have been handed a hostile file.
    pub(crate) fn from_memfd(fd: &OwnedFd) -> Option<Self> {
        // Without this, a truncated file would fault when read rather than fail here.
        fcntl_add_seals(fd, SealFlags::SHRINK | SealFlags::GROW).ok()?;
        let len = usize::try_from(fstat(fd).ok()?.st_size).ok()?;
        if len < decode::HEADER {
            return None;
        }
        // SAFETY: a new read-only mapping of a sealed file, at an address the kernel chooses.
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ,
                MapFlags::SHARED,
                fd,
                0,
            )
        }
        .ok()?;
        // Unmapped again by `drop` if it turns out to be wrong.
        let mut image = Self {
            ptr,
            len,
            w: 0,
            h: 0,
            full: (0, 0),
            header: decode::HEADER,
            delays: Vec::new(),
        };
        // SAFETY: `len` bytes are mapped until `image` is dropped, and at least `HEADER` exist.
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
        let word = |at: usize| Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        image.w = word(4)?;
        image.h = word(8)?;
        image.full = (image.w, image.h);
        let frame = (image.w as u64)
            .checked_mul(image.h as u64)?
            .checked_mul(4)?;
        let frames = match &bytes[..4] {
            magic if magic == decode::MAGIC => 1,
            magic if magic == decode::FITTED_MAGIC => {
                image.header = decode::FITTED_HEADER;
                image.full = (word(12)?, word(16)?);
                if image.full.0 < image.w || image.full.1 < image.h {
                    return None;
                }
                1
            }
            magic if magic == decode::ANIMATION_MAGIC => {
                let count = word(len.checked_sub(4)?)? as u64;
                if !(2..=decode::MAX_FRAMES as u64).contains(&count) {
                    return None;
                }
                count
            }
            _ => return None,
        };
        let pixels_end = frame
            .checked_mul(frames)?
            .checked_add(image.header as u64)?;
        let want = if frames == 1 {
            pixels_end
        } else {
            pixels_end.checked_add(4 * frames + 4)?
        };
        if image.w == 0 || image.h == 0 || want != len as u64 {
            return None;
        }
        if frames > 1 {
            image.delays = (0..frames as usize)
                .map(|i| word(pixels_end as usize + i * 4).map(frame_delay))
                .collect::<Option<_>>()?;
        }
        Some(image)
    }

    /// How many pictures it holds: one, or an animation's frames.
    pub fn frames(&self) -> usize {
        self.delays.len().max(1)
    }

    /// Whether the file has more pixels than this.
    pub fn is_shrunk(&self) -> bool {
        self.full != (self.w, self.h)
    }

    /// The first frame, which is the whole of a still image.
    pub fn pixels(&self) -> &[u8] {
        self.frame(0)
    }

    pub fn frame(&self, index: usize) -> &[u8] {
        let size = self.w as usize * self.h as usize * 4;
        let start = self.header + index.min(self.frames() - 1) * size;
        // SAFETY: mapped for `len` bytes until drop, and `from_memfd` checked every frame fits.
        unsafe { std::slice::from_raw_parts((self.ptr as *const u8).add(start), size) }
    }
}

#[cfg(test)]
impl ImageBuf {
    /// A 1×1 animation with these delays, as a decoder would write it.
    pub fn animation_for_test(delays_ms: &[u32]) -> Self {
        let mut out = decode::ANIMATION_MAGIC.to_vec();
        for word in [1, 1]
            .into_iter()
            .chain(std::iter::repeat_n(0, delays_ms.len()))
            .chain(delays_ms.iter().copied())
            .chain([delays_ms.len() as u32])
        {
            out.extend_from_slice(&word.to_ne_bytes());
        }
        let fd = memfd_create("test", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        rustix::io::write(&fd, &out).unwrap();
        Self::from_memfd(&fd).unwrap()
    }
}

/// How long a frame shows. Browsers show a frame asking for next to no time for a tenth of a
/// second, and files are made to look right in them.
fn frame_delay(ms: u32) -> Duration {
    Duration::from_millis(if ms < 20 { 100 } else { ms.min(60_000) as u64 })
}

impl Drop for ImageBuf {
    fn drop(&mut self) {
        // SAFETY: this is the mapping from `from_memfd`, and nothing can still borrow it.
        let _ = unsafe { munmap(self.ptr, self.len) };
    }
}

/// The file-type database, read the first time a preview needs it rather than at startup.
pub struct Kinds {
    dirs: Vec<PathBuf>,
    lang: Option<String>,
    db: OnceLock<MimeDb>,
    thumbnailer_dirs: Vec<PathBuf>,
    thumbnailers: OnceLock<Thumbnailers>,
}

impl Kinds {
    /// `dirs` are the `mime` folders, first wins; `lang` is the user's language, like `de_DE.UTF-8`.
    pub fn new(dirs: Vec<PathBuf>, lang: Option<String>) -> Self {
        Self {
            dirs,
            lang,
            db: OnceLock::new(),
            thumbnailer_dirs: Vec::new(),
            thumbnailers: OnceLock::new(),
        }
    }

    /// Where the system's thumbnailers are described (`thumbnailers` folders), first wins.
    pub fn with_thumbnailers(mut self, dirs: Vec<PathBuf>) -> Self {
        self.thumbnailer_dirs = dirs;
        self
    }

    pub(crate) fn thumbnailers(&self) -> &Thumbnailers {
        self.thumbnailers
            .get_or_init(|| Thumbnailers::load(&self.thumbnailer_dirs))
    }

    /// The database if it's been read, for a caller that can't wait for that.
    fn ready(&self) -> Option<&MimeDb> {
        self.db.get()
    }

    pub(crate) fn db(&self) -> &MimeDb {
        self.db.get_or_init(|| MimeDb::load(&self.dirs))
    }
}

impl Default for Kinds {
    fn default() -> Self {
        Self::new(Vec::new(), None)
    }
}

/// What can be said about any file, for the ones that have nothing better to show.
#[derive(Clone)]
pub struct Info {
    pub mime: String,
    pub description: String,
    pub icon: Icon,
    pub size: Option<u64>,
    pub modified: Option<i64>,
    /// A picture another program already made of it, if there is one.
    pub thumbnail: Option<Arc<ImageBuf>>,
    /// For a folder, what's in it, once counting has started.
    pub folder: Option<Tally>,
}

pub enum Found {
    Thumbnail(Arc<ImageBuf>),
    Info(Info),
    /// How far counting a folder's contents has got.
    Folder(Tally),
    Full {
        image: Arc<ImageBuf>,
        size: u64,
    },
    Message(String),
    Scaled {
        scale_gen: u64,
        w: i32,
        h: i32,
        rgba: Vec<u8>,
    },
    VideoStarted {
        remote: Remote,
        frames: Frames,
    },
    VideoFrame {
        index: usize,
        w: u32,
        h: u32,
    },
    VideoState(PlayState),
    /// The player has no picture to show, but it's playing: this is what it's playing.
    Sound(Info),
    /// Text, or Markdown, ready to lay out.
    Doc {
        doc: Doc,
        info: Info,
    },
    /// A PDF's page sizes, each to be drawn when it's scrolled to.
    Pdf {
        pages: Vec<tools::Page>,
        info: Info,
    },
    /// One page of a PDF drawn this wide, or `None` if it couldn't be.
    PdfPage {
        index: usize,
        width: i32,
        image: Option<Arc<ImageBuf>>,
    },
    /// A picture of the file that one of the system's thumbnailers made, and which one.
    Picture {
        image: Arc<ImageBuf>,
        by: String,
    },
    /// A video or sound that isn't to play yet, and a picture of it if there is one.
    /// `more` if a sharper picture is on its way.
    Still {
        image: Option<Arc<ImageBuf>>,
        info: Info,
        more: bool,
    },
    /// A picture of one of the files selected together.
    Stacked(Arc<ImageBuf>),
    /// Reading a file ahead came to nothing, so it'll be read when it's asked for.
    NotAhead,
}

pub struct Event {
    pub generation: u64,
    pub found: Found,
}

/// One running decoder process.
pub(crate) struct Helper {
    child: Child,
    /// Its stderr. Nothing's read from this but the end of it, which means it has exited.
    gone: OwnedFd,
    pub(crate) output: OwnedFd,
    status: Option<ExitStatus>,
    /// The pipe has ended. That nearly always means it has exited, but a process can close its
    /// stderr and carry on, so it still gets asked rather than waited on.
    pipe_ended: bool,
}

pub(crate) enum Waited {
    Exited(ExitStatus),
    Cancelled,
    TimedOut,
}

impl Helper {
    /// Decodes `input` as an image, or as a document with `mode` (see `decode::TEXT_ARG`).
    fn spawn(input: File, mode: Option<&str>) -> std::io::Result<Self> {
        let output = memfd_create(
            "gannet-preview",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        // `/proc/self/exe` rather than a path: this binary, even if it's been upgraded since.
        let mut command = Command::new("/proc/self/exe");
        command
            .arg(decode::ARG)
            .args(mode)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(input));
        Self::run(command, output)
    }

    /// Decodes `input` as a list row's thumbnail (see `decode::thumbnail`).
    pub(crate) fn spawn_thumbnail(input: File) -> std::io::Result<Self> {
        let output = memfd_create(
            "gannet-thumbnail",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        let mut command = Command::new("/proc/self/exe");
        command
            .arg(decode::THUMBNAIL_ARG)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(input));
        Self::run(command, output)
    }

    fn run(mut command: Command, output: OwnedFd) -> std::io::Result<Self> {
        let (gone, stderr) = pipe_with(PipeFlags::CLOEXEC)?;
        let child = command
            .stdout(Stdio::from(output.try_clone()?))
            .stderr(Stdio::from(stderr))
            .spawn()?;
        // The `Command` holds its copies of these until it's dropped, and the end of the pipe
        // can't show until then.
        drop(command);
        Ok(Self {
            child,
            gone,
            output,
            status: None,
            pipe_ended: false,
        })
    }

    pub(crate) fn wait(&mut self, cancel: &OwnedFd, limit: Duration) -> Waited {
        if let Some(status) = self.status {
            return Waited::Exited(status);
        }
        let deadline = Instant::now() + limit;
        loop {
            if self.pipe_ended {
                match self.child.try_wait() {
                    Ok(Some(status)) => {
                        self.status = Some(status);
                        return Waited::Exited(status);
                    }
                    Ok(None) => {}
                    Err(_) => return Waited::TimedOut,
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Waited::TimedOut;
            }
            let wait = if self.pipe_ended {
                left.min(Duration::from_millis(1))
            } else {
                left
            };
            let timeout = Timespec {
                tv_sec: wait.as_secs() as _,
                tv_nsec: wait.subsec_nanos() as _,
            };
            let mut fds = [
                PollFd::new(cancel, PollFlags::IN),
                PollFd::new(&self.gone, PollFlags::IN),
            ];
            let watching = if self.pipe_ended { 1 } else { 2 };
            match poll(&mut fds[..watching], Some(&timeout)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(_) => return Waited::TimedOut,
            }
            let (cancelled, readable) =
                (!fds[0].revents().is_empty(), !fds[1].revents().is_empty());
            if cancelled {
                return Waited::Cancelled;
            }
            if readable && !self.pipe_ended {
                let mut buf = [0u8; 256];
                self.pipe_ended = matches!(rustix::io::read(&self.gone, &mut buf), Ok(0) | Err(_));
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if self.status.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The background work for one file. Dropping this stops it, which kills its decoder.
pub struct Job {
    cancel: Arc<OwnedFd>,
}

impl Job {
    fn start(
        hub: Hub,
        generation: u64,
        path: PathBuf,
        kinds: Arc<Kinds>,
        cache_home: Option<PathBuf>,
        slow: Option<Duration>,
        room: Room,
    ) -> Option<Self> {
        Self::run(hub, generation, move |cancel, send| {
            let place = Place {
                path: &path,
                kinds: &kinds,
                cache_home: cache_home.as_deref(),
            };
            fetch(&place, slow, room, cancel, send)
        })
    }

    /// Reads a picture that isn't showing yet, as long as it's still the file the list knows.
    /// A video's is its still, which takes `stills`.
    fn ahead(
        hub: Hub,
        generation: u64,
        path: PathBuf,
        seen: (u64, i64),
        area: (i32, i32),
        stills: Option<(Arc<Kinds>, Option<PathBuf>)>,
    ) -> Option<Self> {
        Self::run(hub, generation, move |cancel, _| {
            let read = || {
                // Looked up first as well, as opening a file on a share that's gone can hang.
                if gannet_core::mounts::on_network(&gannet_core::mounts::read_mounts(), &path) {
                    return None;
                }
                let file = File::options()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&path)
                    .ok()?;
                let meta = file
                    .metadata()
                    .ok()
                    .filter(|m| m.is_file() && (m.len(), m.mtime()) == seen)?;
                // Where it really is, links resolved. From the kernel's memory, so it can't hang.
                let real = std::fs::read_link(format!(
                    "/proc/self/fd/{}",
                    std::os::fd::AsRawFd::as_raw_fd(&file)
                ))
                .ok()?;
                if gannet_core::mounts::on_network(&gannet_core::mounts::read_mounts(), &real) {
                    return None;
                }
                if let Some((kinds, cache_home)) = &stills {
                    let place = Place {
                        path: &path,
                        kinds,
                        cache_home: cache_home.as_deref(),
                    };
                    let found = fetch(
                        &place,
                        None,
                        Room {
                            area,
                            shrink: true,
                            pane: true,
                            play: false,
                        },
                        cancel,
                        &|_| {},
                    );
                    return found.filter(|f| matches!(f, Found::Still { image: Some(_), .. }));
                }
                let mut helper = Helper::spawn(
                    file,
                    Some(&format!("{}{},{}", decode::AHEAD_ARG, area.0, area.1)),
                )
                .ok()?;
                match helper.wait(cancel, DECODE_LIMIT) {
                    Waited::Exited(status) => answer(status, &helper.output, meta.len())
                        .filter(|f| matches!(f, Found::Full { .. })),
                    _ => None,
                }
            };
            let found = read();
            (!cancelled_within(cancel, Duration::ZERO)).then(|| found.unwrap_or(Found::NotAhead))
        })
    }

    /// Runs `work` on a thread of its own, passing on what it finds.
    fn run(
        hub: Hub,
        generation: u64,
        work: impl FnOnce(&OwnedFd, &dyn Fn(Found)) -> Option<Found> + Send + 'static,
    ) -> Option<Self> {
        let cancel = Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).ok()?);
        let theirs = cancel.clone();
        std::thread::Builder::new()
            .name("gannet-preview".into())
            .spawn(move || {
                if let Some(found) = work(&theirs, &|found| {
                    hub.send(Msg::Preview(Event { generation, found }))
                }) {
                    hub.send(Msg::Preview(Event { generation, found }));
                }
            })
            .ok()?;
        Some(Self { cancel })
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = rustix::io::write(&*self.cancel, &1u64.to_ne_bytes());
    }
}

fn message(text: &str) -> Option<Found> {
    Some(Found::Message(text.to_string()))
}

/// The file being fetched, and what's needed to describe it.
struct Place<'a> {
    path: &'a Path,
    kinds: &'a Kinds,
    cache_home: Option<&'a Path>,
}

/// The window's space for a file, and whether a bigger image comes back shrunk to fit it.
#[derive(Clone, Copy)]
struct Room {
    area: (i32, i32),
    shrink: bool,
    /// For the pane, which shows whatever's selected without being asked: a video waits for Play,
    /// and a folder is counted only for so long.
    pane: bool,
    play: bool,
}

/// Gets one file on screen. Returns its final answer, or `None` if it's been cancelled.
fn fetch(
    at: &Place,
    slow: Option<Duration>,
    Room {
        area,
        shrink,
        pane,
        play: plays,
    }: Room,
    cancel: &OwnedFd,
    send: &dyn Fn(Found),
) -> Option<Found> {
    let path = at.path;
    // Folders, pipes, sockets and devices are only described, never opened: a socket can't be,
    // and a device may not be yours to read.
    if let Ok(meta) = std::fs::metadata(path)
        && !meta.is_file()
    {
        let found = describe(at, &meta, None, None, cancel);
        if !meta.is_dir() {
            return Some(found);
        }
        // The pane counts whatever's selected, so not across a network, where it could take minutes.
        if pane && gannet_core::mounts::on_network(&gannet_core::mounts::read_mounts(), path) {
            return Some(found);
        }
        send(found);
        let give_up = pane.then(|| Instant::now() + pane::COUNT_LIMIT);
        let mut last = Tally::default();
        let tally = foldersize::measure(
            path,
            &|| {
                cancelled_within(cancel, Duration::ZERO)
                    || give_up.is_some_and(|t| Instant::now() >= t)
            },
            &mut |tally| {
                last = tally;
                send(Found::Folder(tally));
            },
        );
        return match tally {
            Some(tally) => Some(Found::Folder(tally)),
            None if cancelled_within(cancel, Duration::ZERO) => None,
            // Out of time: what's been counted is the least it holds.
            None => Some(Found::Folder(Tally {
                incomplete: true,
                done: true,
                ..last
            })),
        };
    }
    // Non-blocking so a FIFO swapped in since can't hang this on open. It's turned away just below.
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return message("You don't have permission to read this file");
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return message("This file is no longer here");
        }
        Err(_) => return message("This file can't be read"),
    };
    let Ok(meta) = file.metadata() else {
        return message("This file can't be read");
    };
    if !meta.is_file() {
        return Some(describe(at, &meta, None, None, cancel));
    }
    // Read where it is rather than with `read`, which would move the decoder's starting point.
    let mut head = vec![0u8; mime::HEAD];
    let head = file.read_at(&mut head, 0).ok().map(|n| head[..n].to_vec());
    // Text goes to the decoder as text: no image the decoder reads starts out looking like it. An
    // image that's written as text, like an SVG, is a picture if a thumbnailer can make one.
    let text = head.as_deref().filter(|h| is_text(at, h));
    if let Some(h) = text
        && let mime = at.kinds.db().guess(file_name(at.path), Some(h))
        && mime.starts_with("image/")
        && let Some(found) = picture(at, mime, area, cancel)
    {
        return Some(found);
    }
    let mode = text.map(|h| {
        if is_markdown(at, h) {
            decode::MARKDOWN_ARG
        } else {
            decode::TEXT_ARG
        }
    });
    let fit = shrink.then(|| format!("{}{},{}", decode::FIT_ARG, area.0, area.1));
    let mut helper = match Helper::spawn(file, mode.or(fit.as_deref())) {
        Ok(h) => h,
        Err(_) => return message("The previewer couldn't start"),
    };
    let mut waited = helper.wait(cancel, THUMBNAIL_AFTER);
    // The thumbnail, once it's been looked for: `Some(None)` when there isn't one.
    let mut looked: Option<Option<Arc<ImageBuf>>> = None;
    if slow.is_some() || matches!(waited, Waited::TimedOut) {
        let found = at
            .cache_home
            .and_then(|cache_home| thumbnail(cache_home, path, meta.mtime(), cancel))
            .map(Arc::new);
        if let Some(image) = &found {
            send(Found::Thumbnail(image.clone()));
        }
        looked = Some(found);
        if let Some(slow) = slow
            && cancelled_within(cancel, slow)
        {
            return None;
        }
        waited = helper.wait(cancel, DECODE_LIMIT);
    }
    let unsupported = || Some(describe(at, &meta, head.as_deref(), looked.clone(), cancel));
    if mode.is_some()
        && let Waited::Exited(status) = waited
    {
        // A zero byte past the part that was looked at means it isn't text after all.
        return match (status.code(), read_doc(&helper.output)) {
            (Some(0), Some(mut doc)) => {
                match describe(at, &meta, head.as_deref(), Some(None), cancel) {
                    Found::Info(info) => {
                        // A text file in a language Gannet colours, by its name or its shebang.
                        if let [
                            doc::Block {
                                kind: doc::Kind::Plain,
                                spans,
                                ..
                            },
                        ] = doc.blocks.as_slice()
                        {
                            let text = spans.first().map_or("", |s| s.text.as_str());
                            doc.lang = crate::syntax::Lang::for_file(
                                &String::from_utf8_lossy(file_name(at.path)),
                                text,
                            );
                        }
                        Some(Found::Doc { doc, info })
                    }
                    other => Some(other),
                }
            }
            (Some(decode::EXIT_UNSUPPORTED), _) => unsupported(),
            _ => text_answer(status),
        };
    }
    match waited {
        Waited::Cancelled => None,
        Waited::TimedOut => message("This file is taking too long to read"),
        Waited::Exited(status)
            if status.code() == Some(decode::EXIT_UNSUPPORTED) && is_pdf(at, head.as_deref()) =>
        {
            open_pdf(at, cancel, &|| {
                describe(at, &meta, head.as_deref(), looked.clone(), cancel)
            })
            .or_else(|| other_picture(at, head.as_deref(), area, cancel))
            .or_else(unsupported)
        }
        Waited::Exited(status)
            if status.code() == Some(decode::EXIT_UNSUPPORTED)
                && !plays
                && playable(at, head.as_deref()) =>
        {
            still(
                at,
                &meta,
                head.as_deref(),
                looked.flatten(),
                area,
                cancel,
                send,
            )
        }
        Waited::Exited(status)
            if status.code() == Some(decode::EXIT_UNSUPPORTED) && playable(at, head.as_deref()) =>
        {
            play(path, area, cancel, send, &|| {
                describe(at, &meta, head.as_deref(), looked.clone(), cancel)
            })
        }
        Waited::Exited(status) if status.code() == Some(decode::EXIT_UNSUPPORTED) => {
            other_picture(at, head.as_deref(), area, cancel).or_else(unsupported)
        }
        Waited::Exited(status) => answer(status, &helper.output, meta.len()).or_else(unsupported),
    }
}

/// The type, name, size and date of anything, and a picture of it if another program made one.
/// `looked` is the thumbnail if it's already been looked for.
fn describe(
    at: &Place,
    meta: &std::fs::Metadata,
    head: Option<&[u8]>,
    looked: Option<Option<Arc<ImageBuf>>>,
    cancel: &OwnedFd,
) -> Found {
    let name = at
        .path
        .file_name()
        .map_or(&b""[..], |n| n.as_encoded_bytes());
    let kind = meta.file_type();
    let db = at.kinds.db();
    let mime = if kind.is_dir() {
        mime::FOLDER
    } else if kind.is_fifo() {
        "inode/fifo"
    } else if kind.is_socket() {
        "inode/socket"
    } else if kind.is_char_device() {
        "inode/chardevice"
    } else if kind.is_block_device() {
        "inode/blockdevice"
    } else {
        db.guess(name, head)
    };
    let description = db
        .describe(mime, at.kinds.lang.as_deref())
        .unwrap_or_else(|| fallback_description(mime));
    let icon = icon_for(mime, &db.generic_icon(mime), name);
    let thumbnail = match (looked, at.cache_home) {
        (Some(looked), _) => looked,
        (None, Some(cache_home)) if kind.is_file() => {
            thumbnail(cache_home, at.path, meta.mtime(), cancel).map(Arc::new)
        }
        _ => None,
    };
    let size = kind.is_file().then_some(meta.len());
    Found::Info(Info {
        mime: mime.to_string(),
        description,
        icon,
        size,
        modified: Some(meta.mtime()),
        thumbnail,
        folder: None,
    })
}

/// Words for a type the database doesn't name, which is what an empty database gives.
fn fallback_description(mime: &str) -> String {
    match mime {
        mime::FOLDER => "Folder",
        "inode/fifo" => "Pipe",
        "inode/socket" => "Socket",
        "inode/chardevice" | "inode/blockdevice" => "Device",
        mime::PLAIN_TEXT => "Plain text document",
        mime::EMPTY => "Empty file",
        _ => return mime.to_string(),
    }
    .to_string()
}

/// One of Gannet's own icons for a type, by the generic icon the database gives it.
fn icon_for(mime: &str, generic: &str, name: &[u8]) -> Icon {
    if mime == mime::FOLDER {
        return Icon::Folder;
    }
    match generic {
        "image-x-generic" => Icon::Image,
        "video-x-generic" => Icon::Video,
        "audio-x-generic" => Icon::Audio,
        "package-x-generic" => Icon::Archive,
        "text-x-script" | "text-html" => Icon::Code,
        "text-x-generic"
        | "x-office-document"
        | "x-office-spreadsheet"
        | "x-office-presentation"
        | "x-office-document-template" => Icon::Document,
        _ => match icons::icon_for_name(name) {
            Icon::File if mime.starts_with("text/") => Icon::Document,
            other => other,
        },
    }
}

/// Text, as far as the start of it shows: no zero byte, and either it reads as text, or the
/// database says it is, as for a Latin-1 file or a log with colour codes in it.
fn is_text(at: &Place, head: &[u8]) -> bool {
    // A PDF can start out all plain words, but it's still a PDF.
    if head.is_empty() || head.contains(&0) || head.starts_with(b"%PDF-") {
        return false;
    }
    if mime::looks_like_text(head) {
        return true;
    }
    let name = at
        .path
        .file_name()
        .map_or(&b""[..], |n| n.as_encoded_bytes());
    at.kinds.db().guess(name, Some(head)).starts_with("text/")
}

/// What a decoder reading text ending other than with a document or "not text" means.
fn text_answer(status: ExitStatus) -> Option<Found> {
    match (status.code(), status.signal()) {
        (Some(decode::EXIT_NO_SANDBOX), _) => message(NO_SANDBOX),
        (_, Some(libc::SIGSYS)) => {
            eprintln!("gannet: the sandbox stopped a preview decoder");
            message(SANDBOX_STOPPED)
        }
        (_, Some(libc::SIGABRT | libc::SIGKILL | libc::SIGXFSZ))
        | (Some(decode::EXIT_TOO_LARGE), _) => message(TEXT_TOO_LARGE),
        _ => message(DAMAGED_TEXT),
    }
}

fn file_name(path: &Path) -> &[u8] {
    path.file_name().map_or(&b""[..], |n| n.as_encoded_bytes())
}

/// The longest a program outside gets to make a picture or draw a page.
const TOOL_LIMIT: Duration = Duration::from_secs(30);
const LOCKED_PDF: &str = "This PDF is locked with a password";
const DAMAGED_PDF: &str = "This PDF can't be read. It may be damaged.";
const PAGE_FAILED: &str = "This page can't be drawn";
const SLOW_PDF: &str = "This PDF took too long to open";
const PDF_NO_BUBBLEWRAP: &str = "PDF previews need bubblewrap, which isn't installed";

fn is_pdf(at: &Place, head: Option<&[u8]>) -> bool {
    head.is_some_and(|h| h.starts_with(b"%PDF-"))
        || at.kinds.db().guess(file_name(at.path), head) == "application/pdf"
}

/// Opens the file again for a program outside, as long as it's still a file.
pub(crate) fn reopen(path: &Path) -> Option<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    file.metadata().is_ok_and(|m| m.is_file()).then_some(file)
}

/// Why a jailed program didn't get to end by itself.
pub(crate) enum NotRun {
    NoBubblewrap,
    /// It couldn't start, took too long or was cancelled.
    Stopped,
}

/// Runs a jailed program and waits for it: how it ended, and what it wrote to stdout.
pub(crate) fn run_tool(
    argv: &[OsString],
    input: File,
    bind: Option<&str>,
    cancel: &OwnedFd,
) -> Result<(ExitStatus, OwnedFd), NotRun> {
    let output = memfd_create(
        "gannet-tool",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )
    .map_err(|_| NotRun::Stopped)?;
    let command = tools::jailed(argv, input, bind).map_err(|_| NotRun::Stopped)?;
    let mut helper = Helper::run(command, output).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            NotRun::NoBubblewrap
        } else {
            NotRun::Stopped
        }
    })?;
    match helper.wait(cancel, TOOL_LIMIT) {
        Waited::Exited(status) => Ok((
            status,
            helper.output.try_clone().map_err(|_| NotRun::Stopped)?,
        )),
        _ => Err(NotRun::Stopped),
    }
}

/// Decodes a PNG another program wrote, in the decoder's sandbox like any other image.
fn decode_output(output: &OwnedFd, cancel: &OwnedFd) -> Option<ImageBuf> {
    rustix::fs::seek(output, rustix::fs::SeekFrom::Start(0)).ok()?;
    let mut helper = Helper::spawn(File::from(output.try_clone().ok()?), None).ok()?;
    match helper.wait(cancel, DECODE_LIMIT) {
        Waited::Exited(status) if status.success() => ImageBuf::from_memfd(&helper.output),
        _ => None,
    }
}

/// A picture of the file made by the system's thumbnailer for its type, the biggest that makes
/// sense for a window this size. `None` if there's no thumbnailer for it or it didn't work.
fn picture(at: &Place, mime: &str, area: (i32, i32), cancel: &OwnedFd) -> Option<Found> {
    let ext = tools::extension(at.path);
    let size = area.0.max(area.1).clamp(256, 2048) as u32;
    // Each one for the type that's installed where the jail can see it, until one works.
    for thumbnailer in at.kinds.thumbnailers().find_all(mime) {
        if cancelled_within(cancel, Duration::ZERO) {
            return None;
        }
        let Some(program) = thumbnailer.program(&[PathBuf::from(tools::PROGRAMS)]) else {
            continue;
        };
        let Some(argv) = tools::thumbnailer(
            |input, output| thumbnailer.command(&program, input, output, size),
            &ext,
        ) else {
            continue;
        };
        let Ok((status, output)) = run_tool(&argv, reopen(at.path)?, Some(&ext), cancel) else {
            continue;
        };
        if !status.success() {
            continue;
        }
        let Some(image) = decode_output(&output, cancel) else {
            continue;
        };
        let by = program
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        return Some(Found::Picture {
            image: Arc::new(image),
            by,
        });
    }
    None
}

/// A picture of something nothing else here can show, by its type.
fn other_picture(
    at: &Place,
    head: Option<&[u8]>,
    area: (i32, i32),
    cancel: &OwnedFd,
) -> Option<Found> {
    let mime = at.kinds.db().guess(file_name(at.path), head);
    picture(at, mime, area, cancel)
}

/// A PDF's pages, ready to be drawn as they're scrolled to. `None` if poppler isn't installed.
fn open_pdf(at: &Place, cancel: &OwnedFd, describe: &dyn Fn() -> Found) -> Option<Found> {
    if !Path::new(tools::PROGRAMS).join("pdfinfo").is_file()
        || !Path::new(tools::PROGRAMS).join("pdftoppm").is_file()
    {
        return None;
    }
    let (status, out) = match run_tool(
        &tools::pdfinfo(),
        reopen(at.path)?,
        Some(tools::PDF_EXT),
        cancel,
    ) {
        Ok(ran) => ran,
        Err(NotRun::NoBubblewrap) => return message(PDF_NO_BUBBLEWRAP),
        Err(NotRun::Stopped) => {
            return (!cancelled_within(cancel, Duration::ZERO))
                .then(|| Found::Message(SLOW_PDF.to_string()));
        }
    };
    match tools::parse_pdfinfo(
        &String::from_utf8_lossy(&read_capped(&out)),
        status.success(),
    ) {
        tools::PdfInfo::Pages(pages) => match describe() {
            Found::Info(info) => Some(Found::Pdf { pages, info }),
            other => Some(other),
        },
        tools::PdfInfo::Locked => message(LOCKED_PDF),
        tools::PdfInfo::Unreadable => message(DAMAGED_PDF),
    }
}

/// What a program wrote, up to a size worth reading.
fn read_capped(output: &OwnedFd) -> Vec<u8> {
    let len = fstat(output)
        .map_or(0, |s| s.st_size.max(0) as usize)
        .min(1024 * 1024);
    let mut bytes = vec![0u8; len];
    let mut at = 0;
    while at < len {
        match rustix::io::pread(output, &mut bytes[at..], at as u64) {
            Ok(0) | Err(_) => break,
            Ok(n) => at += n,
        }
    }
    bytes.truncate(at);
    bytes
}

/// Draws one page of a PDF `width` pixels across.
fn pdf_page(
    path: &Path,
    index: usize,
    width: i32,
    turned: bool,
    cancel: &OwnedFd,
) -> Option<Found> {
    let failed = Some(Found::PdfPage {
        index,
        width,
        image: None,
    });
    let Some(file) = reopen(path) else {
        return failed;
    };
    let output = match run_tool(
        &tools::pdftoppm(index, width, turned),
        file,
        Some(tools::PDF_EXT),
        cancel,
    ) {
        Ok((status, output)) if status.success() => output,
        _ if cancelled_within(cancel, Duration::ZERO) => return None,
        _ => return failed,
    };
    match decode_output(&output, cancel) {
        Some(image) => Some(Found::PdfPage {
            index,
            width,
            image: Some(Arc::new(image)),
        }),
        None if cancelled_within(cancel, Duration::ZERO) => None,
        None => failed,
    }
}

/// Markdown, by its name or by what the database says it is.
fn is_markdown(at: &Place, head: &[u8]) -> bool {
    let name = at
        .path
        .file_name()
        .map_or(&b""[..], |n| n.as_encoded_bytes());
    let lower = name.to_ascii_lowercase();
    // The database may be missing, and these are what Markdown is called.
    [&b".md"[..], b".markdown", b".mkd", b".mdown"]
        .iter()
        .any(|ext| lower.ends_with(ext))
        || at.kinds.db().guess(name, Some(head)) == "text/markdown"
}

/// The document the decoder wrote, if it's all there and makes sense.
fn read_doc(output: &OwnedFd) -> Option<doc::Doc> {
    let len = usize::try_from(fstat(output).ok()?.st_size).ok()?;
    if len > doc::MAX_ENCODED {
        return None;
    }
    let mut bytes = vec![0u8; len];
    let mut at = 0;
    while at < len {
        match rustix::io::pread(output, &mut bytes[at..], at as u64) {
            Ok(0) | Err(_) => return None,
            Ok(n) => at += n,
        }
    }
    doc::decode(&bytes)
}

/// Whether the player should have a go at a file the image decoder doesn't know: one that starts
/// like a video, or that the database says is sound or video.
fn playable(at: &Place, head: Option<&[u8]>) -> bool {
    if head.is_some_and(media::looks_like_video) {
        return true;
    }
    let name = at
        .path
        .file_name()
        .map_or(&b""[..], |n| n.as_encoded_bytes());
    let mime = at.kinds.db().guess(name, head);
    mime.starts_with("audio/") || mime.starts_with("video/")
}

/// The frame of a video the list's thumbnails show, big enough for `area`, made as they are by
/// `ffmpeg` in the jail. `None` for a sound, or without `ffmpeg`.
fn video_frame(at: &Place, area: (i32, i32), cancel: &OwnedFd) -> Option<Found> {
    if !Path::new(tools::PROGRAMS).join("ffmpeg").is_file() {
        return None;
    }
    let ext = tools::extension(at.path);
    let size = area.0.max(area.1).clamp(256, 2048) as u32;
    let (status, output) = run_tool(
        &tools::video_frame(&ext, size),
        reopen(at.path)?,
        Some(&ext),
        cancel,
    )
    .ok()?;
    let image = status
        .success()
        .then(|| decode_output(&output, cancel))
        .flatten()?;
    Some(Found::Picture {
        image: Arc::new(image),
        by: "ffmpeg".into(),
    })
}

/// A video or sound as it is before Play: a picture of it, from a thumbnail some program has
/// already made or else one made now, and what it is. One too small for `area` is
/// sent to show meanwhile, while a sharp one is made.
#[allow(clippy::too_many_arguments)]
fn still(
    at: &Place,
    meta: &std::fs::Metadata,
    head: Option<&[u8]>,
    looked: Option<Arc<ImageBuf>>,
    area: (i32, i32),
    cancel: &OwnedFd,
    send: &dyn Fn(Found),
) -> Option<Found> {
    let Found::Info(info) = describe(at, meta, head, looked.map(Some), cancel) else {
        return None;
    };
    let made = info.thumbnail.clone();
    if made
        .as_ref()
        .is_some_and(|i| i.w as i32 >= area.0 || i.h as i32 >= area.1)
    {
        return Some(Found::Still {
            image: made,
            info,
            more: false,
        });
    }
    if made.is_some() {
        send(Found::Still {
            image: made.clone(),
            info: info.clone(),
            more: true,
        });
    }
    let image =
        match video_frame(at, area, cancel).or_else(|| picture(at, &info.mime, area, cancel)) {
            Some(Found::Picture { image, .. }) => Some(image),
            _ if cancelled_within(cancel, Duration::ZERO) => return None,
            _ => made,
        };
    Some(Found::Still {
        image,
        info,
        more: false,
    })
}

/// Plays a video, or sound, until it's cancelled or something stops it. Returns the words to show
/// if so. A file with no picture plays with `otherwise`'s description of it in the picture's place.
fn play(
    path: &Path,
    size: (i32, i32),
    cancel: &OwnedFd,
    send: &dyn Fn(Found),
    otherwise: &dyn Fn() -> Found,
) -> Option<Found> {
    let Ok(video) = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    else {
        return message("This file can't be read");
    };
    // It may have been swapped for something else since it was first looked at.
    if !video.metadata().is_ok_and(|m| m.is_file()) {
        return message("This file has changed. Look at it again to see what it is now.");
    }
    let started = match media::start(video, size) {
        Ok(started) => started,
        Err(StartError::NotFound) => return message(NO_BUBBLEWRAP),
        Err(StartError::Other(e)) => {
            eprintln!("gannet: the video player couldn't start: {e}");
            return message(NO_JAIL);
        }
    };
    send(Found::VideoStarted {
        remote: started.remote,
        frames: started.frames,
    });
    let mut hello = false;
    let status = media::watch(started.child, started.said, cancel, |said| match said {
        Said::Hello => hello = true,
        Said::Frame { index, w, h } => send(Found::VideoFrame { index, w, h }),
        Said::State(state) => send(Found::VideoState(state)),
        // Showing something else drops this job, and that stops the player.
        Said::NoVideo => send(otherwise()),
        Said::Sound => send(match otherwise() {
            Found::Info(info) => Found::Sound(info),
            other => other,
        }),
        Said::CantPlay => send(Found::Message(CANT_PLAY.to_string())),
    })?;
    match media::ending(status, hello) {
        Ending::NoMpv => message(NO_MPV),
        Ending::NoSandbox => message(NO_SANDBOX),
        Ending::PlayerFailed => message(PLAYER_FAILED),
        Ending::JailFailed => message(NO_JAIL),
        Ending::SandboxStopped => {
            eprintln!("gannet: the sandbox stopped a video player");
            message(SANDBOX_STOPPED)
        }
        Ending::Other => message(CANT_PLAY),
    }
}

/// What the decoder's ending means. `None` when it doesn't know the format, so something else
/// should say what the file is.
fn answer(status: ExitStatus, output: &OwnedFd, size: u64) -> Option<Found> {
    match status.code() {
        Some(0) => match ImageBuf::from_memfd(output) {
            Some(image) => Some(Found::Full {
                image: Arc::new(image),
                size,
            }),
            None => message(DAMAGED),
        },
        Some(decode::EXIT_UNSUPPORTED) => None,
        Some(decode::EXIT_TOO_LARGE) => message(TOO_LARGE),
        Some(decode::EXIT_NO_SANDBOX) => message(NO_SANDBOX),
        // Out of memory or CPU, which is what a limit looks like from out here. The kernel sends
        // SIGKILL for the CPU limit, as its soft and hard limits are equal. It can't be our own
        // kill: this only runs for a process we were still waiting for.
        None if matches!(
            status.signal(),
            Some(libc::SIGABRT | libc::SIGKILL | libc::SIGXFSZ)
        ) =>
        {
            message(TOO_LARGE)
        }
        // A hostile file, or something a decoder really needs that the sandbox doesn't allow. It
        // mustn't read as a bad file, or a gap in the sandbox would look like damaged images.
        None if status.signal() == Some(libc::SIGSYS) => {
            eprintln!("gannet: the sandbox stopped a preview decoder");
            message(SANDBOX_STOPPED)
        }
        _ => message(DAMAGED),
    }
}

pub(crate) fn cancelled_within(cancel: &OwnedFd, limit: Duration) -> bool {
    let timeout = Timespec {
        tv_sec: limit.as_secs() as _,
        tv_nsec: limit.subsec_nanos() as _,
    };
    let mut fds = [PollFd::new(cancel, PollFlags::IN)];
    let _ = poll(&mut fds, Some(&timeout));
    !fds[0].revents().is_empty()
}

/// Something other programs already made, if it's there and of this version of the file.
fn thumbnail(cache_home: &Path, path: &Path, mtime: i64, cancel: &OwnedFd) -> Option<ImageBuf> {
    for candidate in thumbcache::candidates(cache_home, path) {
        let Ok(mut file) = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&candidate)
        else {
            continue;
        };
        if !file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= thumbcache::MAX_THUMBNAIL)
        {
            continue;
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err()
            || thumbcache::recorded_mtime(&bytes) != Some(mtime)
        {
            continue;
        }
        let Ok(input) = File::open(&candidate) else {
            continue;
        };
        let Ok(mut helper) = Helper::spawn(input, None) else {
            continue;
        };
        match helper.wait(cancel, THUMBNAIL_LIMIT) {
            Waited::Cancelled => return None,
            Waited::Exited(status) if status.success() => {
                if let Some(image) = ImageBuf::from_memfd(&helper.output) {
                    return Some(image);
                }
            }
            _ => {}
        }
    }
    None
}

/// Shrinks by averaging, weighted by alpha so transparent pixels don't bleed their color.
/// Comes back straight, not premultiplied. `None` if cancelled.
pub fn box_scale(
    src: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    cancel: &AtomicBool,
) -> Option<Vec<u8>> {
    let mut out = vec![0u8; dw * dh * 4];
    for (y, row) in out.chunks_mut(dw * 4).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let y0 = y * sh / dh;
        let y1 = ((y + 1) * sh / dh).max(y0 + 1);
        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x0 = x * sw / dw;
            let x1 = ((x + 1) * sw / dw).max(x0 + 1);
            let (mut r, mut g, mut b, mut a, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for line in src[y0 * sw * 4..y1 * sw * 4].chunks_exact(sw * 4) {
                for p in line[x0 * 4..x1 * 4].as_chunks::<4>().0 {
                    let alpha = p[3] as u64;
                    r += p[0] as u64 * alpha;
                    g += p[1] as u64 * alpha;
                    b += p[2] as u64 * alpha;
                    a += alpha;
                    n += 1;
                }
            }
            px[0] = r.checked_div(a).unwrap_or(0) as u8;
            px[1] = g.checked_div(a).unwrap_or(0) as u8;
            px[2] = b.checked_div(a).unwrap_or(0) as u8;
            px[3] = (a / n) as u8;
        }
    }
    Some(out)
}

pub enum Content {
    Waiting,
    Image {
        image: Arc<ImageBuf>,
        thumbnail: bool,
    },
    Info(Info),
    Video(Video),
    Doc {
        doc: Doc,
        info: Info,
    },
    Pdf(Pdf),
    Message(String),
    /// In the pane, a video or sound before Play.
    Still {
        image: Option<Arc<ImageBuf>>,
        info: Info,
    },
    /// In the pane, pictures of some of the files selected.
    Several(Vec<Arc<ImageBuf>>),
    /// In the pane with nothing selected, the folder itself.
    Here,
}

/// A PDF being shown: its pages' sizes, and the ones drawn so far, at the width they were drawn.
pub struct Pdf {
    pub pages: Vec<tools::Page>,
    pub info: Info,
    /// The width and height it was last laid out at, to keep the same part in view at another.
    laid_out: Option<(i32, i32)>,
    pub drawn: HashMap<usize, (i32, Option<Arc<ImageBuf>>)>,
    /// The page being drawn now, at what width.
    drawing: Option<(usize, i32, Job)>,
}

#[cfg(test)]
impl Pdf {
    /// The page being drawn now, if one is.
    pub fn drawing_page(&self) -> Option<usize> {
        self.drawing.as_ref().map(|d| d.0)
    }
}

/// Where a PDF's pages go, for a window this wide.
struct PdfLayout {
    /// Each page's top and height.
    pages: Vec<(i32, i32)>,
    x: i32,
    width: i32,
    height: i32,
}

fn pdf_layout(sizes: &[tools::Page], area_w: i32, pad: i32, gap: i32) -> PdfLayout {
    let width = (area_w - pad * 2).max(1);
    let mut y = pad;
    let pages = sizes
        .iter()
        .map(|&tools::Page { w, h, .. }| {
            let height = ((width as f32 * h / w).round() as i32).clamp(1, width.saturating_mul(50));
            let slot = (y, height);
            y += height + gap;
            slot
        })
        .collect();
    PdfLayout {
        pages,
        x: pad,
        width,
        height: y - gap + pad,
    }
}

/// A running player, and what it last said.
pub struct Video {
    remote: Remote,
    frames: Frames,
    pub frame: Option<(usize, u32, u32)>,
    pub state: PlayState,
    pub frames_shown: u64,
    /// Playing sound, with no picture: what's shown instead.
    pub sound: Option<Info>,
    /// What was asked for stands until then, as reports on their way may be from before it.
    settled_at: Instant,
    /// The last report that came while what was asked for stood, applied once it's settled. The
    /// player sends a report only when something changes, so one that came in that time and was
    /// right would otherwise never come again, and the footer could stay wrong while paused.
    held: Option<PlayState>,
    /// What a press that hasn't settled yet changed. If no report came in its time, which is so
    /// only while paused (a playing video reports its position), that one thing is said once more
    /// when it settles: the player doesn't wait for commands, so one sent while it was too busy to
    /// read is lost, and with no change to report it would never say so.
    settling: Option<Asked>,
}

/// What a key press asked the player to change.
#[derive(Clone, Copy)]
enum Asked {
    Pause,
    Mute,
    Volume,
}

#[derive(Clone, Copy, PartialEq)]
enum Scrub {
    Seek,
    Volume,
}

/// What a press in a document selects by, from how many clicks it took.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Unit {
    Char,
    Word,
    Line,
}

/// Text selected in a document, as offsets into its layout (see `docview::Layout::text`).
#[derive(Clone, Copy, Debug)]
pub struct TextSel {
    /// What the press first selected: a point, a word or a line. Dragging keeps it and grows from
    /// it by the same unit.
    anchor: (usize, usize),
    unit: Unit,
    pub range: (usize, usize),
    /// The button is still down.
    held: bool,
}

/// Caret mode: a caret moved through a document's text from the keyboard, to select part of it.
/// It doesn't blink, so nothing runs while it's on, and nothing of it is kept while it's off.
#[derive(Clone, Copy, Debug)]
pub struct CaretMode {
    pub caret: docview::Caret,
    /// Where Up and Down aim, in the layout's pixels, kept over lines too short to reach it.
    goal_x: Option<f32>,
    /// Where a selection made with Shift started.
    anchor: Option<usize>,
}

impl CaretMode {
    /// The end of a selection the caret isn't at, which Shift grows the selection from: where
    /// one made with Shift started, or else the far end of what's selected.
    pub fn other_end(&self, selected: Option<(usize, usize)>) -> Option<usize> {
        let (a, b) = selected.filter(|(a, b)| a < b)?;
        Some(
            self.anchor
                .filter(|&x| x == a || x == b)
                .unwrap_or(if self.caret.at <= a { b } else { a }),
        )
    }
}

/// Clicks this close together, in time and place, count as one double or triple click.
const CLICK_TIME: Duration = motion::DOUBLE_CLICK;
const CLICK_NEAR: i32 = 4;

/// Where the video controls go, in the footer.
struct Controls {
    play: Rect,
    time_x: i32,
    seek: Rect,
    mute: Rect,
    volume: Rect,
}

fn fraction_along(track: Rect, x: i32) -> f64 {
    if track.w <= 0 {
        0.0
    } else {
        ((x - track.x) as f64 / track.w as f64).clamp(0.0, 1.0)
    }
}

fn clock(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

struct Scaled {
    w: i32,
    h: i32,
    rgba: Vec<u8>,
}

pub struct Preview {
    generation: u64,
    pub path: PathBuf,
    pub content: Content,
    pub size: Option<u64>,
    /// Image pixels to window pixels. `None` fits the image to the popup.
    pub zoom: Option<f64>,
    pub pan: (f64, f64),
    pub loading_shown: bool,
    /// The frame of an animation that's showing, and when the next one is due.
    pub frame: usize,
    frame_at: Option<Instant>,
    /// How far down a document is scrolled, in pixels, and where its lines go at this width.
    pub scroll: f64,
    pub doc_layout: Option<docview::Layout>,
    /// The thumbnailer that made the picture showing, when one did.
    pub made_by: Option<String>,
    /// The size and time the listing has for this file, to notice it being overwritten.
    seen: Option<(u64, i64)>,
    scaled: Option<Scaled>,
    scale_gen: u64,
    scale_wanted: (i32, i32),
    scale_cancel: Arc<AtomicBool>,
    job: Option<Job>,
    /// When the job started, and whether it's only for more pixels of the picture showing.
    job_at: Instant,
    /// The space the last job was to fit, and whether it was to shrink to it.
    asked: ((i32, i32), bool),
    refetching: bool,
    start_at: Option<Instant>,
    /// When to read the picture again, to fit the window's new size.
    refit_at: Option<Instant>,
    loading_at: Option<Instant>,
    drag: Option<(i32, i32, f64, f64)>,
    scrub: Option<Scrub>,
    /// Text selected in a document, and the last press there: when, where and how many.
    pub text_sel: Option<TextSel>,
    text_clicks: Option<(Instant, (i32, i32), u8)>,
    /// Caret mode, while it's on (F7).
    pub caret: Option<CaretMode>,
    /// Escape just turned caret mode off, so that key repeating doesn't close the window.
    caret_escaped: bool,
    /// How many times the document has been laid out, so a screen reader is told a line laid
    /// out again is a new one.
    pub layouts: u64,
    /// In the pane, what was showing before this, until this is ready. It has no work under way.
    before: Option<Box<Preview>>,
    /// A small picture of this, to show if the sharp one isn't here by `loading_at`.
    soft: Option<Found>,
    /// The picture a video had before Play, until its first frame.
    poster: Option<Arc<ImageBuf>>,
    /// In the pane, Play was pressed on this video or sound.
    plays: bool,
}

/// A picture next to the one showing: being read, read, or (with neither) not worth trying again.
struct Ahead {
    generation: u64,
    path: PathBuf,
    /// The size and time the listing had for it, and the space it's shrunk to fit.
    seen: (u64, i64),
    area: (i32, i32),
    job: Option<Job>,
    image: Option<(Arc<ImageBuf>, u64)>,
    /// What it is, for a video, whose `image` is its still.
    still: Option<Info>,
}

/// The pictures either side of the one showing, so a step to one shows it at once. They're shrunk
/// to fit, so each takes about what the window itself does.
#[derive(Default)]
pub struct ReadAhead {
    items: Vec<Ahead>,
    /// When to look for the next one to read.
    at: Option<Instant>,
    stepped_at: Option<Instant>,
    /// A key is being held, so most of what's passed won't be looked at.
    held: bool,
    back: bool,
    /// The listing wasn't ready when there was last something to read, so look again when it is.
    waiting: bool,
}

#[cfg(any(test, feature = "bench"))]
impl ReadAhead {
    /// The names of those being read, or read.
    #[cfg(test)]
    pub fn started(&self) -> Vec<String> {
        self.items.iter().map(|a| display_name(&a.path)).collect()
    }

    /// The names of the pictures that are ready.
    #[cfg(feature = "bench")]
    pub fn ready(&self) -> impl Iterator<Item = String> {
        self.items
            .iter()
            .filter(|a| a.image.is_some())
            .map(|a| display_name(&a.path))
    }
}

/// Whether a file is a picture Gannet reads itself, by its name. Not GIFs, which mostly move.
fn worth_reading_ahead(name: &[u8]) -> bool {
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    [
        &b"jpg"[..],
        b"jpeg",
        b"png",
        b"webp",
        b"bmp",
        b"tif",
        b"tiff",
    ]
    .iter()
    .any(|ext| name[dot + 1..].eq_ignore_ascii_case(ext))
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.scale_cancel.store(true, Ordering::Relaxed);
    }
}

impl Preview {
    /// A file that's about to be read, with nothing of it to show yet.
    fn waiting(generation: u64, path: PathBuf, seen: Option<(u64, i64)>, now: Instant) -> Self {
        Preview {
            generation,
            path,
            content: Content::Waiting,
            size: None,
            zoom: None,
            pan: (0.0, 0.0),
            loading_shown: false,
            frame: 0,
            frame_at: None,
            scroll: 0.0,
            doc_layout: None,
            made_by: None,
            seen,
            scaled: None,
            scale_gen: 0,
            scale_wanted: (0, 0),
            scale_cancel: Arc::new(AtomicBool::new(false)),
            job: None,
            job_at: now,
            asked: ((0, 0), true),
            refetching: false,
            start_at: None,
            refit_at: None,
            loading_at: Some(now + LOADING_AFTER),
            drag: None,
            scrub: None,
            text_sel: None,
            text_clicks: None,
            caret: None,
            caret_escaped: false,
            layouts: 0,
            before: None,
            soft: None,
            poster: None,
            plays: false,
        }
    }

    #[cfg(feature = "bench")]
    pub fn has_scaled(&self) -> bool {
        self.scaled.is_some()
            || matches!(&self.content, Content::Image { image, thumbnail: false } if image.is_shrunk() && !self.refetching && self.refit_at.is_none())
    }
}

/// Where an image goes in the popup.
struct View {
    area: Rect,
    dest: Rect,
    scale: f64,
    fit: f64,
    pan: (f64, f64),
}

/// The scale for an image in this space, and the scale that fits it. A small image stays sharp
/// at its own size. A thumbnail is standing in for a bigger one, so it fills the space.
fn image_scale(
    area: (i32, i32),
    iw: u32,
    ih: u32,
    thumbnail: bool,
    zoom: Option<f64>,
) -> (f64, f64) {
    let fit = (area.0 as f64 / iw as f64).min(area.1 as f64 / ih as f64);
    let fit = if thumbnail { fit } else { fit.min(1.0) };
    (zoom.unwrap_or(fit), fit)
}

fn place(area: Rect, iw: u32, ih: u32, scale: f64, fit: f64, pan: (f64, f64)) -> View {
    let (dw, dh) = (
        (iw as f64 * scale).round().max(1.0),
        (ih as f64 * scale).round().max(1.0),
    );
    let reach_x = ((dw - area.w as f64) / 2.0).max(0.0);
    let reach_y = ((dh - area.h as f64) / 2.0).max(0.0);
    let pan = (
        pan.0.clamp(-reach_x, reach_x),
        pan.1.clamp(-reach_y, reach_y),
    );
    let x = area.x as f64 + (area.w as f64 - dw) / 2.0 + pan.0;
    let y = area.y as f64 + (area.h as f64 - dh) / 2.0 + pan.1;
    View {
        area,
        dest: Rect::new(x.round() as i32, y.round() as i32, dw as i32, dh as i32),
        scale,
        fit,
        pan,
    }
}

/// One of a video's or a sound's buttons, as its tooltip and a screen reader name it.
pub(crate) struct PreviewButton {
    pub rect: Rect,
    pub name: &'static str,
    pub key: &'static str,
}

/// The popup's outline and the space inside it for content.
#[derive(Clone, Copy)]
struct Frame {
    rect: Rect,
    area: Rect,
}

/// Whether to make a smooth copy, or leave it to the nearest pixels: when it wouldn't shrink, or
/// is so nearly full size and so far past the popup that it's hardly seen.
fn worth_smoothing(view: &View) -> bool {
    view.scale < 1.0
        && view.dest.w as i64 * view.dest.h as i64
            <= view.area.w as i64 * view.area.h as i64 * SMOOTH_MAX_AREAS
}

impl App {
    fn paint_video_controls(
        &mut self,
        c: &mut Canvas,
        frame: Frame,
        state: PlayState,
        text_y: i32,
    ) {
        let co = self.colors;
        let controls = self.video_controls(frame);
        // Icons drawn on their grid, smooth at any scale, centred in their click areas.
        let s = self.px(size::ICON);
        let centred = |r: Rect| (r.x + (r.w - s) / 2, r.y + (r.h - s) / 2);
        let (px, py) = centred(controls.play);
        self.icons.draw(
            c,
            if state.paused {
                Icon::Play
            } else {
                Icon::Pause
            },
            px,
            py,
            s,
            co.foreground,
        );
        let time = format!("{} / {}", clock(state.position), clock(state.duration));
        self.text.draw_fitted(
            c,
            &time,
            controls.time_x as f32,
            text_y,
            (controls.seek.x - controls.time_x - self.px(spacing::SPACE_4)).max(0) as f32,
            co.muted,
        );
        let along = if state.duration > 0.0 {
            state.position / state.duration
        } else {
            0.0
        };
        self.paint_track(c, controls.seek, along);
        // Muted, the waves become a cross, and it turns the danger colour.
        let (mx, my) = centred(controls.mute);
        let (icon, ink) = if state.muted {
            (Icon::Muted, co.danger)
        } else {
            (Icon::Speaker, co.foreground)
        };
        self.icons.draw(c, icon, mx, my, s, ink);
        let volume = if state.muted {
            0.0
        } else {
            state.volume / 100.0
        };
        self.paint_track(c, controls.volume, volume);
    }

    fn paint_track(&mut self, c: &mut Canvas, track: Rect, along: f64) {
        if track.w <= 0 {
            return;
        }
        let co = self.colors;
        let h = self.px(size::SEEK_TRACK).max(2);
        let y = track.y + (track.h - h) / 2;
        c.rrect(Rect::new(track.x, y, track.w, h), h / 2, co.hover);
        let done = (track.w as f64 * along.clamp(0.0, 1.0)) as i32;
        c.rrect(Rect::new(track.x, y, done, h), h / 2, co.accent_mark);
        let knob = self.px(size::SEEK_KNOB);
        c.rrect(
            Rect::new(
                track.x + done - knob / 2,
                track.y + (track.h - knob) / 2,
                knob,
                knob,
            ),
            knob / 2,
            co.accent_mark,
        );
    }

    // ---- Opening, moving and closing ----

    fn path_at_cursor(&self) -> Option<PathBuf> {
        let id = *self.rows.get(self.cursor)?;
        Some(self.listing.as_ref()?.path(id))
    }

    /// The row the preview is about: the cursor's, or in the pane the one selected.
    fn shown_row(&self) -> Option<usize> {
        if self.viewer {
            Some(self.cursor)
        } else {
            self.pane.row
        }
    }

    fn shown_path(&self) -> Option<PathBuf> {
        let id = *self.rows.get(self.shown_row()?)?;
        Some(self.listing.as_ref()?.path(id))
    }

    fn shown_stat(&self) -> Option<(u64, i64)> {
        match self
            .listing
            .as_ref()?
            .stat(*self.rows.get(self.shown_row()?)?)
        {
            Stat::Known { size, mtime } => Some((size, mtime)),
            _ => None,
        }
    }

    fn preview_begin(&mut self, path: PathBuf, settle: bool) {
        self.preview_gen += 1;
        let now = Instant::now();
        let old = self.preview_frame();
        // Only the cursor's row is this file, and only once the listing has caught up.
        let seen = if self.shown_path().as_ref() == Some(&path) {
            self.shown_stat()
        } else {
            None
        };
        // Taken, so a step that isn't from a key isn't told by the last one.
        let held = settle
            && (std::mem::take(&mut self.key_is_repeat)
                || self
                    .ahead
                    .stepped_at
                    .is_some_and(|t| now.duration_since(t) < HELD));
        self.ahead.held = held;
        self.ahead.at = None;
        if settle {
            self.ahead.stepped_at = Some(now);
        }
        self.keep_shown();
        self.prune_ahead();
        let ready = self.take_ahead(&path, seen);
        // Replacing the old one stops its decoder and frees its image. The pane keeps its picture up
        // until the next is ready.
        let before = if self.viewer {
            None
        } else {
            self.preview.take().and_then(Preview::stand_in)
        };
        self.preview = Some(Preview::waiting(self.preview_gen, path.clone(), seen, now));
        let p = self.preview.as_mut().expect("just set");
        if before.is_some() {
            p.loading_at = Some(now + pane::HOLD);
        }
        p.before = before;
        match ready {
            Some(Ahead {
                image: Some((image, size)),
                area,
                still,
                ..
            }) => {
                p.content = match still {
                    Some(info) => Content::Still {
                        image: Some(image),
                        info,
                    },
                    None => Content::Image {
                        image,
                        thumbnail: false,
                    },
                };
                p.size = Some(size);
                p.loading_at = None;
                p.asked = (area, true);
                p.before = None;
                self.read_ahead_soon(now);
            }
            // Nearly here, so it carries on as this file's own.
            Some(Ahead {
                job: Some(job),
                generation,
                area,
                ..
            }) => {
                p.generation = generation;
                p.job = Some(job);
                p.asked = (area, true);
            }
            _ if held => p.start_at = Some(now + MOVE_SETTLE),
            _ => self.preview_start_job(),
        }
        if self.viewer {
            // What went wrong with the last file isn't news about this one.
            self.notices.clear();
            let name = self
                .preview
                .as_ref()
                .map(|p| display_name(&p.path))
                .unwrap_or_default();
            self.cmds.push(Cmd::Title(name));
            self.tell_the_list();
        }
        self.invalidate_popup(old.map_or(Rect::default(), |f| f.rect));
    }

    fn preview_start_job(&mut self) {
        let (hub, kinds, cache_home, slow) = (
            self.hub.clone(),
            self.kinds.clone(),
            self.cache_home.clone(),
            self.slow_preview,
        );
        let area = self.preview_geometry().area;
        let pane = !self.viewer;
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        p.start_at = None;
        p.refit_at = None;
        p.job_at = Instant::now();
        let room = Room {
            area: (area.w.max(1), area.h.max(1)),
            shrink: p.zoom.is_none(),
            pane,
            play: !pane || p.plays,
        };
        p.asked = (room.area, room.shrink);
        p.job = Job::start(
            hub,
            p.generation,
            p.path.clone(),
            kinds,
            cache_home,
            slow,
            room,
        );
        if p.job.is_none() && p.refetching {
            // What's showing can stay.
            p.refetching = false;
            p.asked = ((0, 0), true);
            return;
        }
        if p.job.is_none() {
            p.content = Content::Message("The previewer couldn't start".into());
            p.loading_at = None;
        }
    }

    /// Reads the picture showing again, for the pixels that being shrunk left out. What's on
    /// screen stays until they're here.
    fn preview_refetch(&mut self) {
        self.preview_gen += 1;
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        p.generation = self.preview_gen;
        p.refetching = !matches!(
            p.content,
            Content::Waiting
                | Content::Image {
                    thumbnail: true,
                    ..
                }
        );
        self.preview_start_job();
    }

    // ---- Reading ahead ----

    fn fit_area(&self) -> (i32, i32) {
        let area = if self.viewer {
            self.preview_geometry().area
        } else {
            self.pane_area(None)
        };
        (area.w.max(1), area.h.max(1))
    }

    /// Keeps the picture being left, as going back to it is likely.
    fn keep_shown(&mut self) {
        let area = self.fit_area();
        let Some(p) = &self.preview else { return };
        if let (
            Content::Still {
                image: Some(image),
                info,
            },
            Some(seen),
            None,
        ) = (&p.content, p.seen, &p.job)
        {
            let kept = Ahead {
                generation: 0,
                path: p.path.clone(),
                seen,
                area,
                job: None,
                image: Some((image.clone(), seen.0)),
                still: Some(info.clone()),
            };
            return self.ahead.items.push(kept);
        }
        let (
            Content::Image {
                image,
                thumbnail: false,
            },
            Some(seen),
            Some(size),
            None,
        ) = (&p.content, p.seen, p.size, &p.made_by)
        else {
            return;
        };
        // Not one that moves, was zoomed into, or was fitted to another size.
        if image.frames() > 1
            || (image.w, image.h)
                != decode::fitted(image.full.0, image.full.1, area).unwrap_or(image.full)
        {
            return;
        }
        self.ahead.items.push(Ahead {
            generation: 0,
            path: p.path.clone(),
            seen,
            area,
            job: None,
            image: Some((image.clone(), size)),
            still: None,
        });
    }

    /// The rows either side of the cursor, the way it's going first.
    fn ahead_rows(&self) -> [Option<usize>; 2] {
        let Some(at) = self.shown_row() else {
            return [None, None];
        };
        let next = (at + 1 < self.rows.len()).then_some(at + 1);
        let previous = at.checked_sub(1);
        if self.ahead.back {
            [previous, next]
        } else {
            [next, previous]
        }
    }

    /// Lets go of what isn't next to the cursor any more, stopping it if it's being read.
    fn prune_ahead(&mut self) {
        if self.ahead.items.is_empty() {
            return;
        }
        let near: Vec<PathBuf> = match &self.listing {
            Some(l) => self
                .ahead_rows()
                .into_iter()
                .flatten()
                .chain(self.shown_row())
                .filter_map(|row| self.rows.get(row))
                .map(|&id| l.path(id))
                .collect(),
            None => Vec::new(),
        };
        self.ahead.items.retain(|a| near.contains(&a.path));
    }

    /// What's been read of this file ahead of time, if it's the same file at the same size.
    fn take_ahead(&mut self, path: &Path, seen: Option<(u64, i64)>) -> Option<Ahead> {
        let area = self.fit_area();
        let at = self.ahead.items.iter().position(|a| a.path == path)?;
        let found = self.ahead.items.swap_remove(at);
        (Some(found.seen) == seen && found.area == area).then_some(found)
    }

    /// Whether what's showing is all here, so its neighbours can be got ready. In the pane that's
    /// after anything, as photos and videos are often among other files.
    fn can_read_ahead(&self) -> bool {
        self.preview.as_ref().is_some_and(|p| {
            p.job.is_none()
                && match p.content {
                    Content::Image {
                        thumbnail: false, ..
                    } => true,
                    Content::Waiting | Content::Video(_) => false,
                    _ => !self.viewer,
                }
        })
    }

    /// Something's showing, so there's time to get its neighbours ready.
    fn read_ahead_soon(&mut self, now: Instant) {
        if self.ahead.held {
            self.ahead.at = Some(now + HELD)
        } else {
            self.read_ahead()
        }
    }

    /// Starts reading one of the pictures either side, one at a time.
    fn read_ahead(&mut self) {
        self.ahead.at = None;
        self.ahead.waiting = false;
        // Only while looking through pictures: a video playing wants the processor more.
        let pane = !self.viewer;
        if !self.can_read_ahead() {
            return;
        }
        let area = self.fit_area();
        self.ahead.items.retain(|a| a.area == area);
        self.prune_ahead();
        if self.ahead.items.iter().any(|a| a.job.is_some()) {
            return;
        }
        if self.loading
            || self
                .shown_path()
                .is_none_or(|path| self.preview.as_ref().is_none_or(|p| p.path != path))
        {
            self.ahead.waiting = true;
            return;
        }
        let Some(l) = self.listing.as_ref() else {
            return;
        };
        for row in self.ahead_rows().into_iter().flatten() {
            let id = self.rows[row];
            let path = l.path(id);
            let (size, mtime) = match l.stat(id) {
                Stat::Known { size, mtime } => (size, mtime),
                Stat::Unknown => {
                    self.ahead.waiting = true;
                    continue;
                }
                _ => continue,
            };
            // One that's been written to since is worth another go.
            self.ahead
                .items
                .retain(|a| a.path != path || a.seen == (size, mtime));
            // A link's size and time aren't its file's, and over a network this would fetch
            // whole files nobody may look at.
            // Only a little of a video is read for its still, however big it is.
            let video = pane && crate::icons::icon_for_name(l.name(id)) == Icon::Video;
            if l.kind(id) != gannet_core::listing::Kind::File
                || !(video || (size <= AHEAD_MAX && worth_reading_ahead(l.name(id))))
                || self.over_network(&path)
                || self.ahead.items.iter().any(|a| a.path == path)
            {
                continue;
            }
            self.preview_gen += 1;
            let generation = self.preview_gen;
            let job = Job::ahead(
                self.hub.clone(),
                generation,
                path.clone(),
                (size, mtime),
                area,
                video.then(|| (self.kinds.clone(), self.cache_home.clone())),
            );
            self.ahead.items.push(Ahead {
                generation,
                path,
                seen: (size, mtime),
                area,
                job,
                image: None,
                still: None,
            });
            return;
        }
    }

    fn on_ahead(&mut self, e: Event) {
        let Some(a) = self
            .ahead
            .items
            .iter_mut()
            .find(|a| a.generation == e.generation && a.job.is_some())
        else {
            return;
        };
        a.job = None;
        match e.found {
            Found::Full { image, size } => a.image = Some((image, size)),
            Found::Still {
                image: Some(image),
                info,
                more: false,
            } => (a.image, a.still) = (Some((image, a.seen.0)), Some(info)),
            _ => {}
        }
        self.read_ahead();
    }

    /// Opens the preview window on the item under the cursor, or shows that item in the one
    /// that's open.
    pub fn open_preview(&mut self) {
        if self.viewer {
            return;
        }
        if !self.cursor_shown {
            // Showing the cursor selects its row, unless there's a selection to keep.
            self.step(
                0,
                Mods {
                    ctrl: self.sel_count > 0,
                    ..Mods::default()
                },
            );
        }
        let Some(path) = self.path_at_cursor() else {
            return;
        };
        // One thing playing at a time.
        self.pane_stop_playing();
        if self.previewer.is_some() {
            // Asked for by name, so it's shown even if the cursor hasn't moved: the window may
            // have walked off somewhere the list doesn't follow.
            self.previewer_cursor = Some(path.clone());
            if self.previewer.as_ref() != Some(&path) {
                self.previewer = Some(path.clone());
                self.cmds.push(Cmd::PreviewShow(path, self.view_sort()));
            }
            return;
        }
        self.previewer_gen += 1;
        self.cmds.push(Cmd::OpenPreview {
            generation: self.previewer_gen,
            path: path.clone(),
            hidden: self.show_hidden,
            sort: self.view_sort(),
        });
        self.previewer = Some(path.clone());
        self.previewer_cursor = Some(path);
    }

    /// The preview window closes: from the list, by telling it to; in it, by quitting.
    pub fn close_preview(&mut self) {
        if self.viewer {
            self.cmds.push(Cmd::Quit);
        } else if self.previewer.take().is_some() {
            self.cmds.push(Cmd::ClosePreview);
        }
    }

    /// Space in the list: opens the window, or closes the one that's open.
    pub fn toggle_preview(&mut self) {
        if self.previewer.is_some() {
            self.close_preview()
        } else {
            self.open_preview()
        }
    }

    /// Goes to the next or previous file. The selection follows, as with plain arrows, unless
    /// that would lose a selection of several things.
    pub(crate) fn preview_move(&mut self, delta: isize) {
        self.ahead.back = delta < 0;
        let keep_selection = self.sel_count > 1;
        self.step(
            delta,
            Mods {
                ctrl: keep_selection,
                ..Mods::default()
            },
        );
        if let Some(path) = self.path_at_cursor()
            && self.preview.as_ref().is_some_and(|p| p.path != path)
        {
            self.preview_begin(path, true);
        }
    }

    /// The folder changed underneath: the file showing might be gone or overwritten, so show
    /// what's there. Only ever compares the listing with itself, as its numbers can differ from
    /// the file's own (it describes a symlink, not what it points at).
    pub fn preview_sync(&mut self) {
        if !self.viewer || self.preview.is_none() || self.loading {
            return;
        }
        let Some(path) = self.shown_path() else {
            return self.close_preview();
        };
        let stat = self.shown_stat();
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let overwritten = stat.is_some() && p.seen.is_some() && stat != p.seen;
        if p.seen.is_none() {
            p.seen = stat;
        }
        // A playing video keeps what it has open, and one still being written shouldn't go back to
        // the start every time it grows.
        let overwritten = overwritten && !matches!(p.content, Content::Video(_));
        if p.path != path || overwritten {
            return self.preview_begin(path, false);
        }
        if self.ahead.waiting {
            self.read_ahead();
        }
    }

    pub fn preview_on_timer(&mut self, now: Instant) {
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        if p.loading_at.is_some_and(|t| t <= now) {
            p.loading_at = None;
            if let Some(found) = p.soft.take() {
                let generation = p.generation;
                return self.on_preview(Event { generation, found });
            }
            p.before = None;
            p.loading_shown = true;
            self.invalidate(self.preview_rect());
        }
        if self
            .preview
            .as_ref()
            .is_some_and(|p| p.start_at.is_some_and(|t| t <= now))
        {
            self.preview_start_job();
        }
        if self
            .preview
            .as_ref()
            .is_some_and(|p| p.refit_at.is_some_and(|t| t <= now))
        {
            self.preview_refetch();
        }
        if self.ahead.at.is_some_and(|t| t <= now) {
            self.read_ahead();
        }
        if let Some(video) = self.video_mut()
            && video.settled_at <= now
            && let Some(asked) = video.settling.take()
        {
            if let Some(state) = video.held.take() {
                video.state = state;
                let r = self.preview_geometry();
                self.invalidate(Rect::new(
                    r.rect.x,
                    r.area.bottom(),
                    r.rect.w,
                    r.rect.bottom() - r.area.bottom(),
                ));
            } else {
                // Only what was pressed, so nothing else the player has been told since is undone:
                // a mute press doesn't say "play", which at the end would start the video again.
                let state = video.state;
                match asked {
                    Asked::Pause => video.remote.set_paused(state.paused),
                    Asked::Mute => video.remote.set_muted(state.muted),
                    Asked::Volume => video.remote.set_volume(state.volume),
                }
            }
        }
        self.preview_animate(now);
    }

    pub fn preview_deadline(&self) -> Option<Instant> {
        let p = self.preview.as_ref()?;
        let held = match &p.content {
            Content::Video(v) if v.settling.is_some() => Some(v.settled_at),
            _ => None,
        };
        [
            p.start_at,
            p.refit_at,
            p.loading_at,
            p.frame_at,
            held,
            self.ahead.at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Moves an animation on to the frame that's due.
    fn preview_animate(&mut self, now: Instant) {
        let area = self.preview_geometry().area;
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let (Some(due), Content::Image { image, .. }) = (p.frame_at, &p.content) else {
            return;
        };
        if due > now || image.delays.is_empty() {
            return;
        }
        p.frame = (p.frame + 1) % image.delays.len();
        let next = due + image.delays[p.frame];
        // Falling well behind, as after the machine slept, starts the timing again from now
        // rather than racing through the frames it missed.
        p.frame_at = Some(if next < now {
            now + image.delays[p.frame]
        } else {
            next
        });
        self.invalidate(area);
    }

    pub fn on_preview(&mut self, e: Event) {
        let old = self.preview_rect();
        let Some(p) = self
            .preview
            .as_mut()
            .filter(|p| p.generation == e.generation)
        else {
            return self.on_ahead(e);
        };
        if p.refetching && !matches!(e.found, Found::Full { .. } | Found::Scaled { .. }) {
            // The file has gone or changed since. The listing says so if it matters, and what's
            // showing was right when it was read.
            if !matches!(e.found, Found::Thumbnail(_)) {
                p.refetching = false;
                p.job = None;
            }
            return;
        }
        // While the last picture's still up, a photo's blurry one waits: the sharp one is usually right
        // behind. A video's sharp still takes longer than anyone should wait, so its blurry one shows.
        if p.loading_at.is_some() && p.before.is_some() && matches!(e.found, Found::Thumbnail(_)) {
            p.soft = Some(e.found);
            return;
        }
        p.soft = None;
        match e.found {
            Found::NotAhead => return self.preview_start_job(),
            Found::Thumbnail(image) => {
                if matches!(p.content, Content::Waiting) {
                    p.content = Content::Image {
                        image,
                        thumbnail: true,
                    };
                    p.loading_at = None;
                }
            }
            Found::Full { image, size } => {
                p.frame = 0;
                p.frame_at = image.delays.first().map(|d| Instant::now() + *d);
                p.content = Content::Image {
                    image,
                    thumbnail: false,
                };
                p.size = Some(size);
                p.loading_at = None;
                p.job = None;
                p.refetching = false;
                p.scaled = None;
                p.scale_wanted = (0, 0);
                self.preview_rescale();
            }
            Found::Still { image, info, more } => {
                p.content = Content::Still { image, info };
                p.loading_at = None;
                if !more {
                    p.job = None;
                }
            }
            Found::Stacked(image) => {
                if let Content::Several(stack) = &mut p.content {
                    stack.push(image);
                }
            }
            Found::Message(text) => {
                p.content = Content::Message(text);
                p.loading_at = None;
                p.job = None;
            }
            Found::Info(info) => {
                // A folder's contents are still being counted.
                if info.mime != mime::FOLDER {
                    p.job = None;
                }
                p.content = Content::Info(info);
                p.loading_at = None;
            }
            Found::Doc { doc, info } => {
                p.content = Content::Doc { doc, info };
                // The file was read again: what was selected may not be there now, nor the caret.
                p.text_sel = None;
                p.caret = None;
                p.loading_at = None;
                p.job = None;
                if self.doc_fonts.is_none() {
                    self.doc_fonts = Some(docview::Fonts::new(
                        &self.text,
                        self.scale,
                        self.colors.dark,
                        self.cache_home.as_deref(),
                    ));
                    let hub = self.hub.clone();
                    docview::find_fonts(
                        self.cache_home.clone(),
                        &docview::Role::ALL,
                        move |role, path, index| hub.send(Msg::DocFont(role, path, index)),
                    );
                }
            }
            Found::Picture { image, by } => {
                p.content = Content::Image {
                    image,
                    thumbnail: false,
                };
                p.made_by = Some(by);
                p.loading_at = None;
                p.job = None;
                self.preview_rescale();
            }
            Found::Pdf { pages, info } => {
                p.content = Content::Pdf(Pdf {
                    pages,
                    info,
                    laid_out: None,
                    drawn: HashMap::new(),
                    drawing: None,
                });
                p.loading_at = None;
                p.job = None;
                self.pdf_draw_next();
            }
            Found::PdfPage {
                index,
                width,
                image,
            } => {
                if let Content::Pdf(pdf) = &mut p.content {
                    if pdf
                        .drawing
                        .as_ref()
                        .is_some_and(|d| (d.0, d.1) == (index, width))
                    {
                        pdf.drawing = None;
                    }
                    pdf.drawn.insert(index, (width, image));
                }
                self.pdf_draw_next();
            }
            Found::Folder(tally) => {
                if let Content::Info(info) = &mut p.content {
                    info.folder = Some(tally);
                }
                if tally.done {
                    p.job = None;
                }
            }
            Found::VideoStarted { remote, frames } => {
                let area = self.preview_geometry().area;
                let Some(p) = self.preview.as_mut() else {
                    return;
                };
                let mut remote = remote;
                // The window may have changed since the player was started.
                remote.set_size(area.w.max(1) as u32, area.h.max(1) as u32);
                // What it starts as, so a key pressed before it first reports does the right thing.
                let state = PlayState {
                    volume: 100.0,
                    ..PlayState::default()
                };
                if let Content::Still { image, .. } = &p.content {
                    p.poster = image.clone();
                }
                p.content = Content::Video(Video {
                    remote,
                    frames,
                    frame: None,
                    state,
                    frames_shown: 0,
                    sound: None,
                    settled_at: Instant::now(),
                    held: None,
                    settling: None,
                });
            }
            Found::VideoFrame { index, w, h } => {
                if let Content::Video(video) = &mut p.content {
                    let first = video.frame.is_none();
                    video.frame = Some((index, w, h));
                    video.frames_shown += 1;
                    p.loading_at = None;
                    // Only the picture changes, so only the picture gets painted.
                    if !first {
                        let area = self.preview_geometry().area;
                        return self.invalidate(area);
                    }
                }
            }
            Found::Sound(info) => {
                if let Content::Video(video) = &mut p.content {
                    video.sound = Some(info);
                    p.loading_at = None;
                }
            }
            Found::VideoState(state) => {
                if let Content::Video(video) = &mut p.content {
                    if Instant::now() < video.settled_at {
                        video.state.position = state.position;
                        video.state.duration = state.duration;
                        video.held = Some(state);
                    } else {
                        // The player has spoken since the press settled, so there's nothing to say again.
                        video.state = state;
                        video.held = None;
                        video.settling = None;
                    }
                    let r = self.preview_geometry();
                    let foot = Rect::new(
                        r.rect.x,
                        r.area.bottom(),
                        r.rect.w,
                        r.rect.bottom() - r.area.bottom(),
                    );
                    return self.invalidate(foot);
                }
            }
            Found::Scaled {
                scale_gen,
                w,
                h,
                rgba,
            } => {
                if scale_gen == p.scale_gen {
                    p.scaled = Some(Scaled { w, h, rgba });
                }
            }
        }
        if let Some(p) = self
            .preview
            .as_mut()
            .filter(|p| !matches!(p.content, Content::Waiting))
        {
            p.before = None;
        }
        if self.ahead.at.is_none() && self.can_read_ahead() {
            self.read_ahead_soon(Instant::now());
        }
        self.invalidate_popup(old);
    }

    // ---- Where things go ----

    /// The whole window: a line for the name, the picture, and a line for what it is.
    fn preview_geometry(&self) -> Frame {
        if !self.viewer {
            return self.pane_frame(self.preview.as_ref().map(|p| &p.content));
        }
        let (title, foot) = (self.px(TITLE_H), self.foot_h());
        Frame {
            rect: Rect::new(0, 0, self.w, self.h),
            area: Rect::new(0, title, self.w, (self.h - title - foot).max(0)),
        }
    }

    fn preview_frame(&self) -> Option<Frame> {
        self.preview.as_ref()?;
        Some(self.preview_geometry())
    }

    /// How tall the line under the picture is, which holds a video's controls.
    fn foot_h(&self) -> i32 {
        self.target(FOOT_H)
    }

    fn video_controls(&self, frame: Frame) -> Controls {
        let (y, h) = (frame.area.bottom(), self.foot_h());
        let pad = self.px(spacing::SPACE_10);
        // Play and mute are small icons, each pressed anywhere in a target's width.
        let button = self.px(crate::app::TARGET);
        let play = Rect::new(frame.rect.x + pad, y, button, h);
        let time_x = play.right() + self.px(spacing::SPACE_6);
        // The pane has no room for how loud it is, only for Mute.
        let volume_w = if self.viewer {
            self.px(size::VOLUME_WIDTH)
        } else {
            0
        };
        // The same margin on the right as the play icon has on the left: the knob, which overhangs
        // the track's end by half its width at full volume, stops as far from the edge as the
        // icon starts.
        let margin = pad + (button - self.px(size::ICON)) / 2;
        // paint_track draws the knob from knob / 2 before the track's end, so this much is past it.
        let knob = self.px(size::SEEK_KNOB);
        let volume = Rect::new(
            frame.rect.right() - margin - (knob - knob / 2) - volume_w,
            y,
            volume_w,
            h,
        );
        let mute_x = if self.viewer {
            volume.x - button - self.px(spacing::SPACE_2)
        } else {
            frame.rect.right() - pad - button
        };
        let mute = Rect::new(mute_x, y, button, h);
        // In a narrow pane there may be no room left for the track.
        let seek_x = (time_x + self.px(size::TIME_WIDTH)).min(mute.x);
        let seek = Rect::new(
            seek_x,
            y,
            (mute.x - self.px(spacing::SPACE_10) - seek_x).max(0),
            h,
        );
        Controls {
            play,
            time_x,
            seek,
            mute,
            volume,
        }
    }

    /// Play or Mute, named for what it does now, while the preview's controls show.
    pub(crate) fn tip_button(&self, b: Spot) -> Option<PreviewButton> {
        let frame = self.preview_geometry();
        // A notice takes the window's controls' place, but not the pane's.
        if frame.area.is_empty() || (self.viewer && !self.notices.is_empty()) {
            return None;
        }
        let c = self.video_controls(frame);
        let video = match &self.preview.as_ref()?.content {
            Content::Video(video) => video,
            Content::Still { .. } if b == Spot::Play => {
                return Some(PreviewButton {
                    rect: c.play,
                    name: "Play",
                    key: "",
                });
            }
            _ => return None,
        };
        let (rect, name, key) = match b {
            Spot::Play => (
                c.play,
                if video.state.paused { "Play" } else { "Pause" },
                "p",
            ),
            Spot::Mute => (
                c.mute,
                if video.state.muted { "Unmute" } else { "Mute" },
                "m",
            ),
            Spot::At(_) => return None,
        };
        // In the list's window, a letter goes to the file that starts with it.
        Some(PreviewButton {
            rect,
            name,
            key: if self.viewer { key } else { "" },
        })
    }

    pub fn preview_rect(&self) -> Rect {
        self.preview_frame().map_or(Rect::default(), |f| f.rect)
    }

    /// Repaints the popup, and what it covered if it's only just appeared or gone.
    fn invalidate_popup(&mut self, old: Rect) {
        self.invalidate(old.union(self.preview_rect()));
    }

    fn preview_view(&self) -> Option<View> {
        Self::view_in(self.preview.as_ref()?, self.preview_frame()?.area)
    }

    fn view_in(p: &Preview, area: Rect) -> Option<View> {
        let Content::Image { image, thumbnail } = &p.content else {
            return None;
        };
        if area.is_empty() {
            return None;
        }
        let (scale, fit) = image_scale(
            (area.w, area.h),
            image.full.0,
            image.full.1,
            *thumbnail,
            p.zoom,
        );
        Some(place(area, image.full.0, image.full.1, scale, fit, p.pan))
    }

    /// Shrinking a big image well takes longer than a frame, so it happens off to the side.
    /// Until it's back, the nearest pixels stand in.
    pub fn preview_rescale(&mut self) {
        // A new width wants the pages in view drawn again to fit it.
        self.pdf_draw_next();
        let area = self.preview_geometry().area;
        if let Some(Preview {
            content: Content::Video(video),
            ..
        }) = self.preview.as_mut()
        {
            video
                .remote
                .set_size(area.w.max(1) as u32, area.h.max(1) as u32);
        }
        let fit = self.fit_area();
        // What's been read for another size is no use, so once this one settles it's read again.
        if self.ahead.items.iter().any(|a| a.area != fit) {
            self.ahead.at = Some(Instant::now() + HELD);
        }
        // The window often gets its real size just after it opens: start again to fit that, while
        // little has been done.
        if self.preview.as_ref().is_some_and(|p| {
            p.job.is_some()
                && p.asked.0 != fit
                && p.job_at.elapsed() < MOVE_SETTLE
                && matches!(
                    p.content,
                    Content::Waiting
                        | Content::Image {
                            thumbnail: true,
                            ..
                        }
                )
        }) {
            return self.preview_refetch();
        }
        let Some(view) = self.preview_view() else {
            return;
        };
        let hub = self.hub.clone();
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let Content::Image {
            image,
            thumbnail: false,
        } = &p.content
        else {
            return;
        };
        let wanted = (view.dest.w, view.dest.h);
        if image.is_shrunk() {
            if (image.w as i32, image.h as i32) == wanted {
                // Back to the size it was read for.
                p.refit_at = None;
                p.asked = (fit, true);
                if std::mem::take(&mut p.refetching) {
                    p.job = None;
                }
            } else if p.zoom.is_none() {
                // Once the window stops changing size. Never twice for one size, whatever came.
                p.refit_at = (p.asked != (fit, true)).then(|| Instant::now() + MOVE_SETTLE);
            } else if p.asked.1 {
                self.preview_refetch();
            }
            return;
        }
        // A smooth copy of every frame of an animation would cost far more than it's worth.
        let smooth = worth_smoothing(&view) && image.frames() == 1;
        if p.scaled.as_ref().is_some_and(|s| (s.w, s.h) == wanted)
            || (p.scale_wanted == wanted && smooth)
        {
            return;
        }
        p.scale_cancel.store(true, Ordering::Relaxed);
        p.scaled = None;
        p.scale_gen += 1;
        p.scale_wanted = (0, 0);
        if !smooth {
            return;
        }
        p.scale_wanted = wanted;
        let cancel = Arc::new(AtomicBool::new(false));
        p.scale_cancel = cancel.clone();
        let (image, generation, scale_gen) = (image.clone(), p.generation, p.scale_gen);
        let _ = std::thread::Builder::new()
            .name("gannet-scale".into())
            .spawn(move || {
                let (w, h) = wanted;
                if let Some(rgba) = box_scale(
                    image.pixels(),
                    image.w as usize,
                    image.h as usize,
                    w as usize,
                    h as usize,
                    &cancel,
                ) {
                    hub.send(Msg::Preview(Event {
                        generation,
                        found: Found::Scaled {
                            scale_gen,
                            w,
                            h,
                            rgba,
                        },
                    }));
                }
            });
    }

    // ---- Input ----

    pub fn preview_key(&mut self, sym: u32, m: Mods) {
        if m.alt {
            return;
        }
        if self.preview_caret_key(sym, m) {
            return;
        }
        if m.ctrl && !m.shift && self.preview_text_key(sym) {
            return;
        }
        if self.preview_video_key(sym, m) || self.preview_doc_key(sym, m) {
            return;
        }
        let pan = self.px(80.0) as f64;
        match sym {
            k::KEY_q | k::KEY_w if m.ctrl => self.request_close(),
            k::KEY_space if m.ctrl || self.key_is_repeat => {}
            k::KEY_space | k::KEY_Escape => self.close_preview(),
            k::KEY_Return | k::KEY_KP_Enter if !self.key_is_repeat => self.preview_open_file(),
            k::KEY_Left if m.shift => self.preview_pan(pan, 0.0),
            k::KEY_Right if m.shift => self.preview_pan(-pan, 0.0),
            k::KEY_Up if m.shift => self.preview_pan(0.0, pan),
            k::KEY_Down if m.shift => self.preview_pan(0.0, -pan),
            k::KEY_Left | k::KEY_Up => self.preview_move(-1),
            k::KEY_Right | k::KEY_Down => self.preview_move(1),
            k::KEY_plus | k::KEY_equal | k::KEY_KP_Add => self.preview_zoom(ZOOM_STEP),
            k::KEY_minus | k::KEY_underscore | k::KEY_KP_Subtract => {
                self.preview_zoom(1.0 / ZOOM_STEP)
            }
            k::KEY_0 | k::KEY_KP_0 => self.preview_zoom_fit(),
            _ => {}
        }
    }

    fn video_mut(&mut self) -> Option<&mut Video> {
        match self.preview.as_mut() {
            Some(Preview {
                content: Content::Video(video),
                ..
            }) => Some(video),
            _ => None,
        }
    }

    /// Arrows without Shift still go to other files, and Space still closes.
    fn preview_video_key(&mut self, sym: u32, m: Mods) -> bool {
        if m.ctrl {
            return false;
        }
        let repeat = self.key_is_repeat;
        if self.video_mut().is_none() {
            return false;
        }
        match sym {
            k::KEY_Return | k::KEY_KP_Enter | k::KEY_p | k::KEY_P => {
                if !repeat {
                    self.toggle_pause();
                }
            }
            k::KEY_m | k::KEY_M => {
                if !repeat {
                    self.toggle_mute();
                }
            }
            k::KEY_Left if m.shift => self.video_seek(-SEEK_STEP),
            k::KEY_Right if m.shift => self.video_seek(SEEK_STEP),
            k::KEY_Up if m.shift => self.video_volume(VOLUME_STEP),
            k::KEY_Down if m.shift => self.video_volume(-VOLUME_STEP),
            _ => return false,
        }
        true
    }

    /// These change what's shown straight away, so a second press before the player has answered
    /// builds on the first rather than repeating it.
    pub(crate) fn toggle_pause(&mut self) {
        if self
            .preview
            .as_ref()
            .is_some_and(|p| matches!(p.content, Content::Still { .. }))
        {
            return self.pane_play();
        }
        if let Some(video) = self.video_mut() {
            video.state.paused = !video.state.paused;
            video.settled_at = Instant::now() + REPORTS_CATCH_UP;
            video.held = None;
            video.settling = Some(Asked::Pause);
            let paused = video.state.paused;
            video.remote.set_paused(paused);
        }
    }

    pub(crate) fn toggle_mute(&mut self) {
        if let Some(video) = self.video_mut() {
            video.state.muted = !video.state.muted;
            video.settled_at = Instant::now() + REPORTS_CATCH_UP;
            video.held = None;
            video.settling = Some(Asked::Mute);
            let muted = video.state.muted;
            video.remote.set_muted(muted);
        }
    }

    fn video_volume(&mut self, by: f64) {
        if let Some(video) = self.video_mut() {
            video.state.volume = (video.state.volume + by).clamp(0.0, 100.0);
            video.settled_at = Instant::now() + REPORTS_CATCH_UP;
            video.held = None;
            video.settling = Some(Asked::Volume);
            let volume = video.state.volume;
            video.remote.set_volume(volume);
        }
    }

    fn video_seek(&mut self, by: f64) {
        if let Some(video) = self.video_mut() {
            video.remote.seek_by(by);
        }
    }

    fn real_image(&self) -> bool {
        self.preview.as_ref().is_some_and(|p| {
            matches!(
                p.content,
                Content::Image {
                    thumbnail: false,
                    ..
                }
            )
        })
    }

    fn preview_zoom(&mut self, by: f64) {
        if !self.real_image() {
            return;
        }
        let Some(view) = self.preview_view() else {
            return;
        };
        let old = self.preview_rect();
        let next = (view.scale * by).min(ZOOM_MAX);
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        if next <= view.fit {
            p.zoom = None;
            p.pan = (0.0, 0.0);
        } else {
            // Keeps what's in the middle of the view in the middle.
            let grew = next / view.scale;
            p.zoom = Some(next);
            p.pan = (view.pan.0 * grew, view.pan.1 * grew);
        }
        self.preview_rescale();
        self.invalidate_popup(old);
    }

    fn preview_zoom_fit(&mut self) {
        let old = self.preview_rect();
        if let Some(p) = self.preview.as_mut() {
            p.zoom = None;
            p.pan = (0.0, 0.0);
        }
        self.preview_rescale();
        self.invalidate_popup(old);
    }

    fn preview_pan(&mut self, dx: f64, dy: f64) {
        let Some(view) = self.preview_view() else {
            return;
        };
        if let Some(p) = self.preview.as_mut() {
            p.pan = (view.pan.0 + dx, view.pan.1 + dy);
        }
        self.preview_settle_pan();
        self.invalidate(self.preview_rect());
    }

    /// Stops a pan past the edge from building up where it can't be seen.
    fn preview_settle_pan(&mut self) {
        let Some(view) = self.preview_view() else {
            return;
        };
        if let Some(p) = self.preview.as_mut() {
            p.pan = view.pan;
        }
    }

    pub fn preview_button(&mut self, button: u32, hit: Hit) {
        match button {
            BTN_SIDE => return self.preview_move(-1),
            BTN_EXTRA => return self.preview_move(1),
            BTN_LEFT => {}
            _ => return,
        }
        if hit == Hit::Outside {
            return self.close_preview();
        }
        let (x, y) = self.pointer;
        if self.video_mut().is_some() {
            return self.video_click(x, y);
        }
        if self.info_open_rect().is_some_and(|r| r.contains(x, y)) {
            return self.preview_open_file();
        }
        if self.doc_press(x, y) {
            return;
        }
        let Some(view) = self.preview_view() else {
            return;
        };
        if view.dest.w > view.area.w || view.dest.h > view.area.h {
            let at = view.pan;
            if let Some(p) = self.preview.as_mut() {
                p.drag = Some((x, y, at.0, at.1));
            }
        }
    }

    pub fn preview_release(&mut self) {
        if let Some(p) = self.preview.as_mut() {
            p.drag = None;
            p.scrub = None;
            if let Some(sel) = p.text_sel.as_mut() {
                sel.held = false;
            }
        }
    }

    /// The offset in the document under a point in the window, if a document is showing: the
    /// nearest place between characters, or for a word or line, the character under it.
    fn doc_offset(&mut self, x: i32, y: i32, unit: Unit) -> Option<usize> {
        let area = self.preview_geometry().area;
        let p = self.preview.as_ref()?;
        let layout = p.doc_layout.as_ref()?;
        let fonts = self.doc_fonts.as_mut()?;
        let (x, y) = ((x - area.x) as f32, y - area.y + p.scroll as i32);
        Some(if unit == Unit::Char {
            layout.offset_at(x, y, fonts)
        } else {
            layout.char_at(x, y, fonts)
        })
    }

    /// What a unit around an offset covers.
    fn doc_unit(&self, unit: Unit, at: usize) -> (usize, usize) {
        let Some(layout) = self.preview.as_ref().and_then(|p| p.doc_layout.as_ref()) else {
            return (at, at);
        };
        match unit {
            Unit::Char => (at, at),
            Unit::Word => layout.word_at(at),
            Unit::Line => layout.line_range(at),
        }
    }

    /// A press on a document's text starts selecting: by character, by word on a double click,
    /// by line on a triple. Shift+click grows what's selected to the press. Returns whether the
    /// press was on a document.
    fn doc_press(&mut self, x: i32, y: i32) -> bool {
        if !self.preview_geometry().area.contains(x, y) {
            return false;
        }
        if self.doc_offset(x, y, Unit::Char).is_none() {
            return false;
        }
        let shift = self.mods_now.shift;
        let now = Instant::now();
        let Some(p) = self.preview.as_mut() else {
            return false;
        };
        if shift && let Some(sel) = p.text_sel {
            p.text_sel = Some(TextSel { held: true, ..sel });
            self.doc_select_to(x, y);
            return true;
        }
        // In caret mode, the caret goes where the press was.
        if p.caret.is_some()
            && let Some(at) = self.doc_offset(x, y, Unit::Char)
        {
            self.caret_to_point(at, y);
        }
        let Some(p) = self.preview.as_mut() else {
            return false;
        };
        let count = match p.text_clicks {
            Some((t, (px, py), n))
                if now.duration_since(t) < CLICK_TIME
                    && (px - x).abs() <= CLICK_NEAR
                    && (py - y).abs() <= CLICK_NEAR =>
            {
                n % 3 + 1
            }
            _ => 1,
        };
        p.text_clicks = Some((now, (x, y), count));
        let unit = [Unit::Char, Unit::Word, Unit::Line][count as usize - 1];
        let Some(at) = self.doc_offset(x, y, unit) else {
            return false;
        };
        let anchor = self.doc_unit(unit, at);
        if let Some(p) = self.preview.as_mut() {
            p.text_sel = Some(TextSel {
                anchor,
                unit,
                range: anchor,
                held: true,
            });
        }
        // A word or line taken in caret mode: the caret goes to its end, and Shift grows it from
        // its start.
        if unit != Unit::Char && self.preview.as_ref().is_some_and(|p| p.caret.is_some()) {
            self.caret_to_point(anchor.1, y);
            if let Some(cm) = self.preview.as_mut().and_then(|p| p.caret.as_mut()) {
                cm.anchor = Some(anchor.0);
            }
            // A line that wraps on below the window brings its end into view.
            self.scroll_to_caret();
        }
        self.invalidate(self.preview_rect());
        true
    }

    /// Dragging grows the selection from where the press was to the pointer, a word or line at a
    /// time if that's how it started. Past the top or bottom, the document scrolls along.
    fn doc_select_to(&mut self, x: i32, y: i32) {
        let area = self.preview_geometry().area;
        if y < area.y {
            self.doc_scroll_by((y - area.y) as f64);
        } else if y >= area.bottom() {
            self.doc_scroll_by((y - area.bottom() + 1) as f64);
        }
        let Some(sel) = self.preview.as_ref().and_then(|p| p.text_sel) else {
            return;
        };
        let Some(at) = self.doc_offset(x, y, sel.unit) else {
            return;
        };
        let (from, to) = self.doc_unit(sel.unit, at);
        let range = if from < sel.anchor.0 {
            (from, sel.anchor.1)
        } else {
            (sel.anchor.0, to.max(sel.anchor.1))
        };
        // The pointer moves far more often than the selection changes.
        if let Some(s) = self.preview.as_mut().and_then(|p| p.text_sel.as_mut())
            && s.range != range
        {
            s.range = range;
            self.invalidate(self.preview_rect());
        }
        // In caret mode the caret follows the pointer, at the end of the selection that moves.
        if self.preview.as_ref().is_some_and(|p| p.caret.is_some()) {
            self.caret_to_point(
                if from < sel.anchor.0 {
                    range.0
                } else {
                    range.1
                },
                y,
            );
        }
    }

    /// Puts caret mode's caret at an offset the pointer found, on the line under `y` (in the
    /// window) when the offset is on it.
    fn caret_to_point(&mut self, at: usize, y: i32) {
        let area = self.preview_geometry().area;
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let Some(layout) = p.doc_layout.as_ref() else {
            return;
        };
        let under = layout
            .line_at(y - area.y + p.scroll as i32)
            .min(layout.lines.len().saturating_sub(1));
        let caret = docview::Caret {
            at,
            line: layout.caret_line(at, Some(under)),
        };
        let Some(cm) = p.caret.as_mut() else { return };
        let old = cm.caret;
        *cm = CaretMode {
            caret,
            goal_x: None,
            anchor: None,
        };
        if old != caret {
            self.invalidate_caret_lines(&[old, caret]);
        }
    }

    /// Ctrl+A selects all of a document's text, and Ctrl+C copies what's selected. Returns
    /// whether the key was one of those, with a document showing.
    fn preview_text_key(&mut self, sym: u32) -> bool {
        let Some(p) = self.preview.as_mut() else {
            return false;
        };
        let Some(layout) = p
            .doc_layout
            .as_ref()
            .filter(|_| matches!(p.content, Content::Doc { .. }))
        else {
            return false;
        };
        match sym {
            k::KEY_a | k::KEY_A => {
                // Anchored at the start, so a Shift+click after it can take less.
                p.text_sel = Some(TextSel {
                    anchor: (0, 0),
                    unit: Unit::Char,
                    range: (0, layout.total),
                    held: false,
                });
                // In caret mode the caret goes to the end, and Shift grows it from the start. The
                // view stays where it is, as Page Down leaves it; the next arrow goes to the caret.
                let end = docview::Caret {
                    at: layout.total,
                    line: layout.caret_line(layout.total, None),
                };
                if let Some(cm) = p.caret.as_mut() {
                    *cm = CaretMode {
                        caret: end,
                        goal_x: None,
                        anchor: Some(0),
                    };
                }
                self.invalidate(self.preview_rect());
            }
            k::KEY_c | k::KEY_C | k::KEY_Insert => {
                let text = p
                    .text_sel
                    .map(|s| layout.text(s.range.0, s.range.1))
                    .unwrap_or_default();
                if !text.is_empty() {
                    self.copy_text(text);
                }
            }
            _ => return false,
        }
        true
    }

    /// F7 turns caret mode on and off in a document, and Escape turns it off without closing
    /// the window. While it's on, the arrows move the caret by a character or a line, with Ctrl
    /// Left and Right by a word, and Home and End to the ends of the line, or with Ctrl of the
    /// document. Shift with any of them selects from where it started. Returns whether the key
    /// was one of those.
    fn preview_caret_key(&mut self, sym: u32, m: Mods) -> bool {
        let repeat = self.key_is_repeat;
        let Some(p) = self.preview.as_mut() else {
            return false;
        };
        // Escape held after it turned caret mode off goes on turning it off, not closing the
        // window. Any other key, or Escape pressed again, is itself.
        let escaped = std::mem::take(&mut p.caret_escaped);
        if sym == k::KEY_Escape && repeat && escaped {
            p.caret_escaped = true;
            return true;
        }
        if !matches!(p.content, Content::Doc { .. })
            || p.doc_layout.as_ref().is_none_or(|l| l.lines.is_empty())
        {
            return false;
        }
        let on = p.caret.is_some();
        match sym {
            k::KEY_F7 if !m.ctrl && !m.shift => {
                if !repeat {
                    self.set_caret_mode(!on);
                }
            }
            k::KEY_Escape if on => {
                self.set_caret_mode(false);
                if let Some(p) = self.preview.as_mut() {
                    p.caret_escaped = true;
                }
            }
            k::KEY_Left | k::KEY_Right | k::KEY_Up | k::KEY_Down | k::KEY_Home | k::KEY_End
                if on =>
            {
                self.caret_key(sym, m)
            }
            _ => return false,
        }
        true
    }

    /// Turns caret mode on, with the caret at the start of the first line wholly in view, or off.
    /// Whatever is selected stays selected.
    fn set_caret_mode(&mut self, on: bool) {
        let area = self.preview_geometry().area;
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let Some(layout) = p.doc_layout.as_ref() else {
            return;
        };
        let old = p.caret.map(|c| c.caret);
        if !on {
            p.caret = None;
        } else if p.caret.is_none() {
            let (top, bottom) = (p.scroll as i32, p.scroll as i32 + area.h);
            let first = layout
                .line_at(top)
                .min(layout.lines.len().saturating_sub(1));
            let line = (first..layout.lines.len())
                .take_while(|&i| layout.lines[i].y < bottom)
                .find(|&i| layout.lines[i].y >= top && layout.lines[i].mark != docview::Mark::Rule)
                .unwrap_or(first);
            p.caret = Some(CaretMode {
                caret: layout.line_start(line),
                goal_x: None,
                anchor: None,
            });
        }
        let new = p.caret.map(|c| c.caret);
        if old != new {
            let lines: Vec<docview::Caret> = old.into_iter().chain(new).collect();
            self.invalidate_caret_lines(&lines);
            self.scroll_to_caret();
        }
    }

    /// Moves the caret for an arrow, Home or End, selecting with Shift, and repaints only what
    /// changed: the caret's lines, or the document when the selection or the scroll did.
    fn caret_key(&mut self, sym: u32, m: Mods) {
        let Some(fonts) = self.doc_fonts.as_mut() else {
            return;
        };
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let (Some(layout), Some(cm)) = (p.doc_layout.as_ref(), p.caret) else {
            return;
        };
        // The line it's on can be from before the window was resized.
        let c = docview::Caret {
            at: cm.caret.at.min(layout.total),
            line: layout.caret_line(cm.caret.at.min(layout.total), Some(cm.caret.line)),
        };
        let mut goal_x = None;
        let next = match (sym, m.ctrl) {
            (k::KEY_Left | k::KEY_Right, false) => layout.caret_step(c, sym == k::KEY_Right),
            (k::KEY_Left | k::KEY_Right, true) => layout.caret_word(c, sym == k::KEY_Right),
            (k::KEY_Up | k::KEY_Down, _) => {
                let x = cm.goal_x.unwrap_or_else(|| layout.caret_x(c, fonts).0);
                goal_x = Some(x);
                layout.caret_vertical(c, sym == k::KEY_Down, x, fonts)
            }
            (k::KEY_Home, false) => layout.line_start(c.line),
            (k::KEY_End, false) => layout.line_end(c.line),
            (k::KEY_Home, true) => layout.line_start(0),
            (_, _) => docview::Caret {
                at: layout.total,
                line: layout.caret_line(layout.total, None),
            },
        };
        let old_sel = p.text_sel.map(|s| s.range).filter(|(a, b)| a < b);
        let anchor = if m.shift {
            // From where the selection started: the end of one already there that the caret
            // isn't at, or the caret.
            let from = cm
                .anchor
                .filter(|_| old_sel.is_none())
                .or_else(|| CaretMode { caret: c, ..cm }.other_end(old_sel))
                .unwrap_or(c.at);
            let range = (from.min(next.at), from.max(next.at));
            p.text_sel = Some(TextSel {
                anchor: (from, from),
                unit: Unit::Char,
                range,
                held: false,
            });
            Some(from)
        } else {
            p.text_sel = None;
            None
        };
        p.caret = Some(CaretMode {
            caret: next,
            goal_x,
            anchor,
        });
        let new_sel = p.text_sel.map(|s| s.range).filter(|(a, b)| a < b);
        if new_sel != old_sel {
            self.invalidate(self.preview_geometry().area);
        } else if next != cm.caret {
            self.invalidate_caret_lines(&[cm.caret, next]);
        }
        self.scroll_to_caret();
    }

    /// Repaints the lines these carets are on.
    fn invalidate_caret_lines(&mut self, carets: &[docview::Caret]) {
        let area = self.preview_geometry().area;
        let Some(p) = self.preview.as_ref() else {
            return;
        };
        let Some(layout) = p.doc_layout.as_ref() else {
            return;
        };
        let rects: Vec<Rect> = carets
            .iter()
            .filter_map(|c| layout.lines.get(c.line))
            .map(|l| Rect::new(area.x, area.y + l.y - p.scroll as i32, area.w, l.h).intersect(area))
            .collect();
        for r in rects {
            self.invalidate(r);
        }
    }

    /// Scrolls the document so the caret's line is in view, if it isn't.
    fn scroll_to_caret(&mut self) {
        let area = self.preview_geometry().area;
        let Some(p) = self.preview.as_ref() else {
            return;
        };
        let (Some(layout), Some(cm)) = (p.doc_layout.as_ref(), p.caret) else {
            return;
        };
        if let Some(by) = caret_scroll(layout, cm.caret, p.scroll, area.h) {
            self.doc_scroll_by(by);
        }
    }

    /// Where a document is drawn, for tests to aim at.
    #[cfg(test)]
    pub fn doc_area(&self) -> Rect {
        self.preview_geometry().area
    }

    /// The same, for the bench build's state.
    #[cfg(feature = "bench")]
    pub fn doc_text_area(&self) -> Rect {
        self.preview_geometry().area
    }

    /// Whether a point is over a document's text, where the pointer shows it can be selected.
    pub fn over_doc_text(&self, x: i32, y: i32) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|p| matches!(p.content, Content::Doc { .. }) && p.doc_layout.is_some())
            && self.preview_geometry().area.contains(x, y)
    }

    fn video_click(&mut self, x: i32, y: i32) {
        let frame = self.preview_geometry();
        let c = self.video_controls(frame);
        if c.play.contains(x, y) || frame.area.contains(x, y) {
            self.toggle_pause();
        } else if c.mute.contains(x, y) {
            self.toggle_mute();
        } else if c.seek.contains(x, y) {
            self.video_scrub(Scrub::Seek, x);
        } else if c.volume.contains(x, y) {
            self.video_scrub(Scrub::Volume, x);
        }
    }

    fn video_scrub(&mut self, what: Scrub, x: i32) {
        let c = self.video_controls(self.preview_geometry());
        if let Some(p) = self.preview.as_mut() {
            p.scrub = Some(what);
        }
        let Some(video) = self.video_mut() else {
            return;
        };
        match what {
            Scrub::Seek => video.remote.seek_to_fraction(fraction_along(c.seek, x)),
            Scrub::Volume => video.remote.set_volume(fraction_along(c.volume, x) * 100.0),
        }
    }

    /// Returns whether the pointer is busy dragging the image.
    pub fn preview_drag(&mut self, x: i32, y: i32) -> bool {
        let Some(p) = self.preview.as_mut() else {
            return false;
        };
        if let Some(what) = p.scrub {
            self.video_scrub(what, x);
            return true;
        }
        if p.text_sel.is_some_and(|s| s.held) {
            self.doc_select_to(x, y);
            return true;
        }
        let Some((sx, sy, px, py)) = p.drag else {
            return false;
        };
        p.pan = (px + (x - sx) as f64, py + (y - sy) as f64);
        self.preview_settle_pan();
        self.invalidate(self.preview_rect());
        true
    }

    // ---- Drawing ----

    /// What's shown of a file, in `area`.
    fn paint_content(&mut self, c: &mut Canvas, area: Rect, p: &mut Preview, open: Option<Rect>) {
        let co = self.colors;
        let view = Self::view_in(p, area);
        match (&p.content, &view) {
            (Content::Image { image, .. }, Some(view)) => {
                App::with_clip(c, area, |c| match &p.scaled {
                    Some(s) if (s.w, s.h) == (view.dest.w, view.dest.h) => {
                        c.image(&s.rgba, s.w, s.h, view.dest)
                    }
                    _ => c.image(
                        image.frame(p.frame),
                        image.w as i32,
                        image.h as i32,
                        view.dest,
                    ),
                });
            }
            (
                Content::Video(Video {
                    frame: Some((index, w, h)),
                    frames,
                    ..
                }),
                _,
            ) => {
                let (scale, fit) = image_scale((area.w, area.h), *w, *h, true, None);
                let dest = place(area, *w, *h, scale, fit, (0.0, 0.0)).dest;
                App::with_clip(c, area, |c| {
                    c.xrgb(frames.frame(*index, *w, *h), *w as i32, *h as i32, dest)
                });
            }
            (
                Content::Video(Video {
                    sound: Some(info), ..
                }),
                _,
            ) => self.paint_info(c, area, info, None),
            // Drawn below, as laying it out changes the preview.
            (Content::Doc { .. }, _) => {}
            (Content::Message(text), _) => self.paint_center(c, area, text, co.muted),
            (Content::Info(info), _) => self.paint_info(c, area, info, open),
            _ if p.loading_shown => self.paint_center(c, area, "Loading…", co.muted),
            _ => {}
        }
        if matches!(p.content, Content::Doc { .. }) {
            self.paint_doc(c, area, p);
        }
        if matches!(p.content, Content::Pdf(_)) {
            self.paint_pdf(c, area, p);
        }
    }

    pub fn paint_preview(&mut self, c: &mut Canvas) {
        let Some(Frame { rect: r, area }) = self.preview_frame() else {
            return;
        };
        if r.is_empty() || !c.clip().intersects(r) {
            return;
        }
        let view = self.preview_view();
        let pdf_shown = self.pdf_page_shown();
        let open = self.info_open_rect();
        let Some(mut p) = self.preview.take() else {
            return;
        };
        let co = self.colors;
        c.fill(r, co.surface);
        c.fill(Rect::new(r.x, area.y - HAIRLINE, r.w, HAIRLINE), co.border);
        c.fill(Rect::new(r.x, area.bottom(), r.w, HAIRLINE), co.border);
        let pad = self.px(spacing::SPACE_14);
        let max = (r.w - pad * 2).max(0) as f32;
        let name = display_name(&p.path);
        let title_y = self.baseline(r.y, self.px(TITLE_H));
        self.text
            .draw_fitted(c, &name, (r.x + pad) as f32, title_y, max, co.foreground);
        if !area.is_empty() {
            c.fill(area, co.base);
            self.paint_content(c, area, &mut p, open);
            let foot = foot_parts(&p, view.as_ref(), pdf_shown).join("  ·  ");
            let foot_y = self.baseline(area.bottom(), self.foot_h());
            // The window has no other place for something going wrong, like a file that
            // wouldn't open.
            if let Some(notice) = self.notices.last().cloned() {
                self.text
                    .draw_fitted(c, &notice, (r.x + pad) as f32, foot_y, max, co.danger);
            } else if let Content::Video(video) = &p.content {
                self.paint_video_controls(c, Frame { rect: r, area }, video.state, foot_y);
            } else {
                self.text
                    .draw_fitted(c, &foot, (r.x + pad) as f32, foot_y, max, co.muted);
            }
        }
        self.preview = Some(p);
    }
}

impl App {
    /// Text or Markdown, laid out again if the window's width or the fonts have changed.
    fn paint_doc(&mut self, c: &mut Canvas, area: Rect, p: &mut Preview) {
        let Content::Doc { doc, .. } = &p.content else {
            return;
        };
        let Some(fonts) = self.doc_fonts.as_mut() else {
            return;
        };
        if !p.doc_layout.as_ref().is_some_and(|l| l.fits(area.w, fonts)) {
            // Keeps the same part of it in view, as near as can be.
            // A scroll from before the first layout stands, and is cut to fit below.
            let along = p
                .doc_layout
                .as_ref()
                .map(|l| p.scroll / l.height.max(1) as f64);
            // Whether the caret was in view, so it's kept there; one scrolled away stays away.
            let caret_shown = p.doc_layout.as_ref().zip(p.caret).is_some_and(|(l, cm)| {
                l.lines.get(cm.caret.line).is_some_and(|line| {
                    line.y + line.h > p.scroll as i32 && (line.y as f64) < p.scroll + area.h as f64
                })
            });
            let layout = docview::lay_out(doc, area.w, fonts);
            if let Some(along) = along {
                p.scroll = along * layout.height as f64;
            }
            // The caret keeps its place in the text, on whichever line that is now: at the end
            // of a wrapped line still, if it was, and in view if it was.
            if let Some(cm) = p.caret.as_mut() {
                let at = cm.caret.at.min(layout.total);
                let was_wrap_end = p
                    .doc_layout
                    .as_ref()
                    .and_then(|l| l.lines.get(cm.caret.line))
                    .is_some_and(|l| l.end == docview::End::Wrap && l.at + l.len() == at);
                let wrap_end = layout
                    .lines
                    .iter()
                    .position(|l| {
                        l.end == docview::End::Wrap
                            && l.at + l.len() == at
                            && l.mark != docview::Mark::Rule
                    })
                    .filter(|_| was_wrap_end);
                let caret = docview::Caret {
                    at,
                    line: layout.caret_line(at, wrap_end),
                };
                *cm = CaretMode {
                    caret,
                    goal_x: None,
                    anchor: cm.anchor,
                };
                if caret_shown && let Some(by) = caret_scroll(&layout, caret, p.scroll, area.h) {
                    p.scroll += by;
                }
            }
            p.layouts += 1;
            p.doc_layout = Some(layout);
        }
        let Some(layout) = &p.doc_layout else { return };
        p.scroll = p.scroll.clamp(0.0, (layout.height - area.h).max(0) as f64);
        let co = self.colors;
        let sx = co.syntax;
        let ink = docview::Ink {
            text: co.foreground,
            muted: co.muted,
            link: co.link,
            code: co.surface,
            rule: co.border,
            selection: co.selection,
            on_selection: co.on_selection,
            syntax: [sx.comment, sx.string, sx.keyword, sx.number],
        };
        let selected = p.text_sel.map(|s| s.range);
        let caret = p.caret.map(|c| c.caret);
        App::with_clip(c, area, |c| {
            docview::paint(
                c,
                area,
                p.scroll as i32,
                layout,
                fonts,
                ink,
                selected,
                caret,
            )
        });
    }

    /// Scrolls a document by this much, if one's showing.
    fn doc_scroll_by(&mut self, pixels: f64) {
        let area = self.preview_geometry().area;
        let pdf_height = self.pdf_layout().map(|l| l.height);
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        // Until a document's been laid out, painting stops it at the end.
        let height = match &p.content {
            Content::Doc { .. } => p.doc_layout.as_ref().map_or(i32::MAX, |l| l.height),
            Content::Pdf(_) => pdf_height.unwrap_or(0),
            _ => return,
        };
        let most = height.saturating_sub(area.h).max(0) as f64;
        let next = (p.scroll + pixels).clamp(0.0, most);
        let pdf = matches!(p.content, Content::Pdf(_));
        if next != p.scroll {
            p.scroll = next;
            self.invalidate(area);
            // A PDF's footer says which page is in view, so it changes as it scrolls too.
            if pdf {
                let frame = self.preview_geometry();
                self.invalidate(Rect::new(
                    frame.rect.x,
                    area.bottom(),
                    frame.rect.w,
                    frame.rect.bottom() - area.bottom(),
                ));
            }
            self.pdf_draw_next();
        }
    }

    /// Where a PDF's pages go in the window as it is, if one's showing.
    fn pdf_layout(&self) -> Option<PdfLayout> {
        let Content::Pdf(pdf) = &self.preview.as_ref()?.content else {
            return None;
        };
        Some(pdf_layout(
            &pdf.pages,
            self.preview_geometry().area.w,
            self.px(spacing::SPACE_16),
            self.px(spacing::SPACE_12),
        ))
    }

    /// Draws the next page that's in view, or nearly, and isn't drawn at this width, and lets go of
    /// pages well out of view. One page is drawn at a time, those in view first.
    pub fn pdf_draw_next(&mut self) {
        let Some(layout) = self.pdf_layout() else {
            return;
        };
        let area = self.preview_geometry().area;
        let hub = self.hub.clone();
        let Some(p) = self.preview.as_mut() else {
            return;
        };
        let Content::Pdf(pdf) = &mut p.content else {
            return;
        };
        // At a new width the same part stays in view, and the scroll is cut to fit before it's
        // used, or a window that grew would find nothing in view and let every page go.
        if let Some((width, height)) = pdf.laid_out
            && width != layout.width
        {
            p.scroll *= layout.height as f64 / height.max(1) as f64;
        }
        pdf.laid_out = Some((layout.width, layout.height));
        p.scroll = p.scroll.clamp(0.0, (layout.height - area.h).max(0) as f64);
        let (generation, path, scroll) = (p.generation, p.path.clone(), p.scroll as i32);
        let Content::Pdf(pdf) = &mut p.content else {
            return;
        };
        let in_view = |(top, h): (i32, i32), reach: i32| {
            top + h > scroll - reach && top < scroll + area.h + reach
        };
        let visible: Vec<usize> = (0..layout.pages.len())
            .filter(|&i| in_view(layout.pages[i], 0))
            .collect();
        // Half a window either way, so the next page is ready when it scrolls in.
        let near: Vec<usize> = (0..layout.pages.len())
            .filter(|&i| in_view(layout.pages[i], area.h / 2))
            .collect();
        let keep = |i: usize| {
            near.first().is_some_and(|&f| i + 2 >= f) && near.last().is_some_and(|&l| i <= l + 2)
        };
        pdf.drawn.retain(|&i, _| keep(i));
        let wanted = visible
            .iter()
            .chain(near.iter())
            .copied()
            .find(|i| pdf.drawn.get(i).is_none_or(|d| d.0 != layout.width));
        match (&pdf.drawing, wanted) {
            (Some(d), Some(i)) if (d.0, d.1) == (i, layout.width) => {}
            // What's being drawn is still wanted, just not first: let it finish.
            (Some(d), _)
                if d.1 == layout.width
                    && keep(d.0)
                    && wanted.is_none_or(|i| !visible.contains(&i) || visible.contains(&d.0)) => {}
            (_, Some(i)) => {
                let (width, turned) = (layout.width, pdf.pages[i].turned);
                pdf.drawing = Job::run(hub, generation, move |cancel, _| {
                    pdf_page(&path, i, width, turned, cancel)
                })
                .map(|job| (i, width, job));
            }
            (_, None) => pdf.drawing = None,
        }
    }

    /// The pages in view: each drawn one, scaled if it was drawn at another width, and a blank page
    /// for each still to come.
    fn paint_pdf(&mut self, c: &mut Canvas, area: Rect, p: &mut Preview) {
        let Content::Pdf(pdf) = &p.content else {
            return;
        };
        let layout = pdf_layout(
            &pdf.pages,
            area.w,
            self.px(spacing::SPACE_16),
            self.px(spacing::SPACE_12),
        );
        p.scroll = p.scroll.clamp(0.0, (layout.height - area.h).max(0) as f64);
        let co = self.colors;
        let top = area.y - p.scroll as i32;
        for (i, &(y, h)) in layout.pages.iter().enumerate() {
            let page = Rect::new(area.x + layout.x, top + y, layout.width, h);
            if page.bottom() < area.y || page.y > area.bottom() {
                continue;
            }
            App::with_clip(c, area, |c| match pdf.drawn.get(&i) {
                Some((_, Some(image))) => {
                    c.image(image.pixels(), image.w as i32, image.h as i32, page)
                }
                _ => c.fill(page, 0xffffff),
            });
            if !matches!(pdf.drawn.get(&i), Some((_, Some(_)))) {
                let words = if matches!(pdf.drawn.get(&i), Some((_, None))) {
                    PAGE_FAILED.to_string()
                } else {
                    format!("Page {}", i + 1)
                };
                let clipped = page.intersect(area);
                if !clipped.is_empty() {
                    App::with_clip(c, clipped, |c| self.paint_center(c, page, &words, co.muted));
                }
            }
        }
    }

    /// The page at the top of the view, from 1, and how many there are.
    fn pdf_page_shown(&self) -> Option<(usize, usize)> {
        let layout = self.pdf_layout()?;
        let scroll = self.preview.as_ref()?.scroll as i32 + self.preview_geometry().area.h / 3;
        let shown = layout
            .pages
            .iter()
            .position(|&(y, h)| y + h > scroll)
            .unwrap_or(layout.pages.len().saturating_sub(1));
        Some((shown + 1, layout.pages.len()))
    }

    fn doc_line(&mut self) -> f64 {
        let fallback = self.px(size::DOC_LINE_FALLBACK) as f64;
        self.doc_fonts
            .as_mut()
            .map_or(fallback, docview::Layout::line_height)
    }

    /// The wheel: scrolls a document. Nothing else in the preview scrolls.
    pub fn preview_scroll(&mut self, lines: f64, pixels: f64) {
        let by = lines * 3.0 * self.doc_line() + pixels * self.scale;
        self.doc_scroll_by(by);
    }

    /// Keys that move through a document. Arrows without Shift still go to other files.
    fn preview_doc_key(&mut self, sym: u32, m: Mods) -> bool {
        if !self
            .preview
            .as_ref()
            .is_some_and(|p| matches!(p.content, Content::Doc { .. } | Content::Pdf(_)))
            || m.ctrl
        {
            return false;
        }
        let page =
            (self.preview_geometry().area.h as f64 - self.doc_line() * 2.0).max(self.doc_line());
        let line = self.doc_line();
        match sym {
            k::KEY_Page_Down => self.doc_scroll_by(page),
            k::KEY_Page_Up => self.doc_scroll_by(-page),
            k::KEY_Down if m.shift => self.doc_scroll_by(line),
            k::KEY_Up if m.shift => self.doc_scroll_by(-line),
            k::KEY_Home => self.doc_scroll_by(f64::MIN),
            k::KEY_End => self.doc_scroll_by(f64::MAX),
            _ => return false,
        }
        true
    }
}

/// How far to scroll a document, `scroll` pixels down in a view `h` tall, to bring the caret's
/// line into view: on the first line or the last all the way, margin and all, and a line taller
/// than the view to its top. Nothing when it's in view.
fn caret_scroll(
    layout: &docview::Layout,
    caret: docview::Caret,
    scroll: f64,
    h: i32,
) -> Option<f64> {
    let line = layout.lines.get(caret.line)?;
    let (top, bottom) = (scroll, scroll + h as f64);
    if caret.line == 0 {
        Some(-top).filter(|&by| by != 0.0)
    } else if caret.line + 1 == layout.lines.len() {
        Some(layout.height as f64 - bottom).filter(|&by| by != 0.0)
    } else if (line.y as f64) < top {
        Some(line.y as f64 - top)
    } else if (line.y + line.h) as f64 > bottom {
        Some(((line.y + line.h) as f64 - bottom).min(line.y as f64 - top))
    } else {
        None
    }
}

/// What the footer says about what's shown, a part at a time.
fn foot_parts(p: &Preview, view: Option<&View>, pdf_shown: Option<(usize, usize)>) -> Vec<String> {
    match (&p.content, view) {
        (
            Content::Image {
                image,
                thumbnail: false,
            },
            Some(view),
        ) => {
            let size = p.size.map(format::size);
            let by = p.made_by.as_ref().map(|by| format!("a picture by {by}"));
            [
                Some(format!("{} × {}", image.full.0, image.full.1)),
                size,
                Some(format!("{:.0}%", view.scale * 100.0)),
                by,
            ]
            .into_iter()
            .flatten()
            .collect()
        }
        (Content::Pdf(pdf), _) => {
            let (shown, of) = pdf_shown.unwrap_or((1, pdf.pages.len()));
            [
                Some(pdf.info.description.clone()),
                pdf.info.size.map(format::size),
                Some(format!("page {shown} of {of}")),
            ]
            .into_iter()
            .flatten()
            .collect()
        }
        (
            Content::Image {
                thumbnail: true, ..
            },
            _,
        ) => vec!["Loading the full image…".to_string()],
        (Content::Info(info), _) => vec![info.mime.clone()],
        (Content::Doc { doc, info }, _) => {
            let lines = doc.lines();
            let lines = (lines > 0).then(|| format::count(lines, "line", "lines"));
            let cut = doc
                .cut
                .then(|| format!("showing the first {}", format::size(doc::TEXT_LIMIT as u64)));
            [
                Some(info.description.clone()),
                info.size.map(format::size),
                lines,
                cut,
            ]
            .into_iter()
            .flatten()
            .collect()
        }
        _ => Vec::new(),
    }
}

impl App {
    /// What a screen reader is told about the file the preview window shows: what the window
    /// draws as words, and for a picture or a video, what it is.
    pub(crate) fn a11y_preview(&self) -> crate::a11y::PreviewText {
        let g = self.preview_geometry();
        let (title, foot) = (
            Rect::new(0, 0, g.rect.w, g.area.y),
            Rect::new(
                0,
                g.area.bottom(),
                g.rect.w,
                (g.rect.bottom() - g.area.bottom()).max(0),
            ),
        );
        let can_step = (
            self.cursor > 0 && !self.rows.is_empty(),
            self.cursor + 1 < self.rows.len(),
        );
        let Some(p) = self.preview.as_ref() else {
            return crate::a11y::PreviewText {
                name: String::new(),
                kind: String::new(),
                shows: String::new(),
                title,
                area: g.area,
                foot,
                can_step,
                caret: None,
            };
        };
        let (kind, mut shows) = match &p.content {
            Content::Waiting => (
                String::new(),
                if p.loading_shown {
                    vec!["Loading…".to_string()]
                } else {
                    Vec::new()
                },
            ),
            // What's said here is said again whenever it changes, so it leaves out what changes
            // while nothing new is shown: how far it's zoomed, the page scrolled to, and a count
            // still going.
            Content::Image {
                image,
                thumbnail: false,
            } => (
                "Picture".to_string(),
                [
                    Some(format!("{} × {}", image.full.0, image.full.1)),
                    p.size.map(format::size),
                ]
                .into_iter()
                .flatten()
                .collect(),
            ),
            Content::Image {
                thumbnail: true, ..
            } => (
                "Picture".to_string(),
                vec!["Loading the full image…".to_string()],
            ),
            Content::Info(info) => {
                let contents = (info.mime == mime::FOLDER).then(|| match info.folder {
                    Some(t) if t.done => folder_contents(Some(t)).replace("  ·  ", ", "),
                    _ => "Counting…".to_string(),
                });
                let now = gannet_core::time::now();
                (
                    info.description.clone(),
                    [
                        contents,
                        info.size.map(format::size),
                        info.modified
                            .map(|m| format!("Modified {}", format::date(m, now))),
                    ]
                    .into_iter()
                    .flatten()
                    .collect(),
                )
            }
            Content::Video(v) => {
                let what = if v.sound.is_some() { "Sound" } else { "Video" };
                let kind = v
                    .sound
                    .as_ref()
                    .map_or_else(|| what.to_string(), |i| i.description.clone());
                // Not where it's got to, which would be news every second while it plays.
                let s = v.state;
                let state = if s.paused { "paused" } else { "playing" };
                // Its length once the player knows it.
                (
                    kind,
                    vec![if s.duration > 0.0 {
                        format!("{state}, {} long", clock(s.duration))
                    } else {
                        state.to_string()
                    }],
                )
            }
            Content::Doc { info, .. } => (
                info.description.clone(),
                foot_parts(p, None, None).into_iter().skip(1).collect(),
            ),
            Content::Pdf(pdf) => (
                pdf.info.description.clone(),
                [
                    pdf.info.size.map(format::size),
                    Some(format::count(pdf.pages.len(), "page", "pages")),
                ]
                .into_iter()
                .flatten()
                .collect(),
            ),
            Content::Message(m) => (String::new(), vec![m.clone()]),
            Content::Still { info, .. } => (
                info.description.clone(),
                info.size.map(format::size).into_iter().collect(),
            ),
            // The pane says these its own way (`pane_text`).
            Content::Several(_) | Content::Here => (String::new(), Vec::new()),
        };
        // Something going wrong is said where the window's footer would be.
        if let Some(n) = self.notices.last().filter(|_| self.viewer) {
            shows.push(n.clone());
        }
        // In caret mode, the line the caret is on, which is what a screen reader reads as it moves.
        let caret = p.caret.zip(p.doc_layout.as_ref()).and_then(|(cm, layout)| {
            let line = layout.lines.get(cm.caret.line)?;
            let (text, caret, anchor) = layout.line_for_reading(
                cm.caret.line,
                cm.caret.at,
                cm.other_end(p.text_sel.map(|s| s.range)),
            );
            let rect = Rect::new(
                g.area.x,
                g.area.y + line.y - p.scroll as i32,
                g.area.w,
                line.h,
            );
            // A line laid out again, as the window is resized, is a new one too.
            let line = (p.layouts << 32) | cm.caret.line as u64;
            Some(crate::a11y::CaretLine {
                field: crate::field::Field {
                    text,
                    caret,
                    anchor,
                    error: None,
                },
                line,
                rect,
            })
        });
        crate::a11y::PreviewText {
            name: display_name(&p.path),
            kind,
            shows: shows.join(", "),
            title,
            area: g.area,
            foot,
            can_step,
            caret,
        }
    }
}

/// A file's name as it's shown, or its whole path if it has none.
fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// What a folder holds, as far as it's been counted.
fn folder_contents(tally: Option<Tally>) -> String {
    let Some(t) = tally else {
        return "Counting…".to_string();
    };
    let items = format::count(t.items as usize, "item", "items");
    let bytes = format::size(t.bytes);
    match (t.done, t.incomplete) {
        (false, _) => format!("{items}  ·  {bytes} so far…"),
        (true, false) => format!("{items}  ·  {bytes} in all"),
        // Some of it couldn't be read, so the real total is more.
        (true, true) => format!("{items}  ·  at least {bytes}"),
    }
}

/// Where the parts of the view for any file go.
struct InfoLayout {
    picture: Rect,
    lines: [Rect; 2],
    open: Rect,
}

impl App {
    fn info_layout(&self, area: Rect) -> InfoLayout {
        let side = ((area.w.min(area.h) as f64 * 0.4) as i32)
            .clamp(self.px(size::INFO_ICON_MIN), self.px(size::INFO_ICON_MAX));
        // A whole multiple of the icons' grid, so the file's icon is as sharp as the small ones.
        let unit = self.px(size::ICON).max(1);
        let side = (side / unit).max(1) * unit;
        let (gap, line, button) = (
            self.px(spacing::SPACE_18),
            self.px(size::INFO_LINE),
            self.target(size::BUTTON_HEIGHT),
        );
        let top = area.y + (area.h - (side + gap + line * 2 + gap + button)).max(0) / 2;
        let picture = Rect::new(area.x + (area.w - side) / 2, top, side, side);
        let first = Rect::new(area.x, picture.bottom() + gap, area.w, line);
        let second = Rect::new(area.x, first.bottom(), area.w, line);
        let open_w = self.px(size::INFO_OPEN_WIDTH);
        // In a short area it goes no lower than the area's bottom, over the lines if it must,
        // so all of what takes its clicks is in the area.
        let y = (second.bottom() + gap)
            .min(area.bottom() - button)
            .max(area.y);
        let open = Rect::new(
            area.x + (area.w - open_w) / 2,
            y,
            open_w,
            button.min(area.bottom() - y).max(0),
        );
        InfoLayout {
            picture,
            lines: [first, second],
            open,
        }
    }

    /// The Open button, when the view for any file is showing.
    pub(crate) fn info_open_rect(&self) -> Option<Rect> {
        let p = self.preview.as_ref()?;
        (self.viewer && matches!(p.content, Content::Info(_)))
            .then(|| self.info_layout(self.preview_geometry().area).open)
    }

    fn paint_info(&mut self, c: &mut Canvas, area: Rect, info: &Info, open: Option<Rect>) {
        let co = self.colors;
        let l = self.info_layout(area);
        match &info.thumbnail {
            Some(image) => {
                let (scale, fit) =
                    image_scale((l.picture.w, l.picture.h), image.w, image.h, false, None);
                let dest = place(l.picture, image.w, image.h, scale, fit, (0.0, 0.0)).dest;
                App::with_clip(c, area, |c| {
                    c.image(image.pixels(), image.w as i32, image.h as i32, dest)
                });
            }
            None => self.icons.draw(
                c,
                info.icon,
                l.picture.x,
                l.picture.y,
                l.picture.w,
                co.muted,
            ),
        }
        let now = gannet_core::time::now();
        let contents = (info.mime == mime::FOLDER).then(|| folder_contents(info.folder));
        let details: Vec<String> = [
            contents,
            info.size.map(format::size),
            info.modified
                .map(|m| format!("Modified {}", format::date(m, now))),
        ]
        .into_iter()
        .flatten()
        .collect();
        self.paint_line(c, l.lines[0], &info.description, co.foreground);
        self.paint_line(c, l.lines[1], &details.join("  ·  "), co.muted);
        if let Some(open) = open {
            c.rrect(open, self.px(radius::LARGE_BUTTON), co.accent);
            self.paint_line(c, open, "Open", co.on_accent);
        }
    }

    /// One line of text in the middle of `r`, cut short if it doesn't fit.
    fn paint_line(&mut self, c: &mut Canvas, r: Rect, text: &str, color: u32) {
        let pad = self.px(spacing::SPACE_12);
        let max = (r.w - pad * 2).max(0) as f32;
        let w = self.text.measure(text).min(max);
        let x = r.x as f32 + (r.w as f32 - w) / 2.0;
        let y = self.baseline(r.y, r.h);
        self.text.draw_fitted(c, text, x, y, max, color);
    }

    /// Enter in the preview window: the file opens in its app, and the preview stays.
    fn preview_open_file(&mut self) {
        let Some(path) = self.preview.as_ref().map(|p| p.path.clone()) else {
            return;
        };
        // The list unpacks archives, where the job and its undo can be seen. Handed to the
        // default app instead, an archive would open in whatever claims it, such as Nautilus.
        if path
            .file_name()
            .is_some_and(|n| gannet_core::archive::is_archive(n.as_encoded_bytes()))
        {
            self.notice("Open it from the list to extract it".into());
            return;
        }
        let hub = self.hub.clone();
        gannet_core::open::open_with_default(&path, move |p, why| {
            hub.send(Msg::Notice(format!(
                "Couldn't open {}: {why}",
                display_name(&p)
            )))
        });
    }

    // ---- The preview window's side ----

    /// Sets this app up as the preview window, showing `path` straight away while its folder is
    /// read for the arrows to walk through.
    pub fn start_viewer(&mut self, path: PathBuf) {
        self.viewer = true;
        let dir = path
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        let name = path.file_name().map(|n| n.as_encoded_bytes().to_vec());
        // A hidden file has to be in the listing, or the cursor can't be on it.
        if name.as_ref().is_some_and(|n| n.first() == Some(&b'.')) {
            self.show_hidden = true;
        }
        self.previewer = Some(path.clone());
        self.go(Stop {
            dir,
            cursor_name: name,
            search: None,
        });
        self.preview_begin(path, false);
    }

    /// The list moved its cursor, or changed its order: show what it's on now, walking its
    /// folder in the list's order.
    pub fn on_preview_show(&mut self, path: PathBuf, sort: SortSpec) {
        let resort = sort != self.sort;
        if !self.viewer || (!resort && self.preview.as_ref().is_some_and(|p| p.path == path)) {
            return;
        }
        self.sort = sort;
        self.previewer = Some(path.clone());
        let name = path.file_name().map(|n| n.as_encoded_bytes().to_vec());
        if name.as_ref().is_some_and(|n| n.first() == Some(&b'.')) && !self.show_hidden {
            self.show_hidden = true;
            // Folders sorted by size go by the items that show.
            self.rederive(self.view_sort().key == SortKey::Size);
        }
        let dir = path
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        let row = self
            .listing
            .as_ref()
            .filter(|l| l.dir == dir && !self.loading)
            .and_then(|l| {
                name.as_ref()
                    .and_then(|n| self.rows.iter().position(|&i| *l.key(i) == **n))
            });
        match row {
            Some(row) if !resort => {
                self.ahead.back = row < self.cursor;
                self.move_cursor(row, Mods::default());
            }
            // Read again in the new order, for the arrows to walk.
            _ => self.go(Stop {
                dir,
                cursor_name: name,
                search: None,
            }),
        }
        if self.preview.as_ref().is_some_and(|p| p.path == path) {
            return;
        }
        // Settling, as the list's arrows can run through files as fast as the key repeats.
        self.preview_begin(path, true);
    }

    /// Tells the list which file is showing, if it doesn't know.
    fn tell_the_list(&mut self) {
        let Some(path) = self.preview.as_ref().map(|p| p.path.clone()) else {
            return;
        };
        if self.previewer.as_ref() != Some(&path) {
            self.previewer = Some(path.clone());
            self.cmds.push(Cmd::PreviewStepped(path));
        }
    }

    // ---- The list's side ----

    /// Tells the preview window where the cursor is now, if it's moved.
    pub fn preview_follow(&mut self) {
        if self.viewer || self.previewer.is_none() || !self.cursor_shown {
            return;
        }
        let Some(path) = self.path_at_cursor() else {
            return;
        };
        if self.previewer_cursor.as_ref() != Some(&path) {
            self.previewer_cursor = Some(path.clone());
            if self.previewer.as_ref() != Some(&path) {
                self.previewer = Some(path.clone());
                self.cmds.push(Cmd::PreviewShow(path, self.view_sort()));
            }
        }
    }

    /// The preview window stepped to another file: the cursor follows, and the selection with
    /// it as arrows do, unless that would lose a selection of several things.
    pub fn on_preview_stepped(&mut self, generation: u64, path: PathBuf) {
        if generation != self.previewer_gen || self.previewer.is_none() {
            return;
        }
        self.previewer = Some(path.clone());
        // A search's rows are anywhere below, and found by their paths.
        let search = self.listing.as_ref().is_some_and(|l| l.search().is_some());
        if !search && path.parent() != Some(self.dir.as_path()) {
            return;
        }
        let Some(name) = path.file_name().map(|n| n.as_encoded_bytes()) else {
            return;
        };
        let key = if search {
            path.as_os_str().as_encoded_bytes()
        } else {
            name
        };
        // A file the list doesn't show (its filter hides it, say) leaves the cursor where it is.
        let Some(row) = self
            .listing
            .as_ref()
            .and_then(|l| self.rows.iter().position(|&i| *l.key(i) == *key))
        else {
            return;
        };
        if row != self.cursor || !self.cursor_shown {
            self.move_cursor(
                row,
                Mods {
                    ctrl: self.sel_count > 1,
                    ..Mods::default()
                },
            );
        }
        self.previewer_cursor = Some(path);
    }

    /// The preview window has gone. Said so if it wasn't asked to.
    pub fn on_preview_ended(&mut self, generation: u64, crashed: bool) {
        if generation != self.previewer_gen {
            return;
        }
        self.previewer = None;
        if crashed {
            self.notice("The preview stopped unexpectedly".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn not_cancelled() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn scaling_averages() {
        let src = [
            0, 0, 0, 255, 100, 100, 100, 255, 200, 200, 200, 255, 100, 100, 100, 255,
        ];
        let out = box_scale(&src, 2, 2, 1, 1, &not_cancelled()).unwrap();
        assert_eq!(out, [100, 100, 100, 255]);
    }

    #[test]
    fn transparent_pixels_dont_bleed_their_color() {
        // Fully transparent black beside solid red: the color stays red, half as solid.
        let src = [0, 0, 0, 0, 255, 0, 0, 255];
        let out = box_scale(&src, 2, 1, 1, 1, &not_cancelled()).unwrap();
        assert_eq!(out, [255, 0, 0, 127]);
    }

    #[test]
    fn scaling_handles_any_ratio_and_stops_when_cancelled() {
        let src = vec![200u8; 7 * 5 * 4];
        for (dw, dh) in [(1, 1), (3, 2), (6, 4), (7, 5)] {
            let out = box_scale(&src, 7, 5, dw, dh, &not_cancelled()).unwrap();
            assert_eq!(out.len(), dw * dh * 4);
            assert!(out.iter().all(|&b| b == 200), "{dw}x{dh}");
        }
        assert!(box_scale(&src, 7, 5, 3, 2, &AtomicBool::new(true)).is_none());
    }

    /// A window with nothing in it, for where things go.
    fn bare_app(w: i32, h: i32) -> App {
        use rustix::event::{EventfdFlags, eventfd};
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let root = std::env::temp_dir().join(format!("gannet-test-preview-{}", std::process::id()));
        let (tx, _rx) = std::sync::mpsc::channel();
        let hub = crate::app::Hub {
            tx,
            wake: Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).unwrap()),
        };
        let mut trash = gannet_core::trash::TrashConfig::new(&root.join("data"), 1000);
        trash.mount_of = Arc::new(|_| None);
        let engine = gannet_core::ops::Engine::new(trash, Arc::new(|_| {}));
        App::new(
            hub,
            engine,
            root.join("data/Trash/files"),
            gannet_core::theme::builtin(false),
            gannet_core::theme::Source::Default,
            crate::text::Text::new(14.0, true),
            Vec::new(),
            root,
            w,
            h,
            1.0,
        )
    }

    #[test]
    fn the_volume_knob_stops_as_far_from_the_right_edge_as_play_starts_from_the_left() {
        // 1.5 makes the knob an odd 15 px, which rounds the other way.
        for scale in [1.0, 1.5, 2.0] {
            let mut app = bare_app(960, 720);
            app.scale = scale;
            let frame = app.preview_geometry();
            let c = app.video_controls(frame);
            let icon = app.px(size::ICON);
            let play_left = c.play.x + (c.play.w - icon) / 2 - frame.rect.x;
            // At full volume paint_track draws the knob from knob / 2 before the track's end.
            let knob = app.px(size::SEEK_KNOB);
            let knob_right = frame.rect.right() - (c.volume.right() - knob / 2 + knob);
            assert_eq!(knob_right, play_left, "scale {scale}: {:?}", c.volume);
        }
    }

    #[test]
    fn play_and_mute_are_pressed_44_wide_and_44_tall_with_larger_targets() {
        let mut app = bare_app(960, 720);
        app.viewer = true;
        for (large, foot) in [(false, 32), (true, 44)] {
            app.set_large_targets(large);
            let frame = app.preview_geometry();
            assert_eq!(
                frame.rect.bottom() - frame.area.bottom(),
                foot,
                "the line under the picture"
            );
            let c = app.video_controls(frame);
            for b in [c.play, c.mute] {
                assert_eq!((b.w, b.h), (44, foot), "large: {large}: {b:?}");
                assert!(frame.rect.contains(b.x, b.y) && b.bottom() == frame.rect.bottom());
            }
            assert!(
                c.play.right() < c.time_x
                    && c.seek.x > c.time_x
                    && c.seek.right() < c.mute.x
                    && c.mute.right() < c.volume.x,
                "none overlapping: {:?} {:?} {:?} {:?}",
                c.play,
                c.seek,
                c.mute,
                c.volume
            );
            assert_eq!(
                app.info_layout(frame.area).open.h,
                44,
                "the Open button, 44 either way (ALI-2669)"
            );
        }
    }

    /// The pane at its narrowest and widest, at each scale: the list keeps its room, the parts
    /// don't overlap, and it's gone where there isn't room for both.
    #[test]
    fn the_panes_parts_fit_at_every_width() {
        for scale in [1.0, 1.5, 2.0] {
            let mut app = bare_app(960, 720);
            app.resized((960.0 * scale) as i32, (720.0 * scale) as i32, scale);
            app.toggle_pane();
            for wanted in [1.0, 220.0, 320.0, 9999.0] {
                app.set_pane_width(Some(wanted));
                let l = app.layout();
                assert!(
                    l.pane.w >= app.px(220.0) && l.list.w >= app.px(240.0),
                    "{scale}x, {wanted}: {:?} {:?}",
                    l.pane,
                    l.list
                );
                assert_eq!((l.list.right(), l.pane.right()), (l.pane.x, app.w));
                for large in [false, true] {
                    app.set_large_targets(large);
                    let still = Content::Still {
                        image: None,
                        info: Info {
                            size: None,
                            mime: "video/mp4".into(),
                            description: String::new(),
                            icon: Icon::Video,
                            modified: None,
                            thumbnail: None,
                            folder: None,
                        },
                    };
                    let frame = app.pane_frame(Some(&still));
                    let c = app.video_controls(frame);
                    assert!(
                        c.play.w == app.px(44.0) && c.mute.w == app.px(44.0),
                        "{:?} {:?}",
                        c.play,
                        c.mute
                    );
                    assert!(
                        c.play.x >= l.pane.x
                            && c.play.right() <= c.time_x
                            && c.time_x < c.mute.x
                            && c.mute.right() <= l.pane.right(),
                        "{scale}x, {wanted}: {:?} {} {:?}",
                        c.play,
                        c.time_x,
                        c.mute
                    );
                    assert!(
                        c.seek.w <= 0 || (c.seek.x > c.time_x && c.seek.right() <= c.mute.x),
                        "{scale}x, {wanted}: {:?}",
                        c.seek
                    );
                }
            }
            app.resized((640.0 * scale) as i32, (720.0 * scale) as i32, scale);
            assert!(app.pane.state.shown && !app.pane_shows());
            assert_eq!(app.layout().list.right(), app.w, "the list has it all");
        }
    }

    #[test]
    fn quick_views_open_stays_in_a_short_area() {
        let app = bare_app(960, 720);
        for h in [500, 176, 120, 60, 44] {
            let area = Rect::new(10, 20, 600, h);
            let open = app.info_layout(area).open;
            assert_eq!(open.h, 44, "{h}: a 44 px target");
            assert!(
                open.y >= area.y && open.bottom() <= area.bottom(),
                "{h}: {open:?} in {area:?}"
            );
        }
    }

    const AREA: Rect = Rect::new(10, 20, 1000, 500);

    fn view(iw: u32, ih: u32, thumbnail: bool, zoom: Option<f64>, pan: (f64, f64)) -> View {
        let (scale, fit) = image_scale((AREA.w, AREA.h), iw, ih, thumbnail, zoom);
        place(AREA, iw, ih, scale, fit, pan)
    }

    #[test]
    fn big_images_fit_and_small_ones_stay_their_own_size() {
        let v = view(4000, 1000, false, None, (0.0, 0.0));
        assert_eq!(v.scale, 0.25);
        assert_eq!(v.dest, Rect::new(10, 145, 1000, 250));
        let v = view(100, 50, false, None, (0.0, 0.0));
        assert_eq!(v.scale, 1.0);
        assert_eq!(v.dest, Rect::new(460, 245, 100, 50));
    }

    #[test]
    fn a_thumbnail_fills_the_space_the_real_image_will() {
        assert_eq!(view(100, 50, true, None, (0.0, 0.0)).dest, AREA);
    }

    #[test]
    fn panning_stops_at_the_edges_and_needs_a_zoomed_image() {
        let v = view(2000, 1000, false, Some(1.0), (5000.0, -5000.0));
        assert_eq!(v.pan, (500.0, -250.0));
        assert_eq!(v.dest.x, AREA.x);
        assert_eq!(v.dest.bottom(), AREA.bottom());
        assert_eq!(view(100, 50, false, None, (30.0, 30.0)).pan, (0.0, 0.0));
    }

    #[test]
    fn clocks_read_right() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(65.9), "1:05");
        assert_eq!(clock(3661.0), "1:01:01");
        assert_eq!(clock(-5.0), "0:00");
    }

    #[test]
    fn clicks_on_a_track_stay_on_it() {
        let track = Rect::new(100, 0, 200, 10);
        assert_eq!(fraction_along(track, 100), 0.0);
        assert_eq!(fraction_along(track, 200), 0.5);
        assert_eq!(fraction_along(track, 5000), 1.0);
        assert_eq!(fraction_along(track, -5), 0.0);
        assert_eq!(
            fraction_along(Rect::new(0, 0, 0, 0), 5),
            0.0,
            "a track squeezed to nothing"
        );
    }

    #[test]
    fn extreme_shapes_still_get_a_pixel() {
        let v = view(65_535, 1, false, None, (0.0, 0.0));
        assert!(v.dest.w >= 1 && v.dest.h >= 1);
    }

    #[test]
    fn only_a_smooth_copy_worth_its_memory_gets_made() {
        // Fitted, and a little past the popup.
        assert!(worth_smoothing(&view(
            12_000,
            9_000,
            false,
            None,
            (0.0, 0.0)
        )));
        assert!(worth_smoothing(&view(
            12_000,
            9_000,
            false,
            Some(0.1),
            (0.0, 0.0)
        )));
        // Nearly full size: 350 MB for a window that shows a small part of it.
        assert!(!worth_smoothing(&view(
            12_000,
            9_000,
            false,
            Some(0.9),
            (0.0, 0.0)
        )));
        // Not shrinking at all.
        assert!(!worth_smoothing(&view(
            100,
            50,
            false,
            Some(2.0),
            (0.0, 0.0)
        )));
    }

    #[test]
    fn sockets_and_folders_are_described_without_being_opened() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let dir = std::env::temp_dir().join(format!("gannet-test-describe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder/inner")).unwrap();
        std::fs::write(dir.join("folder/inner/a"), [0; 1234]).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(dir.join("socket")).unwrap();
        let kinds = Kinds::default();
        let cancel = event();
        let socket = dir.join("socket");
        let at = Place {
            path: &socket,
            kinds: &kinds,
            cache_home: None,
        };
        match fetch(
            &at,
            None,
            Room {
                area: (100, 100),
                shrink: true,
                pane: false,
                play: true,
            },
            &cancel,
            &|_| {},
        ) {
            Some(Found::Info(info)) => assert_eq!(info.mime, "inode/socket"),
            Some(Found::Message(m)) => panic!("socket: {m}"),
            _ => panic!("socket: no answer"),
        }
        // A folder is described first, then counted.
        let folder = dir.join("folder");
        let at = Place {
            path: &folder,
            kinds: &kinds,
            cache_home: None,
        };
        let sent = std::cell::RefCell::new(Vec::new());
        match fetch(
            &at,
            None,
            Room {
                area: (100, 100),
                shrink: true,
                pane: false,
                play: true,
            },
            &cancel,
            &|found| sent.borrow_mut().push(found),
        ) {
            Some(Found::Folder(tally)) => {
                assert_eq!((tally.items, tally.bytes, tally.done), (1, 1234, true))
            }
            _ => panic!("folder: no count"),
        }
        assert!(
            matches!(sent.borrow().first(), Some(Found::Info(info)) if info.mime == mime::FOLDER)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn sleeper(script: &str) -> Helper {
        let output = memfd_create("test", MemfdFlags::CLOEXEC).unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", script]).stdin(Stdio::null());
        Helper::run(command, output).unwrap()
    }

    fn event() -> OwnedFd {
        eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).unwrap()
    }

    #[test]
    fn closing_stderr_and_carrying_on_doesnt_hide_a_running_process() {
        let cancel = event();
        let mut helper = sleeper("exec 2>&-; exec sleep 30");
        let start = Instant::now();
        assert!(matches!(
            helper.wait(&cancel, Duration::from_millis(100)),
            Waited::TimedOut
        ));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the limit still holds"
        );
        rustix::io::write(&cancel, &1u64.to_ne_bytes()).unwrap();
        assert!(
            matches!(
                helper.wait(&cancel, Duration::from_secs(5)),
                Waited::Cancelled
            ),
            "and so does cancelling"
        );
    }

    #[test]
    fn an_exit_is_seen_with_its_code_and_asking_again_gives_the_same_answer() {
        let cancel = event();
        let mut helper = sleeper("exit 3");
        for _ in 0..2 {
            let Waited::Exited(status) = helper.wait(&cancel, Duration::from_secs(5)) else {
                panic!("should have exited")
            };
            assert_eq!(status.code(), Some(3));
        }
    }

    fn memfd_with(bytes: &[u8]) -> OwnedFd {
        let fd = memfd_create("test", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        rustix::io::write(&fd, bytes).unwrap();
        fd
    }

    fn wrote(w: u32, h: u32, pixels: &[u8]) -> Vec<u8> {
        let mut out = decode::MAGIC.to_vec();
        out.extend_from_slice(&w.to_ne_bytes());
        out.extend_from_slice(&h.to_ne_bytes());
        out.extend_from_slice(pixels);
        out
    }

    #[test]
    fn reads_what_a_decoder_wrote() {
        let image =
            ImageBuf::from_memfd(&memfd_with(&wrote(1, 2, &[1, 2, 3, 4, 5, 6, 7, 8]))).unwrap();
        assert_eq!((image.w, image.h), (1, 2));
        assert_eq!(image.pixels(), [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    fn fitted(w: u32, h: u32, full: (u32, u32), pixels: &[u8]) -> Vec<u8> {
        let mut out = decode::FITTED_MAGIC.to_vec();
        [w, h, full.0, full.1]
            .iter()
            .for_each(|n| out.extend_from_slice(&n.to_ne_bytes()));
        out.extend_from_slice(pixels);
        out
    }

    #[test]
    fn a_shrunk_picture_knows_the_size_it_had() {
        let image = ImageBuf::from_memfd(&memfd_with(&fitted(
            1,
            2,
            (100, 200),
            &[1, 2, 3, 4, 5, 6, 7, 8],
        )))
        .unwrap();
        assert_eq!(
            (image.w, image.h, image.full, image.is_shrunk()),
            (1, 2, (100, 200), true)
        );
        assert_eq!(image.pixels(), [1, 2, 3, 4, 5, 6, 7, 8]);
        // Fewer pixels than claimed, a picture that grew, and no room for the header.
        assert!(ImageBuf::from_memfd(&memfd_with(&fitted(2, 2, (100, 200), &[0; 8]))).is_none());
        assert!(ImageBuf::from_memfd(&memfd_with(&fitted(1, 2, (1, 1), &[0; 8]))).is_none());
        assert!(
            ImageBuf::from_memfd(&memfd_with(
                &fitted(1, 2, (9, 9), &[])[..decode::HEADER + 2]
            ))
            .is_none()
        );
    }

    #[test]
    fn only_pictures_gannet_reads_itself_are_read_ahead() {
        for name in ["a.jpg", "b.JPEG", "c.d.png", "e.webp"] {
            assert!(worth_reading_ahead(name.as_bytes()), "{name}");
        }
        for name in ["jpg", "a.gif", "a.mp4", "a.pdf", "a.", "", "a.heic"] {
            assert!(!worth_reading_ahead(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn doesnt_believe_a_bad_header() {
        // Wrong size for the claim, overflowing claims, no pixels, wrong magic, and too short.
        assert!(ImageBuf::from_memfd(&memfd_with(&wrote(2, 2, &[0; 8]))).is_none());
        assert!(ImageBuf::from_memfd(&memfd_with(&wrote(u32::MAX, u32::MAX, &[0; 8]))).is_none());
        assert!(ImageBuf::from_memfd(&memfd_with(&wrote(0, 0, &[]))).is_none());
        assert!(ImageBuf::from_memfd(&memfd_with(b"NOPE\0\0\0\0\0\0\0\0")).is_none());
        assert!(ImageBuf::from_memfd(&memfd_with(b"GN")).is_none());
    }

    fn animation(w: u32, h: u32, frames: &[u8], delays: &[u32], count: u32) -> Vec<u8> {
        let mut out = decode::ANIMATION_MAGIC.to_vec();
        for word in [w, h] {
            out.extend_from_slice(&word.to_ne_bytes());
        }
        out.extend_from_slice(frames);
        for word in delays.iter().chain([&count]) {
            out.extend_from_slice(&word.to_ne_bytes());
        }
        out
    }

    #[test]
    fn reads_an_animation_and_its_timing() {
        let image = ImageBuf::from_memfd(&memfd_with(&animation(
            1,
            1,
            &[1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3],
            &[50, 0, 250],
            3,
        )))
        .unwrap();
        assert_eq!(image.frames(), 3);
        assert_eq!(
            (image.frame(0), image.frame(2)),
            (&[1u8; 4][..], &[3u8; 4][..])
        );
        assert_eq!(image.pixels(), image.frame(0));
        // Next to no time reads as a tenth of a second, as in browsers.
        assert_eq!(
            image.delays,
            [
                Duration::from_millis(50),
                Duration::from_millis(100),
                Duration::from_millis(250)
            ]
        );
        assert_eq!(
            image.frame(99),
            image.frame(2),
            "past the end is the last frame, not past the mapping"
        );
    }

    #[test]
    fn doesnt_believe_a_bad_animation() {
        // A count that doesn't match, one frame, too many, and a count off the end.
        assert!(
            ImageBuf::from_memfd(&memfd_with(&animation(1, 1, &[0; 8], &[10, 10], 3))).is_none()
        );
        assert!(ImageBuf::from_memfd(&memfd_with(&animation(1, 1, &[0; 4], &[10], 1))).is_none());
        assert!(
            ImageBuf::from_memfd(&memfd_with(&animation(
                1,
                1,
                &[0; 8],
                &[10, 10],
                decode::MAX_FRAMES + 1
            )))
            .is_none()
        );
        assert!(
            ImageBuf::from_memfd(&memfd_with(&animation(
                u32::MAX,
                u32::MAX,
                &[0; 8],
                &[10, 10],
                2
            )))
            .is_none()
        );
        assert!(
            ImageBuf::from_memfd(&memfd_with(&decode::ANIMATION_MAGIC[..].repeat(3))).is_none()
        );
    }

    #[test]
    fn text_is_known_by_a_zero_byte_or_by_its_type() {
        let kinds = Kinds::new(vec![PathBuf::from("/usr/share/mime")], None);
        let at = |name: &str| PathBuf::from("/nowhere").join(name);
        let is = |name: &str, head: &[u8]| {
            is_text(
                &Place {
                    path: &at(name),
                    kinds: &kinds,
                    cache_home: None,
                },
                head,
            )
        };
        assert!(is("notes", b"plain words\n"));
        // Not GLib's idea of text, but text all the same.
        assert!(
            is("build.log", b"\x1b[31merror\x1b[0m: it broke\n"),
            "colour codes in a log"
        );
        assert!(is("cafe.txt", b"caf\xe9 au lait\n"), "Latin-1");
        assert!(
            !is("data.bin", b"\x89\xfe\x01\x02 no zero byte here"),
            "bytes the database doesn't call text"
        );
        assert!(!is("notes.txt", b"text\0then a zero"));
        assert!(
            !is(
                "plain.pdf",
                b"%PDF-1.4\n1 0 obj << /Type /Catalog >> endobj\n"
            ),
            "a PDF written all in plain words"
        );
        assert!(!is("empty.txt", b""));
    }

    #[test]
    fn a_text_decoder_ending_badly_says_so_in_words_about_text() {
        let said = |raw: i32| match text_answer(ExitStatus::from_raw(raw)) {
            Some(Found::Message(m)) => m,
            _ => panic!("no message for {raw}"),
        };
        assert_eq!(said(libc::SIGKILL), TEXT_TOO_LARGE, "a limit");
        assert_eq!(said(decode::EXIT_TOO_LARGE << 8), TEXT_TOO_LARGE);
        assert_eq!(said(libc::SIGSYS), SANDBOX_STOPPED);
        assert_eq!(said(decode::EXIT_NO_SANDBOX << 8), NO_SANDBOX);
        assert_eq!(said(decode::EXIT_DAMAGED << 8), DAMAGED_TEXT);
        assert!(!said(libc::SIGKILL).contains("image"));
    }

    #[test]
    fn exit_codes_become_the_right_words() {
        let fd = memfd_with(b"");
        let said = |raw: i32| match answer(ExitStatus::from_raw(raw), &fd, 0) {
            Some(Found::Message(m)) => m,
            _ => panic!("expected a message"),
        };
        let exit = |code: i32| code << 8;
        assert!(
            answer(ExitStatus::from_raw(exit(decode::EXIT_UNSUPPORTED)), &fd, 0).is_none(),
            "not known, so something else says what it is"
        );
        assert_eq!(said(exit(decode::EXIT_TOO_LARGE)), TOO_LARGE);
        assert_eq!(said(exit(decode::EXIT_DAMAGED)), DAMAGED);
        assert_eq!(said(exit(decode::EXIT_NO_SANDBOX)), NO_SANDBOX);
        assert_eq!(said(exit(101)), DAMAGED); // A decoder panic.
        assert_eq!(said(libc::SIGABRT), TOO_LARGE); // Out of memory.
        assert_eq!(said(libc::SIGKILL), TOO_LARGE); // Out of CPU time.
        assert_eq!(said(libc::SIGSEGV), DAMAGED);
        assert_eq!(said(libc::SIGSYS), SANDBOX_STOPPED);
        assert_eq!(said(exit(0)), DAMAGED); // Said it worked but wrote nothing.
    }
}
