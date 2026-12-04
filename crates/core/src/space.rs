//! How much room a folder's filesystem has left for this user.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;

use crate::{complete, mounts};

/// The bytes this user can still write in `folder`: the smaller of what the filesystem has free
/// and what's left of the user's quota on it. `/tmp` on a tmpfs mounted with `usrquota` can
/// say gigabytes are free while the quota has room for far less. `None` if it can't be told.
pub fn free(folder: &Path) -> Option<u64> {
    let f = File::open(folder).ok()?;
    let vfs = rustix::fs::fstatvfs(&f).ok()?;
    let disk = vfs.f_bavail.saturating_mul(vfs.f_frsize);
    Some(quota_left(&f).map_or(disk, |q| q.min(disk)))
}

/// What's left of this user's block quota on the file's filesystem, if it has one.
fn quota_left(f: &File) -> Option<u64> {
    // QCMD(Q_GETQUOTA, USRQUOTA): the command above the type's byte.
    const GET_USER_QUOTA: libc::c_uint = (libc::Q_GETQUOTA as libc::c_uint) << 8;
    // SAFETY: an all-zero dqblk is valid; it's plain integers.
    let mut q: libc::dqblk = unsafe { std::mem::zeroed() };
    // SAFETY: the fd is open for the call, and q is a dqblk the kernel fills in.
    let r = unsafe { libc::syscall(libc::SYS_quotactl_fd, f.as_raw_fd(), GET_USER_QUOTA, libc::getuid(), &mut q as *mut libc::dqblk) };
    if r != 0 || q.dqb_valid & libc::QIF_BLIMITS == 0 || q.dqb_bhardlimit == 0 {
        return None;
    }
    // The limit is in 1 KiB blocks and the use in bytes.
    Some(q.dqb_bhardlimit.saturating_mul(1024).saturating_sub(q.dqb_curspace))
}

/// Whether `folder` is on, or inside, a network share, autofs or FUSE mount, where asking for
/// free space is a round trip that can hang. The same mounts the path bar's completion keeps
/// out of ([`complete::avoided_fs`]): a FUSE drive on a local disk (`fuseblk`, as ntfs-3g) is
/// asked, and so is `/`, even as a container's fuse-overlayfs root.
pub fn is_remote(folder: &Path) -> bool {
    remote_in(&mounts::read_mounts(), folder)
}

fn remote_in(all: &[mounts::Mount], folder: &Path) -> bool {
    all.iter().any(|m| complete::avoided_fs(&m.fs_type) && m.point != Path::new("/") && folder.starts_with(&m.point))
}

/// Whether a check for room in `folder` would give a clear answer: not on a share or FUSE
/// (see [`is_remote`]), and not on btrfs, zfs or bcachefs, which can compress what's written,
/// share blocks between subvolumes of one pool, or dedupe, so the source's size says little
/// about what the copy will take.
pub fn worth_checking(folder: &Path) -> bool {
    worth_checking_in(&mounts::read_mounts(), folder)
}

fn worth_checking_in(all: &[mounts::Mount], folder: &Path) -> bool {
    if remote_in(all, folder) {
        return false;
    }
    let point = mounts::mount_point_of(all, folder);
    let fs_type = all.iter().rev().find(|m| Some(&m.point) == point.as_ref()).map(|m| m.fs_type.as_str());
    !matches!(fs_type, Some("btrfs" | "zfs" | "bcachefs"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_is_never_more_than_the_disk_has() {
        let s = crate::testutil::Scratch::new();
        let disk = rustix::fs::statvfs(s.path()).map(|v| v.f_bavail * v.f_frsize).unwrap();
        let free = free(s.path()).unwrap();
        assert!(free <= disk, "{free} > {disk}");
    }

    #[test]
    fn a_small_tmpfs_says_how_little_it_has() {
        // scripts/sandbox-run.sh mounts these, 4 MiB each.
        let free = free(Path::new(SMALL)).unwrap();
        assert!(free <= 4 << 20 && free > 0, "{free}");
        assert!(!is_remote(Path::new(SMALL)) && worth_checking(Path::new(SMALL)));
    }

    #[test]
    fn shares_and_fuse_are_never_asked_but_local_disks_are() {
        let m = |point: &str, fs_type: &str| mounts::Mount { point: point.into(), fs_type: fs_type.into(), source: String::new() };
        let all = [m("/", "fuse.fuse-overlayfs"), m("/mnt/nas", "cifs"), m("/mnt/nas/usb", "ext4"), m("/run/media/me/USB", "fuseblk"), m("/home/me/cloud", "fuse.rclone"), m("/net", "autofs")];
        assert!(!remote_in(&all, Path::new("/home/me/Documents")), "/ is never a share");
        assert!(remote_in(&all, Path::new("/mnt/nas/photos")));
        assert!(remote_in(&all, Path::new("/mnt/nas/usb")), "a mount inside a share counts as the share");
        assert!(!remote_in(&all, Path::new("/run/media/me/USB/x")));
        assert!(remote_in(&all, Path::new("/home/me/cloud")));
        assert!(remote_in(&all, Path::new("/net/host")));
    }

    #[test]
    fn copy_on_write_disks_are_never_checked() {
        let m = |point: &str, fs_type: &str| mounts::Mount { point: point.into(), fs_type: fs_type.into(), source: String::new() };
        let all = [m("/", "ext4"), m("/home", "btrfs"), m("/tank", "zfs"), m("/pool", "bcachefs"), m("/tmp", "tmpfs"), m("/mnt/nas", "nfs4")];
        assert!(worth_checking_in(&all, Path::new("/srv")));
        assert!(worth_checking_in(&all, Path::new("/tmp/x")));
        for no in ["/home/me", "/tank/a", "/pool", "/mnt/nas/a"] {
            assert!(!worth_checking_in(&all, Path::new(no)), "{no}");
        }
    }

    const SMALL: &str = "/run/gannet-small/space";
}
