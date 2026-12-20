# Benchmarks and the headless harness

Graphical checks run in `harness/headless.sh`: a private sway on the pixman renderer,
in bubblewrap with an empty `/dev`. It has no GPU, DRM or input device, and no link to
the live session. `harness/fetch-tools.sh` unpacks sway into `.tools/` (git-ignored);
nothing is installed on the system.

Headless Hyprland was tried first and won't start here. Its backend needs a usable
DRM device, and giving it one means touching the desktop's GPU.

## Stack bake-off

    bench/harness/fetch-tools.sh
    bench/bakeoff/build.sh
    python3 -B bench/bakeoff/run.py 7

Each probe holds a 100,000-row list in a 1200x760 window. "First window" is process
spawn to sway reporting the mapped window, which happens on the first committed buffer.

## Budgets

    cargo build --release -p gannet
    CARGO_TARGET_DIR=target/bench cargo build --release -p gannet --features bench
    CARGO_TARGET_DIR=target/bench cargo build --release -p gannet-core --example copybench --example trashbench --example udisks-standin
    (cd bench/harness/vptr && CARGO_TARGET_DIR=../../../target/vptr cargo build --release)
    python3 -B bench/run.py

Reads only: the fixture lives in `.bench/`, the app runs with HOME and XDG folders in a
scratch root, and Nautilus runs in bubblewrap with the real home hidden. The one thing it
writes outside `.bench/` is a temporary folder for the copy test on `/tmp`. The Trash test
uses a Trash folder inside `.bench/`, not the real one. The whole run is inside
bubblewrap with the desktop's runtime folder covered, so Nautilus's `dbus-run-session` can't
start an accessibility bus over the desktop's (see "Keeping tests off the desktop's buses"
in the main README).

## Ordering right-to-left names

`bench/bidi/run.py` compares ways of putting right-to-left names in order: Gannet's own
(`crates/app/src/bidi.rs`) and the `unicode-bidi` crate, with its own Unicode data and with
swash's. It checks each against Unicode's conformance tests, and measures how long a name takes
and how much each adds to a program. Run `conformance` again after changing `bidi.rs`, with the
files its help says to fetch:

    python3 -B bench/bidi/run.py conformance FOLDER
    python3 -B bench/bidi/run.py speed
    python3 -B bench/bidi/run.py size
    python3 -B bench/bidi/run.py app OLD NEW

The last one times two builds of Gannet, such as main's and a branch's, scrolling 100,000 names.
The `shaping_time` test in `crates/app/src/text.rs` times one name on its own, which shows less
than the app's timings can tell apart.
On 2026-12-19 all three ended up passing every test. Gannet's own was the fastest and the smallest, and needs
nothing Gannet didn't have; the figures are in ALI-3207.

## What scrolling costs the compositor

`bench/run.py` counts only Gannet's own work. The compositor also has to copy what changed to the
graphics card, and on a 4K screen that can cost as much again. `bench/scroll/run.py` counts both,
on headless sway or Hyprland drawing with the graphics card:

    (cd bench/scroll/probe && CARGO_TARGET_DIR=../../../target/scroll cargo build --release)
    python3 -B bench/scroll/run.py --on hyprland
    python3 -B bench/scroll/run.py --on hyprland --folder .bench/fixture-100k --apps gannet=$PWD/target/release/gannet

The first run compares ways of handing a scrolled list over, with a made-up list, and drops any
that leave the wrong picture. The second times whole programs with real keys. Needs a graphics
card, and `Hyprland` for that half. On a processor with fast and slow cores, put
`taskset` on the fast ones in front, or the figures wander. Sway's wander anyway.
