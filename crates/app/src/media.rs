//! Video previews. libmpv isn't memory-safe and plays whatever files people have, so it runs in a
//! copy of this program inside a bubblewrap jail: no home, no network, no other processes, read-only
//! system files, the one video on a descriptor, and a sound socket if there's one to use. A seccomp
//! filter goes on top. Being a jail rather than the image decoder's allowlist, it has to let libmpv
//! run threads and read its own libraries, so it names what's forbidden.
//!
//! What this doesn't stop: code that took over the player can read the one video and system files,
//! draw into its frames, and use the sound socket. A sound server normally lets its clients record
//! too, so with sound on that can include the microphone.
//!
//! The player, its jail and what the two sides say come from the shared `alias-playback` crate,
//! with Alias View and Nitrate, so a colour fix or a test there reaches the preview too. It draws
//! on the CPU, with no hardware decoding: the jail has no /dev/dri. Its jail is
//! `gannet_core::jail::RULES` plus two binds of more read-only system files, `/etc/alternatives`
//! where there is one and `/lib64` as a link to `usr/lib64`; a test below allows only those. What
//! stays here is Gannet's own: the helper's argument, its seccomp filter and limits, and the
//! checks' bench commands.

use std::fs::File;

use alias_playback::{Audio, Options, helper, jail};

use crate::decode;

#[cfg(test)]
pub use alias_playback::helper::parts_for_test;
pub use alias_playback::helper::{
    Ending, Frames, PlayState, Remote, Said, StartError, Started, looks_like_video, watch,
};

/// The argument that makes this program a player rather than a window.
pub const ARG: &str = "--video-helper";
const MAX_MEMORY: u64 = 16 * 1024 * 1024 * 1024;

/// Starts a jailed player for `video`, drawing frames up to `size`. A file with no picture plays
/// as sound rather than stopping at `Said::NoVideo`.
pub fn start(video: File, size: (i32, i32)) -> Result<Started, StartError> {
    let command = jail::command(ARG, true)?;
    helper::start(
        command,
        video,
        (size.0.max(1) as u32, size.1.max(1) as u32),
        true,
    )
}

/// How a player ended, with Gannet's own code for a sandbox that couldn't go on.
pub fn ending(status: std::process::ExitStatus, said_hello: bool) -> Ending {
    helper::ending(status, said_hello, decode::EXIT_NO_SANDBOX)
}

/// Runs a player: the jail's own first word has gone, so the arguments are after `ARG`.
pub fn helper_main(args: &[String]) -> ! {
    // The jail sets this only when it hands the player the sound socket.
    let audio = if std::env::var_os("PULSE_SERVER").is_some() {
        Audio::Pulse
    } else {
        Audio::Off
    };
    helper::run(
        args,
        &Options {
            audio,
            ..Options::cpu()
        },
        decode::EXIT_NO_SANDBOX,
        lock_down_player,
    )
}

/// Limits and the filter, for after libmpv's libraries are loaded and it has started.
fn lock_down_player() -> bool {
    let limit = |resource, value: u64| {
        let mut l = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `l` is a valid rlimit that outlives both calls.
        unsafe {
            if libc::getrlimit(resource, &mut l) != 0 {
                return false;
            }
            let value = value.min(l.rlim_cur).min(l.rlim_max);
            l = libc::rlimit {
                rlim_cur: value,
                rlim_max: value,
            };
            libc::setrlimit(resource, &l) == 0
        }
    };
    limit(libc::RLIMIT_CORE, 0)
        && limit(libc::RLIMIT_AS, MAX_MEMORY)
        && decode::sandbox::enter_player()
}

/// For the checks: a real player in the real jail with no window, printing what it says.
#[cfg(feature = "bench")]
pub const BENCH_RUN_ARG: &str = "--video-jail-run";
/// The first of `bench_run`'s commands, if a file with no picture should play.
#[cfg(feature = "bench")]
const BENCH_SOUND: &str = "sound";

/// With `GANNET_BENCH_FRAME` set to a path, each frame is also written there as a PPM, for checking
/// colours across the whole picture.
#[cfg(feature = "bench")]
pub fn bench_run(path: &str, commands: &[String]) -> ! {
    let video = File::open(path).expect("the video");
    let sound = commands.first().is_some_and(|c| c == BENCH_SOUND);
    let started = jail::command(ARG, true)
        .map_err(StartError::from)
        .and_then(|command| helper::start(command, video, (640, 360), sound));
    let Ok(mut started) = started else {
        std::process::exit(99)
    };
    for command in commands.iter().skip(usize::from(sound)) {
        started.remote.say(command);
    }
    let cancel = rustix::event::eventfd(0, rustix::event::EventfdFlags::CLOEXEC).expect("eventfd");
    let frames = started.frames;
    let dump = std::env::var_os("GANNET_BENCH_FRAME");
    let mut lit = false;
    let status = watch(started.child, started.said, &cancel, |said| {
        if let Said::Frame { index, w, h } = said {
            let pixels = frames.frame(index, w, h);
            lit |= pixels.iter().any(|&p| p & 0xffffff != 0);
            // `bgr0` read as a little-endian number is 0x00RRGGBB.
            let middle = pixels[(h / 2 * w + w / 2) as usize] & 0xffffff;
            if let Some(dump) = &dump {
                let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
                ppm.extend(
                    pixels
                        .iter()
                        .flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]),
                );
                let _ = std::fs::write(dump, ppm);
            }
            println!("frame {w}x{h} lit={lit} middle={middle:06x}");
        } else {
            println!("{said:?}");
        }
    });
    println!("exit {status:?}");
    std::process::exit(0)
}

/// For the checks: tries one thing as a real jailed, locked-down player.
#[cfg(feature = "bench")]
pub const TRY_ARG: &str = "--video-helper-try";
#[cfg(feature = "bench")]
pub const BENCH_TRY_ARG: &str = "--video-jail-try";

#[cfg(feature = "bench")]
pub fn try_main(what: &str) -> ! {
    if !lock_down_player() {
        std::process::exit(decode::EXIT_NO_SANDBOX);
    }
    std::process::exit(decode::attempt_as_player(what))
}

/// Runs `try_main` through the jail, and exits the way it did.
#[cfg(feature = "bench")]
pub fn bench_try(what: &str) -> ! {
    use std::os::unix::process::ExitStatusExt;
    let executable = jail::own_exe().expect("own path");
    let status = std::process::Command::new("bwrap")
        .args(jail::arguments(&executable, None))
        .args([TRY_ARG, what])
        .status()
        .expect("bubblewrap");
    println!("{status:?}");
    std::process::exit(status.code().unwrap_or(128 + status.signal().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The player's jail is the crate's, and it must stay the one every other outside program gets
    /// (`gannet_core::jail::RULES`), plus only what's known and harmless.
    #[test]
    fn the_players_jail_is_gannets_own() {
        let exe = Path::new("/opt/gannet");
        let mut ours: Vec<String> = gannet_core::jail::RULES
            .iter()
            .flat_map(|(option, values)| std::iter::once(*option).chain(values.iter().copied()))
            .map(str::to_owned)
            .collect();
        ours.extend(
            [
                "--ro-bind",
                "/opt/gannet",
                jail::JAILED_SELF,
                "--",
                jail::JAILED_SELF,
            ]
            .map(str::to_owned),
        );
        let mut theirs = jail::arguments(exe, None);
        // Debian's library links, bound only where the folder exists, and /lib64 pointed at the
        // folder that has the loader on systems that keep one (on Arch it's a link to /usr/lib).
        if let Some(at) = theirs
            .windows(3)
            .position(|w| w == ["--ro-bind-try", "/etc/alternatives", "/etc/alternatives"])
        {
            theirs.drain(at..at + 3);
        }
        if let Some(at) = theirs.windows(2).position(|w| w == ["usr/lib64", "/lib64"]) {
            theirs[at] = "usr/lib".to_owned();
        }
        assert_eq!(theirs, ours);
        let with_sound =
            jail::arguments(exe, Some(Path::new("/run/user/1000/pulse/native"))).join(" ");
        assert!(with_sound.contains("--ro-bind /run/user/1000/pulse/native /sound-server --setenv PULSE_SERVER unix:/sound-server"));
        assert!(
            !with_sound.contains("/dev/dri")
                && !with_sound.contains("/proc")
                && !with_sound.contains("/home"),
            "no card, no /proc, no home"
        );
    }

    #[test]
    fn the_player_draws_on_the_cpu_with_no_hardware_decoding() {
        let options = Options::cpu();
        assert_eq!(options.render, alias_playback::RenderPath::Cpu);
        assert_eq!(options.hwdec, alias_playback::Hwdec::Off);
        assert!(options.pairs().contains(&("hwdec", "no")));
        assert!(
            options.pairs().contains(&("keep-open", "yes")),
            "it stops on the last frame"
        );
    }

    #[test]
    fn endings_use_gannets_sandbox_code() {
        use std::os::unix::process::ExitStatusExt;
        let exit = |code: i32| std::process::ExitStatus::from_raw(code << 8);
        assert_eq!(
            ending(exit(decode::EXIT_NO_SANDBOX), false),
            Ending::NoSandbox
        );
        assert_eq!(ending(exit(helper::EXIT_NO_MPV), false), Ending::NoMpv);
        assert_eq!(
            ending(exit(128 + libc::SIGSYS), true),
            Ending::SandboxStopped
        );
    }
}
