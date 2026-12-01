//! Network shares connected through GVfs: which there are, and disconnecting them.
//!
//! GVfs makes each share an ordinary folder under `$XDG_RUNTIME_DIR/gvfs`, through its FUSE
//! helper, so browsing, copying and previewing need nothing from here. What this module adds is
//! the list of shares, from GVfs's mount tracker on the session bus, and disconnecting one, by
//! asking the share's own backend to unmount.
//!
//! GVfs doesn't promise these interfaces stay the same. They've been stable for years, and a
//! change would show as an empty Network section, not as anything worse.
//!
//! The calls block until GVfs answers, so run them off the UI thread.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use crate::bus::Bus;

/// The GVfs daemon, which keeps the mount tracker.
pub const SERVICE: &str = "org.gtk.vfs.Daemon";
pub const TRACKER_PATH: &str = "/org/gtk/vfs/mounttracker";
pub const TRACKER: &str = "org.gtk.vfs.MountTracker";
const MOUNT: &str = "org.gtk.vfs.Mount";
/// Where a backend's questions would go. GVfs's own clients send this when nobody is there to
/// answer them, so a share with files in use says so instead of asking.
const NO_QUESTIONS: &str = "/org/gtk/gvfs/dummy";

/// The kinds of GVfs mount that are network places, by the type in their mount spec. Others,
/// like `trash`, `recent` and `admin`, are views of this computer, and phones (`mtp`, `afc`,
/// `gphoto2`) are devices. `localtest` is GVfs's own test backend, which serves this computer's
/// files as a share: only someone testing mounts it.
const NETWORK: [&str; 14] = ["sftp", "ftp", "ftps", "ftpis", "dav", "davs", "smb-share", "smb-server", "nfs", "afp-volume", "afp-server", "google-drive", "onedrive", "localtest"];

/// A connected network share.
#[derive(Clone, Debug, PartialEq)]
pub struct Share {
    /// What GVfs calls it, like "sftp on example.org" or "photos on nas".
    pub name: String,
    /// Its folder under `$XDG_RUNTIME_DIR/gvfs`.
    pub path: PathBuf,
    /// The folder in it to open, like the account's home on an SFTP server, as GVfs says.
    pub start: PathBuf,
    /// The kind of mount, like `sftp` or `smb-share`.
    pub kind: String,
    /// The backend serving it, on the session bus, and its object there, for disconnecting.
    pub backend: String,
    pub object: String,
}

/// One of the mount tracker's mounts, as it sends them: the backend's bus name and object,
/// names and icons, whether people should see it, its FUSE folder, its mount spec, and the
/// folder in it to open first.
type Info = (String, OwnedObjectPath, String, String, String, String, String, String, bool, Vec<u8>, (Vec<u8>, HashMap<String, OwnedVariant>), Vec<u8>);

/// Why a share couldn't be disconnected, in words the window can show.
#[derive(Clone, Debug, PartialEq)]
pub enum ShareError {
    /// Something has files on it open.
    Busy,
    /// It was already gone.
    Gone,
    /// GVfs isn't running.
    NoService,
    /// GVfs is, but the share's backend didn't answer in time, as when its server is gone.
    NoAnswer,
    Other(String),
}

impl std::fmt::Display for ShareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => write!(f, "files on it are in use"),
            Self::Gone => write!(f, "it's already disconnected"),
            Self::NoService => write!(f, "GVfs isn't running"),
            Self::NoAnswer => write!(f, "the server didn't answer in time"),
            Self::Other(why) => write!(f, "{why}"),
        }
    }
}

/// A byte string as GVfs sends one, maybe ending in a zero byte.
fn trimmed(mut b: Vec<u8>) -> Vec<u8> {
    while b.last() == Some(&0) {
        b.pop();
    }
    b
}

/// The mount spec's type, which GVfs sends as a byte string.
fn spec_type(items: &HashMap<String, OwnedVariant>) -> Option<String> {
    let Variant::Array(a) = &**items.get("type")? else { return None };
    let b: Vec<u8> = a.iter().map(|v| if let Variant::U8(b) = v { Some(*b) } else { None }).collect::<Option<_>>()?;
    String::from_utf8(trimmed(b)).ok()
}

/// Where in a share's folder its default location is. GVfs gives it as a path on the server, under
/// the mount's prefix, which is the share's folder.
fn start_in(path: &Path, prefix: Vec<u8>, default: Vec<u8>) -> PathBuf {
    let (prefix, default) = (trimmed(prefix), trimmed(default));
    let prefix = if prefix.is_empty() { b"/".to_vec() } else { prefix };
    let (prefix, default) = (PathBuf::from(OsString::from_vec(prefix)), PathBuf::from(OsString::from_vec(default)));
    // By whole names: a share of /photos doesn't hold /photos-old.
    let Ok(rest) = default.strip_prefix(&prefix) else { return path.to_path_buf() };
    // Nothing that could climb out of the share.
    if rest.as_os_str().is_empty() || rest.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        return path.to_path_buf();
    }
    path.join(rest)
}

/// The network shares among the mount tracker's mounts: ones people are meant to see, that
/// have a folder to browse, of a network kind.
fn shares_of(infos: Vec<Info>) -> Vec<Share> {
    let mut out: Vec<Share> = infos
        .into_iter()
        .filter_map(|(backend, object, name, _stable, _content, _icon, _symbolic, _encoding, visible, fuse, (prefix, items), default)| {
            let kind = spec_type(&items)?;
            let fuse = trimmed(fuse);
            if !visible || fuse.is_empty() || !NETWORK.contains(&kind.as_str()) {
                return None;
            }
            let path = PathBuf::from(OsString::from_vec(fuse));
            let start = start_in(&path, prefix, default);
            Some(Share { name, path, start, kind, backend, object: object.to_string() })
        })
        .collect();
    // The tracker's order is when each was connected, which changes as they come and go.
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.path.cmp(&b.path)));
    out
}

fn share_error(e: zbus::Error) -> ShareError {
    match &e {
        zbus::Error::MethodError(name, message, _) => {
            let name = name.as_str();
            // GIO's errors come over as `…g_2dio_2derror_2dquark.CodeN`, with N from GIOErrorEnum.
            match name.rsplit_once(".Code").filter(|(quark, _)| quark.ends_with("g_2dio_2derror_2dquark")).map(|(_, code)| code) {
                // G_IO_ERROR_BUSY
                Some("26") => return ShareError::Busy,
                // G_IO_ERROR_NOT_MOUNTED
                Some("16") => return ShareError::Gone,
                _ => {}
            }
            ShareError::Other(message.clone().filter(|m| !m.is_empty()).unwrap_or_else(|| name.to_string()))
        }
        // zbus turns the bus's own errors into these. The backend's gone, so the share is too. A
        // backend still running after its share went has dropped the share's object, and GDBus
        // answers for a missing object with UnknownMethod.
        zbus::Error::FDO(e) if matches!(**e, zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_) | zbus::fdo::Error::UnknownObject(_) | zbus::fdo::Error::UnknownMethod(_)) => ShareError::Gone,
        // `Bus` gives up on a call that takes too long this way. GVfs is there, but the backend is
        // stuck waiting on the server.
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => ShareError::NoAnswer,
        // The bus can give up on the reply first.
        zbus::Error::FDO(e) if matches!(**e, zbus::fdo::Error::NoReply(_) | zbus::fdo::Error::Timeout(_) | zbus::fdo::Error::TimedOut(_)) => ShareError::NoAnswer,
        zbus::Error::InputOutput(_) | zbus::Error::Handshake(_) | zbus::Error::Address(_) => ShareError::NoService,
        _ => ShareError::Other(e.to_string()),
    }
}

/// Whether the GVfs daemon is running. Asking it anything would start it, and nothing needs it
/// until a share is connected, which starts it anyway. The bus not answering isn't a no: the
/// shares that would empty are likely still there.
pub fn running(bus: &Bus) -> Result<bool, ShareError> {
    bus.call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", &(SERVICE,)).map_err(share_error)
}

/// The network shares connected now: none while GVfs isn't running (see `running`).
pub fn shares(bus: &Bus) -> Result<Vec<Share>, ShareError> {
    if !running(bus)? {
        return Ok(Vec::new());
    }
    let (infos,): (Vec<Info>,) = bus.call(SERVICE, TRACKER_PATH, TRACKER, "ListMounts2", &(true,)).map_err(share_error)?;
    Ok(shares_of(infos))
}

/// Disconnects a share. A program that was just told to let go of a folder on it, like this
/// app's own window, can take a moment to, so a busy share gets a few more tries.
pub fn disconnect(bus: &Bus, share: &Share) -> Result<(), ShareError> {
    let mut tries = 5;
    loop {
        let r: Result<(), ShareError> = bus.call(&share.backend, &share.object, MOUNT, "Unmount", &("", OwnedObjectPath::try_from(NO_QUESTIONS).expect("a valid path"), 0u32)).map_err(share_error);
        match r {
            Err(ShareError::Busy) if tries > 1 => {
                tries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, kind: &str, visible: bool, fuse: &[u8]) -> Info {
        info_at(name, kind, visible, fuse, b"/\0", b"")
    }

    fn info_at(name: &str, kind: &str, visible: bool, fuse: &[u8], prefix: &[u8], default: &[u8]) -> Info {
        let items = HashMap::from([("type".to_string(), OwnedVariant::try_from(Variant::from([kind.as_bytes(), b"\0"].concat())).unwrap())]);
        (":1.7".into(), OwnedObjectPath::try_from("/org/gtk/vfs/mount/1").unwrap(), name.into(), String::new(), String::new(), String::new(), String::new(), String::new(), visible, fuse.to_vec(), (prefix.to_vec(), items), default.to_vec())
    }

    #[test]
    fn only_visible_network_shares_with_a_folder_count() {
        let s = shares_of(vec![
            info("Trash", "trash", true, b"/run/user/1/gvfs/trash:\0"),
            info("photos on nas", "smb-share", true, b"/run/user/1/gvfs/smb-share:server=nas,share=photos\0"),
            info("hidden", "sftp", false, b"/run/user/1/gvfs/sftp:host=h\0"),
            info("no folder", "sftp", true, b""),
            info("Pixel 9", "mtp", true, b"/run/user/1/gvfs/mtp:host=Pixel\0"),
            info("Admin", "admin", true, b"/run/user/1/gvfs/admin:\0"),
            info("example.org", "sftp", true, b"/run/user/1/gvfs/sftp:host=example.org"),
        ]);
        let names: Vec<&str> = s.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["example.org", "photos on nas"], "sorted by name, whatever order they connected in");
        assert_eq!(s[1].path, PathBuf::from("/run/user/1/gvfs/smb-share:server=nas,share=photos"), "without the zero byte");
        assert_eq!((s[1].kind.as_str(), s[1].backend.as_str(), s[1].object.as_str()), ("smb-share", ":1.7", "/org/gtk/vfs/mount/1"));
    }

    #[test]
    fn a_share_opens_at_its_default_location() {
        let at = |prefix: &[u8], default: &[u8]| shares_of(vec![info_at("nas", "sftp", true, b"/run/user/1/gvfs/sftp:host=nas\0", prefix, default)])[0].start.clone();
        let root = PathBuf::from("/run/user/1/gvfs/sftp:host=nas");
        assert_eq!(at(b"/\0", b"/home/mike\0"), root.join("home/mike"), "an SFTP account's home, as GVfs gives it");
        assert_eq!(at(b"/", b"/home/mike"), root.join("home/mike"), "without zero bytes too");
        assert_eq!(at(b"/\0", b""), root, "none given");
        assert_eq!(at(b"/\0", b"/\0"), root);
        assert_eq!(at(b"/\0", b"/\0").as_os_str(), root.as_os_str(), "without a slash on the end");
        assert_eq!(at(b"/photos\0", b"/photos/2026\0"), root.join("2026"), "under a mount's prefix");
        assert_eq!(at(b"/photos\0", b"/elsewhere\0"), root, "outside it");
        assert_eq!(at(b"/photos\0", b"/photos-old/2020\0"), root, "a name that only starts the same");
        assert_eq!(at(b"/\0", b"/a/../../etc\0"), root, "nothing that climbs out");
    }

    #[test]
    fn gio_errors_are_told_apart_by_code() {
        let err = |name: &str| zbus::Error::MethodError(zbus::names::OwnedErrorName::try_from(name).unwrap(), Some("words".into()), zbus::message::Message::method_call("/", "x").build(&()).unwrap());
        assert_eq!(share_error(err("org.gtk.GDBus.UnmappedGError.Quark._g_2dio_2derror_2dquark.Code26")), ShareError::Busy);
        assert_eq!(share_error(err("org.gtk.GDBus.UnmappedGError.Quark._g_2dio_2derror_2dquark.Code16")), ShareError::Gone);
        let fdo = |e: zbus::fdo::Error| zbus::Error::FDO(Box::new(e));
        assert_eq!(share_error(fdo(zbus::fdo::Error::ServiceUnknown("x".into()))), ShareError::Gone);
        assert_eq!(share_error(fdo(zbus::fdo::Error::UnknownMethod("x".into()))), ShareError::Gone, "what a backend says once its share is gone");
        let io = |k: std::io::ErrorKind| zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::from(k)));
        assert_eq!(share_error(io(std::io::ErrorKind::TimedOut)), ShareError::NoAnswer, "a backend stuck on a server that's gone");
        assert_eq!(share_error(io(std::io::ErrorKind::ConnectionReset)), ShareError::NoService);
        assert_eq!(share_error(fdo(zbus::fdo::Error::NoReply("x".into()))), ShareError::NoAnswer, "the bus giving up first");
        assert_eq!(share_error(fdo(zbus::fdo::Error::AccessDenied("no".into()))), ShareError::Other("org.freedesktop.DBus.Error.AccessDenied: no".into()));
        assert_eq!(share_error(err("org.gtk.GDBus.UnmappedGError.Quark._g_2dio_2derror_2dquark.Code0")), ShareError::Other("words".into()));
    }
}
