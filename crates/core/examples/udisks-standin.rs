//! A stand-in for udisks2, for the checks: fake drives on a private bus, which "mount" onto
//! folders under a scratch root rather than mounting anything. It reads commands on stdin, one a
//! line, and answers each with `ok` or `error ...`:
//!
//!   drive NAME ID         a removable USB drive, which can be powered off, with a partition
//!                         table on its whole disk (the block NAME)
//!   internal NAME ID      a drive that's neither removable nor on USB
//!   model DRIVE VENDOR MODEL   what udisks2 says made it and what it's called
//!   fs NAME DRIVE LABEL   a filesystem in a partition on it, mounting at ROOT/LABEL
//!   luks NAME DRIVE PASSPHRASE LABEL   an encrypted partition holding a filesystem called LABEL
//!   unplug DRIVE          the drive and everything on it go
//!   busy NAME             unmounting NAME says it's busy until `idle NAME`
//!   idle NAME
//!   mount NAME            mounted by someone else
//!   at NAME PATH          said to be mounted at PATH, which isn't touched
//!   system NAME           udisks2 marks the block as the system's (HintSystem)
//!   lacks TYPE UTILITY    Manager.CanFormat says TYPE needs UTILITY, which isn't installed
//!   refuse                the next Format is refused, as when polkit's prompt is dismissed
//!   slow NAME MS          unmounting NAME takes MS milliseconds, during which other commands
//!                         are taken
//!   swap DRIVE            another card or stick of the same make in its place: the time its
//!                         media went in changes
//!   uuid NAME UUID        the filesystem's UUID (each block's device is /dev/NAME)
//!   loop NAME FILE        a loop device made from FILE
//!   container NAME DRIVE  an MBR extended partition on it, holding the logical ones
//!   version V             what Manager.Version says (2.12.0 to start with)
//!   fail MESSAGE...       the next Format fails with MESSAGE, as udisks2's own errors do, or
//!                         with udisks2's DeviceBusy for `fail busy`
//!   hang MS               the next Format takes MS milliseconds, then fails
//!   size DRIVE BYTES      the drive's size (16 GB to start with)
//!   nomkfs                the next CreatePartitionAndFormat makes the partition, then fails to
//!                         make its filesystem, as with mkfs missing
//!
//!   holder NAME HOLDER    a kernel device, like dm-0, built on NAME, as /sys says
//!
//! Each block's device number is made from its path. A /sys of the stand-in's own, at ROOT/.sys,
//! has `dev/block/MAJ:MIN/holders` for each block it serves, for the checks to point Gannet at.
//!   asked                 each Format and CreatePartitionAndFormat asked for, a line each
//!                         starting `asked `, before the `ok`
//!
//! As with the kernel, unmounting a filesystem is also refused while any process has a file,
//! folder or working directory open inside its folder.
//!
//! Formatting changes only this stand-in's own state: `Block.Format` on a whole disk drops its
//! partitions, and `PartitionTable.CreatePartitionAndFormat` adds one with the filesystem and
//! label asked for. Both are written down for `asked`. No device is ever opened.
//!
//! Usage: udisks-standin ADDRESS ROOT

use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gannet_core::bus::Bus;
use gannet_core::bus::zbus::{self, Connection, OwnedObjectPath, OwnedVariant, Variant, block_on};

const ROOT: &str = "/org/freedesktop/UDisks2";

#[derive(Clone, Default)]
struct DriveState {
    id: String,
    size: Option<u64>,
    media_detected: u64,
    vendor: String,
    model: String,
    removable: bool,
}

#[derive(Clone, Default)]
struct BlockState {
    drive: String,
    label: String,
    usage: String,
    id_type: String,
    backing: String,
    /// For a whole disk: it has a partition table.
    table: bool,
    /// For a partition: its disk's block.
    partition_of: Option<String>,
    system: bool,
    container: bool,
    uuid: String,
    loop_file: Option<String>,
    /// Unmounting takes this long.
    slow: Option<std::time::Duration>,
    /// `Some` for a filesystem: where it's mounted, if it is.
    mounted: Option<Option<PathBuf>>,
    /// `Some` for an encrypted volume: its passphrase, the label inside, and its contents' path.
    luks: Option<(String, String, Option<String>)>,
    busy: bool,
}

#[derive(Default)]
struct State {
    root: PathBuf,
    drives: BTreeMap<String, DriveState>,
    blocks: BTreeMap<String, BlockState>,
    /// Filesystem types CanFormat says can't be made, and the program each needs.
    lacks: HashMap<String, String>,
    refuse: bool,
    version: String,
    fail: Option<String>,
    hang: Option<std::time::Duration>,
    nomkfs: bool,
    /// The formatting calls made, as `asked` lists them.
    asked: Vec<String>,
}

type Shared = Arc<Mutex<State>>;

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.UDisks2.Error")]
enum UdError {
    #[zbus(error)]
    ZBus(zbus::Error),
    DeviceBusy(String),
    Failed(String),
    NotAuthorizedDismissed(String),
    AlreadyMounted(String),
    NotMounted(String),
}

/// Whether any process has something open inside `dir`, or is working in it, which would make
/// the kernel refuse to unmount it.
fn held_open(dir: &Path) -> bool {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return false;
    };
    let inside = |p: &Path| std::fs::read_link(p).is_ok_and(|t| t.starts_with(dir));
    procs
        .flatten()
        .filter(|p| {
            p.file_name()
                .to_str()
                .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        })
        .any(|p| {
            let p = p.path();
            inside(&p.join("cwd"))
                || std::fs::read_dir(p.join("fd"))
                    .is_ok_and(|fds| fds.flatten().any(|fd| inside(&fd.path())))
        })
}

/// A device number for a block, from its path: major 8, as SCSI disks have, and a minor from
/// the path's bytes.
fn devnum(at: &str) -> u64 {
    let minor = at
        .bytes()
        .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b.into()))
        % 1_000_000;
    rustix::fs::makedev(8, minor)
}

/// The block's holders folder in the stand-in's own /sys, made if it isn't there.
fn holders_dir(root: &Path, at: &str) -> PathBuf {
    let n = devnum(at);
    let dir = root.join(format!(
        ".sys/dev/block/{}:{}/holders",
        rustix::fs::major(n),
        rustix::fs::minor(n)
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn path(kind: &str, name: &str) -> String {
    format!("{ROOT}/{kind}/{name}")
}

fn object(p: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(p.to_string()).unwrap()
}

/// Tells anyone following that `iface` on `at` has changed, as udisks2 does.
async fn changed(conn: &Connection, at: &str, iface: &str) {
    let props: HashMap<&str, Variant> = HashMap::new();
    let _ = conn
        .emit_signal(
            None::<()>,
            at,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(
                format!("org.freedesktop.UDisks2.{iface}"),
                props,
                vec!["MountPoints"],
            ),
        )
        .await;
}

struct DriveIface {
    at: String,
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Drive")]
impl DriveIface {
    #[zbus(property)]
    fn id(&self) -> String {
        self.state
            .lock()
            .unwrap()
            .drives
            .get(&self.at)
            .map(|d| d.id.clone())
            .unwrap_or_default()
    }
    #[zbus(property)]
    fn size(&self) -> u64 {
        self.state
            .lock()
            .unwrap()
            .drives
            .get(&self.at)
            .and_then(|d| d.size)
            .unwrap_or(16_000_000_000)
    }
    #[zbus(property)]
    fn vendor(&self) -> String {
        self.state
            .lock()
            .unwrap()
            .drives
            .get(&self.at)
            .map(|d| d.vendor.clone())
            .unwrap_or_default()
    }
    #[zbus(property)]
    fn model(&self) -> String {
        self.state
            .lock()
            .unwrap()
            .drives
            .get(&self.at)
            .map(|d| d.model.clone())
            .unwrap_or_default()
    }
    #[zbus(property)]
    fn removable(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .drives
            .get(&self.at)
            .is_some_and(|d| d.removable)
    }
    #[zbus(property)]
    fn connection_bus(&self) -> String {
        if self.removable() {
            "usb".into()
        } else {
            String::new()
        }
    }
    #[zbus(property)]
    fn ejectable(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_power_off(&self) -> bool {
        self.removable()
    }
    #[zbus(property)]
    fn time_media_detected(&self) -> u64 {
        1_700_000_000_000_000
            + self
                .state
                .lock()
                .unwrap()
                .drives
                .get(&self.at)
                .map_or(0, |d| d.media_detected)
    }

    fn power_off(
        &self,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<(), UdError> {
        let (conn, state, at) = (conn.clone(), self.state.clone(), self.at.clone());
        // Out of the way of this call, which the object being taken away would hold up.
        std::thread::spawn(move || unplug(&conn, &state, &at));
        Ok(())
    }
}

struct BlockIface {
    at: String,
    state: Shared,
}

impl BlockIface {
    /// A block can be read in the moment between leaving the state and leaving the bus, and
    /// then it reads as nothing.
    fn get<T>(&self, f: impl FnOnce(&BlockState) -> T) -> T {
        let gone = BlockState {
            drive: "/".into(),
            backing: "/".into(),
            ..BlockState::default()
        };
        f(self
            .state
            .lock()
            .unwrap()
            .blocks
            .get(&self.at)
            .unwrap_or(&gone))
    }
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Block")]
impl BlockIface {
    #[zbus(property)]
    fn drive(&self) -> OwnedObjectPath {
        object(&self.get(|b| b.drive.clone()))
    }
    #[zbus(property)]
    fn id_label(&self) -> String {
        self.get(|b| {
            if b.luks.is_some() {
                String::new()
            } else {
                b.label.clone()
            }
        })
    }
    #[zbus(property)]
    fn id_usage(&self) -> String {
        self.get(|b| b.usage.clone())
    }
    #[zbus(property)]
    fn id_type(&self) -> String {
        self.get(|b| b.id_type.clone())
    }
    #[zbus(property)]
    fn size(&self) -> u64 {
        if self.get(|b| b.table) {
            16_000_000_000
        } else {
            8_000_000_000
        }
    }
    #[zbus(property)]
    fn hint_system(&self) -> bool {
        self.get(|b| b.system)
    }
    #[zbus(property)]
    fn hint_ignore(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn crypto_backing_device(&self) -> OwnedObjectPath {
        object(&self.get(|b| b.backing.clone()))
    }
    #[zbus(property, name = "IdUUID")]
    fn id_uuid(&self) -> String {
        self.get(|b| b.uuid.clone())
    }
    #[zbus(property)]
    fn device_number(&self) -> u64 {
        devnum(&self.at)
    }
    #[zbus(property)]
    fn device(&self) -> Vec<u8> {
        [
            format!("/dev/{}", self.at.rsplit('/').next().unwrap_or("")).as_bytes(),
            b"\0",
        ]
        .concat()
    }

    /// A new, empty partition table on a whole disk, in this stand-in's state alone.
    async fn format(
        &self,
        kind: String,
        options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<(), UdError> {
        let gone: Vec<String> = {
            let mut s = self.state.lock().unwrap();
            s.asked.push(format!(
                "Format {} {kind} {}",
                self.at.rsplit('/').next().unwrap_or(""),
                written(&options)
            ));
            if std::mem::take(&mut s.refuse) {
                return Err(UdError::NotAuthorizedDismissed(
                    "Not authorized to perform operation".into(),
                ));
            }
            if let Some(why) = s.fail.take() {
                return Err(if why == "busy" {
                    UdError::DeviceBusy("Error wiping device: Device or resource busy".into())
                } else {
                    UdError::Failed(why)
                });
            }
            if let Some(d) = s.hang.take() {
                drop(s);
                std::thread::sleep(d);
                return Err(UdError::Failed("took too long".into()));
            }
            let Some(drive) = s
                .blocks
                .get(&self.at)
                .filter(|b| b.table)
                .map(|b| b.drive.clone())
            else {
                return Err(UdError::Failed("not a whole disk".into()));
            };
            // As with the kernel: nothing on it can be in use.
            let on: Vec<String> = s
                .blocks
                .iter()
                .filter(|(p, b)| b.drive == drive && **p != self.at)
                .map(|(p, _)| p.clone())
                .collect();
            let inside: Vec<String> = s
                .blocks
                .iter()
                .filter(|(_, b)| on.contains(&b.backing))
                .map(|(p, _)| p.clone())
                .collect();
            if on
                .iter()
                .chain(&inside)
                .any(|p| matches!(s.blocks[p].mounted, Some(Some(_))))
                || !inside.is_empty()
            {
                return Err(UdError::DeviceBusy(
                    "Error wiping device: Device or resource busy".into(),
                ));
            }
            for p in &on {
                s.blocks.remove(p);
            }
            on
        };
        // Inside a call, so the object server is asked directly rather than through `remove`.
        let server = conn.object_server();
        for p in &gone {
            let _ = server.remove::<PartitionIface, _>(p.as_str()).await;
            let _ = server.remove::<FilesystemIface, _>(p.as_str()).await;
            let _ = server.remove::<EncryptedIface, _>(p.as_str()).await;
            let _ = server.remove::<BlockIface, _>(p.as_str()).await;
        }
        Ok(())
    }
}

struct FilesystemIface {
    at: String,
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Filesystem")]
impl FilesystemIface {
    #[zbus(property)]
    fn mount_points(&self) -> Vec<Vec<u8>> {
        let state = self.state.lock().unwrap();
        let Some(Some(Some(at))) = state.blocks.get(&self.at).map(|b| b.mounted.clone()) else {
            return Vec::new();
        };
        vec![[at.as_os_str().as_encoded_bytes(), b"\0"].concat()]
    }

    async fn mount(
        &self,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<String, UdError> {
        let at = {
            let mut state = self.state.lock().unwrap();
            let root = state.root.clone();
            let b = state
                .blocks
                .get_mut(&self.at)
                .ok_or_else(|| UdError::Failed("gone".into()))?;
            if let Some(Some(_)) = b.mounted {
                return Err(UdError::AlreadyMounted("already mounted".into()));
            }
            let at = root.join(if b.label.is_empty() {
                self.at.rsplit('/').next().unwrap_or("disk")
            } else {
                &b.label
            });
            std::fs::create_dir_all(&at).map_err(|e| UdError::Failed(e.to_string()))?;
            b.mounted = Some(Some(at.clone()));
            at
        };
        changed(conn, &self.at, "Filesystem").await;
        Ok(at.to_string_lossy().into_owned())
    }

    async fn unmount(
        &self,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<(), UdError> {
        {
            let mut state = self.state.lock().unwrap();
            let b = state
                .blocks
                .get_mut(&self.at)
                .ok_or_else(|| UdError::Failed("gone".into()))?;
            let Some(Some(at)) = &b.mounted else {
                return Err(UdError::NotMounted("not mounted".into()));
            };
            if b.busy || held_open(at) {
                return Err(UdError::DeviceBusy(
                    "Error unmounting: target is busy".into(),
                ));
            }
            b.mounted = Some(None);
            if let Some(d) = b.slow {
                drop(state);
                std::thread::sleep(d);
            }
        }
        changed(conn, &self.at, "Filesystem").await;
        Ok(())
    }
}

struct EncryptedIface {
    at: String,
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Encrypted")]
impl EncryptedIface {
    #[zbus(property)]
    fn cleartext_device(&self) -> OwnedObjectPath {
        let state = self.state.lock().unwrap();
        object(
            state
                .blocks
                .get(&self.at)
                .and_then(|b| b.luks.as_ref()?.2.clone())
                .as_deref()
                .unwrap_or("/"),
        )
    }

    async fn unlock(
        &self,
        passphrase: String,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<OwnedObjectPath, UdError> {
        let inside = {
            let mut state = self.state.lock().unwrap();
            let b = state
                .blocks
                .get_mut(&self.at)
                .ok_or_else(|| UdError::Failed("gone".into()))?;
            let Some((secret, label, open)) = b.luks.as_mut() else {
                return Err(UdError::Failed("not encrypted".into()));
            };
            if open.is_some() {
                return Err(UdError::Failed("already unlocked".into()));
            }
            if passphrase != *secret {
                return Err(UdError::Failed(
                    "Error unlocking: Failed to activate device: Incorrect passphrase.".into(),
                ));
            }
            let name = format!("dm_{}", self.at.rsplit('/').next().unwrap_or("x"));
            let inside = path("block_devices", &name);
            *open = Some(inside.clone());
            let label = label.clone();
            state.blocks.insert(
                inside.clone(),
                BlockState {
                    drive: "/".into(),
                    label,
                    usage: "filesystem".into(),
                    backing: self.at.clone(),
                    mounted: Some(None),
                    ..BlockState::default()
                },
            );
            inside
        };
        let server = conn.object_server();
        holders_dir(&self.state.lock().unwrap().root.clone(), &inside);
        server
            .at(
                inside.as_str(),
                BlockIface {
                    at: inside.clone(),
                    state: self.state.clone(),
                },
            )
            .await?;
        server
            .at(
                inside.as_str(),
                FilesystemIface {
                    at: inside.clone(),
                    state: self.state.clone(),
                },
            )
            .await?;
        changed(conn, &self.at, "Encrypted").await;
        Ok(object(&inside))
    }

    async fn lock(
        &self,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<(), UdError> {
        let inside = {
            let mut state = self.state.lock().unwrap();
            let b = state
                .blocks
                .get_mut(&self.at)
                .ok_or_else(|| UdError::Failed("gone".into()))?;
            let inside = b
                .luks
                .as_mut()
                .and_then(|l| l.2.take())
                .ok_or_else(|| UdError::Failed("not unlocked".into()))?;
            state.blocks.remove(&inside);
            inside
        };
        let server = conn.object_server();
        let _ = server.remove::<FilesystemIface, _>(inside.as_str()).await;
        let _ = server.remove::<BlockIface, _>(inside.as_str()).await;
        changed(conn, &self.at, "Encrypted").await;
        Ok(())
    }
}

/// Options as they're written down: each key and value, in order.
fn written(options: &HashMap<String, OwnedVariant>) -> String {
    let mut v: Vec<String> = options
        .iter()
        .map(|(k, val)| {
            format!(
                "{k}={}",
                match &**val {
                    Variant::Str(s) => s.to_string(),
                    Variant::Bool(b) => b.to_string(),
                    Variant::Array(a) => a
                        .iter()
                        .map(|x| if let Variant::Str(s) = x {
                            s.to_string()
                        } else {
                            format!("{x:?}")
                        })
                        .collect::<Vec<_>>()
                        .join(","),
                    other => format!("{other:?}"),
                }
            )
        })
        .collect();
    v.sort();
    v.join(" ")
}

struct PartitionIface {
    at: String,
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Partition")]
impl PartitionIface {
    #[zbus(property)]
    fn table(&self) -> OwnedObjectPath {
        let s = self.state.lock().unwrap();
        object(
            s.blocks
                .get(&self.at)
                .and_then(|b| b.partition_of.clone())
                .as_deref()
                .unwrap_or("/"),
        )
    }
    #[zbus(property)]
    fn is_container(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .blocks
            .get(&self.at)
            .is_some_and(|b| b.container)
    }
}

struct LoopIface {
    at: String,
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Loop")]
impl LoopIface {
    #[zbus(property)]
    fn backing_file(&self) -> Vec<u8> {
        let s = self.state.lock().unwrap();
        [
            s.blocks
                .get(&self.at)
                .and_then(|b| b.loop_file.clone())
                .unwrap_or_default()
                .as_bytes(),
            b"\0",
        ]
        .concat()
    }
}

struct TableIface {
    at: String,
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.PartitionTable")]
impl TableIface {
    #[zbus(property, name = "Type")]
    fn kind(&self) -> String {
        "gpt".into()
    }

    /// Adds a partition with a filesystem, as udisks2 would, but only to this stand-in's state.
    #[allow(clippy::too_many_arguments)]
    async fn create_partition_and_format(
        &self,
        offset: u64,
        size: u64,
        kind: String,
        name: String,
        _options: HashMap<String, OwnedVariant>,
        format_type: String,
        format_options: HashMap<String, OwnedVariant>,
        #[zbus(connection)] conn: &Connection,
    ) -> Result<OwnedObjectPath, UdError> {
        let made = {
            let mut s = self.state.lock().unwrap();
            s.asked.push(format!(
                "CreatePartitionAndFormat {} {offset} {size} {kind} {name:?} {format_type} {}",
                self.at.rsplit('/').next().unwrap_or(""),
                written(&format_options)
            ));
            let whole = s
                .blocks
                .get(&self.at)
                .cloned()
                .ok_or_else(|| UdError::Failed("gone".into()))?;
            if s.blocks
                .values()
                .any(|b| b.partition_of.as_deref() == Some(self.at.as_str()))
            {
                return Err(UdError::Failed(
                    "no room: the disk already has a partition".into(),
                ));
            }
            let label = match format_options.get("label").map(|v| &**v) {
                Some(Variant::Str(l)) => l.to_string(),
                _ => String::new(),
            };
            let made = format!("{}1", self.at);
            let nomkfs = std::mem::take(&mut s.nomkfs);
            let (usage, id_type, mounted) = if nomkfs {
                (String::new(), String::new(), None)
            } else {
                ("filesystem".into(), format_type, Some(None))
            };
            s.blocks.insert(
                made.clone(),
                BlockState {
                    drive: whole.drive,
                    label,
                    usage,
                    id_type,
                    backing: "/".into(),
                    partition_of: Some(self.at.clone()),
                    mounted,
                    ..BlockState::default()
                },
            );
            (made, nomkfs)
        };
        let (made, nomkfs) = made;
        let server = conn.object_server();
        if nomkfs {
            holders_dir(&self.state.lock().unwrap().root.clone(), &made);
            server
                .at(
                    made.as_str(),
                    BlockIface {
                        at: made.clone(),
                        state: self.state.clone(),
                    },
                )
                .await?;
            server
                .at(
                    made.as_str(),
                    PartitionIface {
                        at: made.clone(),
                        state: self.state.clone(),
                    },
                )
                .await?;
            return Err(UdError::Failed(
                "Error creating file system 'vfat': Executable mkfs.vfat not found".into(),
            ));
        }
        holders_dir(&self.state.lock().unwrap().root.clone(), &made);
        server
            .at(
                made.as_str(),
                BlockIface {
                    at: made.clone(),
                    state: self.state.clone(),
                },
            )
            .await?;
        server
            .at(
                made.as_str(),
                FilesystemIface {
                    at: made.clone(),
                    state: self.state.clone(),
                },
            )
            .await?;
        server
            .at(
                made.as_str(),
                PartitionIface {
                    at: made.clone(),
                    state: self.state.clone(),
                },
            )
            .await?;
        Ok(object(&made))
    }
}

struct ManagerIface {
    state: Shared,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Manager")]
impl ManagerIface {
    #[zbus(property)]
    fn version(&self) -> String {
        self.state.lock().unwrap().version.clone()
    }

    fn can_format(&self, kind: String) -> (bool, String) {
        match self.state.lock().unwrap().lacks.get(&kind) {
            Some(utility) => (false, utility.clone()),
            None => (true, String::new()),
        }
    }
}

/// Serves a block's interfaces, as its state says it has.
fn serve_block(conn: &Connection, state: &Shared, at: &str) {
    holders_dir(&state.lock().unwrap().root, at);
    let (fs, luks, table, partition, looped) = {
        let s = state.lock().unwrap();
        let b = &s.blocks[at];
        (
            b.mounted.is_some(),
            b.luks.is_some(),
            b.table,
            b.partition_of.is_some(),
            b.loop_file.is_some(),
        )
    };
    let server = conn.object_server();
    block_on(server.at(
        at,
        BlockIface {
            at: at.into(),
            state: state.clone(),
        },
    ))
    .unwrap();
    if fs {
        block_on(server.at(
            at,
            FilesystemIface {
                at: at.into(),
                state: state.clone(),
            },
        ))
        .unwrap();
    }
    if luks {
        block_on(server.at(
            at,
            EncryptedIface {
                at: at.into(),
                state: state.clone(),
            },
        ))
        .unwrap();
    }
    if partition {
        block_on(server.at(
            at,
            PartitionIface {
                at: at.into(),
                state: state.clone(),
            },
        ))
        .unwrap();
    }
    if table {
        block_on(server.at(
            at,
            TableIface {
                at: at.into(),
                state: state.clone(),
            },
        ))
        .unwrap();
    }
    if looped {
        block_on(server.at(
            at,
            LoopIface {
                at: at.into(),
                state: state.clone(),
            },
        ))
        .unwrap();
    }
}

fn remove(conn: &Connection, at: &str) {
    let server = conn.object_server();
    let _ = block_on(server.remove::<PartitionIface, _>(at));
    let _ = block_on(server.remove::<TableIface, _>(at));
    let _ = block_on(server.remove::<FilesystemIface, _>(at));
    let _ = block_on(server.remove::<EncryptedIface, _>(at));
    let _ = block_on(server.remove::<BlockIface, _>(at));
    let _ = block_on(server.remove::<DriveIface, _>(at));
}

fn unplug(conn: &Connection, state: &Shared, drive: &str) {
    let gone: Vec<String> = {
        let mut s = state.lock().unwrap();
        s.drives.remove(drive);
        let on: Vec<String> = s
            .blocks
            .iter()
            .filter(|(_, b)| b.drive == drive)
            .map(|(p, _)| p.clone())
            .collect();
        let inside: Vec<String> = s
            .blocks
            .iter()
            .filter(|(_, b)| on.contains(&b.backing))
            .map(|(p, _)| p.clone())
            .collect();
        let all: Vec<String> = on.into_iter().chain(inside).collect();
        for p in &all {
            s.blocks.remove(p);
        }
        all
    };
    for p in gone.iter().chain([&drive.to_string()]) {
        remove(conn, p);
    }
}

fn command(conn: &Connection, state: &Shared, line: &str) -> Result<(), String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.as_slice() {
        [kind @ ("drive" | "internal"), name, id] => {
            let at = path("drives", name);
            let whole = path("block_devices", name);
            {
                let mut s = state.lock().unwrap();
                s.drives.insert(
                    at.clone(),
                    DriveState {
                        id: id.to_string(),
                        removable: *kind == "drive",
                        ..DriveState::default()
                    },
                );
                s.blocks.insert(
                    whole.clone(),
                    BlockState {
                        drive: at.clone(),
                        backing: "/".into(),
                        table: true,
                        ..BlockState::default()
                    },
                );
            }
            block_on(conn.object_server().at(
                at.as_str(),
                DriveIface {
                    at: at.clone(),
                    state: state.clone(),
                },
            ))
            .map_err(|e| e.to_string())?;
            serve_block(conn, state, &whole);
        }
        ["model", drive, vendor, model] => {
            let mut s = state.lock().unwrap();
            let d = s
                .drives
                .get_mut(&path("drives", drive))
                .ok_or("no such drive")?;
            (d.vendor, d.model) = (vendor.to_string(), model.to_string());
        }
        ["fs", name, drive, label] => {
            let at = path("block_devices", name);
            state.lock().unwrap().blocks.insert(
                at.clone(),
                BlockState {
                    drive: path("drives", drive),
                    label: label.to_string(),
                    usage: "filesystem".into(),
                    id_type: "vfat".into(),
                    backing: "/".into(),
                    partition_of: Some(path("block_devices", drive)),
                    mounted: Some(None),
                    ..BlockState::default()
                },
            );
            serve_block(conn, state, &at);
        }
        ["luks", name, drive, passphrase, label] => {
            let at = path("block_devices", name);
            state.lock().unwrap().blocks.insert(
                at.clone(),
                BlockState {
                    drive: path("drives", drive),
                    label: String::new(),
                    usage: "crypto".into(),
                    backing: "/".into(),
                    partition_of: Some(path("block_devices", drive)),
                    luks: Some((passphrase.to_string(), label.to_string(), None)),
                    ..BlockState::default()
                },
            );
            serve_block(conn, state, &at);
        }
        ["at", name, to] => {
            let at = path("block_devices", name);
            state
                .lock()
                .unwrap()
                .blocks
                .get_mut(&at)
                .ok_or("no such block")?
                .mounted = Some(Some(PathBuf::from(to)));
            block_on(changed(conn, &at, "Filesystem"));
        }
        ["system", name] => {
            state
                .lock()
                .unwrap()
                .blocks
                .get_mut(&path("block_devices", name))
                .ok_or("no such block")?
                .system = true
        }
        ["lacks", kind, utility] => {
            state
                .lock()
                .unwrap()
                .lacks
                .insert(kind.to_string(), utility.to_string());
        }
        ["refuse"] => state.lock().unwrap().refuse = true,
        ["fail", why @ ..] if !why.is_empty() => state.lock().unwrap().fail = Some(why.join(" ")),
        ["hang", ms] => {
            state.lock().unwrap().hang = Some(std::time::Duration::from_millis(
                ms.parse().map_err(|_| "not a number")?,
            ))
        }
        ["nomkfs"] => state.lock().unwrap().nomkfs = true,
        ["holder", name, holder] => {
            let root = state.lock().unwrap().root.clone();
            std::fs::create_dir_all(holders_dir(&root, &path("block_devices", name)).join(holder))
                .map_err(|e| e.to_string())?;
        }
        ["size", drive, bytes] => {
            state
                .lock()
                .unwrap()
                .drives
                .get_mut(&path("drives", drive))
                .ok_or("no such drive")?
                .size = Some(bytes.parse().map_err(|_| "not a number")?)
        }
        ["slow", name, ms] => {
            state
                .lock()
                .unwrap()
                .blocks
                .get_mut(&path("block_devices", name))
                .ok_or("no such block")?
                .slow = Some(std::time::Duration::from_millis(
                ms.parse().map_err(|_| "not a number")?,
            ))
        }
        ["swap", drive] => {
            state
                .lock()
                .unwrap()
                .drives
                .get_mut(&path("drives", drive))
                .ok_or("no such drive")?
                .media_detected += 1
        }
        ["uuid", name, uuid] => {
            state
                .lock()
                .unwrap()
                .blocks
                .get_mut(&path("block_devices", name))
                .ok_or("no such block")?
                .uuid = uuid.to_string()
        }
        ["version", v] => state.lock().unwrap().version = v.to_string(),
        ["loop", name, file] => {
            let at = path("block_devices", name);
            state.lock().unwrap().blocks.insert(
                at.clone(),
                BlockState {
                    drive: "/".into(),
                    usage: "filesystem".into(),
                    backing: "/".into(),
                    loop_file: Some(file.to_string()),
                    ..BlockState::default()
                },
            );
            serve_block(conn, state, &at);
        }
        ["container", name, drive] => {
            let at = path("block_devices", name);
            state.lock().unwrap().blocks.insert(
                at.clone(),
                BlockState {
                    drive: path("drives", drive),
                    backing: "/".into(),
                    partition_of: Some(path("block_devices", drive)),
                    container: true,
                    ..BlockState::default()
                },
            );
            serve_block(conn, state, &at);
        }
        ["asked"] => {
            for a in &state.lock().unwrap().asked {
                println!("asked {a}");
            }
        }
        ["unplug", drive] => unplug(conn, state, &path("drives", drive)),
        ["busy" | "idle", name] => {
            let at = path("block_devices", name);
            state
                .lock()
                .unwrap()
                .blocks
                .get_mut(&at)
                .ok_or("no such block")?
                .busy = words[0] == "busy";
        }
        ["mount", name] => {
            let at = path("block_devices", name);
            {
                let mut s = state.lock().unwrap();
                let root = s.root.clone();
                let b = s.blocks.get_mut(&at).ok_or("no such block")?;
                let to = root.join(&b.label);
                std::fs::create_dir_all(&to).map_err(|e| e.to_string())?;
                b.mounted = Some(Some(to));
            }
            block_on(changed(conn, &at, "Filesystem"));
        }
        _ => return Err(format!("don't know {line:?}")),
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, address, root] = args.as_slice() else {
        eprintln!("usage: udisks-standin ADDRESS ROOT");
        std::process::exit(2);
    };
    let bus = Bus::connect(address).expect("the bus");
    let conn = bus.connection().clone();
    block_on(conn.object_server().at(ROOT, zbus::fdo::ObjectManager)).expect("the object manager");
    let state: Shared = Arc::new(Mutex::new(State {
        root: PathBuf::from(root),
        version: "2.12.0".into(),
        ..State::default()
    }));
    block_on(conn.object_server().at(
        format!("{ROOT}/Manager"),
        ManagerIface {
            state: state.clone(),
        },
    ))
    .expect("the manager");
    assert!(
        bus.own_name("org.freedesktop.UDisks2").expect("the name"),
        "someone else is udisks2 on this bus"
    );
    println!("ok");
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        match command(&conn, &state, &line) {
            Ok(()) => println!("ok"),
            Err(e) => println!("error {e}"),
        }
    }
}
