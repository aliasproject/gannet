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
const NETWORK: [&str; 14] = [
    "sftp",
    "ftp",
    "ftps",
    "ftpis",
    "dav",
    "davs",
    "smb-share",
    "smb-server",
    "nfs",
    "afp-volume",
    "afp-server",
    "google-drive",
    "onedrive",
    "localtest",
];

/// A connected network share.
#[derive(Clone, Debug, PartialEq)]
pub struct Share {
    /// What GVfs calls it, like "mike on example.org" or "photos on nas".
    pub name: String,
    /// What the sidebar calls it: the share's name for one share of a server, like "photos",
    /// and the server's for a whole server, like "example.org". GVfs's own name when another
    /// share would be called the same, or when there's nothing shorter.
    pub label: String,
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
type Info = (
    String,
    OwnedObjectPath,
    String,
    String,
    String,
    String,
    String,
    String,
    bool,
    Vec<u8>,
    (Vec<u8>, HashMap<String, OwnedVariant>),
    Vec<u8>,
);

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
    let Variant::Array(a) = &**items.get("type")? else {
        return None;
    };
    let b: Vec<u8> = a
        .iter()
        .map(|v| {
            if let Variant::U8(b) = v {
                Some(*b)
            } else {
                None
            }
        })
        .collect::<Option<_>>()?;
    String::from_utf8(trimmed(b)).ok()
}

/// Where in a share's folder its default location is. GVfs gives it as a path on the server, under
/// the mount's prefix, which is the share's folder.
fn start_in(path: &Path, prefix: Vec<u8>, default: Vec<u8>) -> PathBuf {
    let (prefix, default) = (trimmed(prefix), trimmed(default));
    let prefix = if prefix.is_empty() {
        b"/".to_vec()
    } else {
        prefix
    };
    let (prefix, default) = (
        PathBuf::from(OsString::from_vec(prefix)),
        PathBuf::from(OsString::from_vec(default)),
    );
    // By whole names: a share of /photos doesn't hold /photos-old.
    let Ok(rest) = default.strip_prefix(&prefix) else {
        return path.to_path_buf();
    };
    // Nothing that could climb out of the share.
    if rest.as_os_str().is_empty()
        || rest
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return path.to_path_buf();
    }
    path.join(rest)
}

/// The network shares among the mount tracker's mounts: ones people are meant to see, that
/// have a folder to browse, of a network kind.
fn shares_of(infos: Vec<Info>) -> Vec<Share> {
    let mut out: Vec<Share> = infos
        .into_iter()
        .filter_map(
            |(
                backend,
                object,
                name,
                _stable,
                _content,
                _icon,
                _symbolic,
                _encoding,
                visible,
                fuse,
                (prefix, items),
                default,
            )| {
                let kind = spec_type(&items)?;
                let fuse = trimmed(fuse);
                if !visible || fuse.is_empty() || !NETWORK.contains(&kind.as_str()) {
                    return None;
                }
                let path = PathBuf::from(OsString::from_vec(fuse));
                let start = start_in(&path, prefix, default);
                let label = short_name(&kind, &items_of(&items)).unwrap_or_else(|| name.clone());
                Some(Share {
                    name,
                    label,
                    path,
                    start,
                    kind,
                    backend,
                    object: object.to_string(),
                })
            },
        )
        .collect();
    // Two that would be called the same, like one server's shares as two users, keep GVfs's
    // names, which say more.
    let labels: Vec<String> = out.iter().map(|s| s.label.to_lowercase()).collect();
    for (i, s) in out.iter_mut().enumerate() {
        if labels.iter().filter(|l| **l == labels[i]).count() > 1 {
            s.label = s.name.clone();
        }
    }
    // The tracker's order is when each was connected, which changes as they come and go.
    out.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

/// A share's short name, from its mount spec: the share or volume for one share of a server,
/// the server for a whole one. None for kinds without one, like an online account.
fn short_name(kind: &str, items: &[(String, String)]) -> Option<String> {
    let get = |k: &str| {
        items
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    match kind {
        "smb-share" => get("share"),
        "afp-volume" => get("volume"),
        "smb-server" => get("server"),
        "sftp" | "ftp" | "ftps" | "ftpis" | "dav" | "davs" | "nfs" | "afp-server" => get("host"),
        _ => None,
    }
}

fn share_error(e: zbus::Error) -> ShareError {
    match &e {
        zbus::Error::MethodError(name, message, _) => {
            let name = name.as_str();
            // GIO's errors come over as `…g_2dio_2derror_2dquark.CodeN`, with N from GIOErrorEnum.
            match name
                .rsplit_once(".Code")
                .filter(|(quark, _)| quark.ends_with("g_2dio_2derror_2dquark"))
                .map(|(_, code)| code)
            {
                // G_IO_ERROR_BUSY
                Some("26") => return ShareError::Busy,
                // G_IO_ERROR_NOT_MOUNTED
                Some("16") => return ShareError::Gone,
                _ => {}
            }
            ShareError::Other(
                message
                    .clone()
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| name.to_string()),
            )
        }
        // zbus turns the bus's own errors into these. The backend's gone, so the share is too. A
        // backend still running after its share went has dropped the share's object, and GDBus
        // answers for a missing object with UnknownMethod.
        zbus::Error::FDO(e)
            if matches!(
                **e,
                zbus::fdo::Error::ServiceUnknown(_)
                    | zbus::fdo::Error::NameHasNoOwner(_)
                    | zbus::fdo::Error::UnknownObject(_)
                    | zbus::fdo::Error::UnknownMethod(_)
            ) =>
        {
            ShareError::Gone
        }
        // `Bus` gives up on a call that takes too long this way. GVfs is there, but the backend is
        // stuck waiting on the server.
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            ShareError::NoAnswer
        }
        // The bus can give up on the reply first.
        zbus::Error::FDO(e)
            if matches!(
                **e,
                zbus::fdo::Error::NoReply(_)
                    | zbus::fdo::Error::Timeout(_)
                    | zbus::fdo::Error::TimedOut(_)
            ) =>
        {
            ShareError::NoAnswer
        }
        zbus::Error::InputOutput(_) | zbus::Error::Handshake(_) | zbus::Error::Address(_) => {
            ShareError::NoService
        }
        _ => ShareError::Other(e.to_string()),
    }
}

/// Whether the GVfs daemon is running. Asking it anything would start it, and nothing needs it
/// until a share is connected, which starts it anyway. The bus not answering isn't a no: the
/// shares that would empty are likely still there.
pub fn running(bus: &Bus) -> Result<bool, ShareError> {
    bus.call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameHasOwner",
        &(SERVICE,),
    )
    .map_err(share_error)
}

/// The network shares connected now: none while GVfs isn't running (see `running`).
pub fn shares(bus: &Bus) -> Result<Vec<Share>, ShareError> {
    if !running(bus)? {
        return Ok(Vec::new());
    }
    let (infos,): (Vec<Info>,) = bus
        .call(SERVICE, TRACKER_PATH, TRACKER, "ListMounts2", &(true,))
        .map_err(share_error)?;
    Ok(shares_of(infos))
}

/// Disconnects a share. A program that was just told to let go of a folder on it, like this
/// app's own window, can take a moment to, so a busy share gets a few more tries.
pub fn disconnect(bus: &Bus, share: &Share) -> Result<(), ShareError> {
    let mut tries = 5;
    loop {
        let r: Result<(), ShareError> = bus
            .call(
                &share.backend,
                &share.object,
                MOUNT,
                "Unmount",
                &(
                    "",
                    OwnedObjectPath::try_from(NO_QUESTIONS).expect("a valid path"),
                    0u32,
                ),
            )
            .map_err(share_error);
        match r {
            Err(ShareError::Busy) if tries > 1 => {
                tries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            other => return other,
        }
    }
}

/// GIO's error code in an error a GVfs program sent, with its message. They come over as
/// `…g_2dio_2derror_2dquark.CodeN`, with N from GIOErrorEnum.
fn gio_code(e: &zbus::Error) -> Option<(u32, String)> {
    let zbus::Error::MethodError(name, message, _) = e else {
        return None;
    };
    let (quark, code) = name.as_str().rsplit_once(".Code")?;
    quark.ends_with("g_2dio_2derror_2dquark").then_some(())?;
    Some((code.parse().ok()?, message.clone().unwrap_or_default()))
}

/// Why connecting to a server didn't work, in words the window can show.
#[derive(Clone, Debug, PartialEq)]
pub enum ConnectError {
    /// Someone cancelled a question it asked.
    Cancelled,
    /// GVfs has no backend for this kind of server: its package isn't installed.
    Unsupported,
    /// GVfs itself isn't installed.
    NoGvfs,
    NotFound,
    Unreachable,
    Refused,
    TimedOut,
    LoginFailed,
    /// It connected, but GVfs's folders aren't there to browse it through.
    NoFolder,
    Other(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "it was cancelled"),
            Self::Unsupported => write!(f, "GVfs can't connect to this kind of server here"),
            Self::NoGvfs => write!(f, "GVfs isn't installed"),
            Self::NotFound => write!(f, "there's no server by that name"),
            Self::Unreachable => write!(f, "the server can't be reached"),
            Self::Refused => write!(f, "the server refused the connection"),
            Self::TimedOut => write!(f, "the server didn't answer in time"),
            Self::LoginFailed => write!(f, "the login wasn't accepted"),
            Self::NoFolder => write!(
                f,
                "GVfs's folders aren't available (gvfsd-fuse isn't running)"
            ),
            Self::Other(why) => write!(f, "{why}"),
        }
    }
}

fn connect_error(e: zbus::Error) -> ConnectError {
    if let Some((code, message)) = gio_code(&e) {
        return match code {
            // G_IO_ERROR_FAILED_HANDLED: a question was cancelled, and that's been said. And
            // G_IO_ERROR_CANCELLED.
            19 | 30 => ConnectError::Cancelled,
            // G_IO_ERROR_NOT_MOUNTED, from MountLocation: "Location is not mountable", as GVfs
            // has no backend for the kind of server.
            16 => ConnectError::Unsupported,
            // HOST_NOT_FOUND
            28 => ConnectError::NotFound,
            // HOST_UNREACHABLE, NETWORK_UNREACHABLE
            37 | 38 => ConnectError::Unreachable,
            // CONNECTION_REFUSED
            39 => ConnectError::Refused,
            // TIMED_OUT
            24 => ConnectError::TimedOut,
            // PERMISSION_DENIED
            14 => ConnectError::LoginFailed,
            _ if !message.is_empty() => ConnectError::Other(message),
            _ => ConnectError::Other(format!("GVfs's error {code}")),
        };
    }
    match &e {
        zbus::Error::FDO(f)
            if matches!(
                **f,
                zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_)
            ) =>
        {
            ConnectError::NoGvfs
        }
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            ConnectError::TimedOut
        }
        zbus::Error::FDO(f)
            if matches!(
                **f,
                zbus::fdo::Error::NoReply(_)
                    | zbus::fdo::Error::Timeout(_)
                    | zbus::fdo::Error::TimedOut(_)
            ) =>
        {
            ConnectError::TimedOut
        }
        zbus::Error::MethodError(_, Some(m), _) if !m.is_empty() => ConnectError::Other(m.clone()),
        _ => ConnectError::Other(e.to_string()),
    }
}

/// A byte string as GVfs sends one: with a zero byte on the end.
fn bytestring(b: &[u8]) -> Vec<u8> {
    let mut v = b.to_vec();
    v.push(0);
    v
}

/// A mount spec as GVfs takes one over the bus: the path, then each key with its value as a
/// byte string.
type Spec = (Vec<u8>, HashMap<String, OwnedVariant>);

fn spec_of(spec: &[(String, String)], path: &[u8]) -> Spec {
    let items = spec
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                OwnedVariant::try_from(Variant::from(bytestring(v.as_bytes())))
                    .expect("a byte string is a value"),
            )
        })
        .collect();
    (bytestring(path), items)
}

/// The spec's keys and values, as the mount tracker sends them.
fn items_of(items: &HashMap<String, OwnedVariant>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = items
        .iter()
        .filter_map(|(k, v)| {
            let Variant::Array(a) = &**v else { return None };
            let b: Vec<u8> = a
                .iter()
                .map(|v| {
                    if let Variant::U8(b) = v {
                        Some(*b)
                    } else {
                        None
                    }
                })
                .collect::<Option<_>>()?;
            Some((k.clone(), String::from_utf8(trimmed(b)).ok()?))
        })
        .collect();
    out.sort();
    out
}

/// The folder a mount's info says to browse `path` on the server in: where it is in the mount's
/// folder, the mount being of the server's prefix and below. A path outside it, or one that
/// climbs, is the mount's folder itself. An address with no path, or only `/`, opens where the
/// sidebar opens the share: its default location, like an SFTP account's home.
fn folder_in(info: Info, path: &[u8]) -> Result<PathBuf, ConnectError> {
    let (_, _, _, _, _, _, _, _, _, fuse, (prefix, _), default) = info;
    let fuse = trimmed(fuse);
    if fuse.is_empty() {
        return Err(ConnectError::NoFolder);
    }
    let path = if path.iter().all(|&b| b == b'/') {
        default
    } else {
        path.to_vec()
    };
    Ok(start_in(
        &PathBuf::from(OsString::from_vec(fuse)),
        prefix,
        path,
    ))
}

/// The folder to browse `path` on an already connected server in, if it's connected: GVfs's
/// own lookup, which matches the spec exactly.
pub fn lookup(
    bus: &Bus,
    spec: &[(String, String)],
    path: &[u8],
) -> Result<Option<PathBuf>, ConnectError> {
    let r: zbus::Result<(Info,)> = bus.call(
        SERVICE,
        TRACKER_PATH,
        TRACKER,
        "LookupMount",
        &(spec_of(spec, path),),
    );
    match r {
        Ok((info,)) => folder_in(info, path).map(Some),
        // G_IO_ERROR_NOT_MOUNTED
        Err(e) if gio_code(&e).is_some_and(|(c, _)| c == 16) => Ok(None),
        // G_IO_ERROR_NOT_SUPPORTED: "The specified location is not supported", as GVfs has no
        // backend for the kind of server. Only here: from a backend it means something else.
        Err(e) if gio_code(&e).is_some_and(|(c, _)| c == 15) => Err(ConnectError::Unsupported),
        Err(e) => Err(connect_error(e)),
    }
}

/// Whether a connected mount is the one asked for, though the backend has added keys to its
/// spec, as an SMB backend adds the user and domain someone logged in with. A user or domain
/// asked for has to match.
fn loosely(mount: &[(String, String)], spec: &[(String, String)]) -> bool {
    let added = |k: &str| matches!(k, "user" | "domain") && !spec.iter().any(|(key, _)| key == k);
    spec.iter().all(|kv| mount.contains(kv))
        && mount.iter().all(|kv| added(&kv.0) || spec.contains(kv))
}

/// Like `lookup`, for a mount whose spec the backend changed as it connected.
pub fn find(
    bus: &Bus,
    spec: &[(String, String)],
    path: &[u8],
) -> Result<Option<PathBuf>, ConnectError> {
    let (infos,): (Vec<Info>,) = bus
        .call(SERVICE, TRACKER_PATH, TRACKER, "ListMounts2", &(false,))
        .map_err(connect_error)?;
    let found = infos.into_iter().find(|i| {
        let (prefix, items) = &i.10;
        let p = trimmed(prefix.clone());
        let under = p.is_empty()
            || p == b"/"
            || path.starts_with(&p) && matches!(path.get(p.len()), None | Some(b'/'));
        under && loosely(&items_of(items), spec)
    });
    found.map(|i| folder_in(i, path)).transpose()
}

/// Asks GVfs to connect to a server. It asks its questions, a password or whether to trust a
/// server's key, of the `org.gtk.vfs.MountOperation` object at `asker` on the bus connection
/// named `asker_name`, and waits for the answers, so `bus` should have a long time limit.
/// Already connected counts as done.
pub fn mount(
    bus: &Bus,
    spec: &[(String, String)],
    path: &[u8],
    asker_name: &str,
    asker: &str,
) -> Result<(), ConnectError> {
    let source = (
        asker_name.to_string(),
        OwnedObjectPath::try_from(asker).map_err(|e| ConnectError::Other(e.to_string()))?,
    );
    let r: zbus::Result<()> = bus.call(
        SERVICE,
        TRACKER_PATH,
        TRACKER,
        "MountLocation",
        &(spec_of(spec, path), source),
    );
    match r {
        // G_IO_ERROR_ALREADY_MOUNTED
        Err(e) if gio_code(&e).is_some_and(|(c, _)| c == 17) => Ok(()),
        r => r.map_err(connect_error),
    }
}

/// Waits, up to `limit`, until a share's folder can be read. GVfs's folders answer with I/O
/// errors for a moment when a share is connected again soon after it was disconnected, as GVfs
/// still has the old connection's folder. Anything else is left for the window to say.
pub fn settle(folder: &Path, limit: std::time::Duration) {
    let until = std::time::Instant::now() + limit;
    loop {
        let r = std::fs::read_dir(folder).and_then(|mut d| d.next().transpose().map(|_| ()));
        match r {
            Err(e) if e.raw_os_error() == Some(libc::EIO) && std::time::Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(100))
            }
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, kind: &str, visible: bool, fuse: &[u8]) -> Info {
        info_at(name, kind, visible, fuse, b"/\0", b"")
    }

    fn info_at(
        name: &str,
        kind: &str,
        visible: bool,
        fuse: &[u8],
        prefix: &[u8],
        default: &[u8],
    ) -> Info {
        info_with(name, kind, &[], visible, fuse, prefix, default)
    }

    fn info_with(
        name: &str,
        kind: &str,
        spec: &[(&str, &str)],
        visible: bool,
        fuse: &[u8],
        prefix: &[u8],
        default: &[u8],
    ) -> Info {
        let bytes = |v: &str| {
            OwnedVariant::try_from(Variant::from([v.as_bytes(), b"\0"].concat())).unwrap()
        };
        let mut items = HashMap::from([("type".to_string(), bytes(kind))]);
        items.extend(spec.iter().map(|(k, v)| (k.to_string(), bytes(v))));
        (
            ":1.7".into(),
            OwnedObjectPath::try_from("/org/gtk/vfs/mount/1").unwrap(),
            name.into(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            visible,
            fuse.to_vec(),
            (prefix.to_vec(), items),
            default.to_vec(),
        )
    }

    #[test]
    fn only_visible_network_shares_with_a_folder_count() {
        let s = shares_of(vec![
            info("Trash", "trash", true, b"/run/user/1/gvfs/trash:\0"),
            info(
                "photos on nas",
                "smb-share",
                true,
                b"/run/user/1/gvfs/smb-share:server=nas,share=photos\0",
            ),
            info("hidden", "sftp", false, b"/run/user/1/gvfs/sftp:host=h\0"),
            info("no folder", "sftp", true, b""),
            info("Pixel 9", "mtp", true, b"/run/user/1/gvfs/mtp:host=Pixel\0"),
            info("Admin", "admin", true, b"/run/user/1/gvfs/admin:\0"),
            info(
                "example.org",
                "sftp",
                true,
                b"/run/user/1/gvfs/sftp:host=example.org",
            ),
        ]);
        let names: Vec<&str> = s.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["example.org", "photos on nas"],
            "sorted by name, whatever order they connected in"
        );
        assert_eq!(
            s[1].path,
            PathBuf::from("/run/user/1/gvfs/smb-share:server=nas,share=photos"),
            "without the zero byte"
        );
        assert_eq!(
            (
                s[1].kind.as_str(),
                s[1].backend.as_str(),
                s[1].object.as_str()
            ),
            ("smb-share", ":1.7", "/org/gtk/vfs/mount/1")
        );
    }

    #[test]
    fn the_sidebar_calls_a_share_by_its_short_name() {
        let share = |name: &str, kind: &str, spec: &[(&str, &str)], fuse: &str| {
            info_with(
                name,
                kind,
                spec,
                true,
                format!("/run/user/1/gvfs/{fuse}\0").as_bytes(),
                b"/\0",
                b"",
            )
        };
        let s = shares_of(vec![
            share(
                "files on 192.168.1.76",
                "smb-share",
                &[
                    ("server", "192.168.1.76"),
                    ("share", "files"),
                    ("user", "mike"),
                ],
                "smb-share:server=192.168.1.76,share=files,user=mike",
            ),
            share(
                "mike on 192.168.1.76",
                "sftp",
                &[("host", "192.168.1.76"), ("user", "mike")],
                "sftp:host=192.168.1.76,user=mike",
            ),
            share(
                "Google Drive",
                "google-drive",
                &[("host", "gmail.com"), ("user", "mike")],
                "google-drive:host=gmail.com,user=mike",
            ),
        ]);
        let labels: Vec<(&str, &str)> = s
            .iter()
            .map(|s| (s.label.as_str(), s.name.as_str()))
            .collect();
        assert_eq!(
            labels,
            [
                ("192.168.1.76", "mike on 192.168.1.76"),
                ("files", "files on 192.168.1.76"),
                ("Google Drive", "Google Drive")
            ],
            "sorted by what the sidebar shows"
        );
        let s = shares_of(vec![
            share(
                "mike on nas",
                "sftp",
                &[("host", "nas"), ("user", "mike")],
                "sftp:host=nas,user=mike",
            ),
            share(
                "root on nas",
                "sftp",
                &[("host", "nas"), ("user", "root")],
                "sftp:host=nas,user=root",
            ),
            share(
                "photos on nas",
                "smb-share",
                &[("server", "nas"), ("share", "photos")],
                "smb-share:server=nas,share=photos",
            ),
        ]);
        let labels: Vec<&str> = s.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            labels,
            ["mike on nas", "photos", "root on nas"],
            "one server as two users keeps GVfs's names"
        );
    }

    #[test]
    fn a_share_opens_at_its_default_location() {
        let at = |prefix: &[u8], default: &[u8]| {
            shares_of(vec![info_at(
                "nas",
                "sftp",
                true,
                b"/run/user/1/gvfs/sftp:host=nas\0",
                prefix,
                default,
            )])[0]
                .start
                .clone()
        };
        let root = PathBuf::from("/run/user/1/gvfs/sftp:host=nas");
        assert_eq!(
            at(b"/\0", b"/home/mike\0"),
            root.join("home/mike"),
            "an SFTP account's home, as GVfs gives it"
        );
        assert_eq!(
            at(b"/", b"/home/mike"),
            root.join("home/mike"),
            "without zero bytes too"
        );
        assert_eq!(at(b"/\0", b""), root, "none given");
        assert_eq!(at(b"/\0", b"/\0"), root);
        assert_eq!(
            at(b"/\0", b"/\0").as_os_str(),
            root.as_os_str(),
            "without a slash on the end"
        );
        assert_eq!(
            at(b"/photos\0", b"/photos/2026\0"),
            root.join("2026"),
            "under a mount's prefix"
        );
        assert_eq!(at(b"/photos\0", b"/elsewhere\0"), root, "outside it");
        assert_eq!(
            at(b"/photos\0", b"/photos-old/2020\0"),
            root,
            "a name that only starts the same"
        );
        assert_eq!(
            at(b"/\0", b"/a/../../etc\0"),
            root,
            "nothing that climbs out"
        );
    }

    #[test]
    fn a_spec_goes_to_gvfs_as_byte_strings_and_comes_back() {
        let spec = vec![
            ("host".to_string(), "nas".to_string()),
            ("type".to_string(), "sftp".to_string()),
        ];
        let (path, items) = spec_of(&spec, b"/srv");
        assert_eq!(
            path, b"/srv\0",
            "with the zero byte GVfs's byte strings have"
        );
        let Variant::Array(a) = &*items["host"] else {
            panic!("not an array")
        };
        assert_eq!(a.element_signature().to_string(), "y");
        assert_eq!(items_of(&items), spec);
    }

    #[test]
    fn a_connected_server_is_browsed_at_the_path_asked_for() {
        let at = |prefix: &[u8], fuse: &[u8], path: &[u8]| {
            folder_in(info_at("nas", "sftp", true, fuse, prefix, b"/\0"), path)
        };
        let root = PathBuf::from("/run/user/1/gvfs/sftp:host=nas");
        assert_eq!(
            at(b"/\0", b"/run/user/1/gvfs/sftp:host=nas\0", b"/srv/photos"),
            Ok(root.join("srv/photos"))
        );
        assert_eq!(
            at(b"/\0", b"/run/user/1/gvfs/sftp:host=nas\0", b"/"),
            Ok(root.clone())
        );
        assert_eq!(
            at(
                b"/photos\0",
                b"/run/user/1/gvfs/sftp:host=nas\0",
                b"/photos/2026"
            ),
            Ok(root.join("2026")),
            "under the mount's prefix"
        );
        assert_eq!(
            at(b"/\0", b"", b"/srv"),
            Err(ConnectError::NoFolder),
            "no FUSE folder to browse"
        );
    }

    #[test]
    fn a_server_with_no_path_opens_at_its_default_location() {
        let at = |default: &[u8], path: &[u8]| {
            folder_in(
                info_at(
                    "nas",
                    "sftp",
                    true,
                    b"/run/user/1/gvfs/sftp:host=nas\0",
                    b"/\0",
                    default,
                ),
                path,
            )
        };
        let root = PathBuf::from("/run/user/1/gvfs/sftp:host=nas");
        assert_eq!(
            at(b"/home/mike\0", b""),
            Ok(root.join("home/mike")),
            "sftp://mike@nas opens the account's home"
        );
        assert_eq!(
            at(b"/home/mike\0", b"/"),
            Ok(root.join("home/mike")),
            "and so does sftp://mike@nas/"
        );
        assert_eq!(
            at(b"/home/mike\0", b"/srv"),
            Ok(root.join("srv")),
            "a path asked for wins"
        );
        assert_eq!(at(b"\0", b""), Ok(root), "none given");
    }

    #[test]
    fn a_mount_whose_backend_added_the_user_still_counts() {
        let kv = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<Vec<_>>()
        };
        let asked = kv(&[
            ("server", "nas"),
            ("share", "photos"),
            ("type", "smb-share"),
        ]);
        assert!(loosely(
            &kv(&[
                ("domain", "WORK"),
                ("server", "nas"),
                ("share", "photos"),
                ("type", "smb-share"),
                ("user", "bob")
            ]),
            &asked
        ));
        assert!(
            !loosely(
                &kv(&[("server", "nas"), ("share", "music"), ("type", "smb-share")]),
                &asked
            ),
            "another share"
        );
        assert!(
            !loosely(
                &kv(&[
                    ("port", "1445"),
                    ("server", "nas"),
                    ("share", "photos"),
                    ("type", "smb-share")
                ]),
                &asked
            ),
            "another port"
        );
        let as_ann = kv(&[
            ("server", "nas"),
            ("share", "photos"),
            ("type", "smb-share"),
            ("user", "ann"),
        ]);
        assert!(
            !loosely(
                &kv(&[
                    ("server", "nas"),
                    ("share", "photos"),
                    ("type", "smb-share"),
                    ("user", "bob")
                ]),
                &as_ann
            ),
            "connected as someone else"
        );
        assert!(loosely(
            &kv(&[
                ("domain", "WORK"),
                ("server", "nas"),
                ("share", "photos"),
                ("type", "smb-share"),
                ("user", "ann")
            ]),
            &as_ann
        ));
    }

    #[test]
    fn connect_errors_say_what_happened() {
        let err = |code: u32, message: &str| {
            zbus::Error::MethodError(
                zbus::names::OwnedErrorName::try_from(format!(
                    "org.gtk.GDBus.UnmappedGError.Quark._g_2dio_2derror_2dquark.Code{code}"
                ))
                .unwrap(),
                Some(message.into()),
                zbus::message::Message::method_call("/", "x")
                    .build(&())
                    .unwrap(),
            )
        };
        assert_eq!(
            connect_error(err(30, "Password dialog cancelled")),
            ConnectError::Cancelled
        );
        assert_eq!(
            connect_error(err(19, "Operation was cancelled")),
            ConnectError::Cancelled
        );
        assert_eq!(
            connect_error(err(16, "Location is not mountable")),
            ConnectError::Unsupported
        );
        assert_eq!(
            connect_error(err(15, "Not supported by the server")),
            ConnectError::Other("Not supported by the server".into()),
            "from a backend, it's the backend's to say"
        );
        assert_eq!(connect_error(err(28, "x")), ConnectError::NotFound);
        assert_eq!(connect_error(err(39, "x")), ConnectError::Refused);
        assert_eq!(connect_error(err(14, "x")), ConnectError::LoginFailed);
        assert_eq!(
            connect_error(err(0, "Connection failed")),
            ConnectError::Other("Connection failed".into())
        );
        let fdo = |e: zbus::fdo::Error| zbus::Error::FDO(Box::new(e));
        assert_eq!(
            connect_error(fdo(zbus::fdo::Error::ServiceUnknown("x".into()))),
            ConnectError::NoGvfs
        );
        assert_eq!(
            connect_error(zbus::Error::InputOutput(std::sync::Arc::new(
                std::io::Error::from(std::io::ErrorKind::TimedOut)
            ))),
            ConnectError::TimedOut
        );
    }

    #[test]
    fn gio_errors_are_told_apart_by_code() {
        let err = |name: &str| {
            zbus::Error::MethodError(
                zbus::names::OwnedErrorName::try_from(name).unwrap(),
                Some("words".into()),
                zbus::message::Message::method_call("/", "x")
                    .build(&())
                    .unwrap(),
            )
        };
        assert_eq!(
            share_error(err(
                "org.gtk.GDBus.UnmappedGError.Quark._g_2dio_2derror_2dquark.Code26"
            )),
            ShareError::Busy
        );
        assert_eq!(
            share_error(err(
                "org.gtk.GDBus.UnmappedGError.Quark._g_2dio_2derror_2dquark.Code16"
            )),
            ShareError::Gone
        );
        let fdo = |e: zbus::fdo::Error| zbus::Error::FDO(Box::new(e));
        assert_eq!(
            share_error(fdo(zbus::fdo::Error::ServiceUnknown("x".into()))),
            ShareError::Gone
        );
        assert_eq!(
            share_error(fdo(zbus::fdo::Error::UnknownMethod("x".into()))),
            ShareError::Gone,
            "what a backend says once its share is gone"
        );
        let io = |k: std::io::ErrorKind| {
            zbus::Error::InputOutput(std::sync::Arc::new(std::io::Error::from(k)))
        };
        assert_eq!(
            share_error(io(std::io::ErrorKind::TimedOut)),
            ShareError::NoAnswer,
            "a backend stuck on a server that's gone"
        );
        assert_eq!(
            share_error(io(std::io::ErrorKind::ConnectionReset)),
            ShareError::NoService
        );
        assert_eq!(
            share_error(fdo(zbus::fdo::Error::NoReply("x".into()))),
            ShareError::NoAnswer,
            "the bus giving up first"
        );
        assert_eq!(
            share_error(fdo(zbus::fdo::Error::AccessDenied("no".into()))),
            ShareError::Other("org.freedesktop.DBus.Error.AccessDenied: no".into())
        );
        assert_eq!(
            share_error(err(
                "org.gtk.GDBus.UnmappedGError.Quark._g_2dio_2derror_2dquark.Code0"
            )),
            ShareError::Other("words".into())
        );
    }
}
