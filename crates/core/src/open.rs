//! Opening files with the default app, through `xdg-open`, and starting other programs.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Starts `xdg-open` in its own session. `on_fail` runs on a helper thread if it can't
/// start or reports failure, with a reason for the user.
pub fn open_with_default(path: &Path, on_fail: impl FnOnce(PathBuf, String) + Send + 'static) {
    let path = path.to_path_buf();
    spawn_detached(Command::new("xdg-open").arg(&path), move |reason| {
        on_fail(path, reason)
    });
}

/// Starts another program, on its own, with its output discarded.
pub fn spawn_detached(cmd: &mut Command, on_fail: impl FnOnce(String) + Send + 'static) {
    cmd.stderr(Stdio::null());
    run_detached(cmd, true, on_fail);
}

/// As `spawn_detached`, with a failure said as how the program ended, not as `xdg-open`'s.
pub fn spawn_program(cmd: &mut Command, on_fail: impl FnOnce(String) + Send + 'static) {
    cmd.stderr(Stdio::null());
    run_detached(cmd, false, on_fail);
}

/// As `spawn_detached`, but the program's errors go where ours do, such as a service's
/// journal, so a failure there can be found.
pub fn spawn_detached_logged(cmd: &mut Command, on_fail: impl FnOnce(String) + Send + 'static) {
    cmd.stderr(Stdio::inherit());
    run_detached(cmd, false, on_fail);
}

/// Starts an app, on its own, with its output discarded. Only its failing to start is
/// reported: how it ends, maybe hours later, is its own business.
pub fn launch(cmd: &mut Command) -> std::io::Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // Waited for, so it doesn't linger as a zombie once it's done.
    let _ = std::thread::Builder::new()
        .name("gannet-wait".into())
        .spawn(move || child.wait());
    Ok(())
}

/// `opener` words a failure as `xdg-open` means it; otherwise it just says how it ended.
fn run_detached(cmd: &mut Command, opener: bool, on_fail: impl FnOnce(String) + Send + 'static) {
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match cmd.spawn() {
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("gannet-wait".into())
                .spawn(move || match child.wait() {
                    Ok(s) if s.success() => {}
                    Ok(s) => on_fail(match s.code() {
                        Some(3) if opener => "No app is set up for this type of file".to_string(),
                        Some(c) if opener => format!("The opener reported an error (code {c})"),
                        None if opener => "The opener was stopped".to_string(),
                        Some(c) => format!("it exited with code {c}"),
                        None => "it was stopped by a signal".to_string(),
                    }),
                    Err(e) => on_fail(crate::listing::describe(&e)),
                });
        }
        Err(e) => on_fail(crate::listing::describe(&e)),
    }
}
