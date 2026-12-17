#!/usr/bin/env python3
"""Measure Gannet against its performance budgets, in a headless compositor.

  python3 -B bench/run.py [--runs N] [--no-nautilus] [--only compress|dialog|hover|listing|pane|preview|scroll|tabs|typing]

Prints every budget and exits non-zero if any is missed. The fixture is 100,000 empty
files on the project's own disk (btrfs on Mike's desktop). Times are warm page cache,
medians. Everything renders in software in sway's pixman backend, with no GPU; the time
a real compositor spends uploading the buffer isn't included.
"""
import argparse, json, os, re, shutil, struct, subprocess, sys, time, zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "bench/harness"))
from hl import Headless, cpu_seconds, median, pss_kib, tree
from isolate import host_root_or_exit, isolate

# GANNET_PLAIN_BIN and GANNET_BENCH_BIN run other builds the same way, such as main's, to compare.
PLAIN = Path(os.environ.get("GANNET_PLAIN_BIN") or ROOT / "target/release/gannet")
BENCH = Path(os.environ.get("GANNET_BENCH_BIN") or ROOT / "target/bench/release/gannet")
DATA = ROOT / ".bench"
BIG = DATA / "fixture-100k"
SMALL = DATA / "fixture-small"

# (metric, limit, unit)
BUDGETS = [
    ("first window, small folder", 25, "ms"),
    ("CPU per key typed in the path", 4, "ms"),
    ("launch to sorted rows, 100k", 150, "ms"),
    ("open 100k from inside the app", 100, "ms"),
    ("PSS holding 100k, 1280x800", 30, "MiB"),
    ("idle CPU over 10 s", 0, "ticks"),
    ("idle wakeups", 1, "per s"),
    ("paint scrolling 100k p99, 1280x800", 4, "ms"),
    ("paint scrolling 100k p99, 3840x2160", 8.3, "ms"),
    ("paint hovering rows p99, 1280x800", 4, "ms"),
    ("memory for each tab more", 16, "KiB"),
    ("paint switching tabs p99, 100k", 4, "ms"),
    ("idle CPU over 5 s, 22 tabs", 0.01, "s"),
    ("longest UI stall, slow folder", 16, "ms"),
    ("theme change to new frame", 100, "ms"),
    ("Shift+Delete to the first dialog's frame", 25, "ms"),
    ("Shift+Delete to a later dialog's frame", 25, "ms"),
    ("paint of the first dialog's frame", 4, "ms"),
    ("paint of a later dialog's frame", 4, "ms"),
    ("long name: Shift+Delete to the first dialog's frame", 25, "ms"),
    ("long name: Shift+Delete to a later dialog's frame", 25, "ms"),
    ("long name: paint of the first dialog's frame", 4, "ms"),
    ("long name: paint of a later dialog's frame", 4, "ms"),
    ("first dialog's frame, nothing remembered", 25, "ms"),
    ("paint of that frame, nothing remembered", 4, "ms"),
    ("first dialog's bold, nothing remembered", 100, "ms"),
    ("Open With's first window", 25, "ms"),
    ("long name: Open With's first window", 25, "ms"),
    ("copy 1 GiB across disks, vs cp", 1.10, "x cp"),
    ("move 5,000 files to Trash", 1000, "ms"),
    ("Space to the preview window", 25, "ms"),
    ("Space to a 1600x1200 photo in the preview", 100, "ms"),
    ("step to the next 12 MP photo in the preview", 25, "ms"),
    ("step to the next 12 MP photo in the pane, sharp", 25, "ms"),
    ("jump to a 1080p video in the pane, first picture", 100, "ms"),
    ("jump to a 1080p video in the pane, sharp still", 400, "ms"),
    ("Space to 128 kB of text in the preview", 100, "ms"),
    ("Space to 128 kB of Markdown in the preview", 150, "ms"),
    ("Space to the first page of a PDF in the preview", 200, "ms"),
    ("launch to sorted rows, 3,000 photos", 150, "ms"),
    ("thumbnails on screen, 3,000 photos, made", 300, "ms"),
    ("thumbnails on screen, 3,000 photos, cached", 200, "ms"),
    ("paint scrolling 3,000 photos p99, 1280x800", 4, "ms"),
    ("longest UI stall, scrolling 3,000 photos", 16, "ms"),
    ("paint p99 while compressing 2 GiB, 1280x800", 4, "ms"),
    ("longest UI stall, compressing 2 GiB", 16, "ms"),
    ("Gannet PSS growth while compressing", 2, "MiB"),
    ("folder reads while compressing", 4, "reads"),
]


def fixture():
    marker = BIG / ".gannet-bench-fixture"
    if not marker.exists():
        assert str(BIG).startswith(str(ROOT)), BIG
        BIG.mkdir(parents=True, exist_ok=True)
        print("building the 100,000-file fixture…", flush=True)
        for i in range(100_000):
            (BIG / f"file-{i:06}.txt").touch()
        marker.touch()
    SMALL.mkdir(parents=True, exist_ok=True)
    for i in range(30):
        (SMALL / f"file-{i}.txt").touch()
    # Warm the page cache for everyone equally.
    for _ in os.scandir(BIG):
        pass


def env_for(h, name, extra=None):
    return h.env(f"/tmp/gnbench-client/{name}", {"XDG_SESSION_DESKTOP": "bench", **(extra or {})})


def settle(pid, quiet=0.5, limit=120):
    """Waits for the process tree's CPU use to stop for `quiet` seconds."""
    start = time.monotonic()
    last_cpu, last_change = cpu_seconds(pid), time.monotonic()
    while time.monotonic() - start < limit:
        time.sleep(0.02)
        c = cpu_seconds(pid)
        if c != last_cpu:
            last_cpu, last_change = c, time.monotonic()
        elif time.monotonic() - last_change >= quiet:
            return last_change - start
    return limit


def stop(p):
    p.terminate()
    try:
        p.wait(5)
    except subprocess.TimeoutExpired:
        p.kill()
        p.wait()


def first_window(h, argv, env):
    t0 = time.monotonic()
    p = subprocess.Popen(argv, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return p, (h.wait_window(30) - t0) * 1000


def read_log(path):
    return path.read_text().splitlines() if path.exists() else []


def wait_log(path, prefix, timeout=30, after=0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        hits = [l for l in read_log(path) if l.startswith(prefix)]
        if len(hits) > after:
            return hits[after].split()
        time.sleep(0.002)
    raise AssertionError(f"no {prefix} in {path}")


def key(env, *keys, mods=()):
    cmd = ["wtype"]
    for m in mods:
        cmd += ["-M", m]
    for k in keys:
        cmd += ["-k", k]
    for m in mods:
        cmd += ["-m", m]
    subprocess.run(cmd, env=env, check=True, capture_output=True)


def log_env(h, name, extra=None):
    log = Path(f"/tmp/gnbench-client/{name}.log")
    log.parent.mkdir(parents=True, exist_ok=True)
    log.unlink(missing_ok=True)
    return log, env_for(h, name, {"GANNET_BENCH_LOG": str(log), **(extra or {})})


def p99(values):
    v = sorted(values)
    return v[min(len(v) - 1, int(len(v) * 0.99))]


def measure(runs, results, h):
    # First window
    v = []
    for _ in range(runs * 2):
        p, t = first_window(h, [str(PLAIN), str(SMALL)], env_for(h, "plain"))
        v.append(t)
        stop(p)
    results["first window, small folder"] = median(v)
    # Launch to sorted rows
    v = []
    for _ in range(runs):
        log, env = log_env(h, "rows")
        t0 = time.monotonic() * 1000
        p = subprocess.Popen([str(BENCH), str(BIG)], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        f = wait_log(log, "rows")
        assert f[1] == "100000", f
        v.append(float(f[2]) - t0)
        stop(p)
    results["launch to sorted rows, 100k"] = median(v)
    # Open from inside: reported by the app, from starting the load to rows on screen.
    v = []
    for _ in range(runs):
        log, env = log_env(h, "inside")
        p = subprocess.Popen([str(BENCH), str(DATA)], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        wait_log(log, "rows")
        time.sleep(0.1)
        # Type-ahead lands on the fixture, and Return opens it.
        subprocess.run(["wtype", "-d", "20", "--", "fixture-1"], env=env, check=True)
        time.sleep(0.05)
        key(env, "Return")
        f = wait_log(log, "rows 100000")
        v.append(float(f[3]))
        stop(p)
    results["open 100k from inside the app"] = median(v)
    # Memory and idle
    p, _ = first_window(h, [str(PLAIN), str(BIG)], env_for(h, "plain"))
    settle(p.pid)
    time.sleep(0.5)
    results["PSS holding 100k, 1280x800"] = pss_kib(p.pid) / 1024
    results["_rss"] = int(next(l for l in open(f"/proc/{p.pid}/status") if l.startswith("VmRSS")).split()[1]) / 1024

    def switches(pid):
        total = 0
        for t in os.listdir(f"/proc/{pid}/task"):
            for l in open(f"/proc/{pid}/task/{t}/status"):
                if "ctxt_switches" in l:
                    total += int(l.split()[1])
        return total

    def ticks(pid):
        f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
        return int(f[11]) + int(f[12])

    time.sleep(1)
    c0, s0 = ticks(p.pid), switches(p.pid)
    time.sleep(10)
    results["idle CPU over 10 s"] = ticks(p.pid) - c0
    results["idle wakeups"] = (switches(p.pid) - s0) / 10
    stop(p)


def scroll_paints(h, name):
    log, env = log_env(h, name)
    p = subprocess.Popen([str(BENCH), str(BIG)], env=env, stderr=subprocess.DEVNULL)
    h.wait_window(30)
    wait_log(log, "rows")
    time.sleep(0.3)
    start = len(read_log(log))
    for _ in range(6):
        key(env, *(["Next"] * 60))
    time.sleep(0.5)
    paints = [int(l.split()[1]) / 1000 for l in read_log(log)[start:] if l.startswith("paint")]
    assert len(paints) > 30, f"only {len(paints)} paints"
    stop(p)
    return paints


def measure_typing(h, results, runs):
    """What one key typed in a field costs, from the key to the frame that shows it."""
    ran = lambda pid: sum(int((t / "schedstat").read_text().split()[0]) for t in Path(f"/proc/{pid}/task").iterdir()) / 1e6
    costs, env = [], env_for(h, "typing")
    for i in range(runs):
        p = subprocess.Popen([str(PLAIN), str(SMALL)], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        key(env, "l", mods=["ctrl"])
        settle(p.pid)
        before = ran(p.pid)
        # 25 ms apart, so each key has a frame of its own.
        subprocess.run(["wtype", "-d", "25", "--", "abcdefghij" * 10], env=env, check=True, capture_output=True)
        time.sleep(0.3)
        costs.append((ran(p.pid) - before) / 100)
        stop(p)
    results["CPU per key typed in the path"] = median(costs)


def measure_stall(h, results):
    log, env = log_env(h, "slow", {"GANNET_SLOW_READ_MS": "2"})
    p = subprocess.Popen([str(BENCH), str(BIG)], env=env, stderr=subprocess.DEVNULL)
    h.wait_window(30)
    # Keep the UI busy while the folder arrives in pieces.
    for _ in range(40):
        key(env, "Down")
        time.sleep(0.02)
    wait_log(log, "rows", timeout=120)
    busy = [int(l.split()[1]) / 1000 for l in read_log(log) if l.startswith("busy")]
    results["longest UI stall, slow folder"] = max(busy) if busy else 0
    results["_stall_count"] = len(busy)
    stop(p)


def measure_theme(h, results, runs):
    log, env = log_env(h, "theme")
    cur = Path(env["HOME"]) / ".local/state/aliasos/current"
    shutil.rmtree(cur, ignore_errors=True)
    cur.mkdir(parents=True)
    (cur / "theme").mkdir()
    (cur / "theme/colors.toml").write_text('background = "#101010"\nforeground = "#eeeeee"\n')
    p = subprocess.Popen([str(BENCH), str(SMALL)], env=env, stderr=subprocess.DEVNULL)
    h.wait_window(30)
    wait_log(log, "rows")
    v = []
    for i in range(runs * 2):
        time.sleep(0.2)
        before = len([l for l in read_log(log) if l.startswith("paint")])
        nxt = cur / "next-theme"
        nxt.mkdir()
        (nxt / "colors.toml").write_text(f'background = "#20{i:02x}20"\nforeground = "#eeeeee"\n')
        t0 = time.monotonic() * 1000
        shutil.rmtree(cur / "theme")
        os.rename(nxt, cur / "theme")
        f = wait_log(log, "paint", after=before)
        v.append(float(f[2]) - t0)
    results["theme change to new frame"] = median(v)
    stop(p)


def png(w, h):
    """A plain RGB PNG with some variety in it, so it isn't trivially small to decode."""
    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))
    rows = b"".join(b"\0" + bytes((x * 7 + y * 3) % 256 for x in range(w * 3)) for y in range(h))
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows, 6)) + chunk(b"IEND", b"")


def measure_dialog(h, results, runs):
    """Shift+Delete on a folder's items: until the "Delete for good?" dialog's first frame, and how
    long that frame took to paint. The first dialog a window shows makes the title's text, from
    the bold remembered last time (ALI-3175); a later one draws with what's made. With nothing
    remembered, as on the first run ever, the first title is drawn in the regular and again in
    the bold once fontconfig answers: that's timed too, to the bold's frame. Escape closes each.
    Then Open With, which draws its title in the bold too: launch to its window, for a short name
    and for one that takes two lines (ALI-3203)."""
    timed = {k: [] for k in ("first", "later", "first paint", "later paint", "cold", "cold paint", "cold bold")}
    for _ in range(runs):
        # Nothing remembered first: its run remembers the bold, so the next is warm.
        for cold in (True, False):
            log, env = log_env(h, "dialog")
            remembered = Path(env["XDG_CACHE_HOME"]) / "gannet/font-bold-monospace"
            if cold:
                remembered.unlink(missing_ok=True)
            p = subprocess.Popen([str(BENCH), str(SMALL)], env=env, stderr=subprocess.DEVNULL)
            h.wait_window(30)
            wait_log(log, "rows")
            time.sleep(0.2)
            key(env, "a", mods=("ctrl",))
            for i in range(1 if cold else 4):
                time.sleep(0.2)
                before = len([l for l in read_log(log) if l.startswith("paint")])
                t0 = time.monotonic() * 1000
                key(env, "Delete", mods=("shift",))
                f = wait_log(log, "paint", after=before)
                name = "cold" if cold else "first" if i == 0 else "later"
                timed[name].append(float(f[2]) - t0)
                timed[name + " paint"].append(int(f[1]) / 1000)
                if cold:
                    # The bold's frame: fontconfig's answer repaints the dialog. A build with no
                    # bold title, such as main before ALI-3175, has none.
                    try:
                        f = wait_log(log, "paint", after=before + 1, timeout=2)
                        timed["cold bold"].append(float(f[2]) - t0)
                    except AssertionError:
                        pass
                time.sleep(0.2)
                key(env, "Escape")
            stop(p)
            time.sleep(0.3)
    results["Shift+Delete to the first dialog's frame"] = median(timed["first"])
    results["Shift+Delete to a later dialog's frame"] = median(timed["later"])
    results["paint of the first dialog's frame"] = median(timed["first paint"])
    results["paint of a later dialog's frame"] = median(timed["later paint"])
    results["first dialog's frame, nothing remembered"] = median(timed["cold"])
    results["paint of that frame, nothing remembered"] = median(timed["cold paint"])
    if timed["cold bold"]:
        results["first dialog's bold, nothing remembered"] = median(timed["cold bold"])
    else:
        print("note: the title was never drawn again in the bold; fine before ALI-3175, a bug after")
    # One file whose name is too long for the title's line, which then takes two (ALI-3195).
    folder = DATA / "fixture-long-name"
    folder.mkdir(parents=True, exist_ok=True)
    long_name = "holiday-photos-from-the-coast-" * 3 + "the-end.txt"
    (folder / long_name).write_text("x")
    long = {"first": [], "later": [], "first paint": [], "later paint": []}
    for _ in range(runs):
        log, env = log_env(h, "dialog")
        p = subprocess.Popen([str(BENCH), str(folder)], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        wait_log(log, "rows")
        time.sleep(0.2)
        key(env, "a", mods=("ctrl",))
        for i in range(4):
            time.sleep(0.2)
            before = len([l for l in read_log(log) if l.startswith("paint")])
            t0 = time.monotonic() * 1000
            key(env, "Delete", mods=("shift",))
            f = wait_log(log, "paint", after=before)
            name = "first" if i == 0 else "later"
            long[name].append(float(f[2]) - t0)
            long[name + " paint"].append(int(f[1]) / 1000)
            time.sleep(0.2)
            key(env, "Escape")
        stop(p)
        time.sleep(0.3)
    results["long name: Shift+Delete to the first dialog's frame"] = median(long["first"])
    results["long name: Shift+Delete to a later dialog's frame"] = median(long["later"])
    results["long name: paint of the first dialog's frame"] = median(long["first paint"])
    results["long name: paint of a later dialog's frame"] = median(long["later paint"])
    opened = {"notes.md": [], long_name: []}
    for _ in range(runs):
        for name, v in opened.items():
            p, t = first_window(h, [str(PLAIN), "--open-with", "--what", f"“{name}”", "--type", "text/markdown"], env_for(h, "openwith"))
            v.append(t)
            stop(p)
            time.sleep(0.2)
    results["Open With's first window"] = median(opened["notes.md"])
    results["long name: Open With's first window"] = median(opened[long_name])


def measure_preview(h, results, runs):
    """Space on a 1600x1200 photo: until the preview window is mapped, and until the photo is in it,
    shrunk smoothly to fit."""
    folder = DATA / "fixture-preview"
    folder.mkdir(parents=True, exist_ok=True)
    photo = folder / "photo.png"
    if not photo.exists():
        photo.write_bytes(png(1600, 1200))
    state = Path("/tmp/gnbench-client/preview-state.json")
    shown = Path(str(state) + ".preview")
    log, env = log_env(h, "preview", {"GANNET_STATE": str(state)})
    window, image = [], []
    for _ in range(runs):
        shown.unlink(missing_ok=True)
        p = subprocess.Popen([str(BENCH), str(folder)], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        wait_log(log, "rows")
        time.sleep(0.2)
        t0 = time.monotonic()
        key(env, "space")
        window.append((h.wait_window(30) - t0) * 1000)
        end = time.monotonic() + 10
        while time.monotonic() < end:
            try:
                p_now = json.loads(shown.read_text()).get("preview") or {}
                if p_now.get("state") == "image" and p_now.get("scaled"):
                    break
            except (OSError, ValueError):
                pass
            time.sleep(0.001)
        image.append((time.monotonic() - t0) * 1000)
        stop(p)
        time.sleep(0.3)
    results["Space to the preview window"] = median(window)
    results["Space to a 1600x1200 photo in the preview"] = median(image)


def measure_preview_steps(h, results, runs):
    """Down in the preview window, on 4000x3000 photos looked at for a moment each: until the next
    one is shown, shrunk smoothly to fit."""
    folder = DATA / "fixture-photo-steps"
    if not (folder / "photo-7.png").exists():
        folder.mkdir(parents=True, exist_ok=True)
        one = png(4000, 3000)
        for i in range(8):
            (folder / f"photo-{i}.png").write_bytes(one)
    state = Path("/tmp/gnbench-client/steps-state.json")
    shown = Path(str(state) + ".preview")
    log, env = log_env(h, "steps", {"GANNET_STATE": str(state)})

    def until(name):
        end = time.monotonic() + 10
        while time.monotonic() < end:
            try:
                p = json.loads(shown.read_text()).get("preview") or {}
                if p.get("name") == name and p.get("state") == "image" and p.get("scaled"):
                    return
            except (OSError, ValueError):
                pass
            time.sleep(0.0005)
        raise AssertionError(f"{name} never showed")

    steps = []
    for _ in range(runs):
        shown.unlink(missing_ok=True)
        p = subprocess.Popen([str(BENCH), str(folder / "photo-0.png")], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        wait_log(log, "rows")
        time.sleep(0.2)
        key(env, "space")
        h.wait_window(30)
        until("photo-0.png")
        for i in range(1, 8):
            time.sleep(0.5)
            t0 = time.monotonic()
            key(env, "Down")
            until(f"photo-{i}.png")
            steps.append((time.monotonic() - t0) * 1000)
        stop(p)
        time.sleep(0.3)
    results["step to the next 12 MP photo in the preview"] = median(steps)


def measure_pane(h, results, runs):
    """The preview pane, on 4000x3000 photos with 1080p videos at both ends: Down from one photo
    to the next, looked at for a moment each, until it's sharp; and End and Home, jumping to a
    video nothing has got ready, until something of it shows and until its still is sharp."""
    folder = DATA / "fixture-pane"
    marker = folder / ".gannet-bench-fixture"
    if not marker.exists():
        folder.mkdir(parents=True, exist_ok=True)
        one = png(4000, 3000)
        for i in range(8):
            (folder / f"b-photo-{i}.png").write_bytes(one)
        for name in ["a-clip.mp4", "c-clip.mp4"]:
            subprocess.run(["ffmpeg", "-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=30", "-t", "20", "-c:v", "libx264", "-preset", "veryfast", str(folder / name)], check=True)
        marker.touch()
    state = Path("/tmp/gnbench-client/pane-state.json")
    log, env = log_env(h, "pane", {"GANNET_STATE": str(state)})

    def until(name, sharp, timeout=10):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            try:
                s = json.loads(state.read_text())
                p, pane = s.get("preview") or {}, s["pane"]
                if p.get("name") == name and not pane["standing_in"]:
                    if not sharp and p.get("state") in ("image", "thumbnail", "still"):
                        return
                    if p.get("state") == "image" or (p.get("state") == "still" and p.get("w", 0) >= 500):
                        return
            except (OSError, ValueError, KeyError):
                pass
            time.sleep(0.0005)
        raise AssertionError(f"{name} never showed{' sharp' if sharp else ''}")

    steps, first, sharp = [], [], []
    for _ in range(runs):
        state.unlink(missing_ok=True)
        shutil.rmtree(Path(env["XDG_STATE_HOME"]) / "gannet", ignore_errors=True)
        p = subprocess.Popen([str(BENCH), str(folder)], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        wait_log(log, "rows")
        wait_thumbs(log)
        key(env, "p", mods=("alt",))
        key(env, "Down", "Down")
        until("b-photo-0.png", True)
        for i in range(1, 8):
            time.sleep(0.5)
            t0 = time.monotonic()
            key(env, "Down")
            until(f"b-photo-{i}.png", True)
            steps.append((time.monotonic() - t0) * 1000)
        for jump, name in [("End", "c-clip.mp4"), ("Home", "a-clip.mp4")]:
            time.sleep(0.5)
            t0 = time.monotonic()
            key(env, jump)
            until(name, False)
            first.append((time.monotonic() - t0) * 1000)
            until(name, True)
            sharp.append((time.monotonic() - t0) * 1000)
        stop(p)
        time.sleep(0.3)
    results["step to the next 12 MP photo in the pane, sharp"] = median(steps)
    results["jump to a 1080p video in the pane, first picture"] = median(first)
    results["jump to a 1080p video in the pane, sharp still"] = median(sharp)


def measure_preview_documents(h, results, runs):
    """Space on a text file, and on a Markdown one, each longer than what's shown: until it's laid
    out and drawn in the preview window."""
    folder = DATA / "fixture-documents"
    folder.mkdir(parents=True, exist_ok=True)
    text = folder / "long.log"
    if not text.exists():
        text.write_bytes(b"".join(b"%06d some words in a line of a long log file, for the preview\n" % i for i in range(4000)))
    markdown = folder / "long.md"
    if not markdown.exists():
        section = "## A heading\n\nSome *words* in a paragraph, with **bold** ones and `code`, going on long enough to wrap a few times across the window. " * 2 + "\n\n- an item\n- another, with [a link](https://example.com)\n\n```\nlet code = 1;\n```\n\n"
        markdown.write_text(section * (200_000 // len(section)))
    state = Path("/tmp/gnbench-client/documents-state.json")
    shown = Path(str(state) + ".preview")
    log, env = log_env(h, "documents", {"GANNET_STATE": str(state)})
    for path, label in ((text, "Space to 128 kB of text in the preview"), (markdown, "Space to 128 kB of Markdown in the preview")):
        times = []
        for _ in range(runs):
            shown.unlink(missing_ok=True)
            p = subprocess.Popen([str(BENCH), str(path)], env=env, stderr=subprocess.DEVNULL)
            h.wait_window(30)
            wait_log(log, "rows")
            time.sleep(0.2)
            t0 = time.monotonic()
            key(env, "space")
            end = time.monotonic() + 10
            while time.monotonic() < end:
                try:
                    if ((json.loads(shown.read_text()).get("preview") or {}).get("doc") or {}).get("lines", 0) > 0:
                        break
                except (OSError, ValueError):
                    pass
                time.sleep(0.001)
            times.append((time.monotonic() - t0) * 1000)
            stop(p)
            time.sleep(0.3)
        results[label] = median(times)


def measure_preview_pdf(h, results, runs):
    """Space on a 20-page PDF: until its first page is drawn in the preview window."""
    folder = DATA / "fixture-pdf"
    folder.mkdir(parents=True, exist_ok=True)
    pdf = folder / "report.pdf"
    if not pdf.exists():
        ps = folder / "report.ps"
        ps.write_text("%!PS\n/Helvetica findfont 14 scalefont setfont\n1 1 20 { /n exch def 60 1 40 { /l exch def 72 760 l 16 mul sub moveto (Page ) show n 4 string cvs show ( line ) show l 4 string cvs show ( of some words set in a PDF.) show } for showpage } for\n")
        subprocess.run(["ps2pdf", str(ps), str(pdf)], check=True)
        ps.unlink()
    state = Path("/tmp/gnbench-client/pdf-state.json")
    shown = Path(str(state) + ".preview")
    log, env = log_env(h, "pdf", {"GANNET_STATE": str(state)})
    times = []
    for _ in range(runs):
        shown.unlink(missing_ok=True)
        p = subprocess.Popen([str(BENCH), str(folder)], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        wait_log(log, "rows")
        time.sleep(0.2)
        t0 = time.monotonic()
        key(env, "space")
        end = time.monotonic() + 20
        while time.monotonic() < end:
            try:
                drawn = (((json.loads(shown.read_text()).get("preview") or {}).get("pdf") or {}).get("drawn") or [])
                if any(page[0] == 0 and page[2] for page in drawn):
                    break
            except (OSError, ValueError):
                pass
            time.sleep(0.002)
        times.append((time.monotonic() - t0) * 1000)
        stop(p)
        time.sleep(0.3)
    results["Space to the first page of a PDF in the preview"] = median(times)


def wait_thumbs(log, timeout=60):
    """When the rows on screen all had their thumbnails: the first `thumbs` stamp with some shown
    and none still waiting."""
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        for l in read_log(log):
            f = l.split()
            if f[0] == "thumbs" and int(f[1]) > 0 and f[2] == "0":
                return float(f[3])
        time.sleep(0.005)
    raise AssertionError(f"thumbnails never finished in {log}")


def measure_photos(h, results, runs):
    """A folder of 3,000 photos: rows on screen, their thumbnails made and then read back from
    the cache, and scrolling through while they're being made."""
    folder = DATA / "fixture-photos"
    marker = folder / ".gannet-bench-fixture"
    if not marker.exists():
        folder.mkdir(parents=True, exist_ok=True)
        photo = png(640, 480)
        for i in range(3000):
            (folder / f"photo-{i:04}.png").write_bytes(photo)
        marker.touch()
    for _ in os.scandir(folder):
        pass
    rows, made, cached = [], [], []
    for fresh in [True] * runs + [False] * runs:
        log, env = log_env(h, "photos")
        cache = Path(env["XDG_CACHE_HOME"]) / "thumbnails"
        assert str(cache).startswith("/tmp/gnbench-client/"), cache
        if fresh:
            shutil.rmtree(cache, ignore_errors=True)
        t0 = time.monotonic() * 1000
        p = subprocess.Popen([str(BENCH), str(folder)], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        f = wait_log(log, "rows")
        assert f[1] == "3000", f
        if fresh:
            rows.append(float(f[2]) - t0)
        (made if fresh else cached).append(wait_thumbs(log) - float(f[2]))
        stop(p)
        time.sleep(0.3)
    results["launch to sorted rows, 3,000 photos"] = median(rows)
    results["thumbnails on screen, 3,000 photos, made"] = median(made)
    results["thumbnails on screen, 3,000 photos, cached"] = median(cached)
    log, env = log_env(h, "photos-scroll")
    shutil.rmtree(Path(env["XDG_CACHE_HOME"]) / "thumbnails", ignore_errors=True)
    p = subprocess.Popen([str(BENCH), str(folder)], env=env, stderr=subprocess.DEVNULL)
    h.wait_window(30)
    wait_log(log, "rows")
    time.sleep(0.3)
    start = len(read_log(log))
    for _ in range(6):
        key(env, *(["Next"] * 20))
    time.sleep(1)
    lines = read_log(log)[start:]
    paints = [int(l.split()[1]) / 1000 for l in lines if l.startswith("paint")]
    busy = [int(l.split()[1]) / 1000 for l in lines if l.startswith("busy")]
    assert len(paints) > 30, f"only {len(paints)} paints"
    results["paint scrolling 3,000 photos p99, 1280x800"] = p99(paints)
    results["longest UI stall, scrolling 3,000 photos"] = max(busy, default=0)
    stop(p)


def own_pss_mib(pid):
    """The process's own PSS, without bubblewrap and bsdtar, which `pss_kib` would add in."""
    for line in open(f"/proc/{pid}/smaps_rollup"):
        if line.startswith("Pss:"):
            return int(line.split()[1]) / 1024
    return 0


def bsdtar_peak_mib(pid):
    """The most memory any bsdtar under `pid` has held so far (VmHWM), in MiB."""
    peak = 0
    for p in tree(pid):
        try:
            status = open(f"/proc/{p}/status").read()
        except OSError:
            continue
        if "\nName:\tbsdtar\n" in "\n" + status:
            for line in status.splitlines():
                if line.startswith("VmHWM:"):
                    peak = max(peak, int(line.split()[1]) / 1024)
    return peak


def measure_compress(h, results):
    """Compress to ZIP on a folder of 2 GiB of big files and 20,000 small ones, while the list
    beside it is scrolled: frame times and the longest stall, before and during, Gannet's own
    memory, bsdtar's, and how often the folder on screen is read again."""
    folder = DATA / "fixture-compress"
    src = folder / "src"
    marker = folder / ".gannet-bench-fixture"
    if not marker.exists():
        assert str(folder).startswith(str(ROOT)), folder
        shutil.rmtree(folder, ignore_errors=True)
        print("building the compress fixture (2 GiB + 20,000 files)…", flush=True)
        src.mkdir(parents=True)
        for i in range(4):
            with open(src / f"big-{i}.bin", "wb") as f:
                for _ in range(512):
                    f.write(os.urandom(1 << 20))
        words = b"the quick brown fox jumps over the lazy dog, line %d of a small text file\n"
        for d in range(100):
            sub = src / f"dir-{d:03}"
            sub.mkdir()
            for i in range(200):
                (sub / f"note-{i:03}.txt").write_bytes(b"".join(words % n for n in range(200)))
        for i in range(2000):
            (folder / f"row-{i:04}.txt").touch()
        marker.touch()
    for z in folder.glob("*.zip"):
        z.unlink()
    for p in folder.glob(".gannet-partial-*"):
        p.unlink()
    total = sum(f.stat().st_size for f in src.rglob("*") if f.is_file())
    # Warm, as the other measures are: this times Gannet, not the disk.
    for f in src.rglob("*"):
        if f.is_file():
            with open(f, "rb") as fh:
                while fh.read(1 << 24):
                    pass
    state = Path("/tmp/gnbench-client/compress-state.json")
    log, env = log_env(h, "compress", {"GANNET_STATE": str(state)})

    def s():
        try:
            return json.loads(state.read_text())
        except (OSError, ValueError):
            return {}

    def wait(cond, what, timeout=30):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            got = s()
            if got and cond(got):
                return got
            time.sleep(0.01)
        raise AssertionError(f"waited for {what}: {s()}")

    p = subprocess.Popen([str(BENCH), str(folder)], env=env, stderr=subprocess.DEVNULL)
    h.wait_window(30)
    wait_log(log, "rows")
    time.sleep(0.5)

    def scroll_for(seconds, until=None):
        """Pages down and up through the rows, sampling memory, for `seconds` or until `until`."""
        pss, bsdtar, end, down = [], 0, time.monotonic() + seconds, True
        while time.monotonic() < end and not (until and until()):
            key(env, *(["Next"] * 4 if down else ["Prior"] * 4))
            down = not down
            pss.append(own_pss_mib(p.pid))
            bsdtar = max(bsdtar, bsdtar_peak_mib(p.pid))
            time.sleep(0.05)
        return pss, bsdtar

    key(env, "Home")
    wait(lambda g: g.get("selected") == ["src"], "src selected")
    start = len(read_log(log))
    before_pss, _ = scroll_for(4)
    key(env, "Home")
    wait(lambda g: g.get("selected") == ["src"] and g.get("scroll") == 0, "src selected again")
    mid = len(read_log(log))
    key(env, "Menu")
    items = wait(lambda g: g.get("menu"), "the menu")["menu_items"]
    assert "Compress to ZIP" in items, items
    # The Menu key opens it with the first item already chosen.
    key(env, *["Down"] * items.index("Compress to ZIP"), "Return")
    t0 = time.monotonic()
    wait(lambda g: g.get("jobs"), "the job starts", timeout=10)
    during_pss, bsdtar = scroll_for(600, until=lambda: not s().get("jobs") and (folder / "src.zip").exists())
    took = time.monotonic() - t0
    time.sleep(0.5)
    lines = read_log(log)
    stop(p)
    zip_size = (folder / "src.zip").stat().st_size
    (folder / "src.zip").unlink()

    def stats(chunk):
        paints = [int(l.split()[1]) / 1000 for l in chunk if l.startswith("paint")]
        busy = [int(l.split()[1]) / 1000 for l in chunk if l.startswith("busy")]
        loads = [l for l in chunk if l.startswith("load ")]
        return paints, busy, loads

    paints0, busy0, _ = stats(lines[start:mid])
    paints1, busy1, loads1 = stats(lines[mid:])
    assert len(paints1) > 30, f"only {len(paints1)} paints while compressing"
    results["paint p99 while compressing 2 GiB, 1280x800"] = p99(paints1)
    results["longest UI stall, compressing 2 GiB"] = max(busy1, default=0)
    results["Gannet PSS growth while compressing"] = max(during_pss) - median(before_pss)
    results["folder reads while compressing"] = len(loads1)
    results["_compress"] = dict(
        seconds=took, mib=total / (1 << 20), mib_per_s=total / (1 << 20) / took, zip_mib=zip_size / (1 << 20),
        paint_p99_before=p99(paints0), stall_before=max(busy0, default=0), paints=len(paints1),
        pss_before=median(before_pss), pss_max=max(during_pss), bsdtar_peak=bsdtar,
    )


def print_compress(results):
    c = results["_compress"]
    print(
        f"Compress: {c['mib']:.0f} MiB in {c['seconds']:.1f} s ({c['mib_per_s']:.0f} MiB/s), zip {c['zip_mib']:.0f} MiB. "
        f"Paint p99 {c['paint_p99_before']:.2f} ms before, {results['paint p99 while compressing 2 GiB, 1280x800']:.2f} ms during ({c['paints']} paints). "
        f"Longest stall {c['stall_before']:.2f} ms before, {results['longest UI stall, compressing 2 GiB']:.2f} ms during. "
        f"Gannet PSS {c['pss_before']:.1f} MiB before, {c['pss_max']:.1f} MiB at most during. bsdtar peak RSS {c['bsdtar_peak']:.1f} MiB. "
        f"Folder reads during: {results['folder reads while compressing']}."
    )


def measure_copy(results):
    src = DATA / "copy-1g.bin"
    if not src.exists() or src.stat().st_size != 1 << 30:
        with open(src, "wb") as f:
            for _ in range(1024):
                f.write(os.urandom(1 << 20))
    open(src, "rb").read()
    dest = Path("/tmp/gnbench-copy")
    assert str(dest).startswith("/tmp/gnbench")
    tool = ROOT / "target/bench/release/examples/copybench"
    env = dict(os.environ)
    gannet, cp = [], []
    for _ in range(3):
        for which in ("gannet", "cp"):
            shutil.rmtree(dest, ignore_errors=True)
            dest.mkdir()
            if which == "gannet":
                out = subprocess.run([str(tool), str(src), str(dest)], capture_output=True, text=True, env=env, check=True)
                gannet.append(float(out.stdout))
            else:
                t = time.monotonic()
                subprocess.run(["cp", str(src), str(dest / src.name)], check=True)
                cp.append((time.monotonic() - t) * 1000)
    shutil.rmtree(dest, ignore_errors=True)
    results["copy 1 GiB across disks, vs cp"] = median(gannet) / median(cp)
    results["_copy"] = (median(gannet), median(cp))


def measure_trash(results):
    root = DATA / "trash-test"
    assert str(root).startswith(str(ROOT))
    tool = ROOT / "target/bench/release/examples/trashbench"
    v = []
    for _ in range(3):
        shutil.rmtree(root, ignore_errors=True)
        (root / "work").mkdir(parents=True)
        for i in range(5000):
            (root / "work" / f"file-{i}.txt").write_bytes(b"x" * 4096)
        out = subprocess.run([str(tool), str(root / "work"), str(root / "data")], capture_output=True, text=True, check=True)
        v.append(float(out.stdout))
    shutil.rmtree(root, ignore_errors=True)
    results["move 5,000 files to Trash"] = median(v)


def nautilus(h, runs):
    """Nautilus on the same folder, inside bubblewrap with the real home hidden and a
    private session bus. It browses and nothing else. GTK uses its cairo renderer here."""
    home = os.path.expanduser("~")
    out = {}
    for folder, tag in ((SMALL, "small"), (BIG, "100k")):
        first, settled, pss, cpu = [], [], [], []
        for _ in range(runs):
            env = env_for(h, "nautilus", {"GSK_RENDERER": "cairo", "GDK_BACKEND": "wayland", "GIO_USE_VFS": "local", "GSETTINGS_BACKEND": "memory"})
            root, _ = host_root_or_exit(keep=[str(folder), str(h.root)], omit=[home, "/tmp", "/proc", "/dev"])
            cmd = ["bwrap", "--die-with-parent", *root, "--dev", "/dev", "--proc", "/proc", "--tmpfs", home, "--tmpfs", "/tmp",
                   "--ro-bind", str(folder), str(folder), "--bind", "/tmp/gnbench-client", "/tmp/gnbench-client", "--bind", str(h.root), str(h.root),
                   "dbus-run-session", "--", "nautilus", "--new-window", str(folder)]
            t0 = time.monotonic()
            p = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
            first.append((h.wait_window(60) - t0) * 1000)
            settled.append(settle(p.pid, limit=120))
            pss.append(pss_kib(p.pid) / 1024)
            cpu.append(cpu_seconds(p.pid))
            try:
                os.killpg(p.pid, 15)
            except ProcessLookupError:
                pass
            p.wait(10)
            time.sleep(0.3)
        out[tag] = dict(first=median(first), settled=median(settled), pss=median(pss), cpu=median(cpu))
    return out


def measure_hover(h, results):
    """The pointer going down the rows of the 100,000-file folder, a row at a time."""
    log, env = log_env(h, "hover")
    p = subprocess.Popen([str(BENCH), str(BIG)], env=env, stderr=subprocess.DEVNULL)
    h.wait_window(30)
    wait_log(log, "rows")
    time.sleep(0.3)
    start = len(read_log(log))
    for _ in range(4):
        for row in range(25):
            h.pointer(f"move 600 {72 + 26 * row + 13} 1280 800")
            time.sleep(0.02)
    time.sleep(0.3)
    paints = [int(l.split()[1]) / 1000 for l in read_log(log)[start:] if l.startswith("paint")]
    assert len(paints) > 50, f"only {len(paints)} paints"
    stop(p)
    results["paint hovering rows p99, 1280x800"] = p99(paints)
    results["_hover_median"] = median(paints)


def measure_tabs(h, results, runs):
    """What each of 40 more tabs takes in memory, and how long switching among 22 on the
    100,000-file folder takes to paint. The memory is measured on the small folder: opening or
    switching a tab reads its folder again, and with 100,000 files, what the allocator keeps of
    each read (as F5 and Back do too) is far more than a tab."""
    grew, idle, paints = [], [], []
    for _ in range(runs):
        p = subprocess.Popen([str(BENCH), str(SMALL)], env=env_for(h, "tabs"), stderr=subprocess.DEVNULL)
        h.wait_window(30)
        settle(p.pid)
        # 20 tabs first, so the tab bar and the reads aren't counted.
        sizes = []
        for more in (20, 40):
            for _ in range(more):
                key(env_for(h, "tabs"), "t", mods=("ctrl",))
            settle(p.pid)
            sizes.append(own_pss_mib(p.pid))
        grew.append((sizes[1] - sizes[0]) * 1024 / 40)
        stop(p)

        state = Path("/tmp/gnbench-client/tabs.json")
        state.unlink(missing_ok=True)
        log, env = log_env(h, "tabs", {"GANNET_STATE": str(state)})
        tabs = lambda: len(json.loads(state.read_text())["targets"]["tabs"] or [])
        p = subprocess.Popen([str(BENCH), str(BIG)], env=env, stderr=subprocess.DEVNULL)
        h.wait_window(30)
        wait_log(log, "rows")
        for _ in range(21):
            key(env, "t", mods=("ctrl",))
        settle(p.pid)
        assert tabs() == 22, tabs()
        start = len(read_log(log))
        for _ in range(21):
            key(env, "Tab", mods=("ctrl",))
            time.sleep(0.03)
        time.sleep(0.2)
        paints += [int(l.split()[1]) / 1000 for l in read_log(log)[start:] if l.startswith("paint")]
        settle(p.pid)
        c0 = cpu_seconds(p.pid)
        time.sleep(5)
        idle.append(cpu_seconds(p.pid) - c0)
        stop(p)
    assert len(paints) >= 21 * runs, len(paints)
    results["memory for each tab more"] = median(grew)
    results["paint switching tabs p99, 100k"] = p99(paints)
    results["idle CPU over 5 s, 22 tabs"] = max(idle)


def gannet_same_way(h, runs):
    out = {}
    for folder, tag in ((SMALL, "small"), (BIG, "100k")):
        first, settled, pss, cpu = [], [], [], []
        for _ in range(runs):
            t0 = time.monotonic()
            p = subprocess.Popen([str(PLAIN), str(folder)], env=env_for(h, "plain"), stderr=subprocess.DEVNULL)
            first.append((h.wait_window(30) - t0) * 1000)
            settled.append(settle(p.pid))
            pss.append(pss_kib(p.pid) / 1024)
            cpu.append(cpu_seconds(p.pid))
            stop(p)
        out[tag] = dict(first=median(first), settled=median(settled), pss=median(pss), cpu=median(cpu))
    return out


def main():
    # Nautilus's dbus-run-session would start an accessibility bus; keep it off the desktop's.
    isolate()
    ap = argparse.ArgumentParser()
    ap.add_argument("--runs", type=int, default=7)
    ap.add_argument("--no-nautilus", action="store_true")
    ap.add_argument("--only", choices=["compress", "dialog", "hover", "listing", "pane", "preview", "scroll", "tabs", "typing"], help="run just this measure and print it")
    a = ap.parse_args()
    if a.only:
        results = {}
        if a.only != "compress":
            fixture()
        h = Headless("/tmp/gnbench-h")
        try:
            if a.only == "dialog":
                measure_dialog(h, results, a.runs)
            elif a.only == "listing":
                measure(a.runs, results, h)
            elif a.only == "hover":
                measure_hover(h, results)
            elif a.only == "preview":
                measure_preview(h, results, a.runs)
                measure_preview_steps(h, results, a.runs)
            elif a.only == "pane":
                measure_pane(h, results, a.runs)
            elif a.only == "scroll":
                results["paint scrolling 100k p99, 1280x800"] = p99(scroll_paints(h, "scroll"))
            elif a.only == "tabs":
                measure_tabs(h, results, a.runs)
            elif a.only == "typing":
                measure_typing(h, results, a.runs)
            else:
                measure_compress(h, results)
        finally:
            h.stop()
        for metric, limit, unit in BUDGETS:
            if metric in results:
                print(f"{metric:44s} {results[metric]:10.2f} {limit:>8} {unit:6s} {'ok' if results[metric] <= limit else 'OVER BUDGET'}")
        if a.only == "compress":
            print_compress(results)
        return
    fixture()
    results = {}
    h = Headless("/tmp/gnbench-h")
    try:
        measure(a.runs, results, h)
        results["paint scrolling 100k p99, 1280x800"] = p99(scroll_paints(h, "scroll"))
        measure_hover(h, results)
        measure_tabs(h, results, a.runs)
        measure_stall(h, results)
        measure_theme(h, results, a.runs)
        measure_typing(h, results, a.runs)
        measure_dialog(h, results, a.runs)
        measure_preview(h, results, a.runs)
        measure_preview_steps(h, results, a.runs)
        measure_pane(h, results, a.runs)
        measure_preview_documents(h, results, a.runs)
        measure_preview_pdf(h, results, a.runs)
        measure_photos(h, results, a.runs)
        measure_compress(h, results)
    finally:
        h.stop()
    h = Headless("/tmp/gnbench-h", "3840x2160")
    try:
        paints = scroll_paints(h, "scroll4k")
        results["paint scrolling 100k p99, 3840x2160"] = p99(paints)
        results["_4k_median"] = median(paints)
    finally:
        h.stop()
    measure_copy(results)
    measure_trash(results)
    print(f"\n{'metric':40s} {'measured':>10s} {'budget':>8s}")
    missed = 0
    for metric, limit, unit in BUDGETS:
        v = results[metric]
        ok = v <= limit
        missed += not ok
        print(f"{metric:40s} {v:10.2f} {limit:>8} {unit:6s} {'ok' if ok else 'OVER BUDGET'}")
    print(f"\nRSS holding 100k: {results['_rss']:.1f} MiB. Main-loop passes over 0.5 ms during the slow load: {results['_stall_count']}.")
    print(f"Copy: Gannet {results['_copy'][0]:.0f} ms, cp {results['_copy'][1]:.0f} ms.")
    print_compress(results)
    h = Headless("/tmp/gnbench-h")
    try:
        same = gannet_same_way(h, a.runs)
        naut = None if a.no_nautilus else nautilus(h, max(3, a.runs // 2))
    finally:
        h.stop()
    print(f"\n{'same harness, in sway, software render':40s} {'first window':>13s} {'settled':>9s} {'PSS':>10s} {'CPU':>8s}")
    for name, data in (("Gannet", same), ("Nautilus 51.1", naut)):
        if not data:
            continue
        for tag, d in data.items():
            print(f"{name + ', ' + tag:40s} {d['first']:10.1f} ms {d['settled']:7.2f} s {d['pss']:6.1f} MiB {d['cpu']:6.2f} s")
    shutil.rmtree("/tmp/gnbench-client", ignore_errors=True)
    print("\nmissed budgets:", missed)
    sys.exit(1 if missed else 0)


if __name__ == "__main__":
    main()
