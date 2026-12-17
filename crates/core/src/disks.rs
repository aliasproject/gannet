//! Drives through udisks2: which volumes there are, and mounting, unmounting, unlocking,
//! ejecting and formatting them. udisks2 does the work on the system bus, and polkit decides
//! what's allowed, asking for a password if the system says to.
//!
//! What udisks2 reports is read into a plain model first (`Snapshot`), so the rules for which
//! volumes show in the sidebar (`volumes`) are tested without a bus.
//!
//! The calls block until udisks2 answers, which can be as long as someone takes at polkit's
//! prompt, so run them off the UI thread. Each checks first that the drive is still the one that
//! was picked: a USB stick pulled out and another put in can take the same object path.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use crate::bus::Bus;

pub const SERVICE: &str = "org.freedesktop.UDisks2";
pub const ROOT: &str = "/org/freedesktop/UDisks2";
const MANAGER: &str = "/org/freedesktop/UDisks2/Manager";
const PREFIX: &str = "org.freedesktop.UDisks2.";
/// udisks2's way of saying "none" for an object path.
const NONE: &str = "/";

pub type Properties = HashMap<String, OwnedVariant>;
/// What `GetManagedObjects` answers: each object's interfaces and their properties.
pub type Objects = HashMap<OwnedObjectPath, HashMap<String, Properties>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Drive {
    pub path: String,
    /// Make, model and serial, as one string.
    pub id: String,
    /// Who made it and what it's called, like "SanDisk" and "Ultra", when udisks2 knows.
    pub vendor: String,
    pub model: String,
    pub size: u64,
    pub removable: bool,
    pub ejectable: bool,
    pub can_power_off: bool,
    /// How it's connected, like `usb` or `sdio`.
    pub connection: String,
    /// Microseconds since 1970 when the media went in, which changes when a card is swapped.
    pub media_detected: u64,
}

impl Drive {
    /// Whether it's meant to be taken out. Plenty of internal disks can be powered off, so
    /// that alone doesn't count.
    pub fn can_come_out(&self) -> bool {
        self.removable
            || self.ejectable
            || ["usb", "sdio", "ieee1394"].contains(&self.connection.as_str())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Block {
    pub path: String,
    pub drive: String,
    pub label: String,
    /// What the desktop should call it, when it says.
    pub hint_name: String,
    pub id_usage: String,
    pub id_type: String,
    pub size: u64,
    pub hint_system: bool,
    pub hint_ignore: bool,
    /// For an unlocked volume's contents, the encrypted block they came from.
    pub crypto_backing: String,
    /// Where it's mounted, if it has a filesystem: empty when it isn't.
    pub mount_points: Option<Vec<PathBuf>>,
    /// For an encrypted block, its unlocked contents, or `None` while it's locked.
    pub encrypted: Option<Option<String>>,
    /// It holds a partition table: it's a whole disk.
    pub table: bool,
    /// For a partition, the block whose table it's in. Empty for anything else.
    pub partition_of: String,
    /// It's swap, in use.
    pub swap: bool,
    /// An MBR extended partition, which only holds logical partitions.
    pub container: bool,
    /// Its filesystem's UUID, its partition's UUID and name, and its device, like `/dev/sda1`,
    /// for matching the boot device the kernel was given.
    pub uuid: String,
    pub part_uuid: String,
    pub part_name: String,
    pub device: Option<PathBuf>,
    /// For a loop device, the file it's made from.
    pub loop_file: Option<PathBuf>,
    /// Its device number, for finding it in /sys.
    pub devnum: u64,
}

/// Everything udisks2 knows about drives and the blocks on them, at one moment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub drives: BTreeMap<String, Drive>,
    pub blocks: BTreeMap<String, Block>,
    /// The devices the kernel's command line says the system booted from, as written there:
    /// `UUID=…`, `LABEL=…`, `PARTUUID=…`, `PARTLABEL=…` or a path. See [`boot_devices`].
    pub boot: Vec<String>,
    /// For each block on a drive, the kernel devices built on it (its holders in /sys), like
    /// `dm-0`, `loop3` or `md127`, or `None` where that couldn't be read. The whole map is `None`
    /// until /sys has been asked (`Udisks::snapshot` does). See [`holders_of`].
    pub holders: Option<BTreeMap<String, Option<Vec<String>>>>,
}

/// What makes a drive the one that was picked, more than its path does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub id: String,
    pub size: u64,
    pub media_detected: u64,
}

/// A volume for the sidebar: a filesystem, or an encrypted volume that's still locked.
#[derive(Clone, Debug, PartialEq)]
pub struct Volume {
    /// The block to mount: the filesystem, or the locked encrypted block.
    pub block: String,
    pub drive: String,
    /// Its label, or `None` if it has none and something else has to name it.
    pub label: Option<String>,
    pub size: u64,
    pub mount: Option<PathBuf>,
    pub locked: bool,
    /// It's the contents of an encrypted volume, which unmounting locks again.
    pub unlocked: bool,
    /// Whether the drive can be taken out, so it gets an eject button.
    pub removable: bool,
    /// Whether its drive can be offered for formatting. See [`Snapshot::format_refusal`].
    pub formattable: bool,
    pub identity: Identity,
}

fn bool_of(p: &Properties, key: &str) -> bool {
    matches!(p.get(key).map(|v| &**v), Some(Variant::Bool(true)))
}

fn u64_of(p: &Properties, key: &str) -> u64 {
    match p.get(key).map(|v| &**v) {
        Some(Variant::U64(n)) => *n,
        _ => 0,
    }
}

fn string_of(p: &Properties, key: &str) -> String {
    match p.get(key).map(|v| &**v) {
        Some(Variant::Str(s)) => s.to_string(),
        Some(Variant::ObjectPath(o)) => o.to_string(),
        _ => String::new(),
    }
}

/// A byte string, as udisks2 gives paths: maybe ending in a zero byte.
fn bytes(v: &Variant) -> Option<Vec<u8>> {
    let Variant::Array(a) = v else { return None };
    let mut out: Vec<u8> = a
        .iter()
        .map(|b| {
            if let Variant::U8(b) = b {
                Some(*b)
            } else {
                None
            }
        })
        .collect::<Option<_>>()?;
    while out.last() == Some(&0) {
        out.pop();
    }
    Some(out)
}

/// One path, as udisks2 gives it: a byte string, empty for none.
fn path_of(p: &Properties, key: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    p.get(key)
        .and_then(|v| bytes(v))
        .filter(|b| !b.is_empty())
        .map(|b| PathBuf::from(std::ffi::OsString::from_vec(b)))
}

fn paths_of(p: &Properties, key: &str) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let Some(Variant::Array(a)) = p.get(key).map(|v| &**v) else {
        return Vec::new();
    };
    a.iter()
        .filter_map(bytes)
        .filter(|b| !b.is_empty())
        .map(|b| PathBuf::from(std::ffi::OsString::from_vec(b)))
        .collect()
}

impl Snapshot {
    pub fn from_objects(objects: &Objects) -> Self {
        let mut out = Self::default();
        for (path, interfaces) in objects {
            let path = path.to_string();
            let iface = |name: &str| interfaces.get(&format!("{PREFIX}{name}"));
            if let Some(d) = iface("Drive") {
                out.drives.insert(
                    path.clone(),
                    Drive {
                        path: path.clone(),
                        id: string_of(d, "Id"),
                        vendor: string_of(d, "Vendor").trim().to_string(),
                        model: string_of(d, "Model").trim().to_string(),
                        size: u64_of(d, "Size"),
                        removable: bool_of(d, "Removable") || bool_of(d, "MediaRemovable"),
                        ejectable: bool_of(d, "Ejectable"),
                        can_power_off: bool_of(d, "CanPowerOff"),
                        connection: string_of(d, "ConnectionBus"),
                        media_detected: u64_of(d, "TimeMediaDetected"),
                    },
                );
            }
            if let Some(b) = iface("Block") {
                let mount_points = iface("Filesystem").map(|f| paths_of(f, "MountPoints"));
                let encrypted = iface("Encrypted").map(|e| {
                    Some(string_of(e, "CleartextDevice")).filter(|c| !c.is_empty() && c != NONE)
                });
                out.blocks.insert(
                    path.clone(),
                    Block {
                        path,
                        drive: string_of(b, "Drive"),
                        label: string_of(b, "IdLabel"),
                        hint_name: string_of(b, "HintName"),
                        id_usage: string_of(b, "IdUsage"),
                        id_type: string_of(b, "IdType"),
                        size: u64_of(b, "Size"),
                        hint_system: bool_of(b, "HintSystem"),
                        hint_ignore: bool_of(b, "HintIgnore"),
                        crypto_backing: string_of(b, "CryptoBackingDevice"),
                        mount_points,
                        encrypted,
                        table: iface("PartitionTable").is_some(),
                        partition_of: iface("Partition")
                            .map(|p| string_of(p, "Table"))
                            .filter(|t| t != NONE)
                            .unwrap_or_default(),
                        swap: iface("Swapspace").is_some_and(|w| bool_of(w, "Active")),
                        container: iface("Partition").is_some_and(|p| bool_of(p, "IsContainer")),
                        uuid: string_of(b, "IdUUID"),
                        part_uuid: iface("Partition")
                            .map(|p| string_of(p, "UUID"))
                            .unwrap_or_default(),
                        part_name: iface("Partition")
                            .map(|p| string_of(p, "Name"))
                            .unwrap_or_default(),
                        device: path_of(b, "Device"),
                        loop_file: iface("Loop").and_then(|l| path_of(l, "BackingFile")),
                        devnum: u64_of(b, "DeviceNumber"),
                    },
                );
            }
        }
        out
    }

    /// The block a volume really lives on: an unlocked volume's contents live on the encrypted
    /// block, which is the one on a drive.
    fn underlying<'a>(&'a self, block: &'a Block) -> &'a Block {
        match self.blocks.get(&block.crypto_backing) {
            Some(backing) if block.crypto_backing != NONE => backing,
            _ => block,
        }
    }

    /// The volumes to show, in a steady order: each filesystem, and each encrypted volume while
    /// it's locked, on a drive that isn't the computer's own. Once unlocked, an encrypted volume
    /// shows as what's inside it.
    pub fn volumes(&self) -> Vec<Volume> {
        let mut out = Vec::new();
        let mut formattable: HashMap<&str, bool> = HashMap::new();
        for block in self.blocks.values() {
            let underlying = self.underlying(block);
            let Some(drive) = self.drives.get(&underlying.drive) else {
                continue;
            };
            let locked = block.encrypted == Some(None);
            let shown = match (&block.mount_points, &block.encrypted) {
                (Some(_), _) => block.id_usage == "filesystem",
                (None, Some(None)) => block.id_usage == "crypto",
                _ => false,
            };
            if !shown || block.hint_ignore || underlying.hint_system || underlying.hint_ignore {
                continue;
            }
            let label = [
                &block.label,
                &block.hint_name,
                &underlying.label,
                &underlying.hint_name,
            ]
            .into_iter()
            .find(|l| !l.is_empty())
            .cloned();
            out.push(Volume {
                block: block.path.clone(),
                drive: drive.path.clone(),
                label,
                size: if block.size > 0 {
                    block.size
                } else {
                    underlying.size
                },
                mount: block.mount_points.as_ref().and_then(|m| m.first().cloned()),
                locked,
                unlocked: block.crypto_backing != NONE && !block.crypto_backing.is_empty(),
                removable: drive.can_come_out(),
                formattable: *formattable
                    .entry(drive.path.as_str())
                    .or_insert_with(|| self.format_refusal(&drive.path).is_none()),
                identity: Identity {
                    id: drive.id.clone(),
                    size: drive.size,
                    media_detected: drive.media_detected,
                },
            });
        }
        out
    }

    /// Whether the drive at `drive` is still the one `identity` describes.
    pub fn same_drive(&self, drive: &str, identity: &Identity) -> bool {
        self.drives.get(drive).is_some_and(|d| {
            d.id == identity.id
                && d.size == identity.size
                && d.media_detected == identity.media_detected
        })
    }

    /// The blocks on a drive, including unlocked contents of encrypted ones.
    fn on_drive(&self, drive: &str) -> Vec<&Block> {
        self.blocks
            .values()
            .filter(|b| self.underlying(b).drive == drive)
            .collect()
    }

    /// The block that's the whole of a drive: the one with the partition table, or the only
    /// block on it that isn't a partition, as on a card with no table.
    pub fn whole_disk(&self, drive: &str) -> Option<&Block> {
        let whole: Vec<&Block> = self
            .blocks
            .values()
            .filter(|b| {
                b.drive == drive
                    && b.partition_of.is_empty()
                    && (b.crypto_backing.is_empty() || b.crypto_backing == NONE)
            })
            .collect();
        whole
            .iter()
            .find(|b| b.table)
            .or(if whole.len() == 1 {
                whole.first()
            } else {
                None
            })
            .copied()
    }

    /// Why the drive at `drive` can't be formatted, if it can't. Only a drive meant to come
    /// out can be: removable, or on USB or a card slot. Never one udisks2 says is the system's,
    /// one with the system mounted from it or swap in use on it, one that's part of a RAID or
    /// LVM set, or the stick a live or installer system is running from (`started_from`).
    pub fn format_refusal(&self, drive: &str) -> Option<&'static str> {
        let Some(d) = self.drives.get(drive) else {
            return Some("it's been taken out");
        };
        if !(d.removable || ["usb", "sdio", "ieee1394"].contains(&d.connection.as_str())) {
            return Some("it isn't a removable drive");
        }
        let blocks = self.on_drive(drive);
        let system_mount = |b: &Block| {
            b.mount_points
                .as_ref()
                .is_some_and(|m| m.iter().any(|p| is_system_path(p)))
        };
        if blocks
            .iter()
            .any(|b| b.hint_system || b.swap || system_mount(b))
        {
            return Some("the system uses it");
        }
        if let Some(why) = self.started_from(&blocks) {
            return Some(why);
        }
        if let Some(why) = self.built_on(&blocks) {
            return Some(why);
        }
        if blocks
            .iter()
            .any(|b| b.id_usage == "raid" || b.id_type == "LVM2_member")
        {
            return Some("it's part of a RAID or LVM set");
        }
        if self.whole_disk(drive).is_none() {
            return Some("udisks2 doesn't show the whole drive");
        }
        None
    }

    /// Why `blocks` look like what a live or installer system is running from, if they do: one is
    /// mounted where live systems mount their medium, one is the device the kernel's command
    /// line booted from, or one holds the file a loop device is made from (as a live system's
    /// squashfs is). The last can be any file in use as a loop device, which is refused too.
    fn started_from(&self, blocks: &[&Block]) -> Option<&'static str> {
        const LIVE: [&str; 5] = [
            "/run/archiso",
            "/run/initramfs",
            "/run/live",
            "/cdrom",
            "/lib/live/mount",
        ];
        let mounts: Vec<&PathBuf> = blocks
            .iter()
            .filter_map(|b| b.mount_points.as_ref())
            .flatten()
            .collect();
        let live = mounts.iter().any(|m| LIVE.iter().any(|l| m.starts_with(l)));
        let booted = blocks.iter().any(|b| {
            self.boot.iter().any(|r| match r.split_once('=') {
                Some(("UUID", u)) => !u.is_empty() && b.uuid.eq_ignore_ascii_case(u),
                Some(("LABEL", l)) => !l.is_empty() && b.label == l,
                Some(("PARTUUID", u)) => !u.is_empty() && b.part_uuid.eq_ignore_ascii_case(u),
                Some(("PARTLABEL", l)) => !l.is_empty() && b.part_name == l,
                _ => b
                    .device
                    .as_ref()
                    .is_some_and(|d| std::path::Path::new(r) == d),
            })
        });
        if live || booted {
            return Some("the running system started from it");
        }
        let looped = self
            .blocks
            .values()
            .filter_map(|b| b.loop_file.as_ref())
            .any(|f| mounts.iter().any(|m| f.starts_with(m)));
        looped.then_some("a file on it is in use (as a loop device)")
    }

    /// Why another kernel device built on one of `blocks` stops it being formatted, if one does:
    /// a RAID set, or anything else, like a device-mapper, loop, bcache or nbd device, as a live
    /// system like Ventoy runs from without mounting the stick. The unlocked contents of an
    /// encrypted partition, as udisks2 reports them, are fine: they're locked first. Once /sys
    /// has been asked, a block on the drive it couldn't say about (or with no device number)
    /// refuses it too: it fails closed.
    fn built_on(&self, blocks: &[&Block]) -> Option<&'static str> {
        let held = self.holders.as_ref()?;
        for b in blocks.iter().filter(|b| self.drives.contains_key(&b.drive)) {
            let Some(Some(holders)) = held.get(&b.path) else {
                return Some("can't tell what's built on it");
            };
            let cleartext = b
                .encrypted
                .clone()
                .flatten()
                .and_then(|c| self.blocks.get(&c))
                .and_then(|c| c.device.as_ref())
                .and_then(|d| d.file_name())
                .map(|n| n.to_string_lossy().into_owned());
            if let Some(h) = holders
                .iter()
                .find(|h| cleartext.as_deref() != Some(h.as_str()))
            {
                return Some(if h.starts_with("md") {
                    "it's part of a RAID or LVM set"
                } else {
                    "another device is built on it, as a live system's can be"
                });
            }
        }
        None
    }

    /// What's on a drive, for the warning before it's formatted: each partition, or the whole
    /// disk's own filesystem when it has no partitions. An unlocked partition is told by what's
    /// inside it. An MBR extended partition is left out, as its logical partitions are each told.
    fn parts(&self, drive: &str) -> Vec<(&Block, Option<&Block>)> {
        let Some(whole) = self.whole_disk(drive) else {
            return Vec::new();
        };
        let mut parts: Vec<&Block> = self
            .blocks
            .values()
            .filter(|b| b.partition_of == whole.path && !b.container)
            .collect();
        if parts.is_empty() && !whole.id_usage.is_empty() {
            parts.push(whole);
        }
        parts
            .into_iter()
            .map(|p| {
                (
                    p,
                    p.encrypted
                        .clone()
                        .flatten()
                        .and_then(|c| self.blocks.get(&c)),
                )
            })
            .collect()
    }
}

/// The kernel's command line split into its parameters as the kernel splits it: at spaces,
/// except inside double quotes, which are dropped, so `"root=LABEL=my usb"` and
/// `root="LABEL=my usb"` are both one parameter.
fn kernel_params(cmdline: &str) -> Vec<String> {
    let (mut out, mut word, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    for c in cmdline.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => word.push(c),
        }
    }
    if any || !word.is_empty() {
        out.push(word);
    }
    out
}

/// A label as /dev/disk/by-label and some command lines write it, with `\x20` for a space and
/// other bytes the same way.
fn unescape(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && b.get(i + 1) == Some(&b'x')
            && let Some(n) = s
                .get(i + 2..i + 4)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(n);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The devices the kernel was told to boot from, from its command line: `root=`, and the
/// `archisodevice=`, `archisolabel=`, `archisosearchuuid=` and (when it names a device)
/// `archisosearchfilename=` of an Arch live or installer system, each as `UUID=…`, `LABEL=…`,
/// `PARTUUID=…`, `PARTLABEL=…` or a path. A dracut `live:` prefix (`root=live:CDLABEL=…`) is
/// read through. A `/dev/disk/by-*/` link becomes the same, by its name for UUIDs and labels;
/// `resolve` follows by-id, by-path and other links to the device they point at.
pub fn boot_devices(
    cmdline: &str,
    resolve: impl Fn(&std::path::Path) -> Option<PathBuf>,
) -> Vec<String> {
    let mut out = Vec::new();
    for word in kernel_params(cmdline) {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        let value = value.strip_prefix("live:").unwrap_or(value);
        let r = match key {
            "root" | "archisodevice" => match value.split_once('=') {
                Some(("CDLABEL" | "LABEL", l)) => format!("LABEL={}", unescape(l)),
                Some((k @ ("UUID" | "PARTUUID" | "PARTLABEL"), v)) => {
                    format!("{k}={}", unescape(v))
                }
                // A link name with `..` in it could lead anywhere: it names nothing.
                _ if value.split('/').any(|c| c == "..") => continue,
                _ => match value
                    .strip_prefix("/dev/disk/by-")
                    .and_then(|by| by.split_once('/'))
                {
                    Some(("uuid", v)) => format!("UUID={v}"),
                    Some(("label", v)) => format!("LABEL={}", unescape(v)),
                    Some(("partuuid", v)) => format!("PARTUUID={v}"),
                    Some(("partlabel", v)) => format!("PARTLABEL={}", unescape(v)),
                    Some(_) => match resolve(std::path::Path::new(value)) {
                        Some(to) => to.to_string_lossy().into_owned(),
                        None => value.to_string(),
                    },
                    None => value.to_string(),
                },
            },
            "archisolabel" => format!("LABEL={}", unescape(value)),
            "archisosearchuuid" => format!("UUID={value}"),
            "archisosearchfilename" if value.starts_with("/dev/") => value.to_string(),
            _ => continue,
        };
        out.push(r);
    }
    out
}

/// The kernel devices built on the block device `devnum`, by name, from `sysfs`'s
/// `dev/block/MAJ:MIN/holders`, or `None` if that can't be read or there's no device number.
pub fn holders_of(sysfs: &std::path::Path, devnum: u64) -> Option<Vec<String>> {
    if devnum == 0 {
        return None;
    }
    let dir = sysfs.join(format!(
        "dev/block/{}:{}/holders",
        rustix::fs::major(devnum),
        rustix::fs::minor(devnum)
    ));
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).ok()? {
        out.push(e.ok()?.file_name().to_string_lossy().into_owned());
    }
    out.sort();
    Some(out)
}

/// The kernel's command line, read once: it doesn't change while the system runs.
fn proc_cmdline() -> &'static str {
    static CMDLINE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CMDLINE.get_or_init(|| {
        String::from_utf8_lossy(&std::fs::read("/proc/cmdline").unwrap_or_default()).into_owned()
    })
}

/// Where a `/dev/disk/by-*` link leads, when that's a device under /dev.
fn resolve_dev(p: &std::path::Path) -> Option<PathBuf> {
    std::fs::canonicalize(p)
        .ok()
        .filter(|to| to.starts_with("/dev/"))
}

/// Where the running system's own filesystems are mounted. A drive with one of them mounted from
/// it is never formatted. Anything under `/var/` counts, which also refuses a stick mounted at
/// `/var/mnt/…` (as Fedora Atomic can): rare for a stick, and the safe side to be on.
fn is_system_path(p: &std::path::Path) -> bool {
    const AT: [&str; 11] = [
        "/", "/boot", "/efi", "/home", "/usr", "/var", "/opt", "/srv", "/nix", "/root", "/etc",
    ];
    AT.iter().any(|a| p == std::path::Path::new(a))
        || ["/boot/", "/efi/", "/usr/", "/var/"]
            .iter()
            .any(|a| p.to_str().is_some_and(|p| p.starts_with(a)))
}

/// A filesystem a drive can be formatted with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    Exfat,
    Fat32,
    Ext4,
}

impl FsKind {
    /// In the order they're offered, the one for most drives first.
    pub const ALL: [FsKind; 3] = [FsKind::Exfat, FsKind::Fat32, FsKind::Ext4];

    /// What it's called.
    pub fn name(self) -> &'static str {
        match self {
            FsKind::Exfat => "exFAT",
            FsKind::Fat32 => "FAT32",
            FsKind::Ext4 => "ext4",
        }
    }

    /// What udisks2 calls it.
    pub fn udisks(self) -> &'static str {
        match self {
            FsKind::Exfat => "exfat",
            FsKind::Fat32 => "vfat",
            FsKind::Ext4 => "ext4",
        }
    }

    /// Its partition's type in a GPT: Microsoft basic data for the two that Windows and macOS
    /// read, Linux filesystem data for ext4.
    fn partition_type(self) -> &'static str {
        match self {
            FsKind::Exfat | FsKind::Fat32 => "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7",
            FsKind::Ext4 => "0fc63daf-8483-4772-8e79-3d69d8477de4",
        }
    }

    /// What its names can be, in a few words, for under the name field.
    pub fn label_rule(self) -> &'static str {
        match self {
            FsKind::Exfat => "Up to 11 characters. Emoji count as 2.",
            FsKind::Fat32 => "Up to 11 characters, saved in capitals.",
            FsKind::Ext4 => "Up to 16 bytes. Accents and emoji take more.",
        }
    }

    /// The name as it'll be written, or why it can't be. FAT32 keeps names in capitals, and takes
    /// only A–Z, 0–9, spaces and the symbols in `FAT_SYMBOLS`. None can have a slash, as the name
    /// becomes the folder it's mounted at, or start or end with a space, which shows as nothing
    /// and some systems drop; so a name of spaces alone can't be used either. An empty name is
    /// allowed: the drive then has none.
    pub fn label(self, typed: &str) -> Result<String, String> {
        if let Some(c) = typed.chars().find(|c| c.is_control() || *c == '/') {
            return Err(if c == '/' {
                "Names can't have “/”.".to_string()
            } else {
                "No control characters.".to_string()
            });
        }
        if typed.starts_with(' ') || typed.ends_with(' ') {
            return Err("No space at the start or end.".to_string());
        }
        match self {
            FsKind::Exfat => {
                // mkfs.exfat takes 11 UTF-16 code units, as the volume label's entry holds.
                let n = typed.encode_utf16().count();
                if n > 11 {
                    // The count then isn't what's seen, so it says why, as the rule it replaces did.
                    if n > typed.chars().count() {
                        return Err(format!("11 at most, emoji count 2. This has {n}."));
                    }
                    return Err(format!("11 characters at most. This has {n}."));
                }
                Ok(typed.to_string())
            }
            FsKind::Fat32 => {
                if let Some(c) = typed
                    .chars()
                    .find(|c| !(c.is_ascii_alphanumeric() || *c == ' ' || FAT_SYMBOLS.contains(*c)))
                {
                    return Err(format!("“{c}” can't be used on FAT32."));
                }
                let n = typed.len();
                if n > 11 {
                    return Err(format!("11 characters at most. This has {n}."));
                }
                // mkfs.fat writes no name at all for this one, as it's what FAT calls a drive with none.
                if typed.eq_ignore_ascii_case("NO NAME") {
                    return Err("“NO NAME” means no name on FAT32.".to_string());
                }
                Ok(typed.to_ascii_uppercase())
            }
            FsKind::Ext4 => {
                let n = typed.len();
                if n > 16 {
                    return Err(format!("16 bytes at most. This has {n}."));
                }
                Ok(typed.to_string())
            }
        }
    }
}

/// The symbols a FAT32 name can have, besides A–Z, 0–9 and spaces: those FAT allows in a
/// volume label that every system reads alike.
const FAT_SYMBOLS: &str = "!#$%&'()-@^_`{}~";

/// The package that has a program udisks2 needs to make a filesystem, as Arch names it, or the
/// program itself when it's one this doesn't know.
pub fn package_for(utility: &str) -> String {
    match utility {
        "mkfs.exfat" | "mkexfatfs" => "exfatprogs",
        "mkfs.vfat" | "mkfs.fat" | "mkdosfs" => "dosfstools",
        "mkfs.ext4" | "mke2fs" => "e2fsprogs",
        other => other,
    }
    .to_string()
}

/// One partition on a drive about to be formatted, as the warning tells it.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub label: Option<String>,
    pub size: u64,
    /// How much is stored on it, when it's mounted and that can be asked.
    pub stored: Option<u64>,
    /// It's encrypted and locked, so what's on it can't be seen.
    pub locked: bool,
}

/// A drive picked to be formatted, and what's on it now.
#[derive(Clone, Debug, PartialEq)]
pub struct FormatTarget {
    pub drive: String,
    pub identity: Identity,
    /// The block that's the whole drive, which gets the new partition table.
    pub whole: String,
    /// Its maker and model, like "SanDisk Ultra", or empty when udisks2 doesn't say.
    pub model: String,
    pub size: u64,
    pub parts: Vec<Part>,
    /// The formats that can't be made here, each with why, like "needs the exfatprogs package".
    pub missing: Vec<(FsKind, String)>,
    /// udisks2 passes `mkfs-args` on to mkfs (2.10 and newer), so FAT32 can be asked for as
    /// such. Without it, mkfs.fat picks the FAT size itself: FAT32 from 512 MiB.
    pub mkfs_args: bool,
}

/// How far a format that didn't finish got, which is what the drive was left as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Left {
    /// Nothing was erased: it stopped before the erasing, or udisks2 refused it before it began
    /// (a no at polkit's prompt, or the drive busy).
    Untouched,
    /// The erasing failed some other way, like timing out or the drive going: it may have been
    /// erased. What was mounted isn't mounted again.
    MaybeErased,
    /// Erased, with a new, empty partition table.
    Erased,
    /// Erased and partitioned, but the new partition couldn't be formatted.
    Unformatted,
}

/// Why a format didn't finish, and what that left: how far it got, and whether what was mounted
/// on it before is mounted again.
#[derive(Clone, Debug, PartialEq)]
pub struct FormatFailed {
    pub error: DiskError,
    pub left: Left,
    /// Something that was mounted or unlocked before is no longer. An encrypted volume can't be
    /// unlocked again without its passphrase, so one that was unlocked always counts.
    pub left_unmounted: bool,
}

impl FormatFailed {
    pub fn before_erasing(error: DiskError) -> Self {
        Self {
            error,
            left: Left::Untouched,
            left_unmounted: false,
        }
    }
}

/// Below this, mkfs.fat picks FAT16 or FAT12 unless told FAT32.
const FAT32_LEAST: u64 = 512 << 20;
/// How much smaller the partition made is than the drive: 1 MiB before it, and about as much
/// after it for the GPT's backup and alignment.
const PARTITION_SLACK: u64 = 2 << 20;

/// How far a format has got, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FormatStep {
    Unmounting,
    /// Writing a new, empty partition table. From here it can't be stopped.
    Erasing,
    Making,
    Opening,
}

/// Why something couldn't be done, in words the window can show.
#[derive(Clone, Debug, PartialEq)]
pub enum DiskError {
    /// The system doesn't allow it, or the password asked for wasn't given.
    NotAuthorized,
    /// The user said no at polkit's prompt, which needs no message.
    Cancelled,
    /// Something has files on it open.
    Busy,
    WrongPassphrase,
    /// It's been taken out, or another drive is there now.
    Changed,
    /// udisks2 isn't running, or didn't answer.
    NoService,
    Other(String),
}

impl std::fmt::Display for DiskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAuthorized => write!(f, "the system didn't allow it"),
            Self::Cancelled => write!(f, "it was cancelled"),
            Self::Busy => write!(f, "files on it are in use"),
            Self::WrongPassphrase => write!(f, "that passphrase isn't right"),
            Self::Changed => write!(f, "it's been taken out, or swapped for another"),
            Self::NoService => write!(f, "udisks2 isn't running"),
            Self::Other(why) => write!(f, "{why}"),
        }
    }
}

/// udisks2's errors, by name, in words. `unlocking` is for errors from `Unlock`, where a plain
/// failure nearly always means the passphrase.
fn disk_error(e: zbus::Error, unlocking: bool) -> DiskError {
    match &e {
        zbus::Error::MethodError(name, message, _) => {
            let name = name.as_str();
            let message = message.clone().unwrap_or_default();
            match name.strip_prefix("org.freedesktop.UDisks2.Error.") {
                Some("NotAuthorizedDismissed") => DiskError::Cancelled,
                Some(n) if n.starts_with("NotAuthorized") => DiskError::NotAuthorized,
                Some("DeviceBusy") => DiskError::Busy,
                Some("Failed")
                    if unlocking
                        && (message.contains("passphrase")
                            || message.contains("not permitted")
                            || message.contains("No key available")) =>
                {
                    DiskError::WrongPassphrase
                }
                // Unmounting something busy can come back as a plain failure.
                Some("Failed")
                    if message.contains("target is busy") || message.contains("is busy") =>
                {
                    DiskError::Busy
                }
                _ if name.starts_with("org.freedesktop.DBus.Error.ServiceUnknown")
                    || name.starts_with("org.freedesktop.DBus.Error.NameHasNoOwner") =>
                {
                    DiskError::NoService
                }
                _ if name == "org.freedesktop.DBus.Error.UnknownObject"
                    || name == "org.freedesktop.DBus.Error.UnknownMethod" =>
                {
                    DiskError::Changed
                }
                _ => DiskError::Other(if message.is_empty() {
                    name.to_string()
                } else {
                    message
                }),
            }
        }
        zbus::Error::InputOutput(_) | zbus::Error::Handshake(_) | zbus::Error::Address(_) => {
            DiskError::NoService
        }
        _ => DiskError::Other(e.to_string()),
    }
}

/// Whether udisks2 refused a call before doing anything: polkit said no, or the device was busy.
/// Told by the error's name only, never its message.
fn refused_before_starting(e: &zbus::Error) -> bool {
    let zbus::Error::MethodError(name, ..) = e else {
        return false;
    };
    let name = name.as_str();
    name.starts_with("org.freedesktop.UDisks2.Error.NotAuthorized")
        || name == "org.freedesktop.UDisks2.Error.DeviceBusy"
}

/// Options for each call: polkit may ask the user, rather than just saying no.
fn options() -> HashMap<&'static str, Variant<'static>> {
    HashMap::from([("auth.no_user_interaction", Variant::from(false))])
}

/// udisks2 on one bus connection, for calls that may wait on a person at polkit's prompt.
pub struct Udisks {
    bus: Bus,
    /// The kernel's command line, for the device the system booted from. Test seam: another file.
    cmdline: PathBuf,
    /// Where sysfs is, for what's built on each block. Test seam: a folder made to look like it.
    sysfs: PathBuf,
}

/// Busy filesystems are tried this many times, this far apart: a second in all.
const UNMOUNT_TRIES: u32 = 5;
const UNMOUNT_RETRY: Duration = Duration::from_millis(250);

/// Long enough for someone to answer polkit's password prompt.
pub const ACTION_LIMIT: Duration = Duration::from_secs(600);

impl Udisks {
    pub fn new(bus: Bus) -> Self {
        Self {
            bus,
            cmdline: PathBuf::from("/proc/cmdline"),
            sysfs: PathBuf::from("/sys"),
        }
    }

    /// Test seam: reads what's built on each block from `root`, laid out as /sys, instead.
    pub fn with_sysfs(mut self, root: PathBuf) -> Self {
        self.sysfs = root;
        self
    }

    /// Test seam: reads the kernel's command line from `file` instead.
    pub fn with_cmdline(mut self, file: PathBuf) -> Self {
        self.cmdline = file;
        self
    }

    pub fn connect(address: &str) -> Result<Self, DiskError> {
        Self::connect_with_limit(address, ACTION_LIMIT)
    }

    /// Test seam: calls that take longer than `limit` fail, as a hung udisks2's would.
    pub fn connect_with_limit(address: &str, limit: Duration) -> Result<Self, DiskError> {
        Bus::connect_with_limit(address, limit)
            .map(Self::new)
            .map_err(|e| disk_error(e, false))
    }

    pub fn bus(&self) -> &Bus {
        &self.bus
    }

    pub fn snapshot(&self) -> Result<Snapshot, DiskError> {
        let objects: Objects = self
            .bus
            .call(
                SERVICE,
                ROOT,
                "org.freedesktop.DBus.ObjectManager",
                "GetManagedObjects",
                &(),
            )
            .map_err(|e| disk_error(e, false))?;
        let mut s = Snapshot::from_objects(&objects);
        let cmdline = match self.cmdline.as_path() {
            p if p == std::path::Path::new("/proc/cmdline") => proc_cmdline().to_string(),
            p => String::from_utf8_lossy(&std::fs::read(p).unwrap_or_default()).into_owned(),
        };
        s.boot = boot_devices(&cmdline, resolve_dev);
        // Only blocks on a drive, a handful, and only when udisks2 says something changed.
        s.holders = Some(
            s.blocks
                .values()
                .filter(|b| s.drives.contains_key(&b.drive))
                .map(|b| (b.path.clone(), holders_of(&self.sysfs, b.devnum)))
                .collect(),
        );
        Ok(s)
    }

    /// The snapshot, once it's been checked that `volume`'s drive is still the one it was.
    fn checked(&self, volume: &Volume) -> Result<Snapshot, DiskError> {
        let now = self.snapshot()?;
        if !now.same_drive(&volume.drive, &volume.identity)
            || !now.blocks.contains_key(&volume.block)
        {
            return Err(DiskError::Changed);
        }
        Ok(now)
    }

    fn call<R>(
        &self,
        path: &str,
        interface: &str,
        method: &str,
        body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
        unlocking: bool,
    ) -> Result<R, DiskError>
    where
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        self.bus
            .call(SERVICE, path, &format!("{PREFIX}{interface}"), method, body)
            .map_err(|e| disk_error(e, unlocking))
    }

    /// Unmounts a block. A program that was just told to let go of a folder on it, like this
    /// app's own window, can take a moment to, so a busy filesystem gets a few more tries.
    fn unmount_block(&self, block: &str) -> Result<(), DiskError> {
        let mut tries = UNMOUNT_TRIES;
        loop {
            match self.call::<()>(block, "Filesystem", "Unmount", &(options(),), false) {
                Err(DiskError::Busy) if tries > 1 => {
                    tries -= 1;
                    std::thread::sleep(UNMOUNT_RETRY);
                }
                other => return other,
            }
        }
    }

    /// Mounts a block, and says where. If something else, like an automounter, got there
    /// first, that's where it is.
    fn mount_block(&self, block: &str) -> Result<PathBuf, DiskError> {
        match self.call::<String>(block, "Filesystem", "Mount", &(options(),), false) {
            Ok(at) => Ok(PathBuf::from(at)),
            Err(e) => match self
                .snapshot()
                .ok()
                .and_then(|s| s.blocks.get(block)?.mount_points.as_ref()?.first().cloned())
            {
                Some(at) => Ok(at),
                None => Err(e),
            },
        }
    }

    /// Mounts a volume that isn't locked, and says where.
    pub fn mount(&self, volume: &Volume) -> Result<PathBuf, DiskError> {
        let now = self.checked(volume)?;
        if let Some(at) = now
            .blocks
            .get(&volume.block)
            .and_then(|b| b.mount_points.as_ref()?.first().cloned())
        {
            return Ok(at);
        }
        self.mount_block(&volume.block)
    }

    /// Unlocks an encrypted volume with its passphrase and mounts what's inside, and says where.
    pub fn unlock(&self, volume: &Volume, passphrase: &str) -> Result<PathBuf, DiskError> {
        self.checked(volume)?;
        let cleartext: OwnedObjectPath = self.call(
            &volume.block,
            "Encrypted",
            "Unlock",
            &(passphrase, options()),
            true,
        )?;
        // The contents' filesystem can take a moment to show up after the unlock returns.
        let mut tries = 0;
        let mounted = loop {
            match self.mount_block(cleartext.as_str()) {
                Err(DiskError::Changed) if tries < 20 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(50));
                }
                // Something other than a filesystem inside, like LVM: there's nothing here to open.
                Err(DiskError::Changed) => {
                    break Err(DiskError::Other(
                        "there's nothing on it that can be opened".into(),
                    ));
                }
                other => break other,
            }
        };
        // Unlocked but not opened, it's locked again rather than left open.
        if mounted.is_err() {
            let _ = self.call::<()>(&volume.block, "Encrypted", "Lock", &(options(),), false);
        }
        mounted
    }

    /// Unmounts a volume, and locks it again if it was encrypted.
    pub fn unmount(&self, volume: &Volume) -> Result<(), DiskError> {
        let now = self.checked(volume)?;
        let Some(block) = now.blocks.get(&volume.block) else {
            return Err(DiskError::Changed);
        };
        if block.mount_points.as_ref().is_some_and(|m| !m.is_empty()) {
            self.unmount_block(&block.path)?;
        }
        if block.crypto_backing != NONE && now.blocks.contains_key(&block.crypto_backing) {
            self.call::<()>(
                &block.crypto_backing,
                "Encrypted",
                "Lock",
                &(options(),),
                false,
            )?;
        }
        Ok(())
    }

    /// Unmounts everything on a drive and locks what's encrypted.
    fn release(&self, now: &Snapshot, drive: &str) -> Result<(), DiskError> {
        let blocks = now.on_drive(drive);
        // What's inside an encrypted volume comes out first, then the volume can be locked.
        let mut order: Vec<&Block> = blocks.clone();
        order.sort_by_key(|b| b.crypto_backing == NONE || b.crypto_backing.is_empty());
        for b in &order {
            if b.mount_points.as_ref().is_some_and(|m| !m.is_empty()) {
                self.unmount_block(&b.path)?;
            }
        }
        for b in &blocks {
            if matches!(b.encrypted, Some(Some(_))) {
                self.call::<()>(&b.path, "Encrypted", "Lock", &(options(),), false)?;
            }
        }
        Ok(())
    }

    /// Unmounts everything on the volume's drive, locks what's encrypted, then ejects the media
    /// if the drive can, and powers the drive off if it can, so it's safe to pull out.
    pub fn eject(&self, volume: &Volume) -> Result<(), DiskError> {
        let now = self.checked(volume)?;
        self.release(&now, &volume.drive)?;
        let Some(drive) = now.drives.get(&volume.drive) else {
            return Err(DiskError::Changed);
        };
        // Ejecting opens a tray or lets a card go. Powering off then makes it safe to pull out,
        // and a drive that can be powered off doesn't need its eject to have worked.
        let mut ejected = false;
        if drive.ejectable {
            match self.call::<()>(&drive.path, "Drive", "Eject", &(options(),), false) {
                Ok(()) => ejected = true,
                // A no at polkit's prompt is a no to all of it.
                Err(DiskError::Cancelled) => return Err(DiskError::Cancelled),
                Err(e) if !drive.can_power_off => return Err(e),
                Err(_) => {}
            }
        }
        if drive.can_power_off {
            match self.call::<()>(&drive.path, "Drive", "PowerOff", &(options(),), false) {
                // Ejected, and gone before it could be powered off: that's done too.
                Err(DiskError::Changed) if ejected => {}
                other => other?,
            }
        }
        Ok(())
    }

    /// The program udisks2 is missing to make `kind`, if it is. A udisks2 too old to say is
    /// taken at its word when it formats.
    fn missing(&self, kind: FsKind) -> Option<String> {
        match self.call::<(bool, String)>(MANAGER, "Manager", "CanFormat", &(kind.udisks(),), false)
        {
            Ok((false, utility)) => Some(utility),
            _ => None,
        }
    }

    /// Whether udisks2 is 2.10 or newer, which passes `mkfs-args` on to mkfs. Read from its
    /// Manager's Version; nothing is formatted to find out.
    fn takes_mkfs_args(&self) -> bool {
        let Ok(v) = self.bus.call::<_, OwnedVariant>(
            SERVICE,
            MANAGER,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(format!("{PREFIX}Manager"), "Version"),
        ) else {
            return false;
        };
        let Variant::Str(v) = &*v else { return false };
        let mut n = v.as_str().split('.').map(|p| p.parse::<u32>().unwrap_or(0));
        (n.next().unwrap_or(0), n.next().unwrap_or(0)) >= (2, 10)
    }

    /// The volume's drive, and what's on it, once it's been checked that it can be formatted.
    pub fn look_to_format(&self, volume: &Volume) -> Result<FormatTarget, DiskError> {
        let now = self.checked(volume)?;
        if let Some(why) = now.format_refusal(&volume.drive) {
            return Err(DiskError::Other(why.to_string()));
        }
        let (Some(drive), Some(whole)) =
            (now.drives.get(&volume.drive), now.whole_disk(&volume.drive))
        else {
            return Err(DiskError::Changed);
        };
        let parts = now
            .parts(&volume.drive)
            .into_iter()
            .map(|(p, inside)| {
                let shown = inside.unwrap_or(p);
                let label = [&shown.label, &shown.hint_name, &p.label, &p.hint_name]
                    .into_iter()
                    .find(|l| !l.is_empty())
                    .cloned();
                // What's stored, as the filesystem says, when it's mounted to ask.
                let stored = shown
                    .mount_points
                    .as_ref()
                    .and_then(|m| m.first())
                    .and_then(|at| rustix::fs::statvfs(at).ok())
                    .map(|s| (s.f_blocks - s.f_bfree.min(s.f_blocks)).saturating_mul(s.f_frsize));
                Part {
                    label,
                    size: p.size,
                    stored,
                    locked: p.encrypted == Some(None),
                }
            })
            .collect();
        let model = [drive.vendor.as_str(), drive.model.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let mut missing: Vec<(FsKind, String)> = FsKind::ALL
            .into_iter()
            .filter_map(|k| {
                self.missing(k)
                    .map(|u| (k, format!("needs the {} package", package_for(&u))))
            })
            .collect();
        let mkfs_args = self.takes_mkfs_args();
        // Without asking for FAT32, a drive this small would get FAT16.
        // The partition it makes: from 1 MiB in, short of the GPT's backup at the end.
        let partition = drive.size.saturating_sub(PARTITION_SLACK);
        if !mkfs_args
            && partition < FAT32_LEAST
            && !missing.iter().any(|(k, _)| *k == FsKind::Fat32)
        {
            missing.push((
                FsKind::Fat32,
                "needs udisks2 2.10 or newer on a drive under 512 MiB".into(),
            ));
        }
        Ok(FormatTarget {
            drive: drive.path.clone(),
            identity: volume.identity.clone(),
            whole: whole.path.clone(),
            model,
            size: drive.size,
            parts,
            missing,
            mkfs_args,
        })
    }

    /// Erases the whole drive and makes one partition of `kind` filling it, named `label` (as
    /// `FsKind::label` gives it), then mounts it and says where. It unmounts and locks what's
    /// on the drive first, writes a new GPT partition table, then makes the partition from 1 MiB
    /// in. `step` hears each step as it starts, and saying no before the erasing stops it there;
    /// after that it can't be stopped. polkit asks once, at the erasing, and that wait is inside
    /// udisks2's `Block.Format`: nothing on this side can close its prompt.
    ///
    /// A drive that's changed, or can't be formatted now, is left alone. That's checked before
    /// anything is unmounted, and again after, as unmounting can take seconds. "The same drive"
    /// is its udisks2 Id, size and when its media went in: two sticks of one make with no serial
    /// number can have the same Id, and one swapped for the other while the drive was
    /// unmounting, with the same size, would pass.
    ///
    /// When it stops or fails before the erasing, what was mounted is mounted again, and the
    /// failure says whether it all was.
    pub fn format(
        &self,
        target: &FormatTarget,
        kind: FsKind,
        label: &str,
        step: &mut dyn FnMut(FormatStep) -> bool,
    ) -> Result<Option<PathBuf>, FormatFailed> {
        let check = |now: &Snapshot| -> Result<(), DiskError> {
            if !now.same_drive(&target.drive, &target.identity)
                || now.whole_disk(&target.drive).map(|b| b.path.as_str())
                    != Some(target.whole.as_str())
            {
                return Err(DiskError::Changed);
            }
            match now.format_refusal(&target.drive) {
                Some(why) => Err(DiskError::Other(why.to_string())),
                None => Ok(()),
            }
        };
        let now = self.snapshot().map_err(FormatFailed::before_erasing)?;
        check(&now).map_err(FormatFailed::before_erasing)?;
        if !step(FormatStep::Unmounting) {
            return Err(FormatFailed::before_erasing(DiskError::Cancelled));
        }
        // What's mounted now, to mount again if it goes no further. Unlocked contents can't be.
        let blocks = now.on_drive(&target.drive);
        let mounted: Vec<String> = blocks
            .iter()
            .filter(|b| b.crypto_backing.is_empty() || b.crypto_backing == NONE)
            .filter(|b| b.mount_points.as_ref().is_some_and(|m| !m.is_empty()))
            .map(|b| b.path.clone())
            .collect();
        let unlocked = blocks.iter().any(|b| matches!(b.encrypted, Some(Some(_))));
        // Mounted again only if it's still the same drive and the same blocks on it: after a
        // stick's been swapped, a block's path can be another stick's.
        let undo = |error: DiskError| {
            let same = self
                .snapshot()
                .ok()
                .filter(|s| s.same_drive(&target.drive, &target.identity));
            let mut all = !unlocked;
            for b in &mounted {
                let there = same
                    .as_ref()
                    .is_some_and(|s| s.blocks.get(b).is_some_and(|x| x.drive == target.drive));
                all &= there && self.mount_block(b).is_ok();
            }
            FormatFailed {
                error,
                left: Left::Untouched,
                left_unmounted: !all,
            }
        };
        self.release(&now, &target.drive).map_err(undo)?;
        // Unmounting can take a while, and the drive can change meanwhile.
        let again = self.snapshot().map_err(undo)?;
        check(&again).map_err(|e| {
            undo(match e {
                DiskError::Other(why) => {
                    DiskError::Other(format!("{why}, which changed while it was being unmounted"))
                }
                e => e,
            })
        })?;
        if !step(FormatStep::Erasing) {
            return Err(undo(DiskError::Cancelled));
        }
        // Only udisks2's own refusals before it begins, by their error names (polkit's
        // NotAuthorized*, or DeviceBusy), leave it untouched. Any other failure, like a timeout,
        // the drive going, or a plain Failed whatever its message says, can come partway through.
        if let Err(e) = self.bus.call::<_, ()>(
            SERVICE,
            &target.whole,
            &format!("{PREFIX}Block"),
            "Format",
            &("gpt", options()),
        ) {
            let untouched = refused_before_starting(&e);
            let error = disk_error(e, false);
            return Err(if untouched {
                undo(error)
            } else {
                FormatFailed {
                    error,
                    left: Left::MaybeErased,
                    left_unmounted: true,
                }
            });
        }
        step(FormatStep::Making);
        let mut made = options();
        made.insert("label", Variant::from(label.to_string()));
        // On ext4, the drive's top folder is made the user's, or nothing could be put on it.
        if kind == FsKind::Ext4 {
            made.insert("take-ownership", Variant::from(true));
        }
        // FAT32 as such, where udisks2 passes it on; otherwise mkfs.fat's own pick, which is
        // FAT32 from 512 MiB (smaller drives aren't offered FAT32 then).
        if kind == FsKind::Fat32 && target.mkfs_args {
            made.insert("mkfs-args", Variant::from(vec!["-F", "32"]));
        }
        let created: OwnedObjectPath = self
            .call(
                &target.whole,
                "PartitionTable",
                "CreatePartitionAndFormat",
                &(
                    1u64 << 20,
                    0u64,
                    kind.partition_type(),
                    "",
                    options(),
                    kind.udisks(),
                    made,
                ),
                false,
            )
            .map_err(|error| {
                // The partition can be made and its filesystem then fail, as when mkfs is missing.
                let partitioned = self
                    .snapshot()
                    .is_ok_and(|s| s.blocks.values().any(|b| b.partition_of == target.whole));
                FormatFailed {
                    error,
                    left: if partitioned {
                        Left::Unformatted
                    } else {
                        Left::Erased
                    },
                    left_unmounted: true,
                }
            })?;
        step(FormatStep::Opening);
        // It's formatted. Its filesystem can take a moment to show, and not opening it isn't
        // worth more than saying it's done.
        for _ in 0..20 {
            match self.mount_block(created.as_str()) {
                Ok(at) => return Ok(Some(at)),
                Err(DiskError::Changed) => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(value: Variant<'static>) -> OwnedVariant {
        value.try_into().unwrap()
    }

    fn props(list: Vec<(&str, OwnedVariant)>) -> Properties {
        list.into_iter()
            .map(|(k, val)| (k.to_string(), val))
            .collect()
    }

    fn object(objects: &mut Objects, path: &str, interfaces: Vec<(&str, Properties)>) {
        let path = OwnedObjectPath::try_from(format!("{ROOT}/{path}")).unwrap();
        objects.insert(
            path,
            interfaces
                .into_iter()
                .map(|(i, p)| (format!("{PREFIX}{i}"), p))
                .collect(),
        );
    }

    fn drive(objects: &mut Objects, name: &str, id: &str, removable: bool) {
        // Internal disks can often be powered off too, which doesn't make them removable.
        object(
            objects,
            &format!("drives/{name}"),
            vec![(
                "Drive",
                props(vec![
                    ("Id", v(Variant::from(id.to_string()))),
                    ("Size", v(Variant::U64(32_000_000_000))),
                    ("Removable", v(Variant::Bool(removable))),
                    ("CanPowerOff", v(Variant::Bool(true))),
                    (
                        "ConnectionBus",
                        v(Variant::from(
                            if removable { "usb" } else { "" }.to_string(),
                        )),
                    ),
                    ("TimeMediaDetected", v(Variant::U64(1000))),
                ]),
            )],
        );
    }

    fn block(name: &str, drive: &str, label: &str, usage: &str, hint_system: bool) -> Properties {
        let drive_path = if drive == "/" {
            "/".to_string()
        } else {
            format!("{ROOT}/drives/{drive}")
        };
        props(vec![
            (
                "Drive",
                v(Variant::from(
                    OwnedObjectPath::try_from(drive_path).unwrap(),
                )),
            ),
            ("IdLabel", v(Variant::from(label.to_string()))),
            ("IdUsage", v(Variant::from(usage.to_string()))),
            ("Size", v(Variant::U64(16_000_000_000))),
            ("HintSystem", v(Variant::Bool(hint_system))),
            ("HintIgnore", v(Variant::Bool(false))),
            (
                "CryptoBackingDevice",
                v(Variant::from(
                    OwnedObjectPath::try_from(if name.starts_with("dm") {
                        format!("{ROOT}/block_devices/sdb2")
                    } else {
                        "/".to_string()
                    })
                    .unwrap(),
                )),
            ),
        ])
    }

    fn partition_of(table: &str) -> Properties {
        props(vec![(
            "Table",
            v(Variant::from(
                OwnedObjectPath::try_from(format!("{ROOT}/block_devices/{table}")).unwrap(),
            )),
        )])
    }

    fn mounts(points: &[&str]) -> Properties {
        let list: Vec<Vec<u8>> = points
            .iter()
            .map(|p| [p.as_bytes(), b"\0"].concat())
            .collect();
        props(vec![("MountPoints", v(Variant::from(list)))])
    }

    /// A machine with its own disk, a USB stick with two partitions (one mounted), and an
    /// encrypted partition, as `unlocked` says.
    fn machine(unlocked: bool) -> Objects {
        let mut o = Objects::new();
        drive(&mut o, "Internal", "Samsung-SSD", false);
        drive(&mut o, "Stick", "Kingston-DataTraveler-1234", true);
        object(
            &mut o,
            "block_devices/nvme0n1p1",
            vec![
                (
                    "Block",
                    block("nvme0n1p1", "Internal", "", "filesystem", true),
                ),
                ("Filesystem", mounts(&["/boot"])),
            ],
        );
        object(
            &mut o,
            "block_devices/sdb",
            vec![
                ("Block", block("sdb", "Stick", "", "", false)),
                ("PartitionTable", props(vec![])),
            ],
        );
        object(
            &mut o,
            "block_devices/sdb1",
            vec![
                (
                    "Block",
                    block("sdb1", "Stick", "PHOTOS", "filesystem", false),
                ),
                ("Filesystem", mounts(&["/run/media/me/PHOTOS"])),
                ("Partition", partition_of("sdb")),
            ],
        );
        let cleartext = if unlocked {
            format!("{ROOT}/block_devices/dm_2d1")
        } else {
            "/".to_string()
        };
        object(
            &mut o,
            "block_devices/sdb2",
            vec![
                ("Block", block("sdb2", "Stick", "", "crypto", false)),
                (
                    "Encrypted",
                    props(vec![(
                        "CleartextDevice",
                        v(Variant::from(OwnedObjectPath::try_from(cleartext).unwrap())),
                    )]),
                ),
                ("Partition", partition_of("sdb")),
            ],
        );
        object(
            &mut o,
            "block_devices/sdb3",
            vec![
                (
                    "Block",
                    block("sdb3", "Stick", "SPARE", "filesystem", false),
                ),
                ("Filesystem", mounts(&[])),
                ("Partition", partition_of("sdb")),
            ],
        );
        if unlocked {
            object(
                &mut o,
                "block_devices/dm_2d1",
                vec![
                    (
                        "Block",
                        block("dm_2d1", "/", "SECRETS", "filesystem", false),
                    ),
                    ("Filesystem", mounts(&["/run/media/me/SECRETS"])),
                ],
            );
        }
        object(
            &mut o,
            "block_devices/loop0",
            vec![
                ("Block", block("loop0", "/", "snap", "filesystem", false)),
                ("Filesystem", mounts(&["/snap/x"])),
            ],
        );
        o
    }

    #[test]
    fn the_sidebar_gets_removable_volumes_and_not_the_system() {
        let s = Snapshot::from_objects(&machine(false));
        let volumes = s.volumes();
        let shown: Vec<(Option<&str>, Option<&str>, bool, bool)> = volumes
            .iter()
            .map(|v| {
                (
                    v.label.as_deref(),
                    v.mount.as_ref().and_then(|m| m.to_str()),
                    v.locked,
                    v.removable,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (Some("PHOTOS"), Some("/run/media/me/PHOTOS"), false, true),
                (None, None, true, true),
                (Some("SPARE"), None, false, true)
            ]
        );
        let photos = &s.volumes()[0];
        assert_eq!(
            photos.identity,
            Identity {
                id: "Kingston-DataTraveler-1234".into(),
                size: 32_000_000_000,
                media_detected: 1000
            }
        );
        assert!(photos.block.ends_with("/sdb1") && photos.drive.ends_with("/drives/Stick"));
    }

    #[test]
    fn an_internal_disk_that_can_power_off_gets_no_eject_button() {
        let mut o = machine(false);
        drive(&mut o, "Data", "WD-Blue", false);
        object(
            &mut o,
            "block_devices/sdc1",
            vec![
                ("Block", block("sdc1", "Data", "DATA", "filesystem", false)),
                ("Filesystem", mounts(&["/run/media/me/DATA"])),
            ],
        );
        let s = Snapshot::from_objects(&o);
        let data = s
            .volumes()
            .into_iter()
            .find(|v| v.label.as_deref() == Some("DATA"))
            .unwrap();
        assert!(
            !data.removable,
            "shown, as udisks2 doesn't call it the system's, but it doesn't come out"
        );
        assert!(
            s.volumes()
                .iter()
                .filter(|v| v.label.as_deref() != Some("DATA"))
                .all(|v| v.removable),
            "the USB stick does"
        );
    }

    #[test]
    fn an_unlocked_volume_shows_as_what_is_inside() {
        let s = Snapshot::from_objects(&machine(true));
        let volumes = s.volumes();
        let labels: Vec<Option<&str>> = volumes.iter().map(|v| v.label.as_deref()).collect();
        assert_eq!(
            labels,
            [Some("SECRETS"), Some("PHOTOS"), Some("SPARE")],
            "the locked one is gone, and its contents show"
        );
        let secrets = &s.volumes()[0];
        assert!(
            secrets.drive.ends_with("/drives/Stick"),
            "on the stick it's really on"
        );
        assert!(!secrets.locked && secrets.removable && secrets.unlocked);
        assert!(!s.volumes()[1].unlocked, "a plain one isn't");
        assert_eq!(
            s.blocks[&format!("{ROOT}/block_devices/sdb2")].encrypted,
            Some(Some(format!("{ROOT}/block_devices/dm_2d1")))
        );
    }

    #[test]
    fn the_same_drive_is_more_than_the_same_path() {
        let before = Snapshot::from_objects(&machine(false));
        let picked = before.volumes()[0].clone();
        assert!(before.same_drive(&picked.drive, &picked.identity));
        let mut swapped = machine(false);
        drive(&mut swapped, "Stick", "SanDisk-Ultra-9999", true);
        assert!(
            !Snapshot::from_objects(&swapped).same_drive(&picked.drive, &picked.identity),
            "another stick at the same path"
        );
        let mut gone = machine(false);
        gone.retain(|p, _| !p.as_str().ends_with("/Stick"));
        assert!(!Snapshot::from_objects(&gone).same_drive(&picked.drive, &picked.identity));
    }

    #[test]
    fn only_a_removable_drive_the_system_does_not_use_can_be_formatted() {
        let stick = format!("{ROOT}/drives/Stick");
        let s = Snapshot::from_objects(&machine(true));
        assert_eq!(s.format_refusal(&stick), None);
        assert!(
            s.volumes().iter().all(|v| v.formattable),
            "the stick's volumes offer it"
        );
        assert_eq!(
            s.whole_disk(&stick).map(|b| b.path.as_str()),
            Some(format!("{ROOT}/block_devices/sdb").as_str())
        );
        let parts: Vec<(&str, bool)> = s
            .parts(&stick)
            .iter()
            .map(|(p, inside)| {
                (
                    inside.map_or(p.label.as_str(), |i| i.label.as_str()),
                    p.encrypted.is_some(),
                )
            })
            .collect();
        assert_eq!(
            parts,
            [("PHOTOS", false), ("SECRETS", true), ("SPARE", false)],
            "each partition, an unlocked one by what's inside"
        );
        assert_eq!(
            s.format_refusal(&format!("{ROOT}/drives/Internal")),
            Some("it isn't a removable drive")
        );
        // An internal disk udisks2 doesn't call the system's still shows, but isn't offered.
        let mut o = machine(false);
        drive(&mut o, "Data", "WD-Blue", false);
        object(
            &mut o,
            "block_devices/sdc1",
            vec![
                ("Block", block("sdc1", "Data", "DATA", "filesystem", false)),
                ("Filesystem", mounts(&["/run/media/me/DATA"])),
            ],
        );
        let data = Snapshot::from_objects(&o)
            .volumes()
            .into_iter()
            .find(|v| v.label.as_deref() == Some("DATA"))
            .unwrap();
        assert!(!data.formattable);
        // A stick with anything of the system's on it: marked so, holding /boot, or swap.
        for (what, iface) in [
            ("system", None),
            ("boot", Some(("Filesystem", mounts(&["/boot"])))),
            ("efi", Some(("Filesystem", mounts(&["/boot/efi"])))),
            (
                "swap",
                Some(("Swapspace", props(vec![("Active", v(Variant::Bool(true)))]))),
            ),
        ] {
            let mut o = machine(false);
            let mut parts = vec![
                (
                    "Block",
                    block("sdb4", "Stick", "X", "other", what == "system"),
                ),
                ("Partition", partition_of("sdb")),
            ];
            parts.extend(iface);
            object(&mut o, "block_devices/sdb4", parts);
            let s = Snapshot::from_objects(&o);
            assert_eq!(
                s.format_refusal(&stick),
                Some("the system uses it"),
                "{what}"
            );
            assert!(
                s.volumes().iter().all(|v| !v.formattable),
                "{what}: no volume on it offers it"
            );
        }
        // Part of an LVM set.
        let mut o = machine(false);
        let mut pv = block("sdb4", "Stick", "", "raid", false);
        pv.insert("IdType".into(), v(Variant::from("LVM2_member".to_string())));
        object(&mut o, "block_devices/sdb4", vec![("Block", pv)]);
        assert_eq!(
            Snapshot::from_objects(&o).format_refusal(&stick),
            Some("it's part of a RAID or LVM set")
        );
    }

    #[test]
    fn an_extended_partition_is_not_told_twice() {
        let mut o = machine(false);
        object(
            &mut o,
            "block_devices/sdb4",
            vec![
                ("Block", block("sdb4", "Stick", "", "", false)),
                ("Partition", {
                    let mut p = partition_of("sdb");
                    p.insert("IsContainer".into(), v(Variant::Bool(true)));
                    p
                }),
            ],
        );
        object(
            &mut o,
            "block_devices/sdb5",
            vec![
                (
                    "Block",
                    block("sdb5", "Stick", "LOGICAL", "filesystem", false),
                ),
                ("Filesystem", mounts(&[])),
                ("Partition", partition_of("sdb")),
            ],
        );
        let s = Snapshot::from_objects(&o);
        let labels: Vec<&str> = s
            .parts(&format!("{ROOT}/drives/Stick"))
            .iter()
            .map(|(p, _)| p.label.as_str())
            .collect();
        assert_eq!(
            labels,
            ["PHOTOS", "", "SPARE", "LOGICAL"],
            "the logical partition, not its container"
        );
    }

    #[test]
    fn the_boot_device_is_read_from_the_command_line() {
        let none = |_: &std::path::Path| None;
        let boot = |c: &str| boot_devices(c, none);
        assert_eq!(
            boot("BOOT_IMAGE=/vmlinuz root=UUID=abcd rw quiet"),
            ["UUID=abcd"]
        );
        assert_eq!(
            boot("archisobasedir=arch archisodevice=UUID=2026-01-01 archisolabel=ARCH_202601"),
            ["UUID=2026-01-01", "LABEL=ARCH_202601"]
        );
        assert_eq!(
            boot("root=/dev/disk/by-partuuid/1234-02 root=/dev/sda2 root=PARTLABEL=linux"),
            ["PARTUUID=1234-02", "/dev/sda2", "PARTLABEL=linux"]
        );
        assert!(boot("rootflags=subvol=@ rootfstype=btrfs").is_empty());
        // Arch's search by UUID, and a search file only when it names a device.
        assert_eq!(
            boot(
                "archisosearchuuid=2026-01-01-10-00 archisosearchfilename=/boot/x.uuid archisosearchfilename=/dev/sdc1"
            ),
            ["UUID=2026-01-01-10-00", "/dev/sdc1"]
        );
        // Quotes round the whole parameter, or round a value with spaces, as the kernel reads them.
        assert_eq!(boot("quiet \"root=UUID=x\" splash"), ["UUID=x"]);
        assert_eq!(boot("root=\"LABEL=my usb\" quiet"), ["LABEL=my usb"]);
        assert_eq!(kernel_params("a=\"b c\" \"d e\"  f"), ["a=b c", "d e", "f"]);
        // dracut's live: prefix, and escaped labels.
        assert_eq!(
            boot("root=live:CDLABEL=Fedora-WS-Live-41 rd.live.image"),
            ["LABEL=Fedora-WS-Live-41"]
        );
        assert_eq!(boot("root=live:UUID=abcd"), ["UUID=abcd"]);
        assert_eq!(
            boot("root=live:LABEL=my\\x20usb root=/dev/disk/by-label/my\\x20usb"),
            ["LABEL=my usb", "LABEL=my usb"]
        );
        // by-id and by-path links are followed to their device.
        let resolve = |p: &std::path::Path| {
            (p == std::path::Path::new("/dev/disk/by-id/usb-SanDisk_Ultra-0:0-part1"))
                .then(|| PathBuf::from("/dev/sdb1"))
        };
        assert_eq!(
            boot_devices(
                "root=/dev/disk/by-id/usb-SanDisk_Ultra-0:0-part1 archisodevice=/dev/disk/by-path/x",
                resolve
            ),
            ["/dev/sdb1", "/dev/disk/by-path/x"]
        );
        // A link name with `..` names nothing, and a link is only taken to a device under /dev.
        let anywhere = |_: &std::path::Path| Some(PathBuf::from("/dev/sdb1"));
        assert!(
            boot_devices(
                "root=/dev/disk/by-id/../../sdb1 archisodevice=/dev/disk/by-label/x/..",
                anywhere
            )
            .is_empty()
        );
        let scratch = crate::testutil::Scratch::new();
        std::os::unix::fs::symlink("/dev/null", scratch.path().join("to-dev")).unwrap();
        std::os::unix::fs::symlink(scratch.path(), scratch.path().join("elsewhere")).unwrap();
        assert_eq!(
            resolve_dev(&scratch.path().join("to-dev")),
            Some(PathBuf::from("/dev/null"))
        );
        assert_eq!(resolve_dev(&scratch.path().join("elsewhere")), None);
        // Matched against the blocks on a drive.
        let mut s = Snapshot::from_objects(&machine(false));
        let stick = format!("{ROOT}/drives/Stick");
        s.blocks
            .get_mut(&format!("{ROOT}/block_devices/sdb1"))
            .unwrap()
            .uuid = "ABCD-1234".into();
        s.boot = boot("root=UUID=abcd-1234");
        assert_eq!(
            s.format_refusal(&stick),
            Some("the running system started from it"),
            "a UUID in either case"
        );
        s.boot = boot("archisolabel=SPARE");
        assert_eq!(
            s.format_refusal(&stick),
            Some("the running system started from it")
        );
        s.blocks
            .get_mut(&format!("{ROOT}/block_devices/sdb3"))
            .unwrap()
            .device = Some("/dev/sdb3".into());
        s.boot = boot_devices("root=/dev/disk/by-id/usb-SanDisk_Ultra-0:0-part3", |_| {
            Some(PathBuf::from("/dev/sdb3"))
        });
        assert_eq!(
            s.format_refusal(&stick),
            Some("the running system started from it"),
            "a by-id link to it"
        );
        s.boot = boot("root=UUID=");
        assert_eq!(
            s.format_refusal(&stick),
            None,
            "an empty one matches nothing"
        );
    }

    #[test]
    fn a_device_built_on_the_stick_keeps_it_from_being_formatted() {
        // What's built on each block, read from a sysfs of its own.
        let sys = crate::testutil::Scratch::new();
        let dev = rustix::fs::makedev(8, 17);
        std::fs::create_dir_all(sys.path().join("dev/block/8:17/holders/dm-3")).unwrap();
        std::fs::create_dir_all(sys.path().join("dev/block/8:17/holders/loop0")).unwrap();
        std::fs::create_dir_all(sys.path().join("dev/block/8:18/holders")).unwrap();
        assert_eq!(
            holders_of(sys.path(), dev),
            Some(vec!["dm-3".to_string(), "loop0".to_string()])
        );
        assert_eq!(
            holders_of(sys.path(), rustix::fs::makedev(8, 18)),
            Some(vec![]),
            "none"
        );
        assert_eq!(
            holders_of(sys.path(), rustix::fs::makedev(8, 19)),
            None,
            "can't be read"
        );
        assert_eq!(holders_of(sys.path(), 0), None, "no device number");
        let stick = format!("{ROOT}/drives/Stick");
        let sdb1 = format!("{ROOT}/block_devices/sdb1");
        let refusal = |unlocked: bool, holder: &str, on: &str| {
            let mut s = Snapshot::from_objects(&machine(unlocked));
            if unlocked {
                s.blocks
                    .get_mut(&format!("{ROOT}/block_devices/dm_2d1"))
                    .unwrap()
                    .device = Some("/dev/dm-0".into());
            }
            // Every block on the stick read, with nothing built on it but `holder` on `on`.
            let mut held: BTreeMap<String, Option<Vec<String>>> = s
                .blocks
                .values()
                .filter(|b| b.drive == stick)
                .map(|b| (b.path.clone(), Some(vec![])))
                .collect();
            if !holder.is_empty() {
                held.insert(on.to_string(), Some(vec![holder.to_string()]));
            }
            s.holders = Some(held);
            s.format_refusal(&stick)
        };
        assert_eq!(refusal(false, "", ""), None, "nothing built on it");
        assert_eq!(
            refusal(false, "bcache0", &sdb1),
            Some("another device is built on it, as a live system's can be")
        );
        assert_eq!(
            refusal(false, "nbd0", &sdb1),
            Some("another device is built on it, as a live system's can be")
        );
        // Fails closed: a block on the stick /sys couldn't say about refuses it.
        let mut s = Snapshot::from_objects(&machine(false));
        let mut held: BTreeMap<String, Option<Vec<String>>> = s
            .blocks
            .values()
            .filter(|b| b.drive == stick)
            .map(|b| (b.path.clone(), Some(vec![])))
            .collect();
        held.insert(sdb1.clone(), None);
        s.holders = Some(held.clone());
        assert_eq!(
            s.format_refusal(&stick),
            Some("can't tell what's built on it")
        );
        held.remove(&sdb1);
        s.holders = Some(held);
        assert_eq!(
            s.format_refusal(&stick),
            Some("can't tell what's built on it"),
            "nor one it wasn't asked about"
        );
        // Ventoy's device-mapper device over a partition that isn't mounted.
        assert_eq!(
            refusal(false, "dm-3", &format!("{ROOT}/block_devices/sdb3")),
            Some("another device is built on it, as a live system's can be")
        );
        assert_eq!(
            refusal(false, "loop0", &sdb1),
            Some("another device is built on it, as a live system's can be")
        );
        assert_eq!(
            refusal(false, "md127", &sdb1),
            Some("it's part of a RAID or LVM set")
        );
        // The whole disk mapped, too.
        assert_eq!(
            refusal(false, "dm-1", &format!("{ROOT}/block_devices/sdb")),
            Some("another device is built on it, as a live system's can be")
        );
        // An unlocked encrypted partition's own contents are fine: they're locked first.
        assert_eq!(
            refusal(true, "dm-0", &format!("{ROOT}/block_devices/sdb2")),
            None
        );
        assert_eq!(
            refusal(true, "dm-5", &format!("{ROOT}/block_devices/sdb2")),
            Some("another device is built on it, as a live system's can be"),
            "another one isn't"
        );
    }

    /// The longest names `FsKind::label` takes are what the real mkfs tools take, and one more
    /// is refused by both, checked on image files in a scratch folder, never a device. A tool
    /// that isn't installed is skipped.
    #[test]
    fn name_limits_are_what_mkfs_takes() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        use std::process::Command;
        let scratch = crate::testutil::Scratch::new();
        let image = |name: &str, size: u64| {
            let p = scratch.path().join(name);
            std::fs::File::create(&p).unwrap().set_len(size).unwrap();
            p
        };
        let ok = |tool: &str, args: &[&str], img: &std::path::Path| {
            Command::new(tool)
                .args(args)
                .arg(img)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        let read = |tool: &str, img: &std::path::Path| {
            Command::new(tool)
                .arg(img)
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        };
        if std::path::Path::new("/usr/bin/mkfs.exfat").exists() {
            let img = image("exfat.img", 64 << 20);
            for (fits, longer) in [
                ("ABCDEFGHIJK", "ABCDEFGHIJKL"),
                ("ÉÉÉÉÉÉÉÉÉÉÉ", "ÉÉÉÉÉÉÉÉÉÉÉÉ"),
                ("😀😀😀😀😀", "😀😀😀😀😀😀"),
            ] {
                let name = FsKind::Exfat.label(fits).unwrap();
                assert!(ok("/usr/bin/mkfs.exfat", &["-L", &name], &img), "{fits}");
                assert!(
                    read("/usr/bin/exfatlabel", &img).ends_with(&name),
                    "{fits}: {}",
                    read("/usr/bin/exfatlabel", &img)
                );
                assert!(
                    FsKind::Exfat.label(longer).is_err()
                        && !ok("/usr/bin/mkfs.exfat", &["-L", longer], &img),
                    "{longer}"
                );
            }
        }
        if std::path::Path::new("/usr/bin/mkfs.fat").exists() {
            let img = image("fat.img", 600 << 20);
            for fits in ["ABCDEFGHIJK", "my-cam_(2)!", "A#$%&'@^`{}", "A ~ B"] {
                let name = FsKind::Fat32.label(fits).unwrap();
                assert!(
                    ok("/usr/bin/mkfs.fat", &["-F", "32", "-n", &name], &img),
                    "{fits}"
                );
                assert_eq!(read("/usr/bin/fatlabel", &img), name);
            }
            for longer in ["ABCDEFGHIJKL", "A.B", "A+B", "é"] {
                assert!(
                    FsKind::Fat32.label(longer).is_err()
                        && !ok("/usr/bin/mkfs.fat", &["-F", "32", "-n", longer], &img),
                    "{longer}"
                );
            }
            // mkfs.fat takes NO NAME, but writes it as no name at all.
            assert!(
                FsKind::Fat32.label("NO NAME").is_err()
                    && ok("/usr/bin/mkfs.fat", &["-F", "32", "-n", "NO NAME"], &img)
            );
            assert_eq!(read("/usr/bin/fatlabel", &img), "");
        }
        if std::path::Path::new("/usr/bin/mkfs.ext4").exists() {
            let img = image("ext4.img", 64 << 20);
            for (fits, longer) in [
                ("ABCDEFGHIJKLMNOP", "ABCDEFGHIJKLMNOPQ"),
                ("éééééééé", "éééééééééa"),
            ] {
                let name = FsKind::Ext4.label(fits).unwrap();
                assert!(
                    ok("/usr/bin/mkfs.ext4", &["-q", "-F", "-L", &name], &img),
                    "{fits}"
                );
                assert_eq!(read("/usr/bin/e2label", &img), name);
                // mkfs.ext4 cuts a longer one short rather than failing: refused here instead.
                assert!(FsKind::Ext4.label(longer).is_err(), "{longer}");
                assert!(ok("/usr/bin/mkfs.ext4", &["-q", "-F", "-L", longer], &img));
                assert_ne!(read("/usr/bin/e2label", &img), longer, "cut short");
            }
        }
    }

    #[test]
    fn names_fit_the_format() {
        assert_eq!(FsKind::Exfat.label("Holiday 26"), Ok("Holiday 26".into()));
        assert_eq!(
            FsKind::Exfat.label("Holiday photos"),
            Err("11 characters at most. This has 14.".into())
        );
        assert_eq!(
            FsKind::Exfat.label("😀😀😀😀😀😀"),
            Err("11 at most, emoji count 2. This has 12.".into()),
            "emoji count as 2, and it says so"
        );
        assert_eq!(
            FsKind::Exfat.label("Fotos férias"),
            Err("11 characters at most. This has 12.".into())
        );
        assert_eq!(
            FsKind::Exfat.label("Fotos féria"),
            Ok("Fotos féria".into()),
            "characters, not bytes"
        );
        assert_eq!(
            FsKind::Fat32.label("photos 2026"),
            Ok("PHOTOS 2026".into()),
            "in capitals"
        );
        assert_eq!(
            FsKind::Fat32.label("photos 20266"),
            Err("11 characters at most. This has 12.".into())
        );
        assert_eq!(
            FsKind::Fat32.label("fotos.old"),
            Err("“.” can't be used on FAT32.".into())
        );
        assert_eq!(
            FsKind::Fat32.label("férias"),
            Err("“é” can't be used on FAT32.".into())
        );
        assert_eq!(
            FsKind::Fat32.label("a+b"),
            Err("“+” can't be used on FAT32.".into())
        );
        assert_eq!(
            FsKind::Fat32.label("my-cam_(2)"),
            Ok("MY-CAM_(2)".into()),
            "every symbol FAT allows"
        );
        assert_eq!(
            FsKind::Fat32.label("no name"),
            Err("“NO NAME” means no name on FAT32.".into())
        );
        assert_eq!(
            FsKind::Exfat.label("NO NAME"),
            Ok("NO NAME".into()),
            "only FAT32 reads it so"
        );
        for kind in FsKind::ALL {
            assert_eq!(
                kind.label("   "),
                Err("No space at the start or end.".into()),
                "{kind:?}: spaces alone"
            );
            assert_eq!(
                kind.label(" a"),
                Err("No space at the start or end.".into())
            );
            assert_eq!(
                kind.label("a "),
                Err("No space at the start or end.".into())
            );
            assert!(kind.label("a b").is_ok());
        }
        assert_eq!(
            FsKind::Ext4.label("sixteen-letters!"),
            Ok("sixteen-letters!".into())
        );
        assert_eq!(
            FsKind::Ext4.label("dezasseis-férias"),
            Err("16 bytes at most. This has 17.".into())
        );
        assert_eq!(
            FsKind::Ext4.label("a/b"),
            Err("Names can't have “/”.".into())
        );
        assert_eq!(
            FsKind::Fat32.label(""),
            Ok(String::new()),
            "no name at all is fine"
        );
        assert_eq!(package_for("mkfs.exfat"), "exfatprogs");
        assert_eq!(package_for("mkfs.vfat"), "dosfstools");
        assert_eq!(package_for("mkfs.ext4"), "e2fsprogs");
    }

    #[test]
    fn udisks_errors_become_words() {
        let err = |name: &str, message: &str| {
            zbus::Error::MethodError(
                name.try_into().unwrap(),
                Some(message.to_string()),
                zbus::message::Message::method_call("/", "x")
                    .build(&())
                    .unwrap(),
            )
        };
        assert_eq!(
            disk_error(
                err("org.freedesktop.UDisks2.Error.NotAuthorizedCanObtain", ""),
                false
            ),
            DiskError::NotAuthorized
        );
        assert_eq!(
            disk_error(
                err("org.freedesktop.UDisks2.Error.NotAuthorizedDismissed", ""),
                false
            ),
            DiskError::Cancelled,
            "the user said no"
        );
        assert_eq!(
            disk_error(
                err("org.freedesktop.UDisks2.Error.DeviceBusy", "busy"),
                false
            ),
            DiskError::Busy
        );
        assert_eq!(
            disk_error(
                err(
                    "org.freedesktop.UDisks2.Error.Failed",
                    "Error unmounting: target is busy"
                ),
                false
            ),
            DiskError::Busy
        );
        assert_eq!(
            disk_error(
                err(
                    "org.freedesktop.UDisks2.Error.Failed",
                    "Failed to activate device: Incorrect passphrase."
                ),
                true
            ),
            DiskError::WrongPassphrase
        );
        assert_eq!(
            disk_error(
                err(
                    "org.freedesktop.UDisks2.Error.Failed",
                    "Failed to activate device: Incorrect passphrase."
                ),
                false
            ),
            DiskError::Other("Failed to activate device: Incorrect passphrase.".into())
        );
        assert_eq!(
            disk_error(err("org.freedesktop.DBus.Error.ServiceUnknown", ""), false),
            DiskError::NoService
        );
        assert_eq!(
            disk_error(err("org.freedesktop.DBus.Error.UnknownObject", ""), false),
            DiskError::Changed
        );
    }

    /// The stand-in udisks2 (`examples/udisks-standin.rs`) on a bus of its own, which
    /// scripts/test.sh builds before the tests.
    struct StandIn {
        child: std::process::Child,
        input: std::process::ChildStdin,
        output: std::io::BufReader<std::process::ChildStdout>,
        bus: crate::testutil::PrivateBus,
        root: crate::testutil::Scratch,
    }

    impl StandIn {
        fn start() -> Self {
            use std::io::BufRead;
            // scripts/test.sh says where it built it. Without that, it's beside the tests, where
            // cargo before 1.100 put them.
            let exe = std::env::var_os("GANNET_UDISKS_STANDIN").map_or_else(
                || {
                    std::env::current_exe()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .join("examples/udisks-standin")
                },
                std::path::PathBuf::from,
            );
            let bus = crate::testutil::PrivateBus::start();
            let root = crate::testutil::Scratch::new();
            let mut child = std::process::Command::new(&exe)
                .args([&bus.address, root.path().to_str().unwrap()])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap_or_else(|e| panic!("{}: {e}", exe.display()));
            let input = child.stdin.take().unwrap();
            let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ok", "the stand-in started");
            Self {
                child,
                input,
                output,
                bus,
                root,
            }
        }

        fn say(&mut self, command: &str) {
            use std::io::{BufRead, Write};
            writeln!(self.input, "{command}").unwrap();
            let mut line = String::new();
            self.output.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ok", "{command}");
        }

        /// udisks2 through it, reading the stand-in's own /sys.
        fn udisks(&self) -> Udisks {
            Udisks::connect(&self.bus.address)
                .unwrap()
                .with_sysfs(self.root.path().join(".sys"))
        }

        /// The formatting calls it was asked to make.
        fn asked(&mut self) -> Vec<String> {
            use std::io::{BufRead, Write};
            writeln!(self.input, "asked").unwrap();
            let mut out = Vec::new();
            loop {
                let mut line = String::new();
                self.output.read_line(&mut line).unwrap();
                match line.trim().strip_prefix("asked ") {
                    Some(a) => out.push(a.to_string()),
                    None => break assert_eq!(line.trim(), "ok"),
                }
            }
            out
        }
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn mounting_unlocking_and_ejecting_through_udisks() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mut standin = StandIn::start();
        standin.say("drive Stick Kingston-1234");
        standin.say("fs sdb1 Stick PHOTOS");
        standin.say("luks sdb2 Stick hunter2 SECRETS");
        let udisks = standin.udisks();
        let volumes = udisks.snapshot().unwrap().volumes();
        let labels: Vec<(Option<&str>, bool)> = volumes
            .iter()
            .map(|v| (v.label.as_deref(), v.locked))
            .collect();
        assert_eq!(labels, [(Some("PHOTOS"), false), (None, true)]);
        let (photos, secret) = (volumes[0].clone(), volumes[1].clone());
        // Mounting says where, and the snapshot agrees.
        let at = udisks.mount(&photos).unwrap();
        assert_eq!(at, standin.root.path().join("PHOTOS"));
        assert_eq!(
            udisks.snapshot().unwrap().volumes()[0].mount.as_ref(),
            Some(&at)
        );
        // Busy, then not.
        standin.say("busy sdb1");
        assert_eq!(udisks.unmount(&photos), Err(DiskError::Busy));
        standin.say("idle sdb1");
        // A folder left open keeps it in, as with the kernel, and one let go of a moment
        // later doesn't.
        let open = std::fs::File::open(&at).unwrap();
        assert_eq!(udisks.unmount(&photos), Err(DiskError::Busy));
        let letting_go = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(open);
        });
        udisks.unmount(&photos).unwrap();
        letting_go.join().unwrap();
        assert_eq!(udisks.snapshot().unwrap().volumes()[0].mount, None);
        // A wrong passphrase, then the right one, which mounts what's inside.
        assert_eq!(
            udisks.unlock(&secret, "nope"),
            Err(DiskError::WrongPassphrase)
        );
        let inside = udisks.unlock(&secret, "hunter2").unwrap();
        assert_eq!(inside, standin.root.path().join("SECRETS"));
        let now = udisks.snapshot().unwrap().volumes();
        let shown: Vec<(Option<&str>, bool)> = now
            .iter()
            .map(|v| (v.label.as_deref(), v.mount.is_some()))
            .collect();
        assert!(
            shown.contains(&(Some("SECRETS"), true)) && !now.iter().any(|v| v.locked),
            "unlocked shows as what's inside: {shown:?}"
        );
        // Unmounting the contents locks the volume again.
        let secrets = now
            .iter()
            .find(|v| v.label.as_deref() == Some("SECRETS"))
            .unwrap()
            .clone();
        udisks.unmount(&secrets).unwrap();
        assert!(
            udisks
                .snapshot()
                .unwrap()
                .volumes()
                .iter()
                .any(|v| v.locked),
            "locked again"
        );
        // Ejecting unmounts and locks everything on the drive, then it's gone.
        udisks.mount(&photos).unwrap();
        udisks.unlock(&secret, "hunter2").unwrap();
        udisks.eject(&photos).unwrap();
        let mut tries = 0;
        while !udisks.snapshot().unwrap().volumes().is_empty() && tries < 100 {
            tries += 1;
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            udisks.snapshot().unwrap().volumes().is_empty(),
            "powered off and gone"
        );
    }

    #[test]
    fn formatting_a_drive_through_udisks() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mut standin = StandIn::start();
        standin.say("drive Stick Kingston-1234");
        standin.say("model Stick SanDisk Ultra");
        standin.say("fs sdb1 Stick PHOTOS");
        standin.say("luks sdb2 Stick hunter2 SECRETS");
        let udisks = standin.udisks();
        let photos = udisks.snapshot().unwrap().volumes()[0].clone();
        assert!(photos.formattable);
        udisks.mount(&photos).unwrap();
        let secret = udisks
            .snapshot()
            .unwrap()
            .volumes()
            .into_iter()
            .find(|v| v.locked)
            .unwrap();
        udisks.unlock(&secret, "hunter2").unwrap();
        standin.say("lacks ext4 mkfs.ext4");
        let target = udisks.look_to_format(&photos).unwrap();
        assert_eq!(target.model, "SanDisk Ultra");
        assert_eq!(target.whole, format!("{ROOT}/block_devices/Stick"));
        let parts: Vec<(Option<&str>, bool, bool)> = target
            .parts
            .iter()
            .map(|p| (p.label.as_deref(), p.stored.is_some(), p.locked))
            .collect();
        assert_eq!(
            parts,
            [
                (Some("PHOTOS"), true, false),
                (Some("SECRETS"), true, false)
            ],
            "what's on it, and how much is stored where it's mounted"
        );
        assert_eq!(
            target.missing,
            [(FsKind::Ext4, "needs the e2fsprogs package".to_string())]
        );
        assert!(target.mkfs_args, "udisks2 2.12 takes mkfs-args");
        // Stopped before the erasing: nothing's asked of udisks2 but the unmounting, and PHOTOS is
        // mounted again. SECRETS can't be unlocked again without its passphrase, which is said.
        let mut steps = Vec::new();
        assert_eq!(
            udisks.format(&target, FsKind::Exfat, "NEW", &mut |s| {
                steps.push(s);
                s < FormatStep::Erasing
            }),
            Err(FormatFailed {
                error: DiskError::Cancelled,
                left: Left::Untouched,
                left_unmounted: true
            })
        );
        assert_eq!(steps, [FormatStep::Unmounting, FormatStep::Erasing]);
        assert!(standin.asked().is_empty());
        let mounted = |u: &Udisks| {
            u.snapshot()
                .unwrap()
                .volumes()
                .iter()
                .filter(|v| v.mount.is_some())
                .filter_map(|v| v.label.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(mounted(&udisks), ["PHOTOS"], "mounted again");
        // A no at polkit's prompt changes nothing: it's all mounted again.
        let target = udisks
            .look_to_format(&udisks.snapshot().unwrap().volumes()[0])
            .unwrap();
        standin.say("refuse");
        assert_eq!(
            udisks.format(&target, FsKind::Exfat, "NEW", &mut |_| true),
            Err(FormatFailed {
                error: DiskError::Cancelled,
                left: Left::Untouched,
                left_unmounted: false
            })
        );
        assert_eq!(udisks.snapshot().unwrap().volumes().len(), 2, "still there");
        assert_eq!(mounted(&udisks), ["PHOTOS"], "mounted again");
        // Formatted: everything was unmounted and locked first, the stand-in refusing otherwise,
        // then a new table and one partition, which is mounted.
        let mut steps = Vec::new();
        let at = udisks
            .format(&target, FsKind::Exfat, "Holiday", &mut |s| {
                steps.push(s);
                true
            })
            .unwrap();
        assert_eq!(
            steps,
            [
                FormatStep::Unmounting,
                FormatStep::Erasing,
                FormatStep::Making,
                FormatStep::Opening
            ]
        );
        assert_eq!(at, Some(standin.root.path().join("Holiday")));
        let now = udisks.snapshot().unwrap().volumes();
        let shown: Vec<(Option<&str>, bool)> = now
            .iter()
            .map(|v| (v.label.as_deref(), v.mount.is_some()))
            .collect();
        assert_eq!(shown, [(Some("Holiday"), true)]);
        assert_eq!(
            standin.asked(),
            [
                "Format Stick gpt auth.no_user_interaction=false",
                "Format Stick gpt auth.no_user_interaction=false",
                "CreatePartitionAndFormat Stick 1048576 0 ebd0a0a2-b9e5-4433-87c0-68b6b72699c7 \"\" exfat auth.no_user_interaction=false label=Holiday",
            ]
        );
        // ext4's top folder is made the user's.
        let target = udisks.look_to_format(&now[0]).unwrap();
        udisks
            .format(&target, FsKind::Ext4, "linux", &mut |_| true)
            .unwrap();
        assert!(standin.asked().last().unwrap().ends_with("0fc63daf-8483-4772-8e79-3d69d8477de4 \"\" ext4 auth.no_user_interaction=false label=linux take-ownership=true"));
        // FAT32 is asked for as such, where udisks2 passes mkfs-args on.
        let target = udisks
            .look_to_format(&udisks.snapshot().unwrap().volumes()[0])
            .unwrap();
        udisks
            .format(&target, FsKind::Fat32, "CAMERA", &mut |_| true)
            .unwrap();
        assert!(standin.asked().last().unwrap().ends_with("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7 \"\" vfat auth.no_user_interaction=false label=CAMERA mkfs-args=-F,32"), "{:?}", standin.asked());
        standin.say("version 2.9.5");
        let target = udisks
            .look_to_format(&udisks.snapshot().unwrap().volumes()[0])
            .unwrap();
        assert!(
            !target.mkfs_args && target.missing.iter().all(|(k, _)| *k != FsKind::Fat32),
            "an older udisks2 on a 16 GB drive: mkfs.fat picks FAT32 itself"
        );
        udisks
            .format(&target, FsKind::Fat32, "CAMERA", &mut |_| true)
            .unwrap();
        assert!(
            standin
                .asked()
                .last()
                .unwrap()
                .ends_with("vfat auth.no_user_interaction=false label=CAMERA"),
            "{:?}",
            standin.asked()
        );
        // Another stick in its place is left alone.
        standin.say("unplug Stick");
        std::thread::sleep(Duration::from_millis(100));
        standin.say("drive Stick SanDisk-9999");
        standin.say("fs sdb1 Stick OTHER");
        assert_eq!(
            udisks
                .format(&target, FsKind::Exfat, "X", &mut |_| true)
                .map_err(|f| f.error),
            Err(DiskError::Changed)
        );
        // A drive that isn't removable, or that the system uses, is never formatted.
        standin.say("internal Disk WD-1");
        standin.say("fs sdc1 Disk DATA");
        let data = udisks
            .snapshot()
            .unwrap()
            .volumes()
            .into_iter()
            .find(|v| v.label.as_deref() == Some("DATA"))
            .unwrap();
        assert!(!data.formattable);
        assert_eq!(
            udisks.look_to_format(&data),
            Err(DiskError::Other("it isn't a removable drive".into()))
        );
        let other = udisks
            .snapshot()
            .unwrap()
            .volumes()
            .into_iter()
            .find(|v| v.label.as_deref() == Some("OTHER"))
            .unwrap();
        let target = udisks.look_to_format(&other).unwrap();
        standin.say("at sdb1 /boot");
        assert_eq!(
            udisks
                .format(&target, FsKind::Exfat, "X", &mut |_| true)
                .map_err(|f| f.error),
            Err(DiskError::Other("the system uses it".into()))
        );
        assert_eq!(standin.asked().len(), 9, "nothing more was asked");
    }

    /// The format in a thread of its own, so the stand-in can be told things while it unmounts.
    fn format_meanwhile(
        standin: &StandIn,
        target: FormatTarget,
    ) -> std::thread::JoinHandle<Result<Option<PathBuf>, FormatFailed>> {
        let (address, sys) = (
            standin.bus.address.clone(),
            standin.root.path().join(".sys"),
        );
        std::thread::spawn(move || {
            Udisks::connect(&address).unwrap().with_sysfs(sys).format(
                &target,
                FsKind::Exfat,
                "X",
                &mut |_| true,
            )
        })
    }

    #[test]
    fn a_drive_that_changes_while_it_unmounts_is_left_alone() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mut standin = StandIn::start();
        standin.say("drive Stick Kingston-1234");
        standin.say("fs sdb1 Stick PHOTOS");
        standin.say("fs sdb2 Stick OTHER");
        let udisks = standin.udisks();
        let photos = udisks
            .snapshot()
            .unwrap()
            .volumes()
            .into_iter()
            .find(|v| v.label.as_deref() == Some("PHOTOS"))
            .unwrap();
        udisks.mount(&photos).unwrap();
        // The system mounted from it while it unmounts.
        standin.say("slow sdb1 600");
        let target = udisks.look_to_format(&photos).unwrap();
        let formatting = format_meanwhile(&standin, target.clone());
        std::thread::sleep(Duration::from_millis(200));
        standin.say("at sdb2 /boot");
        let failed = formatting.join().unwrap().unwrap_err();
        assert_eq!(
            failed,
            FormatFailed {
                error: DiskError::Other(
                    "the system uses it, which changed while it was being unmounted".into()
                ),
                left: Left::Untouched,
                left_unmounted: false
            }
        );
        assert!(standin.asked().is_empty(), "nothing erased");
        assert!(
            udisks
                .snapshot()
                .unwrap()
                .volumes()
                .iter()
                .any(|v| v.label.as_deref() == Some("PHOTOS") && v.mount.is_some()),
            "mounted again"
        );
        // Another stick of the same make put in its place while it unmounts.
        standin.say("drive Card SD-1");
        standin.say("fs mmc1 Card CARD");
        let card = udisks
            .snapshot()
            .unwrap()
            .volumes()
            .into_iter()
            .find(|v| v.label.as_deref() == Some("CARD"))
            .unwrap();
        udisks.mount(&card).unwrap();
        standin.say("slow mmc1 600");
        let target = udisks.look_to_format(&card).unwrap();
        let formatting = format_meanwhile(&standin, target);
        std::thread::sleep(Duration::from_millis(200));
        standin.say("swap Card");
        assert_eq!(
            formatting.join().unwrap().unwrap_err(),
            FormatFailed {
                error: DiskError::Changed,
                left: Left::Untouched,
                left_unmounted: true
            }
        );
        assert!(standin.asked().is_empty(), "nothing erased");
        assert!(
            udisks
                .snapshot()
                .unwrap()
                .volumes()
                .iter()
                .any(|v| v.label.as_deref() == Some("CARD") && v.mount.is_none()),
            "another card's partition isn't mounted for it"
        );
    }

    #[test]
    fn a_stick_the_running_system_started_from_is_never_formatted() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mut standin = StandIn::start();
        let cmdline = standin.root.path().join("cmdline");
        std::fs::write(&cmdline, "BOOT_IMAGE=/vmlinuz quiet\n").unwrap();
        standin.say("drive Stick Kingston-1234");
        standin.say("fs sdb1 Stick ARCH_202601");
        let udisks = standin.udisks().with_cmdline(cmdline.clone());
        let offered = |u: &Udisks| u.snapshot().unwrap().volumes()[0].formattable;
        assert!(offered(&udisks));
        // Mounted where a live system mounts its medium.
        standin.say("at sdb1 /run/archiso/bootmnt");
        assert!(!offered(&udisks));
        let v = udisks.snapshot().unwrap().volumes()[0].clone();
        assert_eq!(
            udisks.look_to_format(&v),
            Err(DiskError::Other(
                "the running system started from it".into()
            ))
        );
        // Holding the file its root filesystem is a loop device of.
        let at = standin.root.path().join("ARCH_202601");
        standin.say(&format!("at sdb1 {}", at.display()));
        assert!(offered(&udisks));
        standin.say(&format!(
            "loop loop0 {}/arch/x86_64/airootfs.sfs",
            at.display()
        ));
        assert!(!offered(&udisks));
        let v = udisks.snapshot().unwrap().volumes()[0].clone();
        assert_eq!(
            udisks.look_to_format(&v),
            Err(DiskError::Other(
                "a file on it is in use (as a loop device)".into()
            ))
        );
        // The device the kernel's command line booted from, by UUID, label or path.
        standin.say("drive Card SD-1");
        standin.say("fs mmc1 Card LIVE");
        standin.say("uuid mmc1 2026-01-01-10-00-00-00");
        let card = |u: &Udisks| {
            u.snapshot()
                .unwrap()
                .volumes()
                .into_iter()
                .find(|v| v.label.as_deref() == Some("LIVE"))
                .unwrap()
                .formattable
        };
        assert!(card(&udisks));
        for line in [
            "archisodevice=UUID=2026-01-01-10-00-00-00",
            "archisolabel=LIVE",
            "root=/dev/disk/by-uuid/2026-01-01-10-00-00-00",
            "root=/dev/mmc1",
            "root=LABEL=LIVE",
        ] {
            std::fs::write(&cmdline, format!("BOOT_IMAGE=/vmlinuz {line} quiet\n")).unwrap();
            assert!(!card(&udisks), "{line}");
        }
        std::fs::write(&cmdline, "root=UUID=0000-1111 archisolabel=OTHER\n").unwrap();
        assert!(card(&udisks), "another device");
    }

    #[test]
    fn an_erase_that_fails_partway_may_have_erased_it() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mut standin = StandIn::start();
        standin.say("drive Stick Kingston-1234");
        standin.say("fs sdb1 Stick PHOTOS");
        let udisks = Udisks::connect_with_limit(&standin.bus.address, Duration::from_millis(1500))
            .unwrap()
            .with_sysfs(standin.root.path().join(".sys"));
        let photos = udisks.snapshot().unwrap().volumes()[0].clone();
        let mounted = |u: &Udisks| u.snapshot().unwrap().volumes()[0].mount.is_some();
        // A plain failure, and one that times out: maybe erased, and not mounted again.
        for (say, timeout) in [
            ("fail Error wiping device: Input/output error", false),
            ("hang 3000", true),
        ] {
            udisks.mount(&photos).unwrap();
            standin.say(say);
            let target = udisks.look_to_format(&photos).unwrap();
            let failed = udisks
                .format(&target, FsKind::Exfat, "X", &mut |_| true)
                .unwrap_err();
            assert_eq!(
                (failed.left, failed.left_unmounted),
                (Left::MaybeErased, true),
                "{say}: {failed:?}"
            );
            if timeout {
                // The stand-in is still busy with it for a moment.
                std::thread::sleep(Duration::from_millis(2000));
            } else {
                assert_eq!(
                    failed.error,
                    DiskError::Other("Error wiping device: Input/output error".into())
                );
            }
            assert!(!mounted(&udisks), "{say}: not mounted again");
        }
        // Failed, saying it's busy: told by the message only, so it may have been erased.
        udisks.mount(&photos).unwrap();
        standin.say("fail Error wiping device: device is busy");
        let target = udisks.look_to_format(&photos).unwrap();
        let failed = udisks
            .format(&target, FsKind::Exfat, "X", &mut |_| true)
            .unwrap_err();
        assert_eq!(
            (failed.error.clone(), failed.left, failed.left_unmounted),
            (DiskError::Busy, Left::MaybeErased, true),
            "{failed:?}"
        );
        assert!(!mounted(&udisks), "not mounted again");
        // DeviceBusy, udisks2's own refusal before it begins: nothing erased, mounted again.
        udisks.mount(&photos).unwrap();
        standin.say("fail busy");
        let target = udisks.look_to_format(&photos).unwrap();
        assert_eq!(
            udisks.format(&target, FsKind::Exfat, "X", &mut |_| true),
            Err(FormatFailed {
                error: DiskError::Busy,
                left: Left::Untouched,
                left_unmounted: false
            })
        );
        assert!(mounted(&udisks), "mounted again");
        // Partitioned, then its filesystem couldn't be made.
        standin.say("nomkfs");
        let target = udisks.look_to_format(&photos).unwrap();
        let failed = udisks
            .format(&target, FsKind::Fat32, "X", &mut |_| true)
            .unwrap_err();
        assert_eq!(failed.left, Left::Unformatted, "{failed:?}");
        assert_eq!(
            standin
                .asked()
                .iter()
                .filter(|a| a.starts_with("Format"))
                .count(),
            5
        );
    }

    #[test]
    fn fat32_is_offered_on_an_older_udisks_from_512_mib_of_partition() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mut standin = StandIn::start();
        standin.say("drive Stick Kingston-1234");
        standin.say("fs sdb1 Stick SMALL");
        standin.say("version 2.9.5");
        let udisks = standin.udisks();
        let fat32 = |u: &Udisks| {
            let v = u.snapshot().unwrap().volumes()[0].clone();
            u.look_to_format(&v)
                .unwrap()
                .missing
                .into_iter()
                .find(|(k, _)| *k == FsKind::Fat32)
                .map(|(_, why)| why)
        };
        // A 514 MiB drive makes a 512 MiB partition; a 513 MiB one, less.
        standin.say(&format!("size Stick {}", 514u64 << 20));
        assert_eq!(fat32(&udisks), None);
        standin.say(&format!("size Stick {}", 513u64 << 20));
        assert_eq!(
            fat32(&udisks).as_deref(),
            Some("needs udisks2 2.10 or newer on a drive under 512 MiB")
        );
        standin.say("version 2.10.1");
        assert_eq!(fat32(&udisks), None, "asked for as FAT32");
    }

    #[test]
    fn a_ventoy_style_stick_is_never_formatted() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mut standin = StandIn::start();
        standin.say("drive Stick Ventoy-1234");
        standin.say("fs sdb1 Stick Ventoy");
        let udisks = standin.udisks();
        let v = udisks.snapshot().unwrap().volumes()[0].clone();
        assert!(v.formattable);
        standin.say("holder sdb1 dm-0");
        assert!(!udisks.snapshot().unwrap().volumes()[0].formattable);
        assert_eq!(
            udisks.look_to_format(&v),
            Err(DiskError::Other(
                "another device is built on it, as a live system's can be".into()
            ))
        );
        // With a /sys that doesn't know the stick's devices, it's refused rather than guessed at.
        let blind = Udisks::connect(&standin.bus.address)
            .unwrap()
            .with_sysfs(standin.root.path().join("nowhere"));
        assert!(!blind.snapshot().unwrap().volumes()[0].formattable);
    }

    #[test]
    fn something_else_mounting_it_first_still_says_where_it_is() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mut standin = StandIn::start();
        standin.say("drive Stick Kingston-1234");
        standin.say("fs sdb1 Stick PHOTOS");
        let udisks = standin.udisks();
        // An automounter gets there between the look and the mount.
        standin.say("mount sdb1");
        let at = udisks
            .mount_block(&format!("{ROOT}/block_devices/sdb1"))
            .unwrap();
        assert_eq!(at, standin.root.path().join("PHOTOS"));
    }

    #[test]
    fn a_different_stick_at_the_same_place_is_left_alone() {
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mut standin = StandIn::start();
        standin.say("drive Stick Kingston-1234");
        standin.say("fs sdb1 Stick PHOTOS");
        let udisks = standin.udisks();
        let picked = udisks.snapshot().unwrap().volumes()[0].clone();
        standin.say("unplug Stick");
        std::thread::sleep(Duration::from_millis(100));
        standin.say("drive Stick SanDisk-9999");
        standin.say("fs sdb1 Stick OTHER");
        assert_eq!(udisks.mount(&picked), Err(DiskError::Changed));
        assert_eq!(udisks.eject(&picked), Err(DiskError::Changed));
        assert!(
            udisks.snapshot().unwrap().volumes()[0].mount.is_none(),
            "nothing was done to the other stick"
        );
    }
}
