//! How much room a folder's filesystem has left for this user.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;

use crate::mounts;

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

/// Whether `folder` is on a network share or FUSE, where asking for free space is a round
/// trip that can hang. A FUSE drive on a local disk (`fuseblk`, as ntfs-3g) is asked.
pub fn is_remote(folder: &Path) -> bool {
    let all = mounts::read_mounts();
    let Some(point) = mounts::mount_point_of(&all, folder) else { return false };
    all.iter().rev().find(|m| m.point == point).is_some_and(|m| mounts::inodes_may_change(&m.fs_type) && m.fs_type != "fuseblk")
}

/// What a file of `len` bytes takes on a disk with 4 KiB blocks, which most use.
pub fn on_disk(len: u64) -> u64 {
    len.div_ceil(4096).saturating_mul(4096)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_takes_whole_blocks() {
        assert_eq!(on_disk(0), 0);
        assert_eq!(on_disk(1), 4096);
        assert_eq!(on_disk(4096), 4096);
        assert_eq!(on_disk(4097), 8192);
    }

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
        assert!(!is_remote(Path::new(SMALL)));
    }

    const SMALL: &str = "/run/gannet-small/space";
}
