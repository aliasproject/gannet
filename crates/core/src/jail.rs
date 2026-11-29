//! The bubblewrap jail Gannet runs outside programs in: the video player, the preview tools and
//! `bsdtar`. Each adds only what its program needs on top of these rules.

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// The jail every outside program gets: each bubblewrap option with its values.
pub const RULES: &[(&str, &[&str])] = &[
    // The process: alone, without privileges, and gone when the app is.
    ("--unshare-all", &[]),
    ("--cap-drop", &["ALL"]),
    ("--new-session", &[]),
    ("--die-with-parent", &[]),
    // System files, read-only. No /proc: /proc/self/mem would write to code pages without
    // asking for executable memory.
    ("--ro-bind", &["/usr", "/usr"]),
    ("--symlink", &["usr/bin", "/bin"]),
    ("--symlink", &["usr/lib", "/lib"]),
    ("--symlink", &["usr/lib", "/lib64"]),
    // Finding libraries without this works, but searches every folder for each one.
    ("--ro-bind-try", &["/etc/ld.so.cache", "/etc/ld.so.cache"]),
    ("--dev", &["/dev"]),
    ("--tmpfs", &["/tmp"]),
    // An environment with nothing of the user's in it.
    ("--clearenv", &[]),
    ("--setenv", &["HOME", "/tmp"]),
    ("--setenv", &["LC_ALL", "C"]),
];

/// A copy of `file` well away from the numbers the jail's descriptors are about to be given.
pub fn high(file: &File) -> std::io::Result<OwnedFd> {
    // SAFETY: duplicating a descriptor we hold, and only taking ownership of a good result.
    let copy = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 64) };
    if copy < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a new descriptor from the call above, owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}
