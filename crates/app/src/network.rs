//! Connecting to servers and disconnecting network shares (see `gannet_core::gvfs`). Which
//! shares there are is followed with the session bus's other watches, in `session`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gannet_core::bus::Bus;
use gannet_core::gvfs::{self, ConnectError, Share, ShareError};
use gannet_core::servers::{self, Address};

use crate::app::{Hub, Msg};
use crate::portal::{Handing, hand_over, wait_for};

/// Disconnects `share` on a thread of its own, as a backend can take a while to close its
/// connection, then sends `Msg::ShareDone`.
pub fn disconnect(hub: Hub, address: String, share: Share) {
    let _ = std::thread::Builder::new()
        .name("gannet-share".into())
        .spawn(move || {
            let result = Bus::connect(&address)
                .map_err(|_| ShareError::NoService)
                .and_then(|bus| gvfs::disconnect(&bus, &share));
            hub.send(Msg::ShareDone { share, result });
        });
}

/// How long GVfs gives anyone to answer one of its questions, and so how long a connection can
/// wait on one: half an hour, as GVfs's own clients wait.
const ANSWER_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How long a share's folder can answer with I/O errors after connecting before that's taken
/// as how it is. GVfs takes about a second and a half after a quick reconnect.
const SETTLE_LIMIT: Duration = Duration::from_secs(4);

/// What GVfs asks while it connects.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    /// A password, or a key's passphrase. `flags` are GIO's GAskPasswordFlags: which of a user
    /// name, domain and password it needs, and whether it can save the password or log in as a
    /// guest.
    Password {
        message: String,
        user: String,
        domain: String,
        flags: u32,
    },
    /// A question with a choice of answers, like whether to trust a server whose key isn't known.
    Question {
        message: String,
        choices: Vec<String>,
    },
}

/// An answer to one of GVfs's questions.
#[derive(Clone, PartialEq)]
pub enum Reply {
    Login {
        user: String,
        domain: String,
        password: String,
        save: bool,
    },
    Guest,
    Choice(u32),
    /// Cancelled.
    Abort,
}

impl std::fmt::Debug for Reply {
    // A password never shows in a log or a failed test.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Login {
                user, domain, save, ..
            } => write!(
                f,
                "Login {{ user: {user:?}, domain: {domain:?}, password: …, save: {save} }}"
            ),
            Self::Guest => write!(f, "Guest"),
            Self::Choice(i) => write!(f, "Choice({i})"),
            Self::Abort => write!(f, "Abort"),
        }
    }
}

/// Hands an answer back to GVfs. Dropping it unanswered cancels the question.
pub struct Replier(Handing<Reply>);

impl Replier {
    pub fn send(self, r: Reply) {
        self.0.send(r);
    }

    /// A replier, and a way to see what it answered, for tests.
    #[cfg(test)]
    pub fn for_test() -> (Self, std::sync::Arc<crate::portal::Slot<Reply>>) {
        let (h, slot) = hand_over();
        (Self(h), slot)
    }
}

/// One of GVfs's questions, sent to the window for connection number `connect`.
pub struct Asked {
    pub connect: u64,
    pub ask: Ask,
    pub reply: Replier,
}

/// GIO's GAskPasswordFlags.
pub const NEED_PASSWORD: u32 = 1;
pub const NEED_USERNAME: u32 = 2;
pub const NEED_DOMAIN: u32 = 4;
pub const SAVING_SUPPORTED: u32 = 8;
pub const ANONYMOUS_SUPPORTED: u32 = 16;

/// What GVfs's backends call with their questions while connecting: the window answers them.
struct Asker {
    hub: Hub,
    connect: u64,
}

impl Asker {
    async fn ask(&self, ask: Ask) -> Reply {
        let (reply, slot) = hand_over();
        self.hub.send(Msg::ServerAsks(Asked {
            connect: self.connect,
            ask,
            reply: Replier(reply),
        }));
        // A window that's gone drops the question, which cancels it.
        wait_for(slot).await.unwrap_or(Reply::Abort)
    }
}

#[zbus::interface(name = "org.gtk.vfs.MountOperation")]
impl Asker {
    /// Answers: handled, aborted, password, user name, domain, anonymous, and how to save the
    /// password (GPasswordSave: never, or permanently, in the keyring).
    async fn ask_password(
        &self,
        message: String,
        default_user: String,
        default_domain: String,
        flags: u32,
    ) -> (bool, bool, String, String, String, bool, u32) {
        match self
            .ask(Ask::Password {
                message,
                user: default_user,
                domain: default_domain,
                flags,
            })
            .await
        {
            Reply::Login {
                user,
                domain,
                password,
                save,
            } => (
                true,
                false,
                password,
                user,
                domain,
                false,
                if save { 2 } else { 0 },
            ),
            Reply::Guest => (
                true,
                false,
                String::new(),
                String::new(),
                String::new(),
                true,
                0,
            ),
            Reply::Choice(_) | Reply::Abort => (
                true,
                true,
                String::new(),
                String::new(),
                String::new(),
                false,
                0,
            ),
        }
    }

    async fn ask_question(&self, message: String, choices: Vec<String>) -> (bool, bool, u32) {
        match self.ask(Ask::Question { message, choices }).await {
            Reply::Choice(i) => (true, false, i),
            _ => (true, true, 0),
        }
    }

    /// Only asked when disconnecting, which this doesn't do.
    fn show_processes(
        &self,
        _message: String,
        _choices: Vec<String>,
        _processes: Vec<i32>,
    ) -> (bool, bool, u32) {
        (false, true, 0)
    }

    fn show_unmount_progress(&self, _message: String, _time_left: i64, _bytes_left: i64) {}

    /// GVfs gave up waiting for an answer, as when the server hung up meanwhile.
    fn aborted(&self) {
        self.hub.send(Msg::ServerAskGone {
            connect: self.connect,
        });
    }
}

/// Where a connection went: the folder to show, and the file in it to put the cursor on when
/// the address was a file's.
pub type Arrived = (PathBuf, Option<Vec<u8>>);

static NEXT_ASKER: AtomicU64 = AtomicU64::new(1);

/// Connects to `address` on a thread of its own, answering GVfs's questions through the window,
/// then sends `Msg::Connected`. A server connected to is put first in the recent servers kept in
/// `recent`.
pub fn connect(
    hub: Hub,
    bus_address: String,
    connect: u64,
    address: Address,
    recent: Option<PathBuf>,
) {
    let _ = std::thread::Builder::new()
        .name("gannet-connect".into())
        .spawn(move || {
            let result = arrive(&hub, &bus_address, connect, &address);
            if result.is_ok()
                && let Some(file) = &recent
            {
                let _ = servers::remember(file, &address);
            }
            hub.send(Msg::Connected {
                connect,
                address,
                result,
            });
        });
}

fn arrive(
    hub: &Hub,
    bus_address: &str,
    connect: u64,
    address: &Address,
) -> Result<Arrived, ConnectError> {
    let bus = Bus::connect_with_limits(bus_address, gannet_core::bus::TIME_LIMIT, ANSWER_LIMIT)
        .map_err(|_| ConnectError::Other("there's no session bus".into()))?;
    let (spec, path) = (&address.spec, &address.path);
    // Connected already, maybe by another app, and maybe with the user it logged in as added
    // to its spec, which GVfs's own lookup doesn't match.
    let connected = match gvfs::lookup(&bus, spec, path)? {
        Some(f) => Some(f),
        None => gvfs::find(&bus, spec, path)?,
    };
    let folder = match connected {
        Some(f) => f,
        None => {
            let asker = format!(
                "/com/aliasproject/Gannet/MountOperation/{}",
                NEXT_ASKER.fetch_add(1, Ordering::Relaxed)
            );
            bus.serve(
                &asker,
                Asker {
                    hub: hub.clone(),
                    connect,
                },
            )
            .map_err(|e| ConnectError::Other(e.to_string()))?;
            let name = bus
                .connection()
                .unique_name()
                .map(|n| n.to_string())
                .unwrap_or_default();
            let mounted = gvfs::mount(&bus, spec, path, &name, &asker);
            mounted?;
            match gvfs::lookup(&bus, spec, path)? {
                Some(f) => f,
                None => gvfs::find(&bus, spec, path)?.ok_or_else(|| {
                    ConnectError::Other("GVfs connected, but didn't say where".into())
                })?,
            }
        }
    };
    gvfs::settle(&folder, SETTLE_LIMIT);
    // An address can name a file: its folder is shown, with the file under the cursor.
    match std::fs::metadata(&folder) {
        Ok(m) if !m.is_dir() => match (folder.parent(), folder.file_name()) {
            (Some(dir), Some(name)) => Ok((
                dir.to_path_buf(),
                Some(std::os::unix::ffi::OsStrExt::as_bytes(name).to_vec()),
            )),
            _ => Ok((folder, None)),
        },
        _ => Ok((folder, None)),
    }
}
