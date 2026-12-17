//! Gannet: a very fast file manager for Wayland.

mod a11y;
mod a11y_atspi;
mod app;
mod canvas;
mod chooser;
mod connect;
mod decode;
mod doc;
mod docview;
mod drives;
mod field;
mod format;
mod format_drive;
mod icons;
mod ime;
mod media;
mod network;
mod openwith;
mod paint;
mod portal;
mod preview;
mod preview_window;
mod rename_many;
mod service;
mod session;
mod syntax;
mod tabs;
mod text;
mod thumbs;
mod tools;
mod tooltip;
mod wallpaper;
mod wl;

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Instant;

use app::{App, Cmd, Hub, Msg};
use gannet_core::clipboard;
use gannet_core::mounts::read_mounts;
use gannet_core::ops::Engine;
use gannet_core::places::{disk_places, standard_places};
use gannet_core::theme::{self, ThemePaths, ThemeWatch};
use gannet_core::trash::TrashConfig;
use gannet_core::uri::from_file_uri;
use gannet_core::watch::Watch;
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use wayland_client::backend::WaylandError;

struct Dirs {
    home: PathBuf,
    config: PathBuf,
    cache: PathBuf,
    data: PathBuf,
    state: PathBuf,
    /// The shared-mime-info folders, first wins.
    mime: Vec<PathBuf>,
    /// Where thumbnailers are described, first wins.
    thumbnailers: Vec<PathBuf>,
    /// The installed apps' `applications` folders, and the `mimeapps.list` files that say
    /// which open what, first wins.
    apps: Vec<PathBuf>,
    mimeapps: Vec<PathBuf>,
    /// The desktop's names, from `XDG_CURRENT_DESKTOP`, like `Hyprland`.
    desktops: Vec<String>,
    /// Where programs are found, from `PATH`.
    programs: Vec<PathBuf>,
}

/// The one place Gannet reads where things live. Everything else gets paths as arguments.
fn dirs() -> Dirs {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| "/".into());
    let var = |name: &str, default: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(default))
    };
    let data = var("XDG_DATA_HOME", ".local/share");
    let data_dirs = std::env::var_os("XDG_DATA_DIRS")
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let in_data = |name: &str| {
        std::iter::once(data.join(name))
            .chain(
                std::env::split_paths(&data_dirs)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join(name)),
            )
            .collect::<Vec<_>>()
    };
    let (mime, thumbnailers) = (in_data("mime"), in_data("thumbnailers"));
    let config = var("XDG_CONFIG_HOME", ".config");
    let split = |name: &str, default: &str| {
        std::env::var_os(name)
            .filter(|d| !d.is_empty())
            .map_or_else(
                || std::env::split_paths(default).collect::<Vec<_>>(),
                |d| {
                    std::env::split_paths(&d)
                        .filter(|p| p.is_absolute())
                        .collect()
                },
            )
    };
    let (data_dirs, config_dirs) = (
        split("XDG_DATA_DIRS", "/usr/local/share:/usr/share"),
        split("XDG_CONFIG_DIRS", "/etc/xdg"),
    );
    let desktops: Vec<String> = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty())
        .map(str::to_string)
        .collect();
    let apps = gannet_core::apps::app_dirs(&data, &data_dirs);
    let mimeapps =
        gannet_core::apps::list_files(&config, &config_dirs, &data, &data_dirs, &desktops);
    let programs = split("PATH", "/usr/local/bin:/usr/bin");
    Dirs {
        cache: var("XDG_CACHE_HOME", ".cache"),
        state: var("XDG_STATE_HOME", ".local/state"),
        config,
        data,
        home,
        mime,
        thumbnailers,
        apps,
        mimeapps,
        desktops,
        programs,
    }
}

/// The language messages are in, as GLib chooses it for GTK apps: the first of `LANGUAGE`, then
/// the locale.
fn language() -> Option<String> {
    language_from(|v| std::env::var(v).ok())
}

fn language_from(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    let preferred =
        var("LANGUAGE").and_then(|l| l.split(':').find(|l| !l.is_empty()).map(str::to_string));
    preferred.or_else(|| {
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|v| var(v).filter(|l| !l.is_empty()))
    })
}

/// What to show: the folder, and an entry to put the cursor on if a file was named.
fn start_location(arg: Option<OsString>, home: &Path) -> PathBuf {
    let Some(arg) = arg else {
        return home.to_path_buf();
    };
    let path = arg
        .to_str()
        .and_then(from_file_uri)
        .unwrap_or_else(|| PathBuf::from(arg));
    let abs = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| "/".into())
            .join(path)
    };
    app::clean(&abs)
}

fn main() {
    // Folder names aren't always valid UTF-8, so neither are arguments.
    let arg = std::env::args_os().nth(1);
    // `gannet list`, `info`, `trash` and `restore`: no window, no display and no D-Bus.
    if let Some(verb) = arg
        .as_deref()
        .filter(|a| gannet_core::cli::is_verb(a))
        .and_then(|a| a.to_str())
    {
        std::process::exit(run_command(verb));
    }
    if let Some(a) = arg.as_deref().and_then(|a| a.to_str()) {
        if a == decode::ARG {
            decode::helper_main(std::env::args().nth(2).as_deref());
        }
        if a == decode::THUMBNAIL_ARG {
            decode::thumbnail_main();
        }
        if a == media::ARG {
            media::helper_main(&std::env::args().skip(2).collect::<Vec<_>>());
        }
        #[cfg(feature = "bench")]
        {
            let rest: Vec<String> = std::env::args().skip(2).collect();
            match a {
                media::TRY_ARG => media::try_main(rest.first().map_or("nothing", |w| w)),
                media::BENCH_TRY_ARG => media::bench_try(rest.first().map_or("nothing", |w| w)),
                media::BENCH_RUN_ARG => media::bench_run(&rest[0], &rest[1..]),
                _ => {}
            }
        }
        #[cfg(feature = "bench")]
        if a == decode::TRY_ARG {
            decode::try_main(std::env::args().nth(2).as_deref().unwrap_or("nothing"));
        }
        if a == service::ARG {
            service::main();
        }
        if a == portal::ARG {
            portal::main();
        }
        if a == openwith::ARG {
            openwith::main();
        }
        if a == service::CLAIM_ARG || a == service::RELEASE_ARG {
            service::claim_main(a == service::RELEASE_ARG);
        }
        if a == "--help" || a == "-h" {
            println!(
                "usage: gannet [FOLDER or FILE]\n       gannet --select PATH...\n       {}\n       {}\n       {}\n       gannet {} | {}\n       gannet {}\n       gannet {}\n       {}\n\nA folder named like a command opens as ./NAME. `gannet COMMAND --help` says more.",
                preview_window::USAGE,
                chooser::USAGE,
                openwith::USAGE,
                service::CLAIM_ARG,
                service::RELEASE_ARG,
                service::ARG,
                portal::ARG,
                gannet_core::cli::USAGE
            );
            return;
        }
        if a == "--version" {
            println!("gannet {}", env!("CARGO_PKG_VERSION"));
            return;
        }
    }
    let d = dirs();
    // `--preview FILE`: the preview window, on its own.
    let viewing = match arg.as_deref().is_some_and(|a| a == preview_window::ARG) {
        false => None,
        true => match preview_window::parse(std::env::args_os().skip(2)) {
            Some(mut v) => {
                let abs = start_location(Some(v.path.into_os_string()), &d.home);
                v.path = abs;
                Some(v)
            }
            None => {
                eprintln!("usage: {}", preview_window::USAGE);
                std::process::exit(2);
            }
        },
    };
    // `--choose MODE ...`: an Open or Save dialog for another program.
    let choosing = match arg.as_deref().is_some_and(|a| a == chooser::ARG) {
        false => None,
        true => match chooser::Spec::parse(std::env::args_os().skip(2)) {
            Some(s) => Some(s),
            None => {
                eprintln!("usage: {}", chooser::USAGE);
                std::process::exit(2);
            }
        },
    };
    let mut chooser_out = choosing.as_ref().and_then(|_| chooser::take_stdout());
    // `--select PATH...`: the first path's folder, with the paths in it selected.
    let selecting = arg.as_deref().is_some_and(|a| a == service::SELECT_ARG);
    let picks: Vec<PathBuf> = if selecting {
        std::env::args_os()
            .skip(2)
            .map(|a| start_location(Some(a), &d.home))
            .collect()
    } else {
        Vec::new()
    };
    let start_dir = match (picks.first(), &viewing) {
        _ if choosing.is_some() => choosing
            .as_ref()
            .and_then(chooser::Spec::start_folder)
            .unwrap_or_else(|| d.home.clone()),
        (_, Some(v)) => v
            .path
            .parent()
            .map_or_else(|| v.path.clone(), Path::to_path_buf),
        (Some(first), _) => first
            .parent()
            .map_or_else(|| first.clone(), Path::to_path_buf),
        (None, _) if selecting => d.home.clone(),
        (None, _) => start_location(arg, &d.home),
    };
    let theme_paths = ThemePaths::for_home(&d.home, &d.config);
    let (colors, source) = theme::load(&theme_paths);

    let window = match (&viewing, &choosing) {
        (Some(_), _) => wl::Wl::connect("Preview", preview_window::APP_ID, 960, 720),
        (_, Some(s)) => wl::Wl::connect_dialog(
            &s.title(),
            chooser::APP_ID,
            chooser::SIZE.0,
            chooser::SIZE.1,
            s.parent.as_deref().and_then(|p| p.strip_prefix("wayland:")),
            s.modal,
        ),
        _ => wl::Wl::connect("Gannet", "com.aliasproject.Gannet", 1100, 700),
    };
    let mut wl = match window {
        Ok(w) => w,
        Err(e) => {
            eprintln!("gannet: {e}");
            std::process::exit(1);
        }
    };
    // So Open With can sit over the list, as its child.
    if viewing.is_none() && choosing.is_none() {
        wl.export();
    }

    let mut text = text::Text::new(text::UI_PX, text::UI_HINTED);
    text.set_contrast(colors.dark);
    let primary = text::primary_font(&d.cache);
    match &primary {
        Some((path, index)) => {
            text.add_font(path, *index);
        }
        None => eprintln!("gannet: no font found; is fontconfig installed?"),
    }

    let wake =
        Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).expect("eventfd"));
    let (tx, rx) = channel();
    let hub = Hub {
        tx,
        wake: wake.clone(),
    };

    let mut places = standard_places(&d.home, &d.config, &d.data);
    places.extend(disk_places(&read_mounts()));
    // Nothing in the Trash is for opening or saving.
    if choosing.is_some() {
        places.retain(|p| p.kind != gannet_core::places::PlaceKind::Trash);
    }

    let (w, h) = wl.physical_size();
    let op_hub = hub.clone();
    let trash = TrashConfig::new(&d.data, rustix::process::geteuid().as_raw());
    let engine = Engine::new(trash, Arc::new(move |e| op_hub.send(Msg::Op(e))));
    let mut app = App::new(
        hub.clone(),
        engine,
        d.data.join("Trash/files"),
        colors,
        source,
        text,
        places,
        start_dir.clone(),
        w,
        h,
        wl.scale(),
    );
    app.folder_sorts = gannet_core::folder_sorts::FolderSorts::new(
        d.state.join("gannet/sorts"),
        gannet_core::places::newest_first_dirs(&d.home, &d.config),
    );
    app.pane.file = Some(preview::pane::state_file(&d.state));
    app.pane.state = app
        .pane
        .file
        .as_deref()
        .map(gannet_core::pane_state::read)
        .unwrap_or_default();
    app.servers_file = Some(d.state.join("gannet/servers"));
    let dir_watch = Watch::threaded().ok().map(Arc::new);
    app.watch = dir_watch.clone();
    let count_watch = gannet_core::counts::Watches::new().ok().map(Arc::new);
    app.counts = count_watch.clone();
    app.cache_home = Some(d.cache.clone());
    app.terminal = gannet_core::terminal::Terminal::find(
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR")
            .as_deref()
            .map(Path::new),
    );
    app.kinds = Arc::new(
        preview::Kinds::new(d.mime.clone(), language()).with_thumbnailers(d.thumbnailers.clone()),
    );
    let mut theme_watch = ThemeWatch::new(theme_paths.clone()).ok();
    // Gannet's own settings, in every window, read again whenever the file changes.
    let settings_file = d.config.join(gannet_core::settings::FILE);
    // Watched before it's read, so a change in between isn't missed.
    let mut settings_watch =
        gannet_core::watch::ConfigWatch::new(d.config.clone(), gannet_core::settings::FOLDER).ok();
    app.set_large_targets(gannet_core::settings::read(&settings_file).large_targets);
    // Pins, shared with GTK through its bookmarks file. The preview window has no sidebar.
    let mut bookmarks_watch = None;
    if viewing.is_none() {
        app.thumbs = Some(thumbs::Thumbs::new(
            hub.clone(),
            d.cache.clone(),
            app.kinds.clone(),
        ));
        app.set_bookmarks(d.config.join(gannet_core::bookmarks::FILE));
        bookmarks_watch =
            gannet_core::watch::ConfigWatch::new(d.config.clone(), gannet_core::bookmarks::FOLDER)
                .ok();
    }
    let mut theme_due: Option<Instant> = None;
    #[cfg(feature = "bench")]
    {
        app.slow_read = std::env::var("GANNET_SLOW_READ_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(std::time::Duration::from_millis);
        app.slow_preview = std::env::var("GANNET_SLOW_PREVIEW_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(std::time::Duration::from_millis);
        app.engine.slow_copy = std::env::var("GANNET_SLOW_COPY_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(std::time::Duration::from_millis);
        // So the end-to-end checks can fill a disk partway through a move.
        app.engine.skip_space_check = std::env::var_os("GANNET_SKIP_SPACE_CHECK").is_some();
        // So the end-to-end checks can ask about an archive of a few MiB.
        if let Some(bytes) = std::env::var("GANNET_EXTRACT_ASK_AFTER")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            app.engine.extract_limits.ask_after = bytes;
        }
        // So they can extract onto a disk of a few MiB, which keeping 1 GiB free would refuse.
        if let Some(bytes) = std::env::var("GANNET_EXTRACT_KEEP_FREE")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            app.engine.extract_limits.keep_free = bytes;
            app.engine.extract_limits.keep_free_percent = 0;
        }
    }
    // Saving a file again starts on it.
    let saving_over = choosing
        .as_ref()
        .and_then(|s| s.file.as_ref())
        .filter(|f| f.parent() == Some(start_dir.as_path()) && f.exists())
        .and_then(|f| f.file_name())
        .map(|n| n.as_encoded_bytes().to_vec());
    if let Some(s) = choosing {
        app.chooser = Some(chooser::Chooser::new(s, &d.mime, chooser_out.take()));
    }
    let names: Vec<Vec<u8>> = picks
        .iter()
        .filter(|p| p.parent() == Some(start_dir.as_path()))
        .filter_map(|p| p.file_name())
        .map(|n| n.as_encoded_bytes().to_vec())
        .collect();
    // The list's preview window, while one is open.
    let mut previewer: Option<preview_window::Child> = None;
    let following = viewing.as_ref().is_some_and(|v| v.follow);
    if let Some(v) = viewing {
        app.show_hidden = v.hidden;
        // Opened by the list, it's told the list's order; on its own, the folder's own.
        if let Some(sort) = v.sort {
            app.sort = sort;
        }
        // Following the list, the order always comes from the list, never from what's saved.
        app.fixed_sort = v.sort.is_some() || v.follow;
        app.start_viewer(v.path);
        if v.follow {
            preview_window::listen_to_the_list(hub.clone());
        }
    } else if let Some(name) = saving_over {
        app.open_selecting(start_dir, vec![name]);
    } else if names.is_empty() {
        app.go(gannet_core::history::Stop {
            dir: start_dir,
            cursor_name: None,
            search: None,
        });
    } else {
        app.open_selecting(start_dir, names);
    }
    let mut first_frame = true;
    // What screen readers see, while one is running.
    let mut a11y = a11y::Link::new();
    #[cfg(feature = "bench")]
    let mut bench = bench::Bench::new(app.viewer);

    loop {
        #[cfg(feature = "bench")]
        let busy_start = Instant::now();
        if let Err(e) = wl.queue.dispatch_pending(&mut wl.state) {
            eprintln!("gannet: Wayland error: {e}");
            say_why_the_connection_ended(&wl);
            std::process::exit(1);
        }
        while let Some(i) = wl.state.inputs.pop_front() {
            if matches!(i, wl::Input::Resized) {
                let (w, h) = wl.physical_size();
                app.resized(w, h, wl.scale());
            }
            app.input(i);
        }
        while let Ok(m) = rx.try_recv() {
            app.on_msg(m);
        }
        let now = Instant::now();
        app.on_timer(now);
        if theme_due.is_some_and(|t| t <= now) {
            theme_due = None;
            if let Some(c) = theme::reload(&theme_paths) {
                app.set_colors(c, theme::Source::AliasOs);
            }
        }
        for cmd in app.cmds.drain(..) {
            match cmd {
                Cmd::Title(t) => wl.set_title(&t),
                Cmd::Cursor(c) => wl.set_cursor(c),
                Cmd::SetClipboard(offers) => {
                    wl.set_clipboard(wl::Offer {
                        mimes: offers
                            .into_iter()
                            .map(|(m, d)| (m.to_string(), Arc::new(d)))
                            .collect(),
                    });
                }
                Cmd::ClearClipboard => wl.clear_clipboard(),
                Cmd::ReadClipboard(purpose) => read_clipboard(&wl, &hub, purpose),
                Cmd::StartDrag {
                    formats,
                    marker,
                    move_only,
                    icon,
                } => {
                    let mut mimes: Vec<_> = formats
                        .into_iter()
                        .map(|(m, d)| (m.to_string(), Arc::new(d)))
                        .collect();
                    mimes.extend(marker.map(|m| (m.mime(), Arc::new(Vec::new()))));
                    wl.start_drag(wl::Offer { mimes }, move_only, icon);
                }
                Cmd::CancelDrag => wl.cancel_drag(),
                Cmd::AcceptDrop(accept) => wl.accept_drop(accept),
                Cmd::ReadDrop {
                    dest,
                    trash,
                    decided,
                    pin,
                } => read_drop(&wl, &hub, dest, trash, decided, pin),
                Cmd::FinishDrop => wl.finish_drop(),
                Cmd::AbandonDrop => wl.abandon_drop(),
                Cmd::OpenPreview {
                    generation,
                    path,
                    hidden,
                    sort,
                } => {
                    // Replacing one closes it.
                    previewer = None;
                    match preview_window::Child::start(&hub, generation, &path, hidden, sort) {
                        Ok(child) => previewer = Some(child),
                        Err(e) => {
                            hub.send(Msg::Notice(format!("Couldn't open the preview: {e}")));
                            hub.send(Msg::PreviewEnded {
                                generation,
                                crashed: false,
                            });
                        }
                    }
                }
                Cmd::ClosePreview => previewer = None,
                Cmd::PreviewShow(path, sort) => {
                    if let Some(p) = previewer.as_mut() {
                        p.show(&path, sort);
                    }
                }
                Cmd::PreviewStepped(path) => {
                    if following {
                        preview_window::tell_the_list(&path);
                    }
                }
                Cmd::OpenWith(paths) => openwith::ask(hub.clone(), paths, wl.exported(), &d),
                Cmd::Quit => {
                    // A chooser tells the service what was picked as it goes.
                    if let Some(c) = app.chooser.as_mut() {
                        c.finish();
                    }
                    return;
                }
            }
        }
        // Before painting, so what's left of it isn't drawn.
        app.drop_left_composing();
        if wl.must_paint() || (app.needs_paint() && wl.can_paint() && app.hold_paint.is_none()) {
            let damage = app.take_damage(wl.must_paint());
            #[cfg(feature = "bench")]
            let t0 = Instant::now();
            wl.paint(&damage, |c| app.paint(c));
            #[cfg(feature = "bench")]
            bench.painted(t0.elapsed(), &app);
            if first_frame {
                first_frame = false;
                after_first_frame(&hub, &d.cache, primary.clone());
                app.ask_desktop_theme();
                // Drives aren't needed for the first frame, and the preview window has no sidebar.
                if !app.viewer {
                    let address = gannet_core::bus::system_address(
                        std::env::var("DBUS_SYSTEM_BUS_ADDRESS").ok().as_deref(),
                    );
                    app.system_bus = Some(address.clone());
                    drives::watch(hub.clone(), address);
                }
                // Every window is served to screen readers, and only a file manager window offers
                // "Set as background".
                let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
                if let Some(address) = gannet_core::bus::session_address(
                    std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().as_deref(),
                    runtime.as_deref(),
                ) {
                    let manager = !app.viewer && app.chooser.is_none();
                    if manager {
                        app.session_bus = Some(address.clone());
                    }
                    // The preview reads nothing ahead from a share.
                    app.gvfs_root = runtime.as_ref().map(|r| r.join("gvfs"));
                    // Any window with a sidebar shows the network shares, a chooser's too.
                    if !app.viewer {
                        app.network_bus = Some(address.clone());
                    }
                    session::watch(
                        hub.clone(),
                        address,
                        manager,
                        !app.viewer,
                        a11y.shared.clone(),
                        std::env::var("AT_SPI_BUS_ADDRESS").ok(),
                    );
                }
            }
            let mut missing = app.text.take_missing();
            missing.extend(
                app.doc_fonts
                    .as_mut()
                    .map(|f| f.take_missing())
                    .unwrap_or_default(),
            );
            missing.extend(
                app.title_text
                    .as_mut()
                    .map(|t| t.take_missing())
                    .unwrap_or_default(),
            );
            if !missing.is_empty() {
                find_fallback_fonts(&hub, missing);
            }
        }
        // After painting, so what a screen reader is told is placed as it's drawn.
        a11y.update(&mut app);
        // Likewise for an input method, whose own window opens by the caret.
        wl.tell_typing(app.typing());
        #[cfg(feature = "bench")]
        bench.idle(&mut app);
        #[cfg(feature = "bench")]
        bench.busy(busy_start.elapsed());
        // A full socket isn't an error: wait until it can take more. Anything else means
        // the compositor has gone, and a window with no compositor has nothing to do.
        let flush_blocked = match wl.conn.flush() {
            Ok(()) => false,
            Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(e) => {
                eprintln!("gannet: lost the Wayland connection: {e}");
                say_why_the_connection_ended(&wl);
                std::process::exit(1);
            }
        };

        // Sleep until something happens. With nothing due, this is an endless wait.
        let Some(guard) = wl.queue.prepare_read() else {
            continue;
        };
        let deadline = [app.next_deadline(), theme_due].into_iter().flatten().min();
        let timeout = deadline.map(|t| {
            let d = t.saturating_duration_since(Instant::now());
            Timespec {
                tv_sec: d.as_secs() as _,
                tv_nsec: d.subsec_nanos() as _,
            }
        });
        let mut fds = vec![
            PollFd::from_borrowed_fd(
                wl.fd(),
                if flush_blocked {
                    PollFlags::IN | PollFlags::OUT
                } else {
                    PollFlags::IN
                },
            ),
            PollFd::new(&*wake, PollFlags::IN),
        ];
        let repeat = wl.repeat_fd();
        let repeat_at = repeat.map(|f| {
            fds.push(PollFd::from_borrowed_fd(f, PollFlags::IN));
            fds.len() - 1
        });
        let dir_at = dir_watch.as_ref().map(|w| {
            fds.push(PollFd::from_borrowed_fd(w.as_ref().as_fd(), PollFlags::IN));
            fds.len() - 1
        });
        let counts_at = count_watch.as_ref().map(|w| {
            fds.push(PollFd::from_borrowed_fd(w.as_ref().as_fd(), PollFlags::IN));
            fds.len() - 1
        });
        let theme_at = theme_watch.as_ref().map(|w| {
            fds.push(PollFd::from_borrowed_fd(w.watch.as_fd(), PollFlags::IN));
            fds.len() - 1
        });
        let bookmarks_at = bookmarks_watch.as_ref().map(|w| {
            fds.push(PollFd::from_borrowed_fd(w.watch.as_fd(), PollFlags::IN));
            fds.len() - 1
        });
        let settings_at = settings_watch.as_ref().map(|w| {
            fds.push(PollFd::from_borrowed_fd(w.watch.as_fd(), PollFlags::IN));
            fds.len() - 1
        });
        let _ = poll(&mut fds, timeout.as_ref());
        let ready = |i: usize| {
            fds[i]
                .revents()
                .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP)
        };
        let (wl_ready, wake_ready) = (ready(0), ready(1));
        let wl_hup = fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR);
        let repeat_ready = repeat_at.is_some_and(ready);
        let dir_ready = dir_at.is_some_and(ready);
        let counts_ready = counts_at.is_some_and(ready);
        let theme_ready = theme_at.is_some_and(ready);
        let bookmarks_ready = bookmarks_at.is_some_and(ready);
        let settings_ready = settings_at.is_some_and(ready);
        drop(fds);
        let read_error = if wl_ready {
            guard.read().err().filter(read_is_fatal)
        } else {
            None
        };
        if read_error.is_some() || wl_hup {
            // The compositor went away, or it disconnected this program, in which case it may have
            // said why. A hang-up with nothing wrong is just the session ending.
            let (w, h) = wl.physical_size();
            match &read_error {
                Some(e) => {
                    eprintln!("gannet: reading from the compositor failed: {e} (window {w}x{h})")
                }
                None => eprintln!("gannet: the compositor hung up (window {w}x{h})"),
            }
            if say_why_the_connection_ended(&wl) || read_error.is_some() {
                std::process::exit(1);
            }
            return;
        }
        if wake_ready {
            let mut buf = [0u8; 8];
            let _ = rustix::io::read(&*wake, &mut buf);
        }
        if repeat_ready {
            wl.on_repeat_timer();
        }
        if dir_ready && dir_watch.as_ref().is_some_and(|w| w.drain()) {
            app.folder_changed();
        }
        if counts_ready {
            app.counts_changed();
        }
        if bookmarks_ready
            && bookmarks_watch
                .as_mut()
                .is_some_and(gannet_core::watch::ConfigWatch::changed)
        {
            app.bookmarks_changed();
        }
        if settings_ready
            && settings_watch
                .as_mut()
                .is_some_and(gannet_core::watch::ConfigWatch::changed)
        {
            app.set_large_targets(gannet_core::settings::read(&settings_file).large_targets);
        }
        if theme_ready && theme_watch.as_mut().is_some_and(ThemeWatch::changed) {
            // A swap deletes then moves; a short wait lets it finish.
            theme_due = Some(Instant::now() + std::time::Duration::from_millis(15));
        }
    }
}

/// Runs one of the commands for scripts. Returns the exit code.
fn run_command(verb: &str) -> i32 {
    // Guessing would aim relative paths somewhere else, and `trash` would move the wrong thing.
    let cwd = match std::env::current_dir() {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "gannet {verb}: can't tell what the current folder is: {}",
                gannet_core::listing::describe(&e)
            );
            return 1;
        }
    };
    let d = dirs();
    let mut env = gannet_core::cli::Env {
        cwd,
        trash: TrashConfig::new(&d.data, rustix::process::geteuid().as_raw()),
        mounts: read_mounts(),
        sorts: gannet_core::folder_sorts::FolderSorts::new(
            d.state.join("gannet/sorts"),
            gannet_core::places::newest_first_dirs(&d.home, &d.config),
        ),
        disks_give_up: gannet_core::listing::DISKS_GIVE_UP,
    };
    let args: Vec<OsString> = std::env::args_os().skip(2).collect();
    gannet_core::cli::run(
        &mut env,
        verb,
        &args,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}

/// A read reports `WouldBlock` when it had nothing to dispatch, which is ordinary: all that arrived
/// might be a message the library handles itself, like the `delete_id` from destroying a buffer,
/// and resizing destroys plenty.
fn read_is_fatal(error: &WaylandError) -> bool {
    !matches!(error, WaylandError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

/// A compositor that disconnects a client for breaking the protocol leaves the reason here. Returns
/// whether it did.
fn say_why_the_connection_ended(wl: &wl::Wl) -> bool {
    let Some(error) = wl.conn.protocol_error() else {
        return false;
    };
    let (w, h) = wl.physical_size();
    eprintln!(
        "gannet: the compositor closed the connection: {}@{} error {}: {} (window {w}x{h})",
        error.object_interface, error.object_id, error.code, error.message
    );
    true
}

/// Asks for the clipboard's contents. The read happens off to the side, because another
/// program is on the other end of that pipe and might stall.
fn read_clipboard(wl: &wl::Wl, hub: &Hub, purpose: app::Paste) {
    const MAX: u64 = 64 * 1024 * 1024;
    let offered = wl.clipboard_mimes();
    let mime = match purpose {
        app::Paste::Files { .. } => clipboard::preferred_file_mime(&offered),
        app::Paste::IntoField { .. } => clipboard::preferred_text_mime(&offered),
    };
    let fd = mime.and_then(|m| wl.read_clipboard(m));
    let (Some(mime), Some(fd)) = (mime, fd) else {
        // Still an answer: the app is waiting for one.
        hub.send(Msg::Clipboard(Some(Vec::new()), String::new(), purpose));
        return;
    };
    // KDE programs flag a cut in a format of its own.
    let kde = (mime == clipboard::URI_LIST && offered.iter().any(|o| o == clipboard::KDE_CUT))
        .then(|| wl.read_clipboard(clipboard::KDE_CUT))
        .flatten();
    let hub = hub.clone();
    let _ = std::thread::Builder::new()
        .name("gannet-paste".into())
        .spawn(move || {
            let data = clipboard::read_limited(std::fs::File::from(fd), MAX);
            let is_cut = kde
                .and_then(|k| clipboard::read_limited(std::fs::File::from(k), 16))
                .is_some_and(|d| d.first() == Some(&b'1'));
            let mime = if is_cut {
                clipboard::URI_LIST_CUT
            } else {
                mime
            };
            hub.send(Msg::Clipboard(data, mime.to_string(), purpose));
        });
}

/// Reads a dropped file list off the main thread, since the other program can stall.
fn read_drop(
    wl: &wl::Wl,
    hub: &Hub,
    dest: PathBuf,
    trash: bool,
    decided: Option<app::DropAction>,
    pin: Option<gannet_core::bookmarks::Spot>,
) {
    const MAX: u64 = 64 * 1024 * 1024;
    /// The largest picture taken from a browser.
    const MAX_IMAGE: u64 = 256 * 1024 * 1024;
    let nothing = |dest, pin| app::Dropped {
        paths: Vec::new(),
        dest,
        trash,
        can_copy: false,
        can_move: false,
        decided,
        all_local: false,
        saved: None,
        link: false,
        pin,
    };
    let Some(read) = wl.read_drop() else {
        hub.send(Msg::Dropped(nothing(dest, pin)));
        return;
    };
    let (can_copy, can_move) = (read.can_copy, read.can_move);
    // The other program can stall forever, and an unanswered drop would refuse every later one.
    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);
    // The list and the picture are read at once: the other program may fill one pipe and wait
    // on it before it writes the other.
    let read_in_thread = |fd: Option<std::os::fd::OwnedFd>, max: u64| {
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(fd) = fd {
            // If this can't start, the sender goes with it, and the waiter answers right away.
            let _ = std::thread::Builder::new()
                .name("gannet-drop".into())
                .spawn(move || {
                    let _ = tx.send(clipboard::read_limited(std::fs::File::from(fd), max));
                });
        }
        rx
    };
    let list = read_in_thread(read.list, MAX);
    let (image_mime, image_fd) = read
        .image
        .map_or((None, None), |(m, fd)| (Some(m), Some(fd)));
    // The picture says why it didn't come: too big, or nothing.
    let (image_tx, image) = std::sync::mpsc::channel::<Result<Vec<u8>, &'static str>>();
    if let Some(fd) = image_fd {
        let _ = std::thread::Builder::new()
            .name("gannet-drop".into())
            .spawn(move || {
                use std::io::Read;
                let mut bytes = Vec::new();
                let read = std::fs::File::from(fd)
                    .take(MAX_IMAGE + 1)
                    .read_to_end(&mut bytes);
                let _ = image_tx.send(match read {
                    Ok(_) if bytes.len() as u64 > MAX_IMAGE => Err("it's bigger than 256 MiB"),
                    Ok(_) if bytes.is_empty() => Err("it didn't arrive"),
                    Ok(_) => Ok(bytes),
                    Err(_) => Err("it didn't arrive"),
                });
            });
    }
    let waiter = hub.clone();
    let (wait_dest, wait_trash, pin_back) = (dest.clone(), trash, pin.clone());
    let waiting = std::thread::Builder::new()
        .name("gannet-drop-wait".into())
        .spawn(move || {
            let until = std::time::Instant::now() + PATIENCE;
            let data = list
                .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
                .ok()
                .flatten()
                .unwrap_or_default();
            let (paths, _) = clipboard::parse(clipboard::URI_LIST, &data);
            let all_local = clipboard::uri_list_is_all_local(&data, &paths);
            let address = gannet_core::webdrop::web_address(&data);
            // Files win: a picture is only kept when nothing else came.
            let saved = image_mime
                .filter(|_| paths.is_empty() && pin.is_none())
                .map(|mime| {
                    if wait_trash {
                        return Err("a picture from a browser can't go to the Trash".to_string());
                    }
                    let bytes = image
                        .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
                        .unwrap_or(Err("it didn't arrive"))
                        .map_err(str::to_string)?;
                    let name = gannet_core::webdrop::image_name(address.as_deref(), mime);
                    gannet_core::webdrop::save_new(&wait_dest, &name, &bytes)
                        .map_err(|e| gannet_core::listing::describe(&e).to_lowercase())
                });
            let link = paths.is_empty() && saved.is_none() && address.is_some();
            waiter.send(Msg::Dropped(app::Dropped {
                paths,
                dest: wait_dest,
                trash: wait_trash,
                can_copy,
                can_move,
                decided,
                all_local,
                saved,
                link,
                pin,
            }));
        });
    if waiting.is_err() {
        hub.send(Msg::Dropped(nothing(dest, pin_back)));
    }
}

/// Work that mustn't delay the first frame: confirm the font the cache file named.
fn after_first_frame(hub: &Hub, cache: &Path, primary: Option<(PathBuf, u32)>) {
    let (hub, cache) = (hub.clone(), cache.to_path_buf());
    let _ = std::thread::Builder::new()
        .name("gannet-fonts".into())
        .spawn(move || {
            if let Some(found) = text::fc_match(text::UI_FONT)
                && Some(&found) != primary.as_ref()
            {
                text::store_primary_font(&cache, &found);
                hub.send(Msg::PrimaryFont(found.0, found.1));
            }
        });
}

/// Lookups for one batch of missing characters. Characters left over show blank.
const MAX_FONT_LOOKUPS: usize = 64;

fn find_fallback_fonts(hub: &Hub, chars: Vec<char>) {
    let hub = hub.clone();
    let _ = std::thread::Builder::new()
        .name("gannet-fonts".into())
        .spawn(move || {
            let mut found: Vec<PathBuf> = Vec::new();
            // A long document can need thousands of characters, and one font found for the first
            // usually has the rest, so it's asked before fontconfig is.
            let mut have: Vec<(Vec<u8>, u32)> = Vec::new();
            // fontconfig always answers with something, even for a character no font has, so a file
            // full of those would still be a process each without a limit.
            let mut asked = 0;
            for ch in chars {
                if asked >= MAX_FONT_LOOKUPS {
                    break;
                }
                if have
                    .iter()
                    .any(|(bytes, index)| text::font_has(bytes, *index, ch))
                {
                    continue;
                }
                asked += 1;
                if let Some((path, index)) =
                    text::fc_match(&format!("{}:charset={:x}", text::UI_FONT, ch as u32))
                    && !found.contains(&path)
                {
                    found.push(path.clone());
                    if let Ok(bytes) = std::fs::read(&path) {
                        have.push((bytes, index));
                    }
                    hub.send(Msg::Font(path, index));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn nothing_to_read_isnt_a_lost_connection() {
        assert!(!read_is_fatal(&WaylandError::Io(Error::from(
            ErrorKind::WouldBlock
        ))));
    }

    #[test]
    fn the_language_is_glibs() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |v: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == v)
                    .map(|(_, x)| x.to_string())
            }
        };
        assert_eq!(
            language_from(env(&[("LANG", "en_US.UTF-8"), ("LANGUAGE", "de:fr")])).as_deref(),
            Some("de")
        );
        assert_eq!(
            language_from(env(&[("LANG", "en_US.UTF-8")])).as_deref(),
            Some("en_US.UTF-8")
        );
        assert_eq!(
            language_from(env(&[("LANG", "en_US.UTF-8"), ("LC_ALL", "pt_BR.UTF-8")])).as_deref(),
            Some("pt_BR.UTF-8")
        );
        assert_eq!(
            language_from(env(&[("LANG", "C.UTF-8"), ("LANGUAGE", ":de")])).as_deref(),
            Some("de"),
            "as GLib reads it, in any locale"
        );
        assert_eq!(language_from(env(&[])), None);
    }

    #[test]
    fn a_really_broken_connection_is() {
        assert!(read_is_fatal(&WaylandError::Io(Error::from(
            ErrorKind::BrokenPipe
        ))));
        assert!(read_is_fatal(&WaylandError::Io(Error::from(
            ErrorKind::ConnectionReset
        ))));
    }
}

#[cfg(feature = "bench")]
mod bench {
    //! Stamps and state dumps for bench/ and the end-to-end checks.

    use std::io::Write;
    use std::time::Duration;

    use crate::app::{App, Edit};

    pub struct Bench {
        log: Option<std::fs::File>,
        state_path: Option<String>,
        last_state: String,
        /// The folder whose rows have been reported. A fast load can finish between two
        /// paints, so a paint that isn't ready can't be relied on to mark a new one.
        rows_stamped: Option<std::path::PathBuf>,
        loads_stamped: u64,
        /// The search results last reported: what for, how many, and whether they were all.
        search_stamped: Option<(String, usize, bool)>,
        thumbs_stamped: (usize, usize),
        /// How many folders on screen show their count, of how many folders are on screen.
        counts_stamped: (usize, usize),
    }

    pub fn mono_ms() -> f64 {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        t.tv_sec as f64 * 1000.0 + t.tv_nsec as f64 / 1e6
    }

    impl Bench {
        /// The preview window writes beside the list, as both see the same environment.
        pub fn new(viewer: bool) -> Self {
            let suffix = if viewer { ".preview" } else { "" };
            Self {
                log: std::env::var("GANNET_BENCH_LOG")
                    .ok()
                    .and_then(|p| std::fs::File::create(format!("{p}{suffix}")).ok()),
                state_path: std::env::var("GANNET_STATE")
                    .ok()
                    .map(|p| format!("{p}{suffix}")),
                last_state: String::new(),
                rows_stamped: None,
                loads_stamped: 0,
                search_stamped: None,
                thumbs_stamped: (0, 0),
                counts_stamped: (0, 0),
            }
        }

        fn stamp(&mut self, line: String) {
            if let Some(f) = &mut self.log {
                let _ = writeln!(f, "{line}");
            }
        }

        pub fn painted(&mut self, took: Duration, app: &App) {
            let ready = app.listing.as_ref().is_some_and(|l| l.complete)
                && !app.loading
                && !app.rows.is_empty();
            self.stamp(format!("paint {} {:.1}", took.as_micros(), mono_ms()));
            if ready && self.rows_stamped.as_ref() != Some(&app.dir) {
                self.rows_stamped = Some(app.dir.clone());
                self.stamp(format!(
                    "rows {} {:.1} {:.1}",
                    app.rows.len(),
                    mono_ms(),
                    app.load_elapsed().as_secs_f64() * 1000.0
                ));
            }
            if !ready {
                self.rows_stamped = None;
            }
            // The folders on screen that show their count, as each paint shows more.
            if let Some(l) = app.listing.as_ref().filter(|_| self.log.is_some()) {
                let row_h = app.layout().row_h.max(1);
                let first = (app.scroll / row_h as f64) as usize;
                let on_screen = (app.layout().list.h / row_h + 1) as usize;
                let dirs = app
                    .rows
                    .iter()
                    .skip(first)
                    .take(on_screen)
                    .filter(|&&i| l.kind(i).is_dirlike());
                let (known, all) = dirs.fold((0, 0), |(k, a), &i| {
                    (
                        k + usize::from(l.items(i, app.show_hidden).is_some()),
                        a + 1,
                    )
                });
                if (known, all) != self.counts_stamped {
                    self.counts_stamped = (known, all);
                    self.stamp(format!("counts {known} {all} {:.1}", mono_ms()));
                }
            }
            // Each time the folder is read again, as when a change to it is seen.
            if app.loads() != self.loads_stamped {
                self.loads_stamped = app.loads();
                self.stamp(format!("load {} {:.1}", self.loads_stamped, mono_ms()));
            }
            // Search results as they're painted, timed from when the search started.
            if let Some((l, s)) = app.listing.as_ref().and_then(|l| Some((l, l.search()?))) {
                let now = (s.query.clone(), app.rows.len(), l.complete);
                if self.search_stamped.as_ref() != Some(&now) {
                    self.stamp(format!(
                        "search {} {} {:.1} {}",
                        now.2,
                        now.1,
                        app.load_elapsed().as_secs_f64() * 1000.0,
                        now.0
                    ));
                    self.search_stamped = Some(now);
                }
            }
        }

        /// The time spent on one pass of the main loop, which is how long the UI can't respond.
        pub fn busy(&mut self, took: Duration) {
            if took > Duration::from_micros(500) {
                self.stamp(format!("busy {}", took.as_micros()));
            }
        }

        /// Writes the visible state when it changes, for checks to wait on.
        pub fn idle(&mut self, app: &mut App) {
            // How many rows have a thumbnail, and how many are still being looked for or made. A
            // row just off screen can get one without a paint, so this isn't stamped there.
            if self.log.is_some() {
                let thumbs = (
                    thumbnailed(app).len(),
                    app.thumbs.as_ref().map_or(0, |t| t.waiting()),
                );
                if thumbs != self.thumbs_stamped {
                    self.thumbs_stamped = thumbs;
                    self.stamp(format!("thumbs {} {} {:.1}", thumbs.0, thumbs.1, mono_ms()));
                }
            }
            let Some(path) = self.state_path.clone() else {
                return;
            };
            let targets = targets(app);
            let state = dump(app, &targets);
            if state != self.last_state {
                let tmp = format!("{path}.tmp");
                if std::fs::write(&tmp, &state).is_ok() {
                    let _ = std::fs::rename(&tmp, &path);
                }
                self.last_state = state;
            }
        }
    }

    fn esc(s: &str) -> String {
        let mut o = String::with_capacity(s.len() + 2);
        o.push('"');
        for c in s.chars() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
                c => o.push(c),
            }
        }
        o.push('"');
        o
    }

    fn list(v: impl Iterator<Item = String>) -> String {
        format!("[{}]", v.map(|s| esc(&s)).collect::<Vec<_>>().join(","))
    }

    /// Where the targets are, each as `[x, y, w, h]`, for checking their sizes: Back, Forward
    /// and Up, the crumbs showing, the list's row height, the column headings, each place, each
    /// eject button, the panel's buttons and the menu's items.
    fn targets(a: &mut App) -> String {
        let rect = |r: crate::canvas::Rect| format!("[{},{},{},{}]", r.x, r.y, r.w, r.h);
        let rects = |v: Vec<crate::canvas::Rect>| {
            format!(
                "[{}]",
                v.into_iter().map(rect).collect::<Vec<_>>().join(",")
            )
        };
        let l = a.layout();
        let toolbar = l.toolbar;
        let crumbs = a
            .crumbs()
            .into_iter()
            .map(|(x, w, _)| crate::canvas::Rect::new(x, toolbar.y, w, toolbar.h))
            .collect();
        let places = (0..a.places.len())
            .map(|i| {
                crate::canvas::Rect::new(l.sidebar.x, a.place_top(i), l.sidebar.w, a.place_h())
            })
            .collect();
        let ejects = (0..a.places.len())
            .filter_map(|i| a.eject_rect(i))
            .collect();
        let closes = (0..a.panel_rows()).map(|k| a.panel_close_rect(k)).collect();
        // A gone folder's buttons, each as its label, its place, and whether it has the keyboard.
        let focus = a.gone.as_ref().and_then(|g| g.focus);
        let gone = format!(
            "[{}]",
            a.gone_buttons()
                .into_iter()
                .map(|(b, label, r)| format!("[{},{},{}]", esc(&label), rect(r), focus == Some(b)))
                .collect::<Vec<_>>()
                .join(",")
        );
        // A menu's items, and its submenu's, but not the separators between them, which aren't
        // targets.
        let items = |m: &crate::app::Menu| {
            (0..m.items.len())
                .filter(|&i| !m.items[i].is_separator())
                .map(|i| a.menu_item_rect(m, i))
                .collect()
        };
        let menu = a.menu.as_ref().map(items);
        let submenu = a.menu.as_ref().and_then(|m| m.sub.as_deref()).map(items);
        // A conflict's checkbox row or the passphrase field, Empty Trash, and Quick View's Open.
        let line = matches!(
            a.dialog,
            Some(crate::app::Dialog::Conflict { .. } | crate::app::Dialog::Unlock { .. })
        )
        .then(|| a.dialog_check_rect());
        let optional = |r: Option<crate::canvas::Rect>| r.map_or_else(|| "null".to_string(), rect);
        let (empty_trash, info_open) =
            (optional(a.empty_trash_rect()), optional(a.info_open_rect()));
        let ticked = matches!(
            a.dialog,
            Some(crate::app::Dialog::Conflict {
                apply_to_all: true,
                ..
            })
        );
        // The open dialog's box, its title's lines and its buttons, and a plain one's message as
        // it's drawn.
        let dialog = match a.dialog.take() {
            Some(d) => {
                let (r, title, buttons) = (
                    a.dialog_rect_for(&d),
                    a.dialog_title(&d),
                    a.dialog_button_rects(&d),
                );
                let plain = !matches!(
                    d,
                    crate::app::Dialog::Server(_)
                        | crate::app::Dialog::Format(_)
                        | crate::app::Dialog::RenameMany(_)
                );
                let message = if plain {
                    a.dialog_message(&d)
                } else {
                    Vec::new()
                };
                a.dialog = Some(d);
                format!(
                    "{{\"rect\":{},\"title\":{},\"message\":{},\"buttons\":{}}}",
                    rect(r),
                    list(title.into_iter()),
                    list(message.into_iter()),
                    rects(buttons)
                )
            }
            None => "null".to_string(),
        };
        // The format dialog's parts: its box, the note under the name, where the formats show,
        // each format's row as scrolled, which of them show, and the buttons.
        let format = match a.dialog.take() {
            Some(d @ crate::app::Dialog::Format(_)) => {
                let crate::app::Dialog::Format(f) = &d else {
                    unreachable!()
                };
                let l = a.format_layout(f);
                let shows: Vec<String> = (0..l.kinds.len())
                    .map(|i| l.kinds_view.shows(i).to_string())
                    .collect();
                let buttons = a.dialog_button_rects(&d);
                let out = format!(
                    "{{\"rect\":{},\"note\":{},\"view\":{},\"kinds\":{},\"shows\":[{}],\"scroll\":{},\"most\":{},\"buttons\":{}}}",
                    rect(l.rect),
                    rect(l.name_line),
                    rect(l.kinds_view.view),
                    rects(l.kinds.clone()),
                    shows.join(","),
                    l.kinds_view.scroll,
                    l.kinds_view.most(),
                    rects(buttons)
                );
                a.dialog = Some(d);
                out
            }
            d => {
                a.dialog = d;
                "null".to_string()
            }
        };
        format!(
            "{{\"tabs\":{},\"tab\":{},\"tab_rects\":{},\"new_tab\":{},\"name_field\":{},\"large\":{},\"nav\":{},\"crumbs\":{},\"row_h\":{},\"header\":{},\"places\":{},\"ejects\":{},\"closes\":{},\"menu\":{},\"submenu\":{},\"gone\":{},\"dialog_line\":{},\"empty_trash\":{},\"info_open\":{},\"dialog_ticked\":{},\"format\":{},\"dialog\":{},\"caret\":{}}}",
            list(a.tab_labels().into_iter()),
            a.tabs.at(),
            rects(
                a.tab_strip()
                    .map(|s| (0..a.tabs.len()).map(|i| s.tab(i)).collect())
                    .unwrap_or_default()
            ),
            optional(a.tab_strip().map(|s| s.new)),
            a.name_field_rect().map_or_else(|| "null".to_string(), rect),
            a.large_targets,
            rects((0..3).map(|i| a.nav_rect(i)).collect()),
            rects(crumbs),
            l.row_h,
            rect(l.header),
            rects(places),
            rects(ejects),
            rects(closes),
            menu.map_or_else(|| "null".to_string(), rects),
            submenu.map_or_else(|| "null".to_string(), rects),
            gone,
            optional(line),
            empty_trash,
            info_open,
            ticked,
            format,
            dialog,
            a.typing()
                .and(a.caret_drawn)
                .map_or_else(|| "null".to_string(), |(_, r)| rect(r)),
        )
    }

    pub fn dump(a: &App, targets: &str) -> String {
        let tooltip = a.tips.shown.as_ref().map_or_else(
            || "null".to_string(),
            |t| {
                format!(
                    "{{\"text\":{},\"rect\":[{},{},{},{}]}}",
                    esc(t.text()),
                    t.rect.x,
                    t.rect.y,
                    t.rect.w,
                    t.rect.h
                )
            },
        );
        let name = |i: u32| {
            a.listing.as_ref().map_or_else(String::new, |l| {
                String::from_utf8_lossy(l.name(i)).into_owned()
            })
        };
        let edit = match &a.edit {
            Edit::None => "none".to_string(),
            Edit::Path(f) => format!("path:{}", f.text),
            Edit::Filter(f) => format!("filter:{}", f.text),
            Edit::Rename { field, .. } => format!("rename:{}", field.text),
            Edit::NewFolder(f) => format!("newfolder:{}", f.text),
        };
        format!(
            "{{\"dir\":{},\"loading\":{},\"count\":{},\"names\":{},\"sizes\":{},\"cursor\":{},\"cursor_shown\":{},\"selected\":{},\"filter\":{},\"edit\":{},\"name_error\":{},\"hidden\":{},\"sort\":{},\"desc\":{},\"scroll\":{},\"notices\":{},\"menu\":{},\"menu_items\":{},\"menu_off\":{},\"menu_at\":{},\"submenu\":{},\"submenu_at\":{},\"error\":{},\"base\":{},\"can_back\":{},\"can_forward\":{},\"jobs\":{},\"visible_jobs\":{},\"dialog\":{},\"undo\":{},\"redo\":{},\"panel\":{},\"preview\":{},\"previewing\":{},\"drag\":{},\"places\":{},\"headings\":{},\"side_scroll\":{},\"side_max\":{},\"chooser\":{},\"searching\":{},\"found\":{},\"locations\":{},\"status\":{},\"thumbs\":{},\"side_focus\":{},\"server\":{},\"format\":{},\"suggest\":{},\"message\":{},\"composing\":{},\"tooltip\":{},\"pane\":{},\"targets\":{}}}\n",
            esc(&a.dir.to_string_lossy()),
            a.loading,
            a.rows.len(),
            list(a.rows.iter().take(300).map(|&i| name(i))),
            list(
                a.rows
                    .iter()
                    .take(300)
                    .map(|&i| a.listing.as_ref().map_or_else(String::new, |l| {
                        crate::format::size_cell(l, i, a.show_hidden)
                    }))
            ),
            a.cursor,
            a.cursor_shown,
            list(a.selected_ids().into_iter().take(300).map(name)),
            esc(&a.filter),
            esc(&edit),
            a.name_field()
                .and_then(|f| f.error.as_ref())
                .map_or_else(|| "null".to_string(), |e| esc(e)),
            a.show_hidden,
            esc(&format!("{:?}", a.sort.key)),
            a.sort.descending,
            a.scroll,
            list(a.notices.iter().cloned()),
            a.menu.is_some(),
            // A separator is "-".
            list(
                a.menu
                    .iter()
                    .flat_map(|m| m.items.iter().map(|i| if i.is_separator() {
                        "-".to_string()
                    } else {
                        i.label.to_string()
                    }))
            ),
            list(a.menu.iter().flat_map(|m| {
                m.items
                    .iter()
                    .filter(|i| !i.enabled && !i.is_separator())
                    .map(|i| i.label.to_string())
            })),
            // The item picked, and the submenu open, if one is, with its picked item.
            a.menu
                .as_ref()
                .and_then(|m| m.items.get(m.at))
                .map_or_else(|| "null".to_string(), |i| esc(i.label)),
            a.menu.as_ref().and_then(|m| m.sub.as_deref()).map_or_else(
                || "null".to_string(),
                |s| list(s.items.iter().map(|i| i.label.to_string()))
            ),
            a.menu
                .as_ref()
                .and_then(|m| m.sub.as_deref())
                .and_then(|s| s.items.get(s.at))
                .map_or_else(|| "null".to_string(), |i| esc(i.label)),
            a.load_error
                .as_ref()
                .map_or_else(|| "null".to_string(), |e| esc(e)),
            a.colors.base,
            a.history.can_go_back(),
            a.history.can_go_forward(),
            a.jobs.len(),
            a.visible_jobs().count(),
            esc(match &a.dialog {
                None => "",
                Some(crate::app::Dialog::Conflict { .. }) => "conflict",
                Some(crate::app::Dialog::Expands { .. }) => "expands",
                Some(crate::app::Dialog::ConfirmDelete { empty: true, .. }) => "empty",
                Some(crate::app::Dialog::ConfirmDelete { .. }) => "delete",
                Some(crate::app::Dialog::ConfirmQuit { .. }) => "quit",
                Some(crate::app::Dialog::ConfirmReplace { .. }) => "replace",
                Some(crate::app::Dialog::Unlock { waiting: true, .. }) => "unlock-waiting",
                Some(crate::app::Dialog::Unlock { error: Some(_), .. }) => "unlock-again",
                Some(crate::app::Dialog::Unlock { .. }) => "unlock",
                Some(crate::app::Dialog::RenameMany(d)) if !d.can_rename() => "rename-many-blocked",
                Some(crate::app::Dialog::RenameMany(_)) => "rename-many",
                Some(crate::app::Dialog::Server(a)) if a.is_login() => "server-login",
                Some(crate::app::Dialog::Server(_)) => "server-question",
                Some(crate::app::Dialog::Format(_)) => "format",
            }),
            a.undo.len(),
            a.redo.len(),
            a.panel_rows(),
            preview(a),
            a.previewer
                .as_ref()
                .and_then(|p| p.file_name())
                .map_or_else(|| "null".to_string(), |n| esc(&n.to_string_lossy())),
            esc(&drag(a)),
            places(a),
            format!(
                "[{}]",
                a.sidebar_headings()
                    .iter()
                    .map(|(i, _)| i.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            a.side_scroll,
            a.max_scroll_in(crate::app::Pane::Sidebar),
            chooser(a),
            a.search_below,
            found(a),
            list(a.rows.iter().take(300).map(|&i| {
                a.listing
                    .as_ref()
                    .filter(|l| l.search().is_some())
                    .and_then(|l| l.location(i).map(|f| a.search_location(f)))
                    .unwrap_or_default()
            })),
            esc(&a.status_text()),
            thumbs(a),
            a.side_focus().map_or(-1, |i| i as i64),
            server(a),
            format_dialog(a),
            suggest(a),
            a.list_message()
                .map_or_else(|| "null".to_string(), |m| esc(&m.0)),
            a.composing
                .as_ref()
                .map_or_else(|| "null".to_string(), |(c, _)| esc(&c.text)),
            tooltip,
            pane(a),
            targets,
        )
    }

    /// The preview pane: whether it's on, where it and its parts are, what it's about, what it
    /// says, and what has the keyboard.
    fn pane(a: &App) -> String {
        let rect = |r: crate::canvas::Rect| format!("[{},{},{},{}]", r.x, r.y, r.w, r.h);
        let some = |r: Option<crate::canvas::Rect>| r.map_or_else(|| "null".to_string(), rect);
        let l = a.layout();
        let (name, details) = a.pane_text();
        format!(
            "{{\"on\":{},\"shows\":{},\"width\":{},\"rect\":{},\"grip\":{},\"button\":{},\"about\":{},\"standing_in\":{},\"name\":{},\"details\":{},\"focus\":{},\"play\":{},\"mute\":{},\"columns\":[{},{}]}}",
            a.pane.state.shown,
            a.pane_shows(),
            a.pane
                .state
                .width
                .map_or_else(|| "null".to_string(), |w| w.to_string()),
            rect(l.pane),
            some(a.pane_grip()),
            some(a.pane_button()),
            esc(a.pane_about()),
            a.pane_standing_in(),
            esc(&name),
            list(details.into_iter().map(|(k, v)| format!("{k}: {v}"))),
            a.pane
                .focus
                .map_or_else(|| "null".to_string(), |f| esc(&format!("{f:?}"))),
            some(a.tip_button(crate::tooltip::Spot::Play).map(|b| b.rect)),
            some(a.tip_button(crate::tooltip::Spot::Mute).map(|b| b.rect)),
            l.col_size,
            l.col_date,
        )
    }

    /// A server dialog's title, lines, fields (a password as its length), buttons and which part
    /// has the keyboard.
    fn server(a: &App) -> String {
        let Some(crate::app::Dialog::Server(d)) = &a.dialog else {
            return "null".to_string();
        };
        let fields: Vec<String> = d
            .fields()
            .iter()
            .map(|(stop, name)| {
                let f = d.field(*stop).map_or(String::new(), |f| {
                    if *stop == crate::connect::Stop::Password {
                        format!("{} characters", f.text.chars().count())
                    } else {
                        f.text.clone()
                    }
                });
                format!("[{},{}]", esc(name), esc(&f))
            })
            .collect();
        format!(
            "{{\"title\":{},\"body\":{},\"fields\":[{}],\"buttons\":{},\"focus\":{},\"save\":{},\"can_save\":{}}}",
            esc(&d.title()),
            esc(&d.body()),
            fields.join(","),
            list(d.buttons().into_iter().map(|b| b.into_owned())),
            esc(&format!("{:?}", d.focus)),
            d.saving(),
            d.can_save()
        )
    }

    /// The format dialog's title, warning, name and the line under it, the formats (each with
    /// whether it can be made and what it says), the one picked, which part has the keyboard, and
    /// whether Erase and Format can go ahead.
    fn format_dialog(a: &App) -> String {
        let Some(crate::app::Dialog::Format(d)) = &a.dialog else {
            return "null".to_string();
        };
        let kinds: Vec<String> = gannet_core::disks::FsKind::ALL
            .iter()
            .map(|k| {
                format!(
                    "[{},{},{}]",
                    esc(k.name()),
                    d.missing(*k).is_none(),
                    esc(&d.note(*k))
                )
            })
            .collect();
        format!(
            "{{\"title\":{},\"warning\":{},\"name\":{},\"line\":{},\"error\":{},\"kinds\":[{}],\"kind\":{},\"focus\":{},\"ready\":{}}}",
            esc(&d.title()),
            esc(&d.warning()),
            esc(&d.name.text),
            esc(&d.name_line()),
            d.name.error.is_some(),
            kinds.join(","),
            esc(d.kind.name()),
            esc(&format!("{:?}", d.focus)),
            d.ready().is_some()
        )
    }

    /// The recent servers or folders offered under the path bar, which is picked, and how many
    /// more folders there are.
    fn suggest(a: &App) -> String {
        let Some(s) = &a.suggest else {
            return "null".to_string();
        };
        format!(
            "{{\"items\":{},\"at\":{},\"folders\":{},\"more\":{}}}",
            list(s.items.iter().cloned()),
            s.at.map_or(-1, |i| i as i64),
            s.folders,
            s.more
        )
    }

    /// The names of the rows, of the first 300, that are drawn with a thumbnail, and each one's
    /// picture size.
    fn thumbnailed(a: &App) -> Vec<(String, u32, u32)> {
        let Some(l) = a.listing.as_ref() else {
            return Vec::new();
        };
        a.rows
            .iter()
            .take(300)
            .filter_map(|&id| {
                a.thumbnail(l, id)
                    .map(|p| (String::from_utf8_lossy(l.name(id)).into_owned(), p.w, p.h))
            })
            .collect()
    }

    fn thumbs(a: &App) -> String {
        let shown: Vec<String> = thumbnailed(a)
            .into_iter()
            .map(|(name, w, h)| format!("[{},{w},{h}]", esc(&name)))
            .collect();
        format!(
            "{{\"shown\":[{}],\"waiting\":{}}}",
            shown.join(","),
            a.thumbs.as_ref().map_or(0, |t| t.waiting())
        )
    }

    /// What a search shows: what it was for, and whether it has finished or stopped at the limit.
    fn found(a: &App) -> String {
        let Some(l) = &a.listing else {
            return "null".to_string();
        };
        let Some(s) = l.search() else {
            return "null".to_string();
        };
        format!(
            "{{\"query\":{},\"complete\":{},\"truncated\":{},\"unreadable\":{}}}",
            esc(&s.query),
            l.complete,
            s.truncated,
            s.unreadable
        )
    }

    /// A chooser's name field, whether it has the keyboard, its filter and whether it can finish.
    fn chooser(a: &App) -> String {
        let Some(c) = &a.chooser else {
            return "null".to_string();
        };
        let rect = |r: crate::canvas::Rect| format!("[{},{},{},{}]", r.x, r.y, r.w, r.h);
        let (accept, cancel, filter) = c.drawn;
        format!(
            "{{\"name\":{},\"name_focused\":{},\"filter\":{},\"can_accept\":{},\"accept\":{},\"cancel\":{},\"filter_box\":{}}}",
            esc(&c.name.text),
            c.name_focused,
            c.filter.map_or(-1, |f| f as i64),
            a.chooser_can_accept(),
            rect(accept),
            rect(cancel),
            filter.map_or_else(|| "null".to_string(), rect)
        )
    }

    /// Each place as `label`, then what's true of it: a drive's `mounted`, `locked`, `eject` and
    /// `busy`, and a share's `network` and `busy`.
    fn places(a: &App) -> String {
        list(a.places.iter().map(|p| {
            let mut s = p.label.clone();
            if p.kind == gannet_core::places::PlaceKind::Trash && a.trash_unavailable() {
                s.push_str("|off");
            }
            if let Some(v) = &p.volume {
                for (on, word) in [
                    (v.mount.is_some(), "mounted"),
                    (v.locked, "locked"),
                    (v.removable, "eject"),
                    (a.drive_busy(v), "busy"),
                ] {
                    if on {
                        s.push('|');
                        s.push_str(word);
                    }
                }
            }
            if p.kind == gannet_core::places::PlaceKind::Connect {
                s.push_str("|connect");
            }
            if p.kind == gannet_core::places::PlaceKind::Network {
                s.push_str("|network");
                if a.shares_busy.contains(&p.path) {
                    s.push_str("|busy");
                }
            }
            s
        }))
    }

    fn drag(a: &App) -> String {
        if let Some(d) = &a.pin_drag {
            return match (d.active, d.gap) {
                (false, _) => "pressed".to_string(),
                (true, Some(g)) => format!("pin to {g}"),
                (true, None) => "pin".to_string(),
            };
        }
        match &a.file_drag {
            Some(crate::app::FileDrag::Active(d)) if d.is_out() => "out".to_string(),
            Some(crate::app::FileDrag::Active(d)) => a.drag_label(d),
            Some(crate::app::FileDrag::Pressed { .. }) => "pressed".to_string(),
            Some(crate::app::FileDrag::Band(b)) => {
                if b.active { "band" } else { "pressed" }.to_string()
            }
            None => a
                .incoming
                .as_ref()
                .filter(|i| !i.label.is_empty())
                .and_then(|i| i.target.as_ref().map(|t| a.incoming_label(i, t)))
                .unwrap_or_default(),
        }
    }

    fn preview(a: &App) -> String {
        use crate::preview::{Content, Video};
        let Some(p) = &a.preview else {
            return "null".to_string();
        };
        let name = p
            .path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let (state, w, h, message) = match &p.content {
            Content::Waiting if p.loading_shown => ("loading", 0, 0, ""),
            Content::Waiting => ("waiting", 0, 0, ""),
            Content::Image {
                image,
                thumbnail: true,
            } => ("thumbnail", image.w, image.h, ""),
            Content::Image {
                image,
                thumbnail: false,
            } => ("image", image.full.0, image.full.1, ""),
            Content::Video(Video {
                sound: Some(info), ..
            }) => ("sound", 0, 0, info.description.as_str()),
            Content::Video(video) => (
                "video",
                video.frame.map_or(0, |f| f.1),
                video.frame.map_or(0, |f| f.2),
                "",
            ),
            Content::Message(m) => ("message", 0, 0, m.as_str()),
            Content::Still { image, info } => (
                "still",
                image.as_ref().map_or(0, |i| i.w),
                image.as_ref().map_or(0, |i| i.h),
                info.description.as_str(),
            ),
            Content::Several(stack) => ("several", stack.len() as u32, 0, ""),
            Content::Here => ("here", 0, 0, ""),
            Content::Pdf(pdf) => ("pdf", 0, 0, pdf.info.description.as_str()),
            Content::Doc { doc, info } if doc.lines() > 0 => {
                ("text", 0, 0, info.description.as_str())
            }
            Content::Doc { info, .. } => ("markdown", 0, 0, info.description.as_str()),
            Content::Info(i) => (
                "info",
                i.thumbnail.as_ref().map_or(0, |t| t.w),
                i.thumbnail.as_ref().map_or(0, |t| t.h),
                i.description.as_str(),
            ),
        };
        let kind = match &p.content {
            Content::Info(i)
            | Content::Video(Video { sound: Some(i), .. })
            | Content::Doc { info: i, .. } => esc(&i.mime),
            Content::Pdf(pdf) => esc(&pdf.info.mime),
            Content::Still { info: i, .. } => esc(&i.mime),
            _ => "null".to_string(),
        };
        let rect = a.preview_rect();
        let video = match &p.content {
            Content::Video(v) => format!(
                "{{\"shown\":{},\"position\":{:.3},\"duration\":{:.3},\"paused\":{},\"volume\":{:.0},\"muted\":{},\"ended\":{}}}",
                v.frames_shown,
                v.state.position,
                v.state.duration,
                v.state.paused,
                v.state.volume,
                v.state.muted,
                v.state.ended
            ),
            _ => "null".to_string(),
        };
        let frames = match &p.content {
            Content::Image { image, .. } => image.frames(),
            _ => 0,
        };
        let doc = match (&p.content, &p.doc_layout) {
            (Content::Doc { doc, .. }, layout) => format!(
                "{{\"blocks\":{},\"cut\":{},\"lines\":{},\"scroll\":{:.0},\"height\":{},\"width\":{},\"table_lines\":{},\"table_right\":{},\"text\":{},\"selected\":{},\"caret\":{},\"line_starts\":[{}]}}",
                doc.blocks.len(),
                doc.cut,
                layout.as_ref().map_or(0, |l| l.lines.len()),
                p.scroll,
                layout.as_ref().map_or(0, |l| l.height),
                layout.as_ref().map_or(0, |l| l.width),
                layout.as_ref().map_or(0, |l| l
                    .lines
                    .iter()
                    .filter(|l| matches!(l.mark, crate::docview::Mark::Table { .. }))
                    .count()),
                layout
                    .as_ref()
                    .and_then(|l| l.lines.iter().find_map(|l| match l.mark {
                        crate::docview::Mark::Table { right, .. } => Some(right),
                        _ => None,
                    }))
                    .unwrap_or(0),
                esc(&doc
                    .blocks
                    .iter()
                    .take(3)
                    .flat_map(|b| b.spans.iter().map(|s| s.text.as_str()))
                    .collect::<String>()
                    .chars()
                    .take(200)
                    .collect::<String>()),
                esc(&layout
                    .as_ref()
                    .zip(p.text_sel)
                    .map(|(l, s)| l.text(s.range.0, s.range.1))
                    .unwrap_or_default()),
                // Caret mode's caret, as its offset and line.
                p.caret.map_or("null".to_string(), |c| format!(
                    "[{},{}]",
                    c.caret.at, c.caret.line
                )),
                // Where the first lines' text starts, in the window's pixels at their middle.
                layout.as_ref().map_or(String::new(), |l| {
                    let area = a.doc_text_area();
                    l.lines
                        .iter()
                        .take(8)
                        .map(|line| {
                            format!(
                                "[{:.0},{}]",
                                area.x as f32 + line.pieces.first().map_or(0.0, |p| p.x),
                                area.y + line.y + line.h / 2 - p.scroll as i32
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                }),
            ),
            _ => "null".to_string(),
        };
        let pdf = match &p.content {
            Content::Pdf(pdf) => {
                let mut drawn: Vec<String> = pdf
                    .drawn
                    .iter()
                    .map(|(i, (w, image))| format!("[{i},{w},{}]", image.is_some()))
                    .collect();
                drawn.sort();
                format!(
                    "{{\"pages\":{},\"drawn\":[{}],\"scroll\":{:.0}}}",
                    pdf.pages.len(),
                    drawn.join(","),
                    p.scroll
                )
            }
            _ => "null".to_string(),
        };
        let by = p.made_by.as_deref().map_or_else(|| "null".to_string(), esc);
        let folder = match &p.content {
            Content::Info(crate::preview::Info {
                folder: Some(t), ..
            }) => format!(
                "{{\"items\":{},\"bytes\":{},\"done\":{},\"incomplete\":{}}}",
                t.items, t.bytes, t.done, t.incomplete
            ),
            _ => "null".to_string(),
        };
        // How many pixels are held, which are fewer than the file's while it's shrunk to fit.
        let pixels = match &p.content {
            Content::Image { image, .. } => (image.w, image.h),
            _ => (0, 0),
        };
        let zoom = p
            .zoom
            .map_or_else(|| "null".to_string(), |z| format!("{z:.3}"));
        format!(
            "{{\"name\":{},\"state\":{},\"kind\":{kind},\"w\":{w},\"h\":{h},\"frame\":{},\"frames\":{frames},\"message\":{},\"zoom\":{zoom},\"pan\":[{:.0},{:.0}],\"scaled\":{},\"pixels\":[{},{}],\"ahead\":[{}],\"size\":{},\"rect\":[{},{},{},{}],\"video\":{video},\"doc\":{doc},\"folder\":{folder},\"pdf\":{pdf},\"by\":{by}}}",
            esc(&name),
            esc(state),
            p.frame,
            esc(message),
            p.pan.0,
            p.pan.1,
            p.has_scaled(),
            pixels.0,
            pixels.1,
            a.ahead
                .ready()
                .map(|n| esc(&n))
                .collect::<Vec<_>>()
                .join(","),
            p.size.unwrap_or(0),
            rect.x,
            rect.y,
            rect.w,
            rect.h,
        )
    }
}
