//! What's mounted, from `/proc/self/mountinfo`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub point: PathBuf,
    pub fs_type: String,
    pub source: String,
}

pub fn read_mounts() -> Vec<Mount> {
    std::fs::read("/proc/self/mountinfo")
        .map(|b| parse_mountinfo(&b))
        .unwrap_or_default()
}

/// Lines look like: `36 35 98:0 /root /mnt rw,noatime master:1 - ext3 /dev/root rw`.
pub fn parse_mountinfo(text: &[u8]) -> Vec<Mount> {
    let mut out = Vec::new();
    for line in text.split(|&b| b == b'\n') {
        let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
        let Some(sep) = fields.iter().position(|f| *f == b"-") else {
            continue;
        };
        if fields.len() < 5 || sep + 2 >= fields.len() {
            continue;
        }
        out.push(Mount {
            point: PathBuf::from(OsStr::from_bytes(&unescape(fields[4]))),
            fs_type: String::from_utf8_lossy(fields[sep + 1]).into_owned(),
            source: String::from_utf8_lossy(&unescape(fields[sep + 2])).into_owned(),
        });
    }
    out
}

/// Mount points escape spaces and such as `\040`.
fn unescape(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s;
    loop {
        match rest {
            [
                b'\\',
                a @ b'0'..=b'7',
                b @ b'0'..=b'7',
                c @ b'0'..=b'7',
                after @ ..,
            ] => {
                out.push(((a - b'0') << 6) | ((b - b'0') << 3) | (c - b'0'));
                rest = after;
            }
            [byte, after @ ..] => {
                out.push(*byte);
                rest = after;
            }
            [] => return out,
        }
    }
}

/// Whether a folder on this kind of filesystem can show a different inode number from one look
/// to the next: a network share, or anything through FUSE, such as GVfs, sshfs or an NTFS
/// drive through ntfs-3g (`fuseblk`).
pub fn inodes_may_change(fs_type: &str) -> bool {
    [
        "nfs",
        "nfs4",
        "cifs",
        "smb3",
        "smbfs",
        "9p",
        "ceph",
        "glusterfs",
        "davfs",
    ]
    .contains(&fs_type)
        || fs_type.starts_with("fuse")
}

/// Whether a filesystem of this kind really gives a file another inode number from one look to
/// the next: a network share, or FUSE over a network. Narrower than [`inodes_may_change`],
/// which is for telling a folder apart and so also takes in any FUSE: a local FUSE drive, as
/// ntfs-3g (`fuseblk`) or exFAT, keeps its numbers.
pub fn inodes_renumbered(fs_type: &str) -> bool {
    // Plain `fuse` says nothing about what's behind it, so it's left out, and taken as stable.
    const NETWORK: [&str; 24] = [
        "nfs",
        "nfs4",
        "cifs",
        "smb3",
        "smbfs",
        "9p",
        "ceph",
        "glusterfs",
        "davfs",
        "afs",
        "lustre",
        "vboxsf",
        "sshfs",
        "fuse.sshfs",
        "fuse.gvfsd-fuse",
        "fuse.rclone",
        "fuse.s3fs",
        "fuse.curlftpfs",
        "fuse.glusterfs",
        "fuse.ceph-fuse",
        "fuse.davfs",
        "fuse.mtpfs",
        "fuse.jmtpfs",
        "fuse.simple-mtpfs",
    ];
    NETWORK.contains(&fs_type)
}

/// The mount point holding `path`, which should already be canonical.
pub fn mount_point_of(mounts: &[Mount], path: &Path) -> Option<PathBuf> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.point))
        .max_by_key(|m| m.point.as_os_str().len())
        .map(|m| m.point.clone())
}

/// Whether `path`, which should already be canonical, is on a network share.
pub fn on_network(mounts: &[Mount], path: &Path) -> bool {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.point))
        .max_by_key(|m| m.point.as_os_str().len())
        .is_some_and(|m| inodes_renumbered(&m.fs_type))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_is_on_the_network_and_a_drive_isnt() {
        let m = parse_mountinfo(b"1 0 0:1 / / rw - ext4 /dev/a rw\n2 1 0:2 / /mnt/nas rw - nfs4 nas:/x rw\n3 1 0:3 / /run/user/1000/gvfs rw - fuse.gvfsd-fuse gvfsd-fuse rw\n4 1 0:4 / /mnt/usb rw - fuseblk /dev/b rw\n");
        for (path, network) in [
            ("/home/a.jpg", false),
            ("/mnt/nas/a.jpg", true),
            ("/run/user/1000/gvfs/sftp/a.jpg", true),
            ("/mnt/usb/a.jpg", false),
            ("/mnt/nasty/a.jpg", false),
        ] {
            assert_eq!(on_network(&m, Path::new(path)), network, "{path}");
        }
    }

    const SAMPLE: &[u8] = b"36 35 98:0 / / rw - ext4 /dev/sda1 rw\n\
37 36 98:1 / /home rw shared:1 - btrfs /dev/mapper/root rw\n\
38 36 98:2 / /run/media/me/My\\040Disk rw nosuid - exfat /dev/sdb1 rw\n\
garbage line\n";

    #[test]
    fn unescapes_only_three_octal_digits() {
        assert_eq!(unescape(b"a\\040b"), b"a b");
        assert_eq!(unescape(b"end\\040"), b"end ");
        assert_eq!(unescape(b"\\134"), b"\\");
        assert_eq!(unescape(b"\\777"), [255]);
        assert_eq!(unescape(b"short\\04"), b"short\\04");
        assert_eq!(unescape(b"\\048"), b"\\048");
    }

    #[test]
    fn parses_points_types_and_escapes() {
        let m = parse_mountinfo(SAMPLE);
        assert_eq!(m.len(), 3);
        assert_eq!(m[2].point, Path::new("/run/media/me/My Disk"));
        assert_eq!(m[1].fs_type, "btrfs");
        assert_eq!(m[2].source, "/dev/sdb1");
    }

    #[test]
    fn finds_the_longest_matching_mount() {
        let m = parse_mountinfo(SAMPLE);
        assert_eq!(
            mount_point_of(&m, Path::new("/home/me/x")).unwrap(),
            Path::new("/home")
        );
        assert_eq!(
            mount_point_of(&m, Path::new("/homework")).unwrap(),
            Path::new("/")
        );
    }

    /// Why `place`, a real path, isn't an empty cover in these mounts, if it isn't: a lookup
    /// reaches the last mount at or above it, which has to be a tmpfs on the place itself,
    /// with nothing mounted on it since.
    fn uncovered(mounts: &[Mount], place: &Path) -> Option<String> {
        let i = mounts.iter().rposition(|m| place.starts_with(&m.point))?;
        if (mounts[i].point.as_path(), mounts[i].fs_type.as_str()) != (place, "tmpfs") {
            return Some(format!(
                "{} isn't covered: it's on {} ({})",
                place.display(),
                mounts[i].point.display(),
                mounts[i].fs_type
            ));
        }
        mounts[i + 1..]
            .iter()
            .find(|m| m.point.starts_with(place))
            .map(|m| {
                format!(
                    "{} has {} mounted on its cover",
                    place.display(),
                    m.point.display()
                )
            })
    }

    #[test]
    fn a_cover_is_a_tmpfs_on_the_place_with_nothing_on_it() {
        let m = parse_mountinfo(b"1 0 0:1 / / rw - btrfs /dev/vda3 rw\n2 1 0:2 / /var rw - btrfs /dev/vda3 rw\n3 2 0:3 / /var/mnt/nas rw - cifs //nas/x rw\n");
        // As on Fedora Atomic, where /mnt is a symlink to /var/mnt: uncovered, a share on it.
        assert!(
            uncovered(&m, Path::new("/var/mnt"))
                .unwrap()
                .contains("isn't covered")
        );
        let mut covered = m.clone();
        covered.extend(parse_mountinfo(b"4 2 0:4 / /var/mnt rw - tmpfs tmpfs rw\n"));
        assert_eq!(uncovered(&covered, Path::new("/var/mnt")), None);
        covered.extend(parse_mountinfo(
            b"5 4 0:5 / /var/mnt/stick rw - vfat /dev/sdb1 rw\n",
        ));
        assert!(
            uncovered(&covered, Path::new("/var/mnt"))
                .unwrap()
                .contains("mounted on its cover")
        );
    }

    /// scripts/sandbox-run.sh covers where drives and network shares mount with empty tmpfs,
    /// so no test can reach a real drive or share, and leaves no system bus to reach. Checked
    /// from mountinfo, never by looking inside: an automounted share would connect. A place
    /// that's a symlink, as /mnt is on Fedora Atomic, is checked where it leads, as mountinfo
    /// has real paths.
    #[test]
    fn the_test_sandbox_hides_the_hosts_drives_and_system_bus() {
        use std::os::unix::fs::FileTypeExt;
        assert!(
            std::env::var_os("GANNET_TEST_SANDBOX").is_some(),
            "run tests with scripts/test.sh"
        );
        let mounts = read_mounts();
        for place in ["/mnt", "/media", "/run/media"].map(Path::new) {
            let Ok(real) = place.canonicalize() else {
                continue;
            };
            if let Some(problem) = uncovered(&mounts, &real) {
                panic!("{problem}");
            }
        }
        if let Ok(meta) = std::fs::symlink_metadata("/run/dbus/system_bus_socket") {
            assert!(
                !meta.file_type().is_socket(),
                "the real system bus's socket is visible"
            );
        }
    }
}
