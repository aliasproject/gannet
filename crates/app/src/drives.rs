//! The sidebar's drives, from udisks2 (see `gannet_core::disks`). One thread follows udisks2's
//! signals and sends the window the volumes again after each burst of changes, so nothing runs
//! while nothing changes. Mounting, unlocking, unmounting, ejecting and formatting each get a
//! thread of their own, as polkit may keep one waiting on a person.

use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::Duration;

use gannet_core::bus::{Bus, zbus};
use std::sync::atomic::Ordering;

use gannet_core::disks::{self, DiskError, FormatStep, FormatTarget, FsKind, Udisks, Volume};
use gannet_core::ops::Job;

use crate::app::{Hub, Msg};

/// A change usually comes as several signals at once, and one look at the end covers them.
const SETTLE: Duration = Duration::from_millis(100);
const CONNECT_LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, PartialEq)]
pub enum Doing {
    Mount,
    Unlock(String),
    Unmount,
    Eject,
}

/// Never with the passphrase, so a log or a panic can't show it.
impl std::fmt::Debug for Doing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Doing::Mount => "Mount",
            Doing::Unlock(_) => "Unlock(…)",
            Doing::Unmount => "Unmount",
            Doing::Eject => "Eject",
        })
    }
}

impl Doing {
    /// For "Couldn't … “PHOTOS”".
    pub fn verb(&self) -> &'static str {
        match self {
            Doing::Mount => "open",
            Doing::Unlock(_) => "unlock",
            Doing::Unmount => "unmount",
            Doing::Eject => "eject",
        }
    }
}

/// udisks2 on its own connection. In a bench build, the end-to-end checks can point it at a
/// /sys of their own (`GANNET_SYSFS`), as their stand-in udisks2's devices aren't in the real one.
fn connect(address: &str) -> Result<Udisks, DiskError> {
    Udisks::connect(address).map(seams)
}

fn seams(u: Udisks) -> Udisks {
    #[cfg(feature = "bench")]
    if let Some(sys) = std::env::var_os("GANNET_SYSFS") {
        return u.with_sysfs(sys.into());
    }
    u
}

/// Follows udisks2 on the system bus at `address`, sending `Msg::Volumes` with what's there now,
/// and again whenever it changes. Without a system bus it gives up quietly. Without udisks2, its
/// drives leave the sidebar, though anything mounted still shows as a mount.
pub fn watch(hub: Hub, address: String) {
    let _ = std::thread::Builder::new()
        .name("gannet-drives".into())
        .spawn(move || {
            let Ok(bus) = Bus::connect_with_limit(&address, CONNECT_LIMIT) else {
                return;
            };
            let (tx, rx) = channel();
            let Ok(rule) = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(disks::SERVICE)
                .build()
            else {
                return;
            };
            // udisks2 starting late, or again, says nothing itself: the bus says its name changed hands.
            let Ok(started) = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.freedesktop.DBus")
                .member("NameOwnerChanged")
                .arg(0, disks::SERVICE)
                .build()
            else {
                return;
            };
            let tx2 = tx.clone();
            let Ok(_following) = bus.follow(rule, move |_| tx.send(()).is_ok()) else {
                return;
            };
            let Ok(_starting) = bus.follow(started, move |_| tx2.send(()).is_ok()) else {
                return;
            };
            let udisks = seams(Udisks::new(bus));
            let mut sent: Option<Vec<disks::Volume>> = None;
            loop {
                match udisks.snapshot() {
                    // Most of what udisks2 says doesn't change what the sidebar shows.
                    Ok(snapshot) => {
                        let volumes = snapshot.volumes();
                        if sent.as_ref() != Some(&volumes) {
                            sent = Some(volumes.clone());
                            hub.send(Msg::Volumes(volumes));
                        }
                    }
                    // With udisks2 gone, so are its drives, until it's back.
                    Err(disks::DiskError::NoService) => {
                        if sent.as_ref().is_none_or(|v| !v.is_empty()) {
                            sent = Some(Vec::new());
                            hub.send(Msg::NoUdisks);
                        }
                    }
                    Err(_) => {}
                }
                if rx.recv().is_err() {
                    return;
                }
                while rx.recv_timeout(SETTLE).is_ok() {}
            }
        });
}

/// Does `doing` to `volume`, then sends `Msg::DiskDone`, with where it's mounted for a mount or
/// an unlock.
pub fn act(hub: Hub, address: String, volume: Volume, doing: Doing) {
    let _ = std::thread::Builder::new()
        .name("gannet-drive".into())
        .spawn(move || {
            let result =
                connect(&address).and_then(|udisks| -> Result<Option<PathBuf>, DiskError> {
                    match &doing {
                        Doing::Mount => udisks.mount(&volume).map(Some),
                        Doing::Unlock(passphrase) => udisks.unlock(&volume, passphrase).map(Some),
                        Doing::Unmount => udisks.unmount(&volume).map(|()| None),
                        Doing::Eject => udisks.eject(&volume).map(|()| None),
                    }
                });
            // The passphrase isn't kept: only what was done goes back.
            let doing = if let Doing::Unlock(_) = doing {
                Doing::Unlock(String::new())
            } else {
                doing
            };
            hub.send(Msg::DiskDone {
                volume,
                doing,
                result,
            });
        });
}

/// Looks at the volume's drive to format it: whether it can be, what's on it, and which formats
/// can be made. Sends `Msg::FormatLooked`.
pub fn look_to_format(hub: Hub, address: String, volume: Volume) {
    let _ = std::thread::Builder::new()
        .name("gannet-drive".into())
        .spawn(move || {
            let result = connect(&address).and_then(|udisks| udisks.look_to_format(&volume));
            hub.send(Msg::FormatLooked { volume, result });
        });
}

/// Says a format is over even if its thread never ran or panicked, so the drive isn't left
/// marked busy. It may have got as far as erasing, so that's what's said.
struct FormatDoneGuard {
    hub: Hub,
    job: u64,
    target: Option<FormatTarget>,
    kind: FsKind,
}

impl FormatDoneGuard {
    fn done(mut self, result: Result<Option<PathBuf>, disks::FormatFailed>) {
        if let Some(target) = self.target.take() {
            self.hub.send(Msg::FormatDone {
                job: self.job,
                target,
                kind: self.kind,
                result,
            });
        }
    }
}

impl Drop for FormatDoneGuard {
    fn drop(&mut self) {
        if let Some(target) = self.target.take() {
            let error = DiskError::Other("formatting stopped unexpectedly".into());
            self.hub.send(Msg::FormatDone {
                job: self.job,
                target,
                kind: self.kind,
                result: Err(disks::FormatFailed {
                    error,
                    left: disks::Left::MaybeErased,
                    left_unmounted: true,
                }),
            });
        }
    }
}

/// Formats the drive as `kind`, named `label`, keeping `job`'s progress as steps finished, of
/// four: each step's start means the ones before it are done, and the end, all four. A stop
/// asked for before the erasing begins stops it. Sends `Msg::FormatDone`, always.
pub fn format(
    hub: Hub,
    address: String,
    target: FormatTarget,
    kind: FsKind,
    label: String,
    job: Job,
) {
    let guard = FormatDoneGuard {
        hub: hub.clone(),
        job: job.id,
        target: Some(target.clone()),
        kind,
    };
    let _ = std::thread::Builder::new()
        .name("gannet-format".into())
        .spawn(move || {
            let p = job.progress.clone();
            p.total_items.store(4, Ordering::Relaxed);
            let mut step = |s: FormatStep| {
                p.done_items.store(s as u64, Ordering::Relaxed);
                hub.send(Msg::Op(gannet_core::ops::Event::Progress(job.id)));
                !(job.is_cancelled() && s <= FormatStep::Erasing)
            };
            let result = match connect(&address) {
                Ok(udisks) => udisks.format(&target, kind, &label, &mut step),
                Err(error) => Err(disks::FormatFailed::before_erasing(error)),
            };
            if result.is_ok() {
                p.done_items.store(4, Ordering::Relaxed);
            }
            guard.done(result);
        });
}
