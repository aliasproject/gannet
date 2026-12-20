#!/usr/bin/env python3
"""End-to-end checks: the real app in a headless compositor, driven by real key and
pointer events, on scratch folders only. The app runs in bubblewrap with the real home, the
host's drives and network shares and the system bus hidden, and everything else read-only, so
a bug here can't reach real files, and the sidebar shows only the checks' stand-in drives.

  python3 -B tests/e2e.py [filter]
"""
import select, hashlib, json, os, re, shutil, signal, stat, struct, subprocess, sys, threading, time, zlib
from pathlib import Path
from urllib.parse import quote

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "bench/harness"))
from hl import Headless, Ipc, tree as hl_tree
from isolate import host_root_or_exit, is_network, isolate, kernel_mount, mount_entries, visible_mounts, within

BIN = ROOT / "target/bench/release/gannet"
PREVIEW_APP_ID = "com.aliasproject.Gannet.Preview"
SCRATCH = Path("/tmp/gne2e")
SHOTS = ROOT / ".bench/shots"


class App:
    def __init__(self, h, start, extra_env=None, path_prefix=None, args=None, bwrap_extra=(), state_name="state.json", window=True, launch=True, wrap=None):
        self.h = h
        self.fs = SCRATCH / "fs"
        self.state_file = SCRATCH / state_name
        # The preview window writes its own beside it.
        self.preview_file = SCRATCH / (state_name + ".preview")
        for f in (self.state_file, self.preview_file):
            if f.exists():
                f.unlink()
        self.env = h.env(SCRATCH / "client", {"GANNET_STATE": str(self.state_file), **(extra_env or {})})
        if path_prefix:
            self.env["PATH"] = f"{path_prefix}:{self.env['PATH']}"
        self.proc = None
        if not launch:
            # Something else starts the window, and this only watches it.
            return
        cmd = sandboxed(args if args is not None else [str(start)], bwrap_extra)
        if wrap:
            cmd = wrap(cmd)
        self.proc = subprocess.Popen(cmd, env=self.env, stderr=open(SCRATCH / "stderr.log", "a"), stdout=subprocess.DEVNULL)
        if window:
            h.wait_window(10)

    def state(self):
        """The list's state, with "preview" being what its preview window is showing, if one's open."""
        try:
            s = json.loads(self.state_file.read_text())
        except (OSError, ValueError):
            return {}
        # What the preview pane shows, which is the list's own.
        s["in_pane"] = s.get("preview")
        if s.get("previewing") is None:
            # The window has gone, so whatever it last wrote is out of date.
            self.preview_file.unlink(missing_ok=True)
            s["preview"] = None
        else:
            try:
                s["preview"] = json.loads(self.preview_file.read_text()).get("preview")
            except (OSError, ValueError):
                s["preview"] = None
        return s

    def preview_window(self):
        """The preview window's place on screen, as sway has it: x, y, w, h."""
        def find(node):
            if node.get("app_id") == PREVIEW_APP_ID:
                return node
            for child in node.get("nodes", []) + node.get("floating_nodes", []):
                found = find(child)
                if found:
                    return found
            return None
        node = find(self.h.cmd.call(4))
        assert node, "no preview window"
        r = node["rect"]
        return r["x"], r["y"], r["width"], r["height"]

    def resize_preview(self, w, h):
        self.sway(f'[app_id="{PREVIEW_APP_ID}"] resize set {w} {h}')

    def focus_list(self):
        self.sway('[app_id="^com\\.aliasproject\\.Gannet$"] focus')

    def wait(self, pred, what="", timeout=6):
        end = time.monotonic() + timeout
        s = {}
        while time.monotonic() < end:
            s = self.state()
            try:
                if s and pred(s):
                    return s
            except (KeyError, IndexError, TypeError):
                pass
            time.sleep(0.01)
        raise AssertionError(f"timed out waiting for {what or pred}: {json.dumps(s)[:1500]}")

    def key(self, *keys, mods=()):
        """Each key is a keysym name, like Down or F2."""
        cmd = ["wtype"]
        for m in mods:
            cmd += ["-M", m]
        for k in keys:
            cmd += ["-k", k]
        for m in mods:
            cmd += ["-m", m]
        r = subprocess.run(cmd, env=self.env, capture_output=True, timeout=10)
        assert r.returncode == 0, r.stderr

    def type(self, text):
        r = subprocess.run(["wtype", "--", text], env=self.env, capture_output=True, timeout=10)
        assert r.returncode == 0, r.stderr

    def sway(self, *cmd):
        return self.h.cmd.call(0, " ".join(cmd).encode())

    def move(self, x, y):
        self.h.pointer(f"move {x} {y} 1280 800")
        time.sleep(0.03)

    def click(self, x, y, button=0x110):
        self.move(x, y)
        self.h.pointer(f"button {button} 1")
        self.h.pointer(f"button {button} 0")
        time.sleep(0.03)

    def scroll(self, lines):
        self.h.pointer(f"scroll {lines}")
        time.sleep(0.03)

    def shot(self, name):
        SHOTS.mkdir(parents=True, exist_ok=True)
        time.sleep(0.1)  # The state changes a frame or so before the picture does.
        subprocess.run(["grim", str(SHOTS / f"{name}.png")], env=self.env, capture_output=True, timeout=10)

    def close(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(3)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        # Let the compositor finish removing the window, or the next one shares its
        # layout for a moment and pointer events go astray.
        time.sleep(0.3)

    def alive(self):
        return self.proc is not None and self.proc.poll() is None


def sandboxed(args, bwrap_extra=(), die_with_parent=True):
    """The command that runs Gannet with the real home hidden and only the scratch folder writable."""
    home = os.path.expanduser("~")
    # The host's drives and network shares, and its system bus, are left out too.
    root, hidden = host_root_or_exit(keep=[str(SCRATCH), str(BIN)], omit=[home, "/proc", "/dev"])
    # A full path, because D-Bus starts services without searching PATH.
    return [shutil.which("bwrap") or "/usr/bin/bwrap", *(["--die-with-parent"] if die_with_parent else []), *root, "--dev", "/dev", "--proc", "/proc", "--tmpfs", home,
            *hide_real_trash(hidden), "--ro-bind", str(BIN), str(BIN), "--bind", str(SCRATCH), str(SCRATCH), *bwrap_extra, str(BIN), *args]


def hide_real_trash(hidden=()):
    """The Trash view looks on every disk, so real disks' Trash folders are covered over. Those
    on the `hidden` drives and shares are covered already, and never looked for."""
    uid = os.geteuid()
    out = []
    for point, _, _ in visible_mounts():
        if any(within(point, h) for h in hidden):
            continue
        for t in (Path(point) / f".Trash-{uid}", Path(point) / ".Trash" / str(uid)):
            try:
                if t.is_dir() and not str(t).startswith(str(SCRATCH)):
                    out += ["--tmpfs", str(t)]
            except OSError:
                pass
    return out


def AppWithDisk(h, start, disk):
    return App(h, start, bwrap_extra=("--tmpfs", str(disk)))


def AppWithDisk2(h, disk):
    """A second window, on a folder that's a disk of its own."""
    return App(h, disk, state_name="state2.json", bwrap_extra=("--tmpfs", str(disk)))


def fresh_fs():
    fs = SCRATCH / "fs"
    assert str(fs).startswith("/tmp/gne2e/")
    if fs.exists():
        subprocess.run(["chmod", "-R", "u+rwx", str(fs)])
        shutil.rmtree(fs)
    fs.mkdir(parents=True)
    return fs


def tree(fs, spec):
    for name, content in spec.items():
        p = fs / name
        p.parent.mkdir(parents=True, exist_ok=True)
        if content is None:
            p.mkdir(exist_ok=True)
        else:
            p.write_bytes(content if isinstance(content, bytes) else content.encode())


TESTS = []


def check(f):
    TESTS.append(f)
    return f


# Row and column positions, in logical pixels at scale 1.
SIDE, BAR, HEAD, ROW = 190, 44, 28, 26


# The height of the strip the Trash shows above its list while it has something in it.
TRASH_STRIP = 44


def row_y(i):
    return BAR + HEAD + i * ROW + ROW // 2


# On a short name, where a drag carries the file. Beside the name, it draws a box.
ROW_X = 235
BESIDE_X = 900


def menu_choose(a, label):
    """Chooses an item in the menu the pointer opened by keyboard, wherever it is in the list.
    Down passes over the separators, which are "-" in the list, and the items that can't be
    used, which are in "menu_off"."""
    s = a.wait(lambda s: s["menu"], "the menu")
    items, off = s["menu_items"], set(s["menu_off"])
    assert label in items and label not in off, (items, off)
    a.key(*["Down"] * len([i for i in items[: items.index(label) + 1] if i != "-" and i not in off]))
    a.wait(lambda s: s["menu_at"] == label, f"{label} picked")
    a.key("Return")


@check
def browse_sort_and_history(h):
    fs = fresh_fs()
    tree(fs, {"b10.txt": "x", "b9.txt": "xxxxx", "A.TXT": "xxx", ".hidden": "", "zdir/inner.txt": "", "adir/deep/er.txt": ""})
    a = App(h, fs)
    s = a.wait(lambda s: not s["loading"] and s["count"] == 5, "first listing")
    assert s["names"] == ["adir", "zdir", "A.TXT", "b9.txt", "b10.txt"], s["names"]
    a.shot("browse")
    # Hidden files
    a.key("h", mods=["ctrl"])
    s = a.wait(lambda s: s["count"] == 6, "hidden shown")
    assert ".hidden" in s["names"] and s["hidden"]
    a.key("h", mods=["ctrl"])
    a.wait(lambda s: s["count"] == 5, "hidden hidden")
    # Sort by size, biggest first, then the other way
    a.key("2", mods=["ctrl"])
    a.wait(lambda s: s["sort"] == "Size" and s["desc"] and s["names"][2:] == ["b9.txt", "A.TXT", "b10.txt"], "size descending")
    a.key("2", mods=["ctrl"])
    a.wait(lambda s: not s["desc"] and s["names"][2:] == ["b10.txt", "A.TXT", "b9.txt"], "size ascending")
    a.key("1", mods=["ctrl"])
    a.wait(lambda s: s["sort"] == "Name" and s["names"][2] == "A.TXT", "name again")
    # Into a folder with the keyboard, back, forward, up
    a.key("Down")
    s = a.wait(lambda s: s["selected"] == ["adir"], "first press selects the first row")
    a.key("Return")
    s = a.wait(lambda s: s["dir"] == str(fs / "adir") and s["names"] == ["deep"], "entered adir")
    assert s["can_back"]
    a.key("Left", mods=["alt"])
    s = a.wait(lambda s: s["dir"] == str(fs) and s["selected"] == ["adir"], "back keeps the cursor")
    assert s["can_forward"]
    a.key("Right", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs / "adir"), "forward")
    a.key("BackSpace")
    a.wait(lambda s: s["dir"] == str(fs) and s["selected"] == ["adir"], "up lands on the folder it came from")
    a.close()


@check
def each_folder_keeps_its_sort_after_a_restart(h):
    fs = fresh_fs()
    tree(fs, {"old.txt": "x", "new.txt": "xx", "mid.txt": "xxx", "sub/a.txt": "", "sub/bb.txt": "x"})
    now = time.time()
    for name, age in (("old.txt", 300), ("mid.txt", 200), ("new.txt", 100)):
        os.utime(fs / name, (now - age, now - age))
    a = App(h, fs)
    a.wait(lambda s: not s["loading"] and s["names"] == ["sub", "mid.txt", "new.txt", "old.txt"], "by name at first")
    # One press of Ctrl+3 puts the newest at the top.
    a.key("3", mods=["ctrl"])
    a.wait(lambda s: s["sort"] == "Modified" and s["desc"] and s["names"] == ["sub", "new.txt", "mid.txt", "old.txt"], "newest first")
    a.shot("sort-newest-first")
    # The folder inside takes it too, until it's sorted on its own.
    a.key("Down")
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "sub") and s["sort"] == "Modified" and s["desc"], "the folder inside inherits")
    a.key("2", mods=["ctrl"])
    a.wait(lambda s: s["sort"] == "Size" and s["names"] == ["bb.txt", "a.txt"], "sub biggest first")
    a.close()
    a = App(h, fs)
    a.wait(lambda s: not s["loading"] and s["sort"] == "Modified" and s["names"] == ["sub", "new.txt", "mid.txt", "old.txt"], "still newest first after a restart")
    a.key("Down")
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "sub") and s["sort"] == "Size" and s["desc"], "sub kept its own")
    a.close()
    # Downloads starts newest first; a folder beside it doesn't.
    home = Path(a.env["HOME"])
    for d in ("Downloads", "Documents"):
        shutil.rmtree(home / d, ignore_errors=True)
        tree(home / d, {"older.zip": "", "newer.zip": ""})
        os.utime(home / d / "older.zip", (now - 100, now - 100))
    a = App(h, home / "Downloads")
    a.wait(lambda s: not s["loading"] and s["sort"] == "Modified" and s["desc"] and s["names"] == ["newer.zip", "older.zip"], "Downloads newest first")
    a.shot("sort-downloads")
    a.key("l", mods=["ctrl"])
    a.type(str(home / "Documents"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(home / "Documents") and s["sort"] == "Name" and s["names"] == ["newer.zip", "older.zip"], "Documents by name")
    a.close()
    for d in ("Downloads", "Documents"):
        shutil.rmtree(home / d, ignore_errors=True)


@check
def typed_path_filter_and_type_ahead(h):
    fs = fresh_fs()
    tree(fs, {"apple.txt": "", "banana.txt": "", "Blueberry.md": "", "cherry.txt": "", "sub/x": ""})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 5)
    # Filter
    a.type("/")
    a.wait(lambda s: s["edit"].startswith("filter:") and not s["searching"])
    a.type("BERRY")
    s = a.wait(lambda s: s["filter"] == "BERRY" and s["names"] == ["Blueberry.md", "cherry.txt"] or s["names"] == ["Blueberry.md"], "filter applied")
    a.shot("filter")
    a.key("Escape")
    a.wait(lambda s: s["filter"] == "" and s["count"] == 5, "filter cleared")
    # Type-ahead
    a.type("ch")
    a.wait(lambda s: s["selected"] == ["cherry.txt"], "type-ahead found it")
    time.sleep(1.0)
    a.type("b")
    a.wait(lambda s: s["selected"] == ["banana.txt"] or s["selected"] == ["Blueberry.md"], "type-ahead restarted")
    # Typed path
    a.key("l", mods=["ctrl"])
    a.wait(lambda s: s["edit"].startswith("path:"))
    a.type(str(fs / "sub"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "sub") and s["names"] == ["x"], "typed path")
    # A folder that doesn't exist reports, and back still works
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "nope"))
    a.key("Return")
    s = a.wait(lambda s: s["dir"] == str(fs / "nope") and s["error"], "error for a missing folder")
    assert "No such file" in s["error"]
    a.shot("missing-folder")
    a.key("Left", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs / "sub") and s["names"] == ["x"], "back from the error")
    a.close()


def suggested(s):
    """The folders offered under the path bar, if folders are what's offered."""
    return s["suggest"]["items"] if s["suggest"] and s["suggest"]["folders"] else []


@check
def the_path_bar_suggests_folders_and_tab_completes_them(h):
    fs = fresh_fs()
    tree(fs, {"Projects/gannet/x": "", "Programs/p": "", "Public/q": "", "Music/Live/m": "", ".config/c": "", "Pro notes.txt": "", **{f"many/d{i}/f": "" for i in range(20)}})
    home = SCRATCH / "client/home"
    (home / "Zebra-stripes").mkdir(parents=True, exist_ok=True)
    gtk = SCRATCH / "client/config/gtk-4.0"
    shutil.rmtree(gtk, ignore_errors=True)
    shutil.rmtree(home / ".local/state/aliasos", ignore_errors=True)

    def path_bar(a, text):
        a.key("l", mods=["ctrl"])
        a.wait(lambda s: s["edit"].startswith("path:"), "the path bar")
        a.key("a", mods=["ctrl"])
        a.type(text)

    a = App(h, fs)
    s = a.wait(lambda s: not s["loading"] and s["count"] == 6, "listed")
    assert s["base"] == 0xfafafa, "light"
    path_bar(a, f"{fs}/pro")
    s = a.wait(lambda s: suggested(s) == [f"{fs}/Programs/", f"{fs}/Projects/"], "the folders the typing starts, case ignored")
    assert s["suggest"]["more"] == 0 and s["suggest"]["at"] == -1, s["suggest"]
    a.shot("path-suggest-light")
    # Tab fills what they share, then steps through them.
    a.key("Tab")
    a.wait(lambda s: s["edit"] == f"path:{fs}/Pro", "Tab filled what they share")
    a.key("Tab")
    a.wait(lambda s: s["edit"] == f"path:{fs}/Programs/" and s["suggest"]["at"] == 0, "a second Tab picked the first")
    a.shot("path-suggest-picked-light")
    a.key("Tab")
    a.wait(lambda s: s["edit"] == f"path:{fs}/Projects/" and s["suggest"]["at"] == 1, "and the next")
    # One that fits: all of it, and a /, and then what's in it.
    a.key("a", mods=["ctrl"])
    a.type(f"{fs}/mu")
    a.wait(lambda s: suggested(s) == [f"{fs}/Music/"], "one fits")
    a.key("Tab")
    a.wait(lambda s: s["edit"] == f"path:{fs}/Music/" and suggested(s) == [f"{fs}/Music/Live/"], "filled with a /, and what's in it offered")
    # Hidden folders wait for a dot.
    a.key("a", mods=["ctrl"])
    a.type(f"{fs}/")
    a.wait(lambda s: [p.rstrip("/").rsplit("/", 1)[1] for p in suggested(s)] == ["many", "Music", "Programs", "Projects", "Public"], "no hidden folders, no files")
    a.type(".")
    a.wait(lambda s: suggested(s) == [f"{fs}/.config/"], "hidden ones after a dot")
    # Eight at most, and how many more.
    a.key("a", mods=["ctrl"])
    a.type(f"{fs}/many/")
    s = a.wait(lambda s: len(suggested(s)) == 8 and s["suggest"]["more"] == 12, "eight, and 12 more")
    assert suggested(s)[:3] == [f"{fs}/many/d0/", f"{fs}/many/d1/", f"{fs}/many/d2/"], "in the list's order"
    a.shot("path-suggest-more-light")
    # Escape closes the list, then the field.
    a.key("Escape")
    a.wait(lambda s: s["suggest"] is None and s["edit"].startswith("path:"), "the list closed")
    a.key("Escape")
    a.wait(lambda s: s["edit"] == "none", "then the field")
    # An address isn't listed.
    path_bar(a, "smb://nas/")
    a.wait(lambda s: s["edit"] == "path:smb://nas/", "typed")
    time.sleep(0.3)
    assert a.state()["suggest"] is None, "nothing for a network address"
    # ~ is the home folder.
    a.key("a", mods=["ctrl"])
    a.type("~/zeb")
    a.wait(lambda s: suggested(s) == ["~/Zebra-stripes/"], "~ is home")
    a.key("Tab", "Return")
    a.wait(lambda s: s["dir"] == str(home / "Zebra-stripes") and s["edit"] == "none", "Tab and Enter went there")
    a.close()

    # The same in the dark theme.
    gtk.mkdir(parents=True, exist_ok=True)
    try:
        (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
        a = App(h, fs)
        s = a.wait(lambda s: not s["loading"] and s["count"] == 6, "listed")
        assert s["base"] != 0xfafafa and s["base"] < 0x808080, f"dark: {s['base']:06x}"
        path_bar(a, f"{fs}/pro")
        a.wait(lambda s: len(suggested(s)) == 2, "offered")
        a.shot("path-suggest-dark")
        a.key("Down")
        a.wait(lambda s: s["suggest"]["at"] == 0, "picked")
        a.shot("path-suggest-picked-dark")
        a.key("a", mods=["ctrl"])
        a.type(f"{fs}/many/")
        a.wait(lambda s: s["suggest"] and s["suggest"]["more"] == 12, "eight, and 12 more")
        a.shot("path-suggest-more-dark")
        a.close()
    finally:
        shutil.rmtree(gtk)
    shutil.rmtree(home / "Zebra-stripes")


@check
def searching_below_finds_opens_and_comes_back(h):
    fs = fresh_fs()
    tree(fs, {"notes.txt": "x", "other.txt": "", "a/b/notes-deep.md": "xyz", "a/notes-dir/inside": "", "a/c/plain": "", ".hid/notes-hidden": ""})
    # Enough files below that the walk has something to do.
    for i in range(40):
        tree(fs, {f"many/d{i}/f{j}.txt": "" for j in range(50)})
    a = App(h, fs)
    a.wait(lambda s: not s["loading"] and s["count"] == 4, "first listing")
    # / filters only here, and says the search is there.
    a.type("/")
    a.wait(lambda s: s["edit"] == "filter:" and not s["searching"], "filter box")
    a.shot("filter-empty")
    a.type("deep")
    s = a.wait(lambda s: s["filter"] == "deep" and s["count"] == 0 and not s["searching"], "nothing here")
    a.shot("search-filter-finds-nothing")
    # Ctrl+F, in the box, takes it into every folder below, and back again.
    a.key("f", mods=["ctrl"])
    s = a.wait(lambda s: s["searching"] and s["found"] and s["found"]["complete"] and s["names"] == ["notes-deep.md"], "found below")
    assert s["locations"] == ["fs/a/b"], s["locations"]
    a.key("f", mods=["ctrl"])
    a.wait(lambda s: not s["searching"] and s["filter"] == "deep" and s["count"] == 0 and s["found"] is None, "a filter again")
    a.key("f", mods=["ctrl"])
    a.wait(lambda s: s["searching"] and s["found"] and s["found"]["complete"] and s["names"] == ["notes-deep.md"], "and a search")
    a.key("Escape")
    a.wait(lambda s: not s["searching"] and s["filter"] == "" and s["count"] == 4 and s["found"] is None, "back to the folder")
    # Straight from the list, an empty box says how far it reaches.
    a.key("f", mods=["ctrl"])
    a.wait(lambda s: s["edit"] == "filter:" and s["searching"], "search box")
    a.shot("search-empty")
    a.type("notes")
    s = a.wait(lambda s: s["found"] and s["found"]["complete"] and s["found"]["query"] == "notes" and s["count"] == 3, "found")
    assert s["names"] == ["notes-dir", "notes-deep.md", "notes.txt"], s["names"]
    assert s["locations"] == ["fs/a", "fs/a/b", "fs"], s["locations"]
    assert s["status"] == "3 items found in fs and the folders in it", s["status"]
    a.shot("search-results")
    # Into a folder found, and back to the search on it.
    a.key("Down")
    a.wait(lambda s: s["edit"] == "none" and s["selected"] == ["notes-dir"], "on the first")
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "a/notes-dir") and s["names"] == ["inside"] and not s["searching"], "opened")
    a.key("Left", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs) and s["searching"] and s["found"] and s["found"]["complete"] and s["selected"] == ["notes-dir"], "back to the search")
    # Alt+Enter goes to where a match is, with it selected.
    a.key("Down")
    a.wait(lambda s: s["selected"] == ["notes-deep.md"])
    a.key("Return", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs / "a/b") and s["selected"] == ["notes-deep.md"], "shown in its folder")
    a.key("Left", mods=["alt"])
    a.wait(lambda s: s["searching"] and s["found"] and s["found"]["complete"] and s["selected"] == ["notes-deep.md"], "back again")
    # Hidden folders are searched while hidden files show.
    a.key("h", mods=["ctrl"])
    a.wait(lambda s: "notes-hidden" in s["names"], "hidden one found")
    a.key("h", mods=["ctrl"])
    a.wait(lambda s: "notes-hidden" not in s["names"] and s["found"]["complete"], "and gone again")
    # The context menu has what fits a search.
    a.key("Menu")
    s = a.wait(lambda s: s["menu"], "menu")
    assert "Show in folder" in s["menu_items"] and "Paste" not in s["menu_items"], s["menu_items"]
    a.shot("search-menu")
    a.key("Escape")
    # A broad search stops at the limit, and says so.
    a.key("f", mods=["ctrl"])
    a.key("a", mods=["ctrl"])
    a.type("f")
    s = a.wait(lambda s: s["found"] and s["found"]["query"] == "f" and s["found"]["complete"], "broad search")
    assert s["found"]["truncated"] and s["count"] == 1000, (s["found"], s["count"])
    assert s["status"] == "The first 1,000 found. Type more to narrow it", s["status"]
    a.shot("search-limit")
    a.key("Escape")
    a.wait(lambda s: not s["searching"] and s["count"] == 4 and s["found"] is None, "the folder at the end")
    a.close()


@check
def mouse_selection_and_columns(h):
    fs = fresh_fs()
    tree(fs, {f"f{i}.txt": "" for i in range(6)} | {"dir1/x": ""})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 7)
    a.click(ROW_X, row_y(1))
    a.wait(lambda s: s["selected"] == ["f0.txt"], "click selects")
    a.key("Down", mods=["shift"])
    a.wait(lambda s: s["selected"] == ["f0.txt", "f1.txt"], "shift extends")
    a.key("a", mods=["ctrl"])
    a.wait(lambda s: len(s["selected"]) == 7, "select all")
    a.key("Escape")
    a.wait(lambda s: s["selected"] == [], "escape clears")
    # Header click sorts
    a.click(1200, BAR + HEAD // 2)
    a.wait(lambda s: s["sort"] == "Modified", "header sorts")
    a.click(SIDE + 40, BAR + HEAD // 2)
    a.wait(lambda s: s["sort"] == "Name", "name header")
    # Double click enters a folder
    a.click(ROW_X, row_y(0))
    a.click(ROW_X, row_y(0))
    a.wait(lambda s: s["dir"] == str(fs / "dir1"), "double click opens")
    # Toolbar back button
    a.click(6 + 18, BAR // 2)
    a.wait(lambda s: s["dir"] == str(fs), "back button")
    # Right click menu, chosen by keyboard
    a.click(ROW_X, row_y(2), 0x111)
    a.wait(lambda s: s["menu"] and s["selected"] == ["f1.txt"], "context menu on a row")
    a.shot("menu")
    a.key("Escape")
    a.wait(lambda s: not s["menu"], "menu closes")
    a.close()


@check
def scrolling_with_wheel_keys_and_scrollbar(h):
    fs = fresh_fs()
    for i in range(500):
        (fs / f"f{i:03}").touch()
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 500 and not s["loading"])
    a.move(ROW_X, row_y(3))
    a.scroll(2)
    s = a.wait(lambda s: s["scroll"] > 0, "wheel scrolls")
    first = s["scroll"]
    a.scroll(-2)
    a.wait(lambda s: s["scroll"] == 0, "wheel back")
    assert first == 6 * ROW, first
    a.key("End")
    s = a.wait(lambda s: s["cursor"] == 499 and s["scroll"] > 0, "End goes to the bottom")
    a.shot("scrolled")
    a.key("Home")
    a.wait(lambda s: s["cursor"] == 0 and s["scroll"] == 0, "Home goes to the top")
    a.key("Next")
    a.wait(lambda s: s["cursor"] > 10, "Page Down")
    # Scrollbar: clicking low on the track jumps down.
    a.click(1278, 700)
    a.wait(lambda s: s["scroll"] > 5000, "scrollbar click")
    # After release, moving the pointer doesn't drag it.
    now = a.state()["scroll"]
    a.move(1278, 200)
    time.sleep(0.1)
    assert a.state()["scroll"] == now
    a.close()


@check
def opening_uses_the_default_app(h):
    fs = fresh_fs()
    tree(fs, {"doc.txt": "hello", "bad.xyz": ""})
    bin_dir = SCRATCH / "fakebin"
    bin_dir.mkdir(exist_ok=True)
    log = SCRATCH / "opened.log"
    log.unlink(missing_ok=True)
    opener = bin_dir / "xdg-open"
    opener.write_text(f'#!/bin/sh\necho "$1" >> {log}\ncase "$1" in *.xyz) exit 3;; esac\nexit 0\n')
    opener.chmod(0o755)
    a = App(h, fs, path_prefix=str(bin_dir))
    a.wait(lambda s: s["count"] == 2)
    a.type("doc")
    a.wait(lambda s: s["selected"] == ["doc.txt"])
    a.key("Return")
    end = time.monotonic() + 5
    while time.monotonic() < end and not log.exists():
        time.sleep(0.02)
    assert log.read_text().strip() == str(fs / "doc.txt"), log.read_text()
    assert a.wait(lambda s: s["notices"] == [], "no complaint")
    time.sleep(1.0)
    a.type("bad")
    a.wait(lambda s: s["selected"] == ["bad.xyz"])
    a.key("Return")
    s = a.wait(lambda s: s["notices"], "failure shown")
    assert "bad.xyz" in s["notices"][0] and "No app" in s["notices"][0], s["notices"]
    a.shot("open-failed")
    a.close()


@check
def opening_an_archive_extracts_it_in_gannet(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "a", "src/b.txt": "b", "pack/project/readme": "r"})
    subprocess.run(["bsdtar", "-a", "-cf", str(fs / "photos.zip"), "-C", str(fs / "src"), "a.txt", "b.txt"], check=True)
    subprocess.run(["bsdtar", "-a", "-cf", str(fs / "project-1.0.tar.gz"), "-C", str(fs / "pack"), "project"], check=True)
    shutil.rmtree(fs / "src")
    shutil.rmtree(fs / "pack")
    # Anything handed to the default app would land here, as Nautilus did.
    bin_dir = SCRATCH / "fakebin"
    bin_dir.mkdir(exist_ok=True)
    log = SCRATCH / "opened.log"
    log.unlink(missing_ok=True)
    opener = bin_dir / "xdg-open"
    opener.write_text(f'#!/bin/sh\necho "$1" >> {log}\nexit 0\n')
    opener.chmod(0o755)
    a = App(h, fs, path_prefix=str(bin_dir))
    a.wait(lambda s: s["names"] == ["photos.zip", "project-1.0.tar.gz"], "listed")
    a.type("photos")
    a.wait(lambda s: s["selected"] == ["photos.zip"])
    a.key("Return")
    s = a.wait(lambda s: s["names"] == ["photos", "photos.zip", "project-1.0.tar.gz"] and s["selected"] == ["photos"] and not s["jobs"], "the folder appears, selected")
    assert s["notices"] == [], s["notices"]
    assert sorted(os.listdir(fs / "photos")) == ["a.txt", "b.txt"]
    a.shot("extract-opened")
    # From the menu: one folder inside comes out as itself, not wrapped in another.
    a.click(ROW_X, row_y(2), 0x111)
    items = a.wait(lambda s: s["menu"], "the menu")["menu_items"]
    assert items.index("Extract") == items.index("Preview") + 1, items
    a.shot("extract-menu")
    menu_choose(a, "Extract")
    s = a.wait(lambda s: "project" in s["names"] and s["selected"] == ["project"] and not s["jobs"], "extracted from the menu")
    assert (fs / "project/readme").read_text() == "r"
    a.click(ROW_X, row_y(0), 0x111)
    assert "Extract" not in a.wait(lambda s: s["menu"], "the menu")["menu_items"], "not for a folder"
    a.key("Escape")
    # Undo sends the last one to the Trash.
    a.key("z", mods=("ctrl",))
    a.wait(lambda s: "project" not in s["names"], "undone")
    a.shot("extract-undone")
    time.sleep(0.5)
    assert not log.exists(), f"handed to another app: {log.read_text()}"
    a.close()


def zip_bomb(path, size):
    """A tar.zst of one file of `size` zeros: a few kB that unpack to far more."""
    import tarfile
    info = tarfile.TarInfo("zeros")
    info.size = size
    with open(path, "wb") as out:
        z = subprocess.Popen(["zstd", "-q", "-1", "-c"], stdin=subprocess.PIPE, stdout=out)
        z.stdin.write(info.tobuf(tarfile.USTAR_FORMAT))
        chunk = bytes(1 << 20)
        left = -(-size // 512) * 512 + 1024
        while left:
            n = min(left, len(chunk))
            z.stdin.write(chunk[:n])
            left -= n
        z.stdin.close()
        assert z.wait() == 0


@check
def an_archive_unpacking_far_more_than_its_size_asks_first(h):
    fs = fresh_fs()
    zip_bomb(fs / "bomb.tar.zst", 2 << 30)
    zip_bomb(fs / "smaller.tar.zst", 512 << 20)
    # It asks after 1 MiB rather than 1 GiB, so the check doesn't fill the disk.
    a = App(h, fs, extra_env={"GANNET_EXTRACT_ASK_AFTER": str(1 << 20)})
    a.wait(lambda s: s["names"] == ["bomb.tar.zst", "smaller.tar.zst"], "listed")
    a.type("bomb")
    a.wait(lambda s: s["selected"] == ["bomb.tar.zst"])
    a.key("Return")
    a.wait(lambda s: s["dialog"] == "expands", "the question")
    a.shot("extract-expands")
    time.sleep(0.45)  # A new question ignores input for a moment.
    # Enter means Stop, and Stop is Cancel: nothing is left, and it only says it stopped.
    a.key("Return")
    s = a.wait(lambda s: not s["dialog"] and not s["jobs"], "stopped")
    assert s["notices"] == ["Stopped: Extracting “bomb.tar.zst”"], s["notices"]
    assert sorted(os.listdir(fs)) == ["bomb.tar.zst", "smaller.tar.zst"], os.listdir(fs)
    # Keep going unpacks it all.
    a.key("Down")
    a.wait(lambda s: s["selected"] == ["smaller.tar.zst"])
    a.key("Return")
    a.wait(lambda s: s["dialog"] == "expands", "asked again, for this one")
    time.sleep(0.45)
    a.type("k")
    s = a.wait(lambda s: "smaller" in s["names"] and not s["jobs"], "kept going", timeout=30)
    assert s["notices"] == ["Stopped: Extracting “bomb.tar.zst”"], s["notices"]
    assert (fs / "smaller/zeros").stat().st_size == 512 << 20
    a.close()
    (fs / "smaller/zeros").unlink()


@check
def compress_to_zip_makes_a_zip_in_the_jail_and_selects_it(h):
    fs = fresh_fs()
    tree(fs, {"photos/a.jpg": "a", "photos/sub/b.jpg": "b", "notes.txt": "n"})
    a = App(h, fs)
    a.wait(lambda s: s["names"] == ["photos", "notes.txt"], "listed")
    a.click(ROW_X, row_y(0), 0x111)
    items = a.wait(lambda s: s["menu"], "the menu")["menu_items"]
    assert items.index("Compress to ZIP") == items.index("Preview") + 1, items
    a.shot("compress-menu")
    menu_choose(a, "Compress to ZIP")
    s = a.wait(lambda s: "photos.zip" in s["names"] and s["selected"] == ["photos.zip"] and not s["jobs"], "the zip appears, selected")
    assert s["notices"] == [], s["notices"]
    listed = subprocess.run(["bsdtar", "-tf", str(fs / "photos.zip")], capture_output=True, text=True, check=True).stdout.split()
    assert sorted(listed) == ["photos/", "photos/a.jpg", "photos/sub/", "photos/sub/b.jpg"], listed
    assert not [n for n in os.listdir(fs) if n.startswith(".gannet-partial")], os.listdir(fs)
    a.shot("compress-done")
    # Both items: named after the folder they're in.
    a.key("a", mods=("ctrl",))
    a.click(ROW_X, row_y(0), 0x111)
    a.wait(lambda s: s["menu"], "the menu")
    menu_choose(a, "Compress to ZIP")
    zip_name = fs.name + ".zip"
    a.wait(lambda s: zip_name in s["names"] and s["selected"] == [zip_name] and not s["jobs"], "the second zip")
    # Undo sends it to the Trash.
    a.key("z", mods=("ctrl",))
    a.wait(lambda s: zip_name not in s["names"], "undone")
    a.close()
    # From Recent, which isn't a folder the zip shows in, a notice says where it went, drawn as
    # news rather than as something gone wrong.
    data = Path(App(h, fs, launch=False).env["XDG_DATA_HOME"])
    data.mkdir(parents=True, exist_ok=True)
    t = "2026-01-01T00:00:00Z"
    (data / "recently-used.xbel").write_text(f'<?xml version="1.0"?><xbel version="1.0"><bookmark href="file://{fs}/notes.txt" added="{t}" modified="{t}" visited="{t}"/></xbel>')
    a = App(h, data / "recently-used.xbel")
    a.wait(lambda s: s["names"] == ["notes.txt"], "Recent")
    a.click(ROW_X, row_y(0), 0x111)
    a.wait(lambda s: s["menu"], "the menu")
    menu_choose(a, "Compress to ZIP")
    a.wait(lambda s: s["notices"] == [f"Made “notes.zip” in {fs.name}"] and not s["jobs"], "where it went")
    assert (fs / "notes.zip").exists()
    a.shot("compress-from-recent")
    a.close()


@check
def open_in_terminal_asks_xdg_terminal_exec_for_the_folder(h):
    fs = fresh_fs()
    tree(fs, {"my project/readme": "r", "broken/x": "", "notes.txt": "n"})
    # A stand-in for the launcher: it logs where it started and what it was asked, and never
    # starts a real terminal. In "broken" it fails, as when no terminal is set up.
    bin_dir = SCRATCH / "terminal-bin"
    shutil.rmtree(bin_dir, ignore_errors=True)
    bin_dir.mkdir()
    log = SCRATCH / "terminal.log"
    log.unlink(missing_ok=True)
    launcher = bin_dir / "xdg-terminal-exec"
    launcher.write_text(f'#!/bin/sh\nprintf "%s|%s\\n" "$PWD" "$*" >> {log}\ncase "$PWD" in */broken) exit 1;; esac\nexit 0\n')
    launcher.chmod(0o755)

    def logged(n):
        end = time.monotonic() + 5
        while time.monotonic() < end and (not log.exists() or len(log.read_text().splitlines()) < n):
            time.sleep(0.02)
        return log.read_text().splitlines() if log.exists() else []

    def menu_at(row_or_y):
        a.click(ROW_X, row_or_y, 0x111)
        return a.wait(lambda s: s["menu"], "the menu")["menu_items"]

    a = App(h, fs, path_prefix=str(bin_dir))
    a.wait(lambda s: s["names"] == ["broken", "my project", "notes.txt"], "listed")
    # The empty space: the folder on screen.
    items = menu_at(row_y(6))
    assert items[-4:] == ["Open in terminal", "Reload", "New tab", "New window"], items
    a.shot("terminal-menu-empty")
    menu_choose(a, "Open in terminal")
    assert logged(1) == [f"{fs}|--dir={fs}"], logged(1)
    # A folder: that folder.
    items = menu_at(row_y(1))
    assert items.index("Open in terminal") < items.index("-"), items
    a.shot("terminal-menu-folder")
    menu_choose(a, "Open in terminal")
    assert logged(2)[1] == f"{fs / 'my project'}|--dir={fs / 'my project'}", logged(2)
    assert a.state()["notices"] == [], a.state()["notices"]
    # Not for a file.
    assert "Open in terminal" not in menu_at(row_y(2)), "not for a file"
    a.key("Escape")
    # A terminal that can't start says so.
    assert "Open in terminal" in menu_at(row_y(0))
    menu_choose(a, "Open in terminal")
    s = a.wait(lambda s: s["notices"], "the failure shown")
    assert s["notices"] == ["Couldn't open a terminal in “broken”: it exited with code 1"], s["notices"]
    a.shot("terminal-failed")
    a.close()
    # Without xdg-terminal-exec it isn't offered.
    shutil.rmtree(bin_dir)
    bin_dir.mkdir()
    for tool in ("fc-match", "xdg-open"):
        if shutil.which(tool):
            os.symlink(shutil.which(tool), bin_dir / tool)
    a = App(h, fs, bwrap_extra=("--setenv", "PATH", str(bin_dir)))
    a.wait(lambda s: s["count"] == 3, "listed")
    assert "Open in terminal" not in menu_at(row_y(6)), "not without the launcher"
    assert "Open in terminal" not in menu_at(row_y(1))
    a.key("Escape")
    a.close()
    shutil.rmtree(bin_dir, ignore_errors=True)
    assert len(logged(3)) == 3, "nothing more was started"


@check
def live_refresh_keeps_selection(h):
    fs = fresh_fs()
    tree(fs, {"a": "", "b": "", "c": ""})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 3)
    a.type("b")
    a.wait(lambda s: s["selected"] == ["b"])
    (fs / "aa").write_text("")
    s = a.wait(lambda s: s["count"] == 4 and s["selected"] == ["b"], "new file appears, selection stays")
    assert s["names"] == ["a", "aa", "b", "c"]
    (fs / "b").unlink()
    a.wait(lambda s: s["count"] == 3 and s["selected"] == [], "removed file goes")
    a.close()


@check
def a_folders_size_says_how_many_items_it_holds(h):
    fs = fresh_fs()
    spec = {f"eight/{i}.txt": "" for i in range(8)}
    spec.update({"one/x.txt": "", "none": None, "secret/.hidden": "", "notes.txt": "abc"})
    tree(fs, spec)
    # Past 10,000, counting stops. The long name shows the count fits beside a name cut short.
    big = fs / "Every photo from the whole trip, from every camera and phone, sorted by day, with the ones from the boat and the hike up the mountain too"
    big.mkdir()
    for i in range(10_001):
        (big / str(i)).touch()
    sizes = lambda s: dict(zip(s["names"], s["sizes"]))
    want = {big.name: "10,000+ items", "eight": "8 items", "none": "Empty", "one": "1 item", "secret": "Empty", "notes.txt": "3 B"}
    # The built-in themes, light then dark, whatever theme an earlier check left.
    shutil.rmtree(SCRATCH / "client/home/.local/state/aliasos", ignore_errors=True)
    gtk = SCRATCH / "client/config/gtk-4.0"
    try:
        for theme in ("light", "dark"):
            if theme == "dark":
                gtk.mkdir(parents=True, exist_ok=True)
                (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
            a = App(h, fs)
            s = a.wait(lambda s: sizes(s) == want, "each folder's count")
            assert (s["base"] == 0xfafafa) == (theme == "light"), f"{theme}: {s['base']:06x}"
            a.shot(f"folder-counts-{theme}")
            # Renaming the folder beside the wide count: the field stops short of it.
            a.type("Every")
            a.wait(lambda s: s["cursor"] == s["names"].index(big.name), "on the long name")
            a.key("F2")
            a.wait(lambda s: s["edit"].startswith("rename:"), "renaming")
            a.shot(f"folder-counts-rename-{theme}")
            a.key("Escape")
            a.wait(lambda s: s["edit"] == "none", "rename put away")
            if theme == "light":
                # A change in a folder shown counts it again, by itself.
                (fs / "one/y.txt").write_text("")
                a.wait(lambda s: sizes(s)["one"] == "2 items", "counted again after a change in it")
                (fs / "eight/0.txt").unlink()
                a.wait(lambda s: sizes(s)["eight"] == "7 items", "and after a removal")
                # Hidden files count once they show.
                a.key("h", mods=["ctrl"])
                a.wait(lambda s: s["hidden"] and sizes(s).get("secret") == "1 item", "a hidden file counts once shown")
                a.key("h", mods=["ctrl"])
                a.wait(lambda s: not s["hidden"] and sizes(s).get("secret") == "Empty", "and not once hidden again")
                # Sorted by size, folders stay first, the fullest first.
                a.key("2", mods=["ctrl"])
                a.wait(lambda s: s["sort"] == "Size" and s["names"] == [big.name, "eight", "one", "none", "secret", "notes.txt"], "folders by count, before files")
                a.shot("folder-counts-by-size-light")
                (fs / "one/y.txt").unlink()
                (fs / "eight/0.txt").write_text("")
            else:
                # 480 px wide at twice the scale: no room beside the count, so the rename field
                # covers it rather than vanish.
                try:
                    a.sway("output * mode 960x800")
                    a.sway("output * scale 2")
                    a.wait(lambda s: s["targets"]["row_h"] >= 2 * ROW, "at twice the scale")
                    a.type("Every")
                    a.key("F2")
                    s = a.wait(lambda s: s["edit"].startswith("rename:") and s["targets"]["name_field"], "renaming, narrow")
                    x, y, w, fh = s["targets"]["name_field"]
                    assert w >= 2 * 44, s["targets"]["name_field"]
                    a.shot("folder-counts-rename-narrow-dark")
                    a.key("Escape")
                    a.wait(lambda s: s["edit"] == "none", "rename put away")
                finally:
                    a.sway("output * scale 1")
                    a.sway("output * mode 1280x800")
                a.wait(lambda s: s["targets"]["row_h"] == ROW, "back to one")
                # Opened sorted by size, every folder was counted for the sort, and each on
                # screen is still watched.
                assert s["sort"] == "Size", s["sort"]
                (fs / "none/new.txt").write_text("")
                a.wait(lambda s: sizes(s)["none"] == "1 item", "a folder counted for the sort counted again after a change")
            a.close()
    finally:
        shutil.rmtree(gtk, ignore_errors=True)


@check
def theme_follows_swaps_and_works_without_any(h):
    fs = fresh_fs()
    client = SCRATCH / "client"
    if client.exists():
        shutil.rmtree(client)
    a = App(h, fs)
    s = a.wait(lambda s: "base" in s)
    assert s["base"] == 0xfafafa, "no theme at all means the light default"
    a.shot("theme-none")
    # A theme appears where aliasOS keeps it.
    cur = client / "home/.local/state/aliasos/current"
    cur.mkdir(parents=True)
    next_dir = cur / "next-theme"
    next_dir.mkdir()
    (next_dir / "colors.toml").write_text('background = "#112233"\nforeground = "#ddeeff"\naccent = "#ff8800"\n')
    os.rename(next_dir, cur / "theme")
    a.wait(lambda s: s["base"] == 0x112233, "first theme applied")
    a.shot("theme-one")
    # The same swap aliasos-theme-apply does.
    for color, val in (("#445566", 0x445566), ("#778899", 0x778899)):
        next_dir.mkdir()
        (next_dir / "colors.toml").write_text(f'background = "{color}"\nforeground = "#000000"\n')
        shutil.rmtree(cur / "theme")
        os.rename(next_dir, cur / "theme")
        a.wait(lambda s: s["base"] == val, f"swap to {color}")
    a.shot("theme-two")
    a.close()
    shutil.rmtree(client)


@check
def asks_for_a_minimum_window_size(h):
    # Headless sway doesn't report floating resizes, so this checks the request that
    # makes a compositor stop the drag.
    log = SCRATCH / "stderr.log"
    log.write_text("")
    a = App(h, fresh_fs(), extra_env={"WAYLAND_DEBUG": "1"})
    try:
        a.wait(lambda s: s["count"] == 0)
        a.close()
        text = log.read_text()
    finally:
        log.write_text("")  # The trace would bury the app's real errors in the report.
    assert "xdg_toplevel" in text, "precondition: the log has the protocol trace"
    assert re.search(r"xdg_toplevel@\d+\.set_min_size\(480, 320\)", text), "no set_min_size(480, 320) request"


@check
def huge_names_odd_names_and_a_resize(h):
    fs = fresh_fs()
    tree(fs, {"n" * 250 + ".txt": "", "日本語のファイル.txt": "", "emoji 😀 file.png": "", "tab\tname": ""})
    raw = str(fs).encode() + b"/bad\xff\xfename"
    with open(raw, "wb"):
        pass
    a = App(h, fs)
    s = a.wait(lambda s: s["count"] == 5)
    time.sleep(0.5)
    a.shot("odd-names")
    a.sway("output HEADLESS-1 scale 1.5")
    time.sleep(0.3)
    assert a.alive()
    a.shot("scale-1.5")
    a.sway("output HEADLESS-1 scale 1")
    time.sleep(0.2)
    a.sway("output HEADLESS-1 resolution 300x200")
    time.sleep(0.3)
    assert a.alive(), "survives a tiny window"
    a.sway("output HEADLESS-1 resolution 300x40")
    time.sleep(0.3)
    assert h.cmd.call(3)[0]["rect"]["height"] == 40, "precondition: the output really shrank"
    assert a.alive(), "survives a window shorter than its bars"
    a.key("Down")
    a.wait(lambda s: s["cursor_shown"])
    a.sway("output HEADLESS-1 resolution 1280x800")
    time.sleep(0.2)
    assert a.alive()
    a.close()


@check
def slow_folder_doesnt_block_the_ui(h):
    fs = fresh_fs()
    (fs / "big").mkdir()
    for i in range(3000):
        (fs / "big" / f"f{i}").touch()
    (fs / "quick").mkdir()
    (fs / "quick" / "done").touch()
    a = App(h, fs / "big", {"GANNET_SLOW_READ_MS": "150"})
    s = a.wait(lambda s: s["loading"] and 0 < s["count"] < 3000, "partial rows while it reads")
    a.shot("slow-partial")
    # The UI stays responsive, and leaving doesn't wait for the slow read.
    a.key("Down")
    a.wait(lambda s: s["cursor_shown"], "keys work during the read")
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "quick"))
    start = time.monotonic()
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "quick") and s["names"][:1] == ["done"], "can leave at once")
    assert time.monotonic() - start < 1.0
    a.close()


@check
def permission_denied_is_shown(h):
    fs = fresh_fs()
    tree(fs, {"locked/secret": "", "ok": ""})
    (fs / "locked").chmod(0o000)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2)
    a.key("Down")
    a.wait(lambda s: s["selected"] == ["locked"])
    a.key("Return")
    s = a.wait(lambda s: s["error"] and "denied" in s["error"], "denied message")
    a.shot("denied")
    a.key("Left", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs) and s["count"] == 2, "back out")
    a.close()
    (fs / "locked").chmod(0o755)


def gone_buttons(s):
    """A gone folder's buttons, each as its label, its place and whether it has the keyboard."""
    return s["targets"]["gone"]


def trash_by_hand(data, folder):
    """Moves a folder to the scratch home's Trash as any program would: its info file first."""
    trash = data / "Trash"
    (trash / "files").mkdir(parents=True, exist_ok=True)
    (trash / "info").mkdir(parents=True, exist_ok=True)
    info = trash / "info" / f"{folder.name}.trashinfo"
    info.write_text(f"[Trash Info]\nPath={quote(str(folder))}\nDeletionDate={time.strftime('%Y-%m-%dT%H:%M:%S')}\n")
    os.rename(folder, trash / "files" / folder.name)
    return info


@check
def the_open_folder_deleted_or_trashed_says_so_and_offers_a_way_out(h):
    fs = fresh_fs()
    tree(fs, {"work/Projects/plan.txt": "x", "work/Projects/sub/y": ""})
    proj = fs / "work/Projects"
    # The built-in themes, light then dark, whatever theme an earlier check left.
    shutil.rmtree(SCRATCH / "client/home/.local/state/aliasos", ignore_errors=True)
    a = App(h, proj)
    s = a.wait(lambda s: s["names"] == ["sub", "plan.txt"], "listed")
    assert s["base"] == 0xfafafa, "light"
    data = Path(a.env["XDG_DATA_HOME"])
    shutil.rmtree(data / "Trash", ignore_errors=True)

    # Deleted from outside: the window stays, says so, and offers the folder above.
    shutil.rmtree(proj)
    s = a.wait(lambda s: s["message"] == "This folder was deleted or moved" and gone_buttons(s), "the message")
    assert s["dir"] == str(proj) and s["count"] == 0 and s["error"], "it stays on the folder"
    [(label, (x, y, w, bh), focused)] = gone_buttons(s)
    assert label == "Go to “work”" and not focused, gone_buttons(s)
    assert w >= 44 and bh >= 44, (w, bh)
    a.shot("folder-gone-light")

    # Made again: the list comes back by itself.
    tree(fs, {"work/Projects/new.txt": ""})
    a.wait(lambda s: s["names"] == ["new.txt"] and s["message"] is None and not gone_buttons(s), "back by itself")

    # Moved to the Trash: Restore, reached with Tab, brings it back.
    info = trash_by_hand(data, proj)
    s = a.wait(lambda s: s["message"] == "This folder was moved to the Trash" and len(gone_buttons(s)) == 2, "the Trash message")
    assert [b[0] for b in gone_buttons(s)] == ["Go to “work”", "Restore"], gone_buttons(s)
    assert all(b[1][2] >= 44 and b[1][3] >= 44 for b in gone_buttons(s)), gone_buttons(s)
    a.shot("folder-trashed-light")
    a.key("Tab")
    a.wait(lambda s: [b[2] for b in gone_buttons(s)] == [True, False], "Go to has the keyboard")
    a.shot("folder-trashed-go-to-focused-light")
    a.key("Tab")
    a.wait(lambda s: [b[2] for b in gone_buttons(s)] == [False, True], "then Restore")
    a.shot("folder-trashed-restore-focused-light")
    a.key("ISO_Left_Tab", mods=["shift"])
    a.wait(lambda s: [b[2] for b in gone_buttons(s)] == [True, False], "Shift+Tab back to Go to")
    a.key("Tab")
    a.wait(lambda s: [b[2] for b in gone_buttons(s)] == [False, True], "Restore again")
    a.key("Return")
    a.wait(lambda s: s["names"] == ["new.txt"] and s["message"] is None and s["jobs"] == 0, "restored, and listed again")
    assert (proj / "new.txt").exists() and not info.exists(), "back where it was, and gone from the Trash"

    # Go to, clicked, opens the folder above, and Back still works.
    shutil.rmtree(proj)
    s = a.wait(lambda s: s["message"] == "This folder was deleted or moved" and gone_buttons(s), "gone again")
    x, y, w, bh = gone_buttons(s)[0][1]
    a.move(x + w // 2, y + bh // 2)
    a.shot("folder-gone-go-to-hover-light")
    a.click(x + w // 2, y + bh // 2)
    a.wait(lambda s: s["dir"] == str(fs / "work") and s["message"] == "This folder is empty" and s["can_back"], "went up")
    a.close()

    # The same in the dark theme.
    gtk = SCRATCH / "client/config/gtk-4.0"
    gtk.mkdir(parents=True, exist_ok=True)
    try:
        (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
        tree(fs, {"work/Projects/plan.txt": "x"})
        a = App(h, proj)
        s = a.wait(lambda s: s["names"] == ["plan.txt"], "listed")
        assert s["base"] != 0xfafafa and s["base"] < 0x808080, f"dark: {s['base']:06x}"
        trash_by_hand(data, proj)
        a.wait(lambda s: len(gone_buttons(s)) == 2, "the Trash message")
        a.shot("folder-trashed-dark")
        a.key("Tab")
        a.wait(lambda s: [b[2] for b in gone_buttons(s)] == [True, False], "Go to has the keyboard")
        a.shot("folder-trashed-go-to-focused-dark")
        a.key("Tab")
        s = a.wait(lambda s: [b[2] for b in gone_buttons(s)] == [False, True], "then Restore")
        a.shot("folder-trashed-restore-focused-dark")
        x, y, w, bh = gone_buttons(s)[1][1]
        a.move(x + w // 2, y + bh // 2)
        a.shot("folder-trashed-restore-hover-dark")
        a.close()
    finally:
        shutil.rmtree(gtk)


@check
def a_folder_above_the_open_one_trashed_or_deleted_is_noticed(h):
    """The open folder is empty, so it hears nothing of going itself, and a move two folders up
    tells only the folder moved and the one it was in."""
    fs = fresh_fs()
    middle = fs / "tmp-gone/New Folder/New Folder"
    deepest = middle / "New Folder"
    deepest.mkdir(parents=True)
    a = App(h, deepest)
    a.wait(lambda s: s["message"] == "This folder is empty", "the empty folder")
    data = Path(a.env["XDG_DATA_HOME"])
    shutil.rmtree(data / "Trash", ignore_errors=True)

    # Gannet's own Trash, as another window's Delete does.
    r = subprocess.run(sandboxed(["trash", str(middle)]), env=a.env, capture_output=True, timeout=20)
    assert r.returncode == 0, r.stderr
    s = a.wait(lambda s: s["message"] == "This folder was moved to the Trash" and len(gone_buttons(s)) == 2, "the Trash message")
    assert [b[0] for b in gone_buttons(s)] == ["Go to “New Folder”", "Restore"], gone_buttons(s)
    a.shot("folder-above-trashed")
    x, y, w, bh = gone_buttons(s)[1][1]
    a.click(x + w // 2, y + bh // 2)
    a.wait(lambda s: s["message"] == "This folder is empty" and not gone_buttons(s) and s["jobs"] == 0, "the folder above restored, and this one back")
    assert deepest.is_dir() and not list((data / "Trash/files").iterdir()), "restored from the Trash"

    # Deleted from outside, two folders up.
    shutil.rmtree(middle)
    s = a.wait(lambda s: s["message"] == "This folder was deleted or moved" and gone_buttons(s), "the message")
    assert [b[0] for b in gone_buttons(s)] == ["Go to “New Folder”"], gone_buttons(s)
    assert s["dir"] == str(deepest)
    deepest.mkdir(parents=True)
    a.wait(lambda s: s["message"] == "This folder is empty" and not gone_buttons(s), "made again, and back by itself")

    # Renamed with mv, three folders up, and back.
    top = fs / "tmp-gone/New Folder"
    os.rename(top, fs / "tmp-gone/Renamed")
    s = a.wait(lambda s: s["message"] == "This folder was deleted or moved" and gone_buttons(s), "renamed above")
    assert [b[0] for b in gone_buttons(s)] == ["Go to “tmp-gone”"], gone_buttons(s)
    os.rename(fs / "tmp-gone/Renamed", top)
    a.wait(lambda s: s["message"] == "This folder is empty" and not gone_buttons(s), "renamed back")

    # The open folder itself, empty, removed: it's held open, so only its parent hears it.
    deepest.rmdir()
    a.wait(lambda s: s["message"] == "This folder was deleted or moved" and gone_buttons(s), "rmdir")
    deepest.mkdir()
    a.wait(lambda s: s["message"] == "This folder is empty", "back")

    # Another folder moved over it.
    tree(fs, {"tmp-gone/other/marker.txt": "x"})
    os.rename(fs / "tmp-gone/other", deepest)
    a.wait(lambda s: s["names"] == ["marker.txt"] and not gone_buttons(s), "the folder put in its place shows")
    a.close()


@check
def a_screen_reader_hears_once_that_the_open_folder_went_and_reaches_its_buttons(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"work/Projects/plan.txt": "x"})
    proj = fs / "work/Projects"
    sr = ScreenReader()
    try:
        a = App(h, proj, extra_env={"DBUS_SESSION_BUS_ADDRESS": sr.session.address})
        a.wait(lambda s: s["names"] == ["plan.txt"], "listed")
        data = Path(a.env["XDG_DATA_HOME"])
        shutil.rmtree(data / "Trash", ignore_errors=True)
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered once a screen reader is on")
        sr.ask("events")
        trash_by_hand(data, proj)
        a.wait(lambda s: len(gone_buttons(s)) == 2, "the Trash message")
        heard = sr.until("events", lambda e: any(x["type"] == "object:announcement" for x in e), "the message announced")
        # Anything else said about it would come with the change: wait a moment for it.
        time.sleep(0.5)
        heard += sr.ask("events")
        # Said at once, and again when the Trash's answer changes what it says, unless both came
        # before the screen reader was told, when only the last is.
        assert announced(heard) in (["This folder was moved to the Trash"], ["This folder was deleted or moved", "This folder was moved to the Trash"]), heard
        assert not any(x["type"] == "object:property-change:accessible-description" and x["source"] == "Projects" for x in heard), "said twice"
        assert sr.until("tree", lambda t: t["files_description"] == "This folder was moved to the Trash", "the list says it too")
        w = sr.until('dump ["Projects"]', lambda w: a11y_find(w, "Restore", "button"), "the buttons")
        assert a11y_find(w, "Go to “work”", "button"), w
        # Tab reaches them, and the screen reader hears which has the keyboard.
        a.key("Tab")
        sr.until('dump ["Projects"]', lambda w: a11y_focus(w) == ["Go to “work”"], "Go to focused")
        a.key("Tab")
        sr.until('dump ["Projects"]', lambda w: a11y_focus(w) == ["Restore"], "Restore focused")
        # Pressing Restore with the screen reader brings it back.
        assert sr.ask('do ["Projects", "Restore"]') is True
        a.wait(lambda s: s["names"] == ["plan.txt"] and s["message"] is None and s["jobs"] == 0, "restored")
        a.close()
    finally:
        sr.stop()


def wl_tool(a, argv, **kw):
    return subprocess.run(argv, env=a.env, capture_output=True, timeout=10, **kw)


@check
def copy_paste_within_the_app(h):
    fs = fresh_fs()
    shutil.rmtree(SCRATCH / "client/data/Trash", ignore_errors=True)
    tree(fs, {"src/a.txt": "AAA", "src/b.txt": "BBB", "dst/keep": "k"})
    a = App(h, fs / "src")
    a.wait(lambda s: s["count"] == 2)
    a.key("a", mods=["ctrl"])
    a.wait(lambda s: len(s["selected"]) == 2)
    a.key("c", mods=["ctrl"])
    time.sleep(0.1)
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "dst"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "dst"))
    a.key("v", mods=["ctrl"])
    s = a.wait(lambda s: s["count"] == 3 and sorted(s["selected"]) == ["a.txt", "b.txt"] and s["jobs"] == 0, "pasted and selected")
    assert (fs / "dst/a.txt").read_text() == "AAA" and (fs / "src/a.txt").exists()
    # Pasting again asks, and Keep both makes a copy name.
    a.key("v", mods=["ctrl"])
    a.wait(lambda s: s["dialog"] == "conflict", "conflict question")
    a.shot("conflict")
    time.sleep(0.45)  # A new conflict ignores input for a moment.
    a.type("a")
    a.type("k")
    a.wait(lambda s: s["jobs"] == 0 and s["count"] == 5, "kept both for all")
    assert (fs / "dst/b (copy).txt").read_text() == "BBB"
    # Replace overwrites only when asked.
    (fs / "src/a.txt").write_text("NEW")
    a.key("v", mods=["ctrl"])
    a.wait(lambda s: s["dialog"] == "conflict")
    time.sleep(0.45)
    a.key("Return")  # Enter means Skip.
    time.sleep(0.1)
    a.wait(lambda s: s["dialog"] == "conflict", "second file asks too")
    time.sleep(0.45)
    a.type("s")
    a.wait(lambda s: s["jobs"] == 0)
    assert (fs / "dst/a.txt").read_text() == "AAA", "skip must not overwrite"
    a.key("v", mods=["ctrl"])
    a.wait(lambda s: s["dialog"] == "conflict")
    time.sleep(0.45)
    a.type("a")
    a.key("Left")
    a.key("Return")
    a.wait(lambda s: s["jobs"] == 0)
    assert (fs / "dst/a.txt").read_text() == "NEW"
    # Replace put the old one in the Trash, and undo and redo swap them back and forth.
    trash = SCRATCH / "client/data/Trash/files"
    assert sorted(p.read_text() for p in trash.iterdir()) == ["AAA", "BBB"], "the replaced files are in the Trash"
    a.key("z", mods=["ctrl"])
    a.wait(lambda s: s["jobs"] == 0 and s["redo"] == 1, "undone")
    assert (fs / "dst/a.txt").read_text() == "AAA" and (fs / "dst/b.txt").read_text() == "BBB"
    assert sorted(p.read_text() for p in trash.iterdir()) == ["BBB", "NEW"], "the copies went to the Trash"
    a.key("z", mods=["ctrl", "shift"])
    a.wait(lambda s: s["jobs"] == 0 and s["redo"] == 0, "redone")
    assert (fs / "dst/a.txt").read_text() == "NEW"
    a.close()


@check
def cut_paste_moves_and_undo_brings_it_back(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "AAA", "src/other": "", "dst/x": ""})
    a = App(h, fs / "src")
    a.wait(lambda s: s["count"] == 2)
    a.type("a")
    a.wait(lambda s: s["selected"] == ["a.txt"])
    a.key("x", mods=["ctrl"])
    time.sleep(0.1)
    assert (fs / "src/a.txt").exists(), "a cut does nothing until the paste"
    # The cut file's name is quieter and its icon has scissors on it.
    a.shot("cut")
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "dst"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "dst"))
    a.key("v", mods=["ctrl"])
    a.wait(lambda s: s["selected"] == ["a.txt"] and s["jobs"] == 0, "moved")
    assert not (fs / "src/a.txt").exists() and (fs / "dst/a.txt").read_text() == "AAA"
    a.key("z", mods=["ctrl"])
    a.wait(lambda s: s["count"] == 1 and s["jobs"] == 0, "undone")
    assert (fs / "src/a.txt").read_text() == "AAA" and not (fs / "dst/a.txt").exists()
    a.close()


@check
def clipboard_works_with_other_programs(h):
    fs = fresh_fs()
    tree(fs, {"my file.txt": "hello", "dst/k": "", "outside/from-elsewhere.txt": "other"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 3)
    a.type("my")
    a.wait(lambda s: s["selected"] == ["my file.txt"])
    a.key("c", mods=["ctrl"])
    time.sleep(0.2)
    types = wl_tool(a, ["wl-paste", "-l"]).stdout.decode()
    assert "x-special/gnome-copied-files" in types and "text/uri-list" in types, types
    got = wl_tool(a, ["wl-paste", "-n", "-t", "x-special/gnome-copied-files"]).stdout.decode()
    assert got == f"copy\nfile://{fs}/my%20file.txt", got
    # And from another program, as Nautilus would put it there, this time a cut.
    payload = f"cut\nfile://{fs}/outside/from-elsewhere.txt"
    p = subprocess.Popen(["wl-copy", "-t", "x-special/gnome-copied-files", "--", payload], env=a.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    p.wait(5)
    time.sleep(0.2)
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "dst"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "dst"))
    a.key("v", mods=["ctrl"])
    a.wait(lambda s: "from-elsewhere.txt" in s["names"] and s["jobs"] == 0, "pasted from another program")
    assert not (fs / "outside/from-elsewhere.txt").exists(), "a cut from elsewhere moves"
    # Plain text on the clipboard isn't files.
    subprocess.Popen(["wl-copy", "--", "just words"], env=a.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).wait(5)
    time.sleep(0.2)
    a.key("v", mods=["ctrl"])
    s = a.wait(lambda s: s["notices"], "says so")
    assert "no files" in s["notices"][0]
    a.close()


@check
def rename_new_folder_and_bad_names(h):
    fs = fresh_fs()
    tree(fs, {"report.pdf": "x", "taken.pdf": "y"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2)
    a.type("rep")
    a.wait(lambda s: s["selected"] == ["report.pdf"])
    a.key("F2")
    a.wait(lambda s: s["edit"] == "rename:report.pdf")
    a.shot("rename")
    a.type("summary")
    a.wait(lambda s: s["edit"] == "rename:summary.pdf", "typing replaces the stem only")
    a.key("Return")
    a.wait(lambda s: s["selected"] == ["summary.pdf"] and s["jobs"] == 0, "renamed and selected")
    assert (fs / "summary.pdf").read_text() == "x" and not (fs / "report.pdf").exists()
    a.key("z", mods=["ctrl"])
    a.wait(lambda s: s["selected"] == ["report.pdf"], "undo rename")
    assert (fs / "report.pdf").exists()
    # Escape cancels.
    a.key("F2")
    a.wait(lambda s: s["edit"].startswith("rename:"))
    a.type("zzz")
    a.key("Escape")
    a.wait(lambda s: s["edit"] == "none")
    assert (fs / "report.pdf").exists() and not (fs / "zzz.pdf").exists()
    # A name that's taken keeps the field open, with the name as typed and why under it, and
    # overwrites nothing.
    a.key("F2")
    a.wait(lambda s: s["edit"].startswith("rename:"))
    a.key("a", mods=["ctrl"])
    a.type("taken.pdf")
    a.key("Return")
    s = a.wait(lambda s: s["name_error"] == "“taken.pdf” is already in this folder", "taken name refused under the field")
    assert s["edit"] == "rename:taken.pdf" and s["notices"] == [], s
    a.shot("rename-taken")
    assert (fs / "taken.pdf").read_text() == "y" and (fs / "report.pdf").read_text() == "x", s
    # Fixed, it goes as it's typed, and Enter renames.
    a.type("2")
    a.wait(lambda s: s["edit"] == "rename:taken.pdf2" and s["name_error"] is None, "the error gone once the name will do")
    a.key("Escape")
    a.wait(lambda s: s["edit"] == "none")
    a.key("Escape")
    a.wait(lambda s: s["selected"] == [])
    # A name with a slash is refused, under the field, which keeps it.
    a.key("n", mods=["ctrl", "shift"])
    a.wait(lambda s: s["edit"] == "newfolder:New Folder", "new folder field")
    a.shot("new-folder")
    a.type("a/b")
    a.key("Return")
    s = a.wait(lambda s: s["name_error"] == "A name can't contain “/”", "bad name refused")
    assert s["edit"] == "newfolder:a/b" and s["notices"] == [], s
    a.shot("new-folder-slash")
    assert not (fs / "a").exists()
    # The field has a row of its own, so the first file is on the next row, under the error's
    # box only by its name: a click on its date, which still shows, lands on it. That drops
    # the name, and the notice says so.
    a.click(1150, row_y(1))
    s = a.wait(lambda s: s["edit"] == "none" and s["notices"], "dropped by a click away")
    assert s["notices"] == ["A name can't contain “/”, so no folder was made"], s
    s = a.wait(lambda s: s["selected"] == ["report.pdf"] and s["scroll"] == 0, "the first file, clicked, and the room gone")
    a.key("Escape")
    a.wait(lambda s: s["selected"] == [])
    if a.state()["notices"]:
        a.key("Escape")
    a.wait(lambda s: s["notices"] == [])
    a.key("n", mods=["ctrl", "shift"])
    a.wait(lambda s: s["edit"].startswith("newfolder:"))
    a.type("Made Here")
    a.key("Return")
    a.wait(lambda s: s["selected"] == ["Made Here"] and s["jobs"] == 0, "folder made and selected")
    assert (fs / "Made Here").is_dir()
    a.close()


@check
def a_refused_name_fits_on_the_last_row_at_twice_the_scale(h):
    fs = fresh_fs()
    tree(fs, {f"file {i:02}.txt": "" for i in range(40)})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 40)
    a.sway("output HEADLESS-1 scale 2")
    time.sleep(0.3)
    # The last row, at the foot of the list: the error goes above the field.
    a.key("End")
    a.wait(lambda s: s["cursor"] == 39 and s["cursor_shown"])
    a.key("F2")
    a.wait(lambda s: s["edit"] == "rename:file 39.txt")
    a.key("a", mods=["ctrl"])
    a.type("file 00.txt")
    a.key("Return")
    a.wait(lambda s: s["name_error"] == "“file 00.txt” is already in this folder")
    time.sleep(0.3)
    a.shot("rename-taken-last-row-2x")
    a.key("Escape")
    # The first row: under it.
    a.key("Home")
    a.wait(lambda s: s["cursor"] == 0 and s["scroll"] == 0)
    a.key("F2")
    a.key("a", mods=["ctrl"])
    a.type("x/")
    a.key("Return")
    a.wait(lambda s: s["name_error"] == "A name can't contain “/”")
    time.sleep(0.3)
    a.shot("rename-slash-first-row-2x")
    a.key("Escape")
    a.sway("output HEADLESS-1 scale 1")
    time.sleep(0.2)
    assert a.alive()
    a.close()


@check
def renaming_several_files_at_once(h):
    fs = fresh_fs()
    tree(fs, {"IMG_1.jpg": "1", "IMG_2.jpg": "2", "IMG_3.jpg": "3", "notes.txt": "n"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 4)
    a.key("a", mods=["ctrl"])
    a.wait(lambda s: len(s["selected"]) == 4)
    a.key("F2")
    a.wait(lambda s: s["dialog"] == "rename-many-blocked", "F2 on several opens the dialog, with nothing to do yet")
    a.type("IMG_")
    a.key("Tab")
    a.type("Trip ")
    a.wait(lambda s: s["dialog"] == "rename-many")
    a.shot("rename-many")
    a.key("Return")
    a.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0 and s["selected"] == ["Trip 1.jpg", "Trip 2.jpg", "Trip 3.jpg"], "renamed and selected")
    assert sorted(p.name for p in fs.iterdir()) == ["Trip 1.jpg", "Trip 2.jpg", "Trip 3.jpg", "notes.txt"]
    a.key("z", mods=["ctrl"])
    a.wait(lambda s: s["jobs"] == 0 and s["undo"] == 0, "one undo")
    assert sorted(p.name for p in fs.iterdir()) == ["IMG_1.jpg", "IMG_2.jpg", "IMG_3.jpg", "notes.txt"]
    # Every name the same: refused, and the dialog says which clash.
    a.key("a", mods=["ctrl"])
    a.key("F2")
    a.wait(lambda s: s["dialog"].startswith("rename-many"))
    a.key("Tab")
    a.type("same")
    a.wait(lambda s: s["dialog"] == "rename-many-blocked")
    a.shot("rename-many-clash")
    a.key("Return")
    a.key("Escape")
    a.wait(lambda s: s["dialog"] == "")
    assert sorted(p.name for p in fs.iterdir()) == ["IMG_1.jpg", "IMG_2.jpg", "IMG_3.jpg", "notes.txt"]
    # {n} counts in the list's order. Sorted by name backwards, IMG_3 becomes IMG_1 and IMG_1
    # becomes IMG_3: they swap names.
    a.key("1", mods=["ctrl"])
    a.wait(lambda s: s["desc"] and s["names"][0] == "notes.txt")
    a.key("Escape")
    a.key("Home")
    a.key("Down")
    a.wait(lambda s: s["selected"] == ["IMG_3.jpg"])
    a.key("Down", mods=["shift"])
    a.key("Down", mods=["shift"])
    a.wait(lambda s: s["selected"] == ["IMG_3.jpg", "IMG_2.jpg", "IMG_1.jpg"])
    a.key("F2")
    a.wait(lambda s: s["dialog"].startswith("rename-many"))
    a.key("Tab")
    a.type("IMG_{n}")
    a.wait(lambda s: s["dialog"] == "rename-many")
    a.shot("rename-many-swap")
    a.key("Return")
    a.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0 and s["undo"] == 1, "swapped")
    assert [(fs / f"IMG_{i}.jpg").read_text() for i in (1, 2, 3)] == ["3", "2", "1"]
    assert not [p.name for p in fs.iterdir() if p.name.startswith(".gannet")]
    a.key("z", mods=["ctrl"])
    a.wait(lambda s: s["jobs"] == 0 and s["undo"] == 0, "swap undone")
    assert [(fs / f"IMG_{i}.jpg").read_text() for i in (1, 2, 3)] == ["1", "2", "3"]
    a.close()


@check
def trash_undo_and_delete_for_good(h):
    fs = fresh_fs()
    tree(fs, {"doomed.txt": "bye", "gone-for-good.txt": "x", "stay.txt": "s"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 3)
    trash = SCRATCH / "client/data/Trash"
    shutil.rmtree(trash, ignore_errors=True)
    a.type("doomed")
    a.wait(lambda s: s["selected"] == ["doomed.txt"])
    a.key("Delete")
    a.wait(lambda s: s["count"] == 2 and s["jobs"] == 0, "trashed")
    assert not (fs / "doomed.txt").exists()
    assert (trash / "files/doomed.txt").read_text() == "bye"
    info = (trash / "info/doomed.txt.trashinfo").read_text().splitlines()
    assert info[0] == "[Trash Info]" and info[1] == f"Path={fs}/doomed.txt" and info[2].startswith("DeletionDate="), info
    a.key("z", mods=["ctrl"])
    a.wait(lambda s: s["count"] == 3 and s["selected"] == ["doomed.txt"], "restored by undo")
    assert (fs / "doomed.txt").read_text() == "bye" and not (trash / "files/doomed.txt").exists()
    # Delete for good asks first, and Enter on the default does nothing.
    time.sleep(1.0)
    a.type("gone")
    a.wait(lambda s: s["selected"] == ["gone-for-good.txt"])
    a.key("Delete", mods=["shift"])
    a.wait(lambda s: s["dialog"] == "delete", "asks")
    a.shot("confirm-delete")
    a.key("Return")
    a.wait(lambda s: s["dialog"] == "", "enter takes the safe default")
    assert (fs / "gone-for-good.txt").exists()
    a.key("Delete", mods=["shift"])
    a.wait(lambda s: s["dialog"] == "delete")
    a.type("d")
    a.wait(lambda s: s["count"] == 2 and s["jobs"] == 0, "deleted")
    assert not (fs / "gone-for-good.txt").exists() and not (trash / "files/gone-for-good.txt").exists()
    a.close()


@check
def a_long_name_in_a_dialogs_title_takes_two_lines(h):
    """Delete for good with a file name too long for one line of its title: the title takes two,
    starting with the start of the question and ending with the end of the name and the question,
    and the dialog is one line taller, centred where it was, with its buttons still inside it. A
    short name keeps one line. At 1x and 2x; the screenshots show it."""
    fs = fresh_fs()
    long = "holiday-photos-from-the-coast-" * 3 + "the-end.txt"
    tree(fs, {"notes.txt": "n", long: "x"})
    for scale in (1, 2):
        a = App(h, fs)
        try:
            if scale == 2:
                a.sway("output * scale 2")
            a.wait(lambda s: s["count"] == 2 and s["targets"]["row_h"] == scale * ROW, "listed")
            boxes = {}
            # The long name sorts first.
            for name, key in (("notes.txt", "End"), (long, "Home")):
                a.key(key)
                a.wait(lambda s: s["selected"] == [name])
                a.key("Delete", mods=["shift"])
                s = a.wait(lambda s: s["dialog"] == "delete" and s["targets"]["dialog"], "asks")
                d = s["targets"]["dialog"]
                boxes[name] = d
                a.shot(f"long-title-{'long' if name == long else 'short'}-{scale}x")
                x, y, w, hh = d["rect"]
                assert all(by + bh <= y + hh for _, by, _, bh in d["buttons"]), f"{scale}x: buttons {d['buttons']} outside {d['rect']}"
                a.key("Escape")
                a.wait(lambda s: s["dialog"] == "")
            short, longer = boxes["notes.txt"], boxes[long]
            assert short["title"] == ["Delete “notes.txt” for good?"], short
            question = f"Delete “{long}” for good?"
            first, second = longer["title"]
            assert question in (first + second, f"{first} {second}"), longer
            # One line taller, centred where it was.
            sx, sy, sw, sh = short["rect"]
            lx, ly, lw, lh = longer["rect"]
            assert (lw, lh - sh) == (sw, scale * 26), f"{scale}x: {short['rect']} then {longer['rect']}"
            assert abs((ly + lh / 2) - (sy + sh / 2)) <= 1, f"{scale}x: {short['rect']} then {longer['rect']}"
            assert (fs / long).exists() and (fs / "notes.txt").exists()
        finally:
            if scale == 2:
                a.sway("output * scale 1")
            a.close()


@check
def delete_twice_trashes_two_files(h):
    # After a delete the file that takes its place is selected, so Delete works again.
    fs = fresh_fs()
    tree(fs, {"a.txt": "a", "b.txt": "b", "c.txt": "c", "d.txt": "d"})
    trash = SCRATCH / "client/data/Trash"
    shutil.rmtree(trash, ignore_errors=True)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 4)
    a.type("b")
    a.wait(lambda s: s["selected"] == ["b.txt"])
    a.key("Delete")
    a.wait(lambda s: s["count"] == 3 and s["jobs"] == 0 and s["selected"] == ["c.txt"], "the next file selected")
    a.shot("delete-selects-next")
    a.key("Delete")
    a.wait(lambda s: s["count"] == 2 and s["jobs"] == 0 and s["selected"] == ["d.txt"], "Delete again trashed it")
    assert sorted(p.name for p in (trash / "files").iterdir()) == ["b.txt", "c.txt"]
    # The last file gone, the new last one is selected.
    a.key("Delete")
    a.wait(lambda s: s["count"] == 1 and s["jobs"] == 0 and s["selected"] == ["a.txt"], "the new last file selected")
    a.shot("delete-last-selects-new-last")
    assert sorted(p.name for p in (trash / "files").iterdir()) == ["b.txt", "c.txt", "d.txt"]
    a.close()


@check
def trash_on_another_disk_and_a_real_cross_disk_move(h):
    fs = fresh_fs()
    disk = SCRATCH / "otherdisk"
    disk.mkdir(exist_ok=True)
    tree(fs, {"here/file.txt": "move me", "here/d/inner": "inside"})
    # bubblewrap gives the app a real second filesystem at this path. The test can't see
    # it from outside, so the app itself makes and checks everything there.
    a = AppWithDisk(h, fs / "here", disk)
    a.wait(lambda s: s["count"] == 2)
    a.key("a", mods=["ctrl"])
    a.key("x", mods=["ctrl"])
    time.sleep(0.1)
    a.key("l", mods=["ctrl"])
    a.type(str(disk))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(disk))
    a.key("v", mods=["ctrl"])
    s = a.wait(lambda s: sorted(s["names"]) == ["d", "file.txt"] and s["jobs"] == 0, "moved across disks")
    assert s["notices"] == [], s["notices"]
    assert not (fs / "here/file.txt").exists() and not (fs / "here/d").exists(), "sources removed after copying"
    # Trash on that disk uses its own .Trash folder, not the home one.
    a.type("file")
    a.wait(lambda s: s["selected"] == ["file.txt"])
    a.key("Delete")
    a.wait(lambda s: s["count"] == 1 and s["jobs"] == 0, "trashed on the other disk")
    a.key("h", mods=["ctrl"])
    s = a.wait(lambda s: any(n.startswith(".Trash-") for n in s["names"]), "per-disk Trash folder")
    assert not (SCRATCH / "client/data/Trash/files/file.txt").exists()
    a.close()


@check
def the_trash_view_restores_and_empties_across_disks(h):
    fs = fresh_fs()
    disk = SCRATCH / "otherdisk"
    disk.mkdir(exist_ok=True)
    tree(fs, {"home/a.txt": "a", "home/b.txt": "b", "home/c.txt": "c"})
    trash = SCRATCH / "client/data/Trash"
    shutil.rmtree(trash, ignore_errors=True)
    a = AppWithDisk(h, fs / "home", disk)
    a.wait(lambda s: s["count"] == 3)

    def go(path):
        a.key("l", mods=["ctrl"])
        a.type(str(path))
        a.key("Return")
        a.wait(lambda s: s["dir"] == str(path) and not s["loading"], f"at {path}")

    def pick(name):
        time.sleep(1.0)  # Let type-ahead forget the last name.
        a.type(name)
        a.wait(lambda s: s["selected"] == [name], f"{name} selected")

    def menu_pick(downs):
        a.key("F10")
        a.wait(lambda s: s["menu"], "menu open")
        for _ in range(downs):
            a.key("Down")
        a.key("Return")

    for n in ["a.txt", "b.txt"]:
        pick(n)
        a.key("Delete")
        a.wait(lambda s, n=n: n not in s["names"] and s["jobs"] == 0, f"{n} trashed")
    # c.txt goes to the other disk's own Trash. The app makes everything there itself.
    pick("c.txt")
    a.key("x", mods=["ctrl"])
    time.sleep(0.1)
    go(disk)
    a.key("v", mods=["ctrl"])
    a.wait(lambda s: s["names"] == ["c.txt"] and s["jobs"] == 0, "moved to the other disk")
    pick("c.txt")
    a.key("Delete")
    a.wait(lambda s: s["names"] == [] and s["jobs"] == 0, "trashed on the other disk")

    go(trash / "files")
    s = a.wait(lambda s: sorted(s["names"]) == ["a.txt", "b.txt", "c.txt"], "every Trash folder in one list")
    a.shot("trash-view")
    pick("a.txt")
    a.key("F10")
    a.wait(lambda s: s["menu"])
    a.shot("trash-menu")
    a.key("Escape")
    # The menu opens on Open, then Preview, Copy, and Restore.
    menu_pick(3)
    a.wait(lambda s: sorted(s["names"]) == ["b.txt", "c.txt"] and s["jobs"] == 0, "a.txt restored")
    assert (fs / "home/a.txt").read_text() == "a"
    assert not (trash / "files/a.txt").exists() and not (trash / "info/a.txt.trashinfo").exists()
    pick("c.txt")
    menu_pick(3)
    s = a.wait(lambda s: s["names"] == ["b.txt"] and s["jobs"] == 0, "c.txt restored to its disk")
    assert s["notices"] == [], s["notices"]
    # With nothing selected, Empty Trash is first, and asks first.
    pick("b.txt")
    a.key("Escape")
    a.wait(lambda s: s["selected"] == [], "nothing selected")
    menu_pick(0)
    a.wait(lambda s: s["dialog"] == "empty", "asks before emptying")
    a.shot("confirm-empty")
    a.key("Return")
    a.wait(lambda s: s["dialog"] == "", "enter takes the safe default")
    assert (trash / "files/b.txt").exists()
    # The Trash's strip, under the toolbar, has Empty Trash at its right. It asks the same.
    a.click(1220, 66)
    a.wait(lambda s: s["dialog"] == "empty", "the button asks too")
    a.type("e")
    a.wait(lambda s: s["names"] == [] and s["jobs"] == 0, "emptied")
    a.shot("trash-emptied")
    assert list((trash / "files").iterdir()) == [] and list((trash / "info").iterdir()) == []
    go(disk)
    a.wait(lambda s: s["names"] == ["c.txt"], "c.txt is back on its disk")
    a.close()


class PrivateBus:
    """A D-Bus session bus of our own, so nothing reaches the real one. Services in
    `services` are started by the bus itself, as on a desktop, with `env`."""

    def __init__(self, services=None, env=None, name="bus"):
        conf = SCRATCH / f"{name}.conf"
        sock = SCRATCH / f"{name}.sock"
        sdir = SCRATCH / f"{name}-services"
        shutil.rmtree(sdir, ignore_errors=True)
        sdir.mkdir()
        for name, text in (services or {}).items():
            (sdir / name).write_text(text)
        if sock.exists():
            sock.unlink()
        conf.write_text(f"""<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>unix:path={sock}</listen><auth>EXTERNAL</auth>
<servicedir>{sdir}</servicedir>
<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy>
</busconfig>
""")
        self.proc = subprocess.Popen(["dbus-daemon", "--nofork", "--print-address=1", f"--config-file={conf}"], stdout=subprocess.PIPE, stderr=open(SCRATCH / "stderr.log", "a"), env=env)
        self.address = self.proc.stdout.readline().decode().strip()
        assert self.address, "dbus-daemon printed no address"

    def call(self, *args):
        return subprocess.run(["busctl", f"--address={self.address}", *args], capture_output=True, text=True, timeout=20)

    def stop(self):
        self.proc.kill()
        self.proc.wait()


STANDIN = ROOT / "target/bench/release/examples/udisks-standin"


class StandIn:
    """The stand-in udisks2, on a private bus, with drives that "mount" onto folders in `root`."""

    def __init__(self, root):
        assert STANDIN.exists(), "run: CARGO_TARGET_DIR=target/bench cargo build --release -p gannet-core --example udisks-standin"
        self.bus = PrivateBus()
        self.root = root
        root.mkdir(parents=True, exist_ok=True)
        self.proc = subprocess.Popen([str(STANDIN), self.bus.address, str(root)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(SCRATCH / "stderr.log", "a"), text=True)
        assert self.proc.stdout.readline().strip() == "ok", "the stand-in didn't start"

    def say(self, *lines):
        for line in lines:
            self.proc.stdin.write(line + "\n")
            self.proc.stdin.flush()
            answer = self.proc.stdout.readline().strip()
            assert answer == "ok", f"{line}: {answer}"

    @property
    def env(self):
        """The app's environment for it: its bus, and its own /sys for what's built on its drives."""
        return {"DBUS_SYSTEM_BUS_ADDRESS": self.bus.address, "GANNET_SYSFS": str(self.root / ".sys")}

    def asked(self):
        """The formatting calls the stand-in was asked to make, oldest first."""
        self.proc.stdin.write("asked\n")
        self.proc.stdin.flush()
        out = []
        while (line := self.proc.stdout.readline().strip()) != "ok":
            assert line.startswith("asked "), line
            out.append(line[len("asked "):])
        return out

    def stop(self):
        self.proc.kill()
        self.proc.wait()
        self.bus.stop()


def place_index(s, label):
    """Where a place is in the sidebar, by its label (before any `|` flags)."""
    names = [p.split("|")[0] for p in s["places"]]
    return names.index(label)


SIDEBAR_HEADING, SIDEBAR_GAP = 24, 10


def place_y(s, label):
    """The middle of a place's row, below the headings of its section and those before it, in
    the sidebar as it's scrolled."""
    i = place_index(s, label)
    headings = sum(1 for h in s["headings"] if h <= i)
    return BAR + 8 + 30 * i + headings * SIDEBAR_HEADING + max(headings - 1, 0) * SIDEBAR_GAP + 15 - int(s["side_scroll"])


def click_place(a, s, label, eject=False):
    y = place_y(s, label)
    a.click(SIDE - 20 if eject else 60, y)


def place_flags(s, label):
    for p in s["places"]:
        name, *flags = p.split("|")
        if name == label:
            return set(flags)
    return None


@check
def drives_mount_unlock_and_eject_from_the_sidebar(h):
    fs = fresh_fs()
    media = SCRATCH / "media"
    shutil.rmtree(media, ignore_errors=True)
    tree(media, {"PHOTOS/beach.png": png_bytes(10, 10), "SECRETS/diary.txt": "dear diary", "CARD/pic.png": png_bytes(20, 20)})
    disks = StandIn(media)
    try:
        disks.say("drive Stick Kingston-1234", "fs sdb1 Stick PHOTOS", "luks sdb2 Stick hunter2 SECRETS")
        a = App(h, fs, extra_env={**disks.env})
        s = a.wait(lambda s: place_flags(s, "PHOTOS") == {"eject"} and place_flags(s, "8.0 GB Volume") == {"locked", "eject"}, "both volumes, not mounted yet")
        a.shot("drives-sidebar")
        # A click mounts it and opens it.
        click_place(a, s, "PHOTOS")
        s = a.wait(lambda s: s["dir"] == str(media / "PHOTOS") and s["names"] == ["beach.png"], "the drive's files", timeout=10)
        # udisks2's news of the mount comes a moment after its answer.
        s = a.wait(lambda s: place_flags(s, "PHOTOS") == {"mounted", "eject"}, "shown as mounted")
        # The locked one asks for its passphrase, and says when it's wrong.
        click_place(a, s, "8.0 GB Volume")
        a.wait(lambda s: s["dialog"] == "unlock", "asked for the passphrase")
        a.type("nope")
        a.key("Return")
        a.wait(lambda s: s["dialog"] == "unlock-again", "told it's wrong", timeout=10)
        a.shot("drives-wrong-passphrase")
        a.type("hunter2")
        a.key("Return")
        s = a.wait(lambda s: s["dialog"] == "" and s["dir"] == str(media / "SECRETS"), "unlocked and opened", timeout=10)
        assert s["names"] == ["diary.txt"], s
        s = a.wait(lambda s: place_flags(s, "SECRETS") == {"mounted", "eject"} and place_flags(s, "8.0 GB Volume") is None, "shown as what's inside now")
        # Busy files keep it in, and say so.
        disks.say("busy sdb1")
        click_place(a, s, "PHOTOS", eject=True)
        s = a.wait(lambda s: any("files on it are in use" in n for n in s["notices"]), "says it's busy", timeout=10)
        assert place_flags(s, "PHOTOS") == {"mounted", "eject"}, "still there"
        disks.say("idle sdb1")
        # Eject: everything on it is unmounted and locked, it's powered off, and the window
        # goes home from the drive it was on.
        click_place(a, s, "PHOTOS", eject=True)
        s = a.wait(lambda s: not any(p.split("|")[0] in ("PHOTOS", "SECRETS") for p in s["places"]), "gone from the sidebar", timeout=10)
        a.wait(lambda s: not s["dir"].startswith(str(media)), "the window left the drive")
        # Drives come and go while the window's open.
        disks.say("drive Card SD-1", "fs mmc1 Card CARD")
        a.wait(lambda s: place_flags(s, "CARD") == {"eject"}, "a card put in")
        disks.say("mount mmc1")
        s = a.wait(lambda s: place_flags(s, "CARD") == {"mounted", "eject"}, "mounted by something else")
        # Opened, its picture previewed and the window gone home: the kernel won't unmount a
        # folder that's open, and none of those may keep one open on it.
        click_place(a, s, "CARD")
        s = a.wait(lambda s: s["dir"] == str(media / "CARD") and s["names"] == ["pic.png"], "the card's files", timeout=10)
        go_to(a, "pic.png")
        a.key("space")
        s = a.wait(lambda s: preview_of(s).get("state") == "image", "its picture previewed")
        click_place(a, s, "Home")
        s = a.wait(lambda s: not s["dir"].startswith(str(media)), "gone home")
        # The preview can cover the eject button, so it's ejected from the drive's menu.
        a.click(60, place_y(s, "CARD"), 0x111)
        menu_choose(a, "Eject")
        s = a.wait(lambda s: place_flags(s, "CARD") is None, "ejected", timeout=10)
        assert not any("CARD" in n for n in s["notices"]), s["notices"]
        assert s["previewing"] is None, "the preview of its picture closed"
        assert a.alive()
        a.close()
    finally:
        disks.stop()


def shots_in_the_smallest_window(a, name):
    """Screenshots of what's showing in the smallest window Gannet allows, 480 x 320, at 1x and
    at twice the scale, then the output back as it was."""
    for mode, scale in (("480x320", 1), ("960x640", 2)):
        a.sway(f"output * mode {mode}")
        a.sway(f"output * scale {scale}")
        time.sleep(0.6)
        a.shot(f"{name}-min-window-{scale}x")
    a.sway("output * scale 1")
    a.sway("output * mode 1280x800")
    time.sleep(0.6)


def open_format_dialog(a, label):
    """Opens the Format dialog from a drive's menu in the sidebar."""
    s = a.state()
    a.click(60, place_y(s, label), 0x111)
    # It's always last, and Unmount above it can be unavailable, which Down skips.
    items = a.wait(lambda s: s["menu"], "the menu")["menu_items"]
    assert items[-1] == "Format…", items
    a.key("Up", "Return")
    return a.wait(lambda s: s["dialog"] == "format", "the Format dialog", timeout=10)


def format_focus(a, focus):
    return a.wait(lambda s: s["format"] and s["format"]["focus"] == focus, f"{focus} has the keyboard")


@check
def a_removable_drive_is_formatted_from_the_sidebar(h):
    """Only through the stand-in udisks2, which formats nothing: it writes down what it was
    asked and changes its own pretend drives."""
    fs = fresh_fs()
    media = SCRATCH / "media"
    shutil.rmtree(media, ignore_errors=True)
    tree(media, {"ARCH_202512/arch/boot.img": "x" * 5000})
    disks = StandIn(media)
    gtk = SCRATCH / "client/config/gtk-4.0"
    shutil.rmtree(SCRATCH / "client/home/.local/state/aliasos", ignore_errors=True)
    try:
        disks.say("drive Stick SanDisk-1234", "model Stick SanDisk Ultra", "fs sdb1 Stick ARCH_202512", "fs sdb2 Stick ARCHISO_EF1")
        # Drives never offered: one that isn't removable, one holding /boot, and one with a
        # partition udisks2 marks as the system's.
        disks.say("internal Disk WD-1", "fs sdc1 Disk DATA")
        disks.say("drive Card SD-1", "fs mmc1 Card CARDBOOT", "fs mmc2 Card CARDDATA", "at mmc1 /boot")
        disks.say("drive Sys SYS-1", "fs sys1 Sys SYSDATA", "fs sys2 Sys HIDDEN", "system sys2")
        # And the stick a live system is running from.
        disks.say("drive Live LIVE-1", "fs live1 Live LIVEDATA", "fs live2 Live LIVEBOOT", "at live2 /run/archiso/bootmnt")
        # And one a device-mapper device is built on, as Ventoy's is.
        disks.say("drive Vent VENT-1", "fs vent1 Vent VENTOY", "holder vent1 dm-0")
        env = {**disks.env}
        a = App(h, fs, extra_env=env)
        s = a.wait(lambda s: all(place_flags(s, l) is not None for l in ("ARCH_202512", "ARCHISO_EF1", "DATA", "CARDDATA", "SYSDATA", "LIVEDATA", "VENTOY")), "the drives")
        assert s["base"] == 0xfafafa, "light"
        for label in ("DATA", "CARDDATA", "SYSDATA", "LIVEDATA", "VENTOY"):
            a.click(60, place_y(s, label), 0x111)
            items = a.wait(lambda s: s["menu"], f"{label}'s menu")["menu_items"]
            assert "Format…" not in items, f"{label}: {items}"
            a.key("Escape")
            a.wait(lambda s: not s["menu"], "closed")
        # Opened, so the warning can say how much is stored on it.
        click_place(a, s, "ARCH_202512")
        a.wait(lambda s: s["dir"] == str(media / "ARCH_202512") and s["names"] == ["arch"], "the stick's files", timeout=10)
        a.wait(lambda s: place_flags(s, "ARCH_202512") == {"mounted", "eject"}, "shown as mounted")

        # The warning names the drive and lists what's on it, and the keyboard starts on Cancel.
        s = open_format_dialog(a, "ARCH_202512")
        f = s["format"]
        assert f["title"] == "Format “SanDisk Ultra, 16.0 GB”?", f
        assert re.fullmatch(r"Everything on this drive will be erased: “ARCH_202512” \([0-9.]+ [kMGT]?B of files\) and “ARCHISO_EF1” \(8\.0 GB\)\. This can't be undone\.", f["warning"]), f["warning"]
        assert (f["focus"], f["kind"], f["name"], f["ready"]) == ("Button(1)", "exFAT", "", True), f
        assert f["line"] == "Up to 11 characters. Emoji count as 2.", f
        assert [k[0] for k in f["kinds"]] == ["exFAT", "FAT32", "ext4"] and all(k[1] for k in f["kinds"]), f["kinds"]
        a.shot("format-dialog-light")
        shots_in_the_smallest_window(a, "format-dialog")
        format_focus(a, "Button(1)")
        # Enter on Cancel cancels.
        a.key("Return")
        a.wait(lambda s: s["dialog"] == "", "cancelled")

        # Enter never confirms: not from the name, the formats, or Erase and Format itself.
        open_format_dialog(a, "ARCH_202512")
        a.key("Tab")
        format_focus(a, "Name")
        a.type("Holiday")
        a.wait(lambda s: s["format"]["name"] == "Holiday", "named")
        for focus in ("Name", "Kind", "Button(0)"):
            format_focus(a, focus)
            a.key("Return")
            a.key("KP_Enter")
            time.sleep(0.3)
            assert a.state()["dialog"] == "format", f"Enter on {focus} closed it"
            if focus == "Kind":
                a.shot("format-kinds-focused-light")
            a.key("Tab")
        format_focus(a, "Button(1)")
        a.key("ISO_Left_Tab", mods=["shift"])
        format_focus(a, "Button(0)")
        a.shot("format-erase-focused-light")
        assert disks.asked() == [], "nothing was asked of udisks2"

        # The name is checked against each format's limits, under the field.
        a.key("ISO_Left_Tab", mods=["shift"])
        format_focus(a, "Kind")
        a.key("Down")
        a.wait(lambda s: s["format"]["kind"] == "FAT32", "FAT32")
        a.key("ISO_Left_Tab", mods=["shift"])
        format_focus(a, "Name")
        a.type(" photos")
        s = a.wait(lambda s: s["format"]["name"] == "Holiday photos" and s["format"]["error"], "too long for FAT32")
        assert s["format"]["line"] == "11 characters at most. This has 14." and not s["format"]["ready"], s["format"]
        a.shot("format-name-error-light")
        # Erase and Format pressed with a name that can't be used goes back to the name.
        a.key("Tab", "Tab")
        format_focus(a, "Button(0)")
        a.key("space")
        format_focus(a, "Name")
        assert a.state()["dialog"] == "format" and disks.asked() == []
        a.key("Down")
        a.key("Up")
        a.key("Tab")
        format_focus(a, "Kind")
        a.key("Down")
        s = a.wait(lambda s: s["format"]["kind"] == "ext4" and not s["format"]["error"], "fits ext4")
        assert s["format"]["line"].startswith("Up to 16 bytes"), s["format"]
        a.key("Down")
        s = a.wait(lambda s: s["format"]["kind"] == "exFAT" and s["format"]["error"], "too long for exFAT, round past ext4")
        assert s["format"]["line"] == "11 characters at most. This has 14.", s["format"]
        a.key("ISO_Left_Tab", mods=["shift"])
        format_focus(a, "Name")
        a.type(" 2026")
        s = a.wait(lambda s: s["format"]["name"] == "Holiday photos 2026" and s["format"]["error"], "too long for exFAT")
        assert s["format"]["line"] == "11 characters at most. This has 19.", s["format"]
        a.key("a", mods=["ctrl"])
        a.type("Holiday")

        # exFAT: erased on purpose, with Space on Erase and Format. The window lets go of the
        # drive first, then it's there again by its new name, mounted.
        a.key("Tab", "Tab")
        format_focus(a, "Button(0)")
        # Unmounting takes a moment, and meanwhile the drive shows as busy, and can't be ejected.
        disks.say("slow sdb1 2500")
        a.key("space")
        s = a.wait(lambda s: "busy" in (place_flags(s, "ARCH_202512") or set()) and "busy" in place_flags(s, "ARCHISO_EF1"), "busy while it's formatted")
        a.shot("format-busy-light")
        a.click(60, place_y(s, "ARCHISO_EF1"), 0x111)
        menu = a.wait(lambda s: s["menu"], "its menu")
        a.key("Escape")
        assert menu["menu_items"][-2:] == ["Eject", "Format…"] and {"Unmount", "Eject", "Format…"} <= set(menu["menu_off"]), menu
        s = a.wait(lambda s: place_flags(s, "Holiday") == {"mounted", "eject"} and s["jobs"] == 0, "formatted and mounted", timeout=10)
        assert place_flags(s, "ARCH_202512") is None and place_flags(s, "ARCHISO_EF1") is None, s["places"]
        assert not s["dir"].startswith(str(media / "ARCH_202512")), "the window left the drive"
        assert "Formatted “SanDisk Ultra, 16.0 GB” as exFAT" in s["notices"], s["notices"]
        asked = disks.asked()
        assert asked == ["Format Stick gpt auth.no_user_interaction=false", 'CreatePartitionAndFormat Stick 1048576 0 ebd0a0a2-b9e5-4433-87c0-68b6b72699c7 "" exfat auth.no_user_interaction=false label=Holiday'], asked

        # FAT32, its name kept in capitals.
        s = open_format_dialog(a, "Holiday")
        assert re.fullmatch(r"Everything on this drive will be erased: “Holiday” \(.+ of files\)\. This can't be undone\.", s["format"]["warning"]), s["format"]
        a.key("Tab")
        a.type("camera")
        a.key("Tab", "Down")
        a.wait(lambda s: s["format"]["kind"] == "FAT32" and s["format"]["ready"], "FAT32")
        a.key("Tab", "space")
        s = a.wait(lambda s: place_flags(s, "CAMERA") == {"mounted", "eject"} and s["jobs"] == 0, "formatted as FAT32", timeout=10)
        # Asked for as FAT32, as the stand-in's udisks2 (2.12) passes mkfs-args on.
        assert disks.asked()[-1] == 'CreatePartitionAndFormat Stick 1048576 0 ebd0a0a2-b9e5-4433-87c0-68b6b72699c7 "" vfat auth.no_user_interaction=false label=CAMERA mkfs-args=-F,32', disks.asked()

        # ext4, whose top folder is made the user's.
        open_format_dialog(a, "CAMERA")
        a.key("Tab")
        a.type("linux")
        a.key("Tab", "Down", "Down")
        a.wait(lambda s: s["format"]["kind"] == "ext4" and s["format"]["ready"], "ext4")
        a.key("Tab", "space")
        s = a.wait(lambda s: place_flags(s, "linux") == {"mounted", "eject"} and s["jobs"] == 0, "formatted as ext4", timeout=10)
        assert disks.asked()[-1].endswith('0fc63daf-8483-4772-8e79-3d69d8477de4 "" ext4 auth.no_user_interaction=false label=linux take-ownership=true'), disks.asked()

        # A no at the password prompt changes nothing, and needs no notice.
        notices = s["notices"]
        disks.say("refuse")
        open_format_dialog(a, "linux")
        a.key("ISO_Left_Tab", mods=["shift"])
        format_focus(a, "Button(0)")
        a.key("space")
        s = a.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0 and disks.asked()[-1].startswith("Format Stick gpt"), "asked, and refused", timeout=10)
        time.sleep(0.3)
        s = a.state()
        assert place_flags(s, "linux") is not None and s["notices"] == notices, s

        # A format whose tool isn't installed is unavailable, and names its package.
        disks.say("lacks exfat mkfs.exfat")
        s = open_format_dialog(a, "linux")
        f = s["format"]
        assert f["kinds"][0] == ["exFAT", False, "Unavailable: needs the exfatprogs package"] and f["kind"] == "FAT32", f
        a.key("Tab", "Tab", "Down", "Down")
        a.wait(lambda s: s["format"]["kind"] == "FAT32", "round past exFAT to FAT32")
        a.shot("format-missing-tool-light")
        a.key("Escape")
        a.wait(lambda s: s["dialog"] == "", "cancelled")
        assert a.alive()
        a.close()

        # The same dialog in the dark theme.
        gtk.mkdir(parents=True, exist_ok=True)
        (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
        a = App(h, fs, extra_env=env)
        s = a.wait(lambda s: place_flags(s, "linux") is not None, "the stick")
        assert s["base"] != 0xfafafa and s["base"] < 0x808080, f"dark: {s['base']:06x}"
        open_format_dialog(a, "linux")
        a.shot("format-missing-tool-dark")
        a.key("Tab")
        a.type("A name far too long")
        a.wait(lambda s: s["format"]["error"], "too long")
        a.shot("format-name-error-dark")
        a.key("Tab")
        format_focus(a, "Kind")
        a.shot("format-kinds-focused-dark")
        a.key("Tab")
        format_focus(a, "Button(0)")
        a.shot("format-erase-focused-dark")
        a.key("Tab")
        format_focus(a, "Button(1)")
        a.shot("format-dialog-dark")
        a.key("Escape")
        a.close()
    finally:
        shutil.rmtree(gtk, ignore_errors=True)
        disks.stop()


@check
def the_format_dialog_fits_and_its_formats_scroll(h):
    """The Format dialog's formats sit the usual 8 px under the room kept for the name's note,
    whatever it says, and typing a name or picking another format moves nothing (ALI-3115). In the smallest window, 480 x 320 at 1x and 2x, the formats scroll inside the
    dialog, clear of its buttons, and each can be reached by the keyboard, the wheel and a
    screen reader (ALI-3116). Light and dark."""
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    media = SCRATCH / "media"
    shutil.rmtree(media, ignore_errors=True)
    disks = StandIn(media)
    gtk = SCRATCH / "client/config/gtk-4.0"
    shutil.rmtree(gtk, ignore_errors=True)
    # An aliasOS theme left by another check would be neither light nor dark.
    shutil.rmtree(SCRATCH / "client/home/.local/state/aliasos", ignore_errors=True)
    sr = ScreenReader()

    def geom(s):
        return s["targets"]["format"]

    def clear_of_buttons(g, tag):
        vx, vy, vw, vh = g["view"]
        assert all(vy + vh <= b[1] for b in g["buttons"]), f"{tag}: formats {g['view']} over the buttons {g['buttons']}"
        nx, ny, nw, nh = g["note"]
        assert ny + nh <= vy, f"{tag}: the note {g['note']} over the formats {g['view']}"

    def shows_whole(g, i):
        vx, vy, vw, vh = g["view"]
        k = g["kinds"][i]
        return k[1] >= vy and k[1] + k[3] <= vy + vh

    try:
        disks.say("drive Stick SanDisk-1234", "model Stick SanDisk Ultra", "fs sdb1 Stick PHOTOS", "fs sdb2 Stick ARCHISO_EF1")
        for theme in ("light", "dark"):
            if theme == "dark":
                gtk.mkdir(parents=True, exist_ok=True)
                (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
            a = App(h, fs, extra_env={**disks.env, "DBUS_SESSION_BUS_ADDRESS": sr.session.address})
            try:
                s = a.wait(lambda s: place_flags(s, "PHOTOS") is not None, "the stick")
                assert (s["base"] == 0xfafafa) == (theme == "light"), f"{theme}: {s['base']:06x}"
                for scale in (1, 2):
                    tag = f"{theme}-{scale}x"
                    if scale == 2:
                        # 1280 x 800 in logical pixels, at twice the scale.
                        a.sway("output * mode 2560x1600")
                        a.sway("output * scale 2")
                        a.wait(lambda s: s["targets"]["row_h"] == 2 * ROW, "twice the scale")
                    s = open_format_dialog(a, "PHOTOS")
                    g = geom(s)
                    # ALI-3115: the usual gap under the note, and nothing scrolls at 1280 x 800.
                    assert g["view"][1] - (g["note"][1] + g["note"][3]) == 8 * scale, f"{tag}: {g}"
                    assert g["most"] == 0 and all(g["shows"]), f"{tag}: all the formats show: {g}"
                    clear_of_buttons(g, tag)
                    a.shot(f"format-fit-{tag}")
                    # A name the note says can't be used moves nothing.
                    a.key("Tab")
                    format_focus(a, "Name")
                    a.type("Holiday photos 2026")
                    s = a.wait(lambda s: s["format"]["error"], "too long for exFAT")
                    g2 = geom(s)
                    assert (g2["rect"], g2["note"], g2["view"], g2["kinds"]) == (g["rect"], g["note"], g["view"], g["kinds"]), f"{tag}: moved: {g} then {g2}"
                    a.shot(f"format-fit-error-{tag}")
                    a.key("a", mods=["ctrl"])
                    a.key("BackSpace")
                    a.wait(lambda s: not s["format"]["error"] and s["format"]["name"] == "", "the name cleared")
                    # Picking another format moves nothing: the dialog, its buttons, the note's
                    # room and the formats stay put, the usual gap under the note's room.
                    a.key("Tab")
                    format_focus(a, "Kind")
                    for key, kind in (("Down", "FAT32"), ("Down", "ext4"), ("Up", "FAT32"), ("Up", "exFAT")):
                        a.key(key)
                        g2 = geom(a.wait(lambda s: s["format"]["kind"] == kind, f"{tag}: {kind} picked"))
                        assert (g2["rect"], g2["buttons"]) == (g["rect"], g["buttons"]), f"{tag}: {kind} moved the dialog: {g} then {g2}"
                        assert (g2["note"], g2["view"], g2["kinds"]) == (g["note"], g["view"], g["kinds"]), f"{tag}: {kind} moved the formats: {g} then {g2}"
                        assert g2["view"][1] - (g2["note"][1] + g2["note"][3]) == 8 * scale, f"{tag}: {kind}: {g2}"
                        if kind == "FAT32":
                            a.shot(f"format-fit-fat32-{tag}")
                    a.key("ISO_Left_Tab", mods=["shift"])
                    format_focus(a, "Name")
                    # ALI-3116: the smallest window.
                    a.sway(f"output * mode {480 * scale}x{320 * scale}")
                    s = a.wait(lambda s: s["targets"]["format"]["rect"][3] <= (320 - 24) * scale, f"{tag}: the smallest window")
                    g = geom(s)
                    clear_of_buttons(g, f"{tag} small")
                    assert g["most"] > 0 and g["scroll"] == 0 and shows_whole(g, 0), f"{tag}: the formats scroll: {g}"
                    a.shot(f"format-fit-min-window-{tag}")
                    # From the keyboard, down to ext4 and back up: the one picked always shows whole.
                    a.key("Tab")
                    format_focus(a, "Kind")
                    for key, kind, i in (("Down", "FAT32", 1), ("Down", "ext4", 2), ("Up", "FAT32", 1), ("Up", "exFAT", 0)):
                        a.key(key)
                        s = a.wait(lambda s: s["format"]["kind"] == kind and shows_whole(s["targets"]["format"], i), f"{tag}: {kind} picked and in view")
                        clear_of_buttons(geom(s), f"{tag} {kind}")
                        if kind == "ext4":
                            a.shot(f"format-fit-min-window-ext4-{tag}")
                    # The wheel scrolls them to the end and back, and nothing under the dialog.
                    a.scroll(5)
                    s = a.wait(lambda s: s["targets"]["format"]["scroll"] == s["targets"]["format"]["most"], f"{tag}: wheeled down")
                    assert s["format"]["kind"] == "exFAT", "the wheel picks nothing"
                    a.scroll(-5)
                    a.wait(lambda s: s["targets"]["format"]["scroll"] == 0, f"{tag}: wheeled up")
                    # A screen reader hears every format; ext4, out of view, isn't showing, and
                    # choosing it brings it into view.
                    if scale == 1 and theme == "light":
                        sr.screen_reader(True)
                        sr.until("apps", lambda x: x == ["Gannet"], "registered once a screen reader is on")
                        title = s["format"]["title"]
                        win = json.dumps([fs.name])
                        w = sr.until(f"dump {win}", lambda w: a11y_find(w, "ext4", "radio button"), "the formats")
                        radios = [a11y_find(w, k, "radio button") for k in ("exFAT", "FAT32", "ext4")]
                        assert all(radios) and "showing" in radios[0]["states"] and "showing" not in radios[2]["states"], radios
                        assert sr.ask(f'do {json.dumps([fs.name, title, "Format", "ext4"])}') is True
                        s = a.wait(lambda s: s["format"]["kind"] == "ext4" and shows_whole(s["targets"]["format"], 2), "ext4 chosen, and in view")
                        sr.until(f"dump {win}", lambda w: "showing" in (a11y_find(w, "ext4", "radio button") or {"states": []})["states"], "ext4 showing")
                        sr.screen_reader(False)
                    a.key("Escape")
                    a.wait(lambda s: s["dialog"] == "", "cancelled")
                    a.sway("output * mode 1280x800")
                    a.sway("output * scale 1")
                    a.wait(lambda s: s["targets"]["row_h"] == ROW, "back to 1x")
                assert disks.asked() == [], "nothing was asked of udisks2"
                assert a.alive()
            finally:
                a.close()
    finally:
        shutil.rmtree(gtk, ignore_errors=True)
        sr.stop()
        disks.stop()


@check
def a_screen_reader_hears_the_format_warning(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    media = SCRATCH / "media"
    shutil.rmtree(media, ignore_errors=True)
    disks = StandIn(media)
    sr = ScreenReader()
    try:
        disks.say("drive Stick SanDisk-1234", "model Stick SanDisk Ultra", "fs sdb1 Stick PHOTOS", "lacks ext4 mkfs.ext4")
        a = App(h, fs, extra_env={**disks.env, "DBUS_SESSION_BUS_ADDRESS": sr.session.address})
        a.wait(lambda s: place_flags(s, "PHOTOS") is not None, "the stick")
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered once a screen reader is on")
        s = open_format_dialog(a, "PHOTOS")
        title, warning = s["format"]["title"], s["format"]["warning"]
        win = json.dumps([fs.name])
        # An alert, described by its warning, which a screen reader reads as it opens.
        w = sr.until(f"dump {win}", lambda w: a11y_find(w, title, "alert"), "the dialog, as an alert")
        alert = a11y_find(w, title, "alert")
        assert alert["description"] == warning and warning.startswith("Everything on this drive will be erased"), alert
        assert "modal" in alert["states"], alert
        name = a11y_find(alert, "Name", "entry")
        assert name and name["description"] == "Up to 11 characters. Emoji count as 2." and "invalid" not in name["states"], name
        radios = [a11y_find(alert, k, "radio button") for k in ("exFAT", "FAT32", "ext4")]
        assert all(radios), alert
        assert "checked" in radios[0]["states"] and "enabled" in radios[0]["states"], radios[0]
        assert "enabled" not in radios[2]["states"] and radios[2]["description"] == "Unavailable: needs the e2fsprogs package", radios[2]
        erase, cancel = a11y_find(alert, "Erase and Format", "button"), a11y_find(alert, "Cancel", "button")
        assert a11y_focus(w) == ["Cancel"], a11y_focus(w)
        assert "default" in cancel["states"] and "default" not in erase["states"], (cancel, erase)
        # A name too long: the field is marked so, and says why.
        a.key("Tab")
        a.type("Sixteen letters!")
        w = sr.until(f"dump {win}", lambda w: "invalid" in (a11y_find(w, "Name", "entry") or {"states": []})["states"], "the name marked as invalid")
        name = a11y_find(w, "Name", "entry")
        assert name["description"] == "11 characters at most. This has 16.", name
        assert "enabled" not in a11y_find(w, "Erase and Format", "button")["states"], "can't go ahead"
        assert "default" not in a11y_find(w, "Cancel", "button")["states"], "Enter presses nothing from the name"
        # A format picked with the screen reader, and Cancel pressed with it.
        assert sr.ask(f'do {json.dumps([fs.name, title, "Format", "FAT32"])}') is True
        a.wait(lambda s: s["format"]["kind"] == "FAT32", "FAT32 picked")
        assert sr.ask(f'do {json.dumps([fs.name, title, "Cancel"])}') is True
        a.wait(lambda s: s["dialog"] == "", "cancelled")
        assert disks.asked() == []
        a.close()
    finally:
        sr.stop()
        disks.stop()


def sandboxed_pid(a):
    """The app's own process, inside bubblewrap's."""
    todo = [a.proc.pid]
    while todo:
        pid = todo.pop()
        try:
            if pid != a.proc.pid and Path(f"/proc/{pid}/exe").resolve() == BIN.resolve():
                return pid
            for task in os.listdir(f"/proc/{pid}/task"):
                todo += [int(c) for c in Path(f"/proc/{pid}/task/{task}/children").read_text().split()]
        except OSError:
            pass
    raise AssertionError("the app's process isn't running")


# The sidebar's own places, other than drives, for a home with no user folders or pins.
# Connect… shows once the session bus has been looked for.
OWN_PLACES = {"Home", "Recent", "Trash", "Connect…"}


@check
def the_sidebar_shows_only_the_tests_drives(h):
    """Whatever the host has plugged in or mounted, the app sees only the stand-in drives: real
    drives and network shares are covered over in its sandbox, and it can't reach the real
    system bus. Without the cover, this fails on a machine with a USB stick or a share mounted."""
    fs = fresh_fs()
    media = SCRATCH / "media"
    shutil.rmtree(media, ignore_errors=True)
    tree(media, {"PHOTOS/beach.png": png_bytes(10, 10)})
    disks = StandIn(media)
    try:
        disks.say("drive Stick Kingston-1234", "fs sdb1 Stick PHOTOS", "mount sdb1")
        a = App(h, fs, extra_env={**disks.env})
        s = a.wait(lambda s: place_flags(s, "PHOTOS") == {"mounted", "eject"}, "the stand-in drive")
        a.shot("sidebar-only-stand-ins")
        names = [p.split("|")[0] for p in s["places"]]
        assert set(names) <= OWN_PLACES | {"PHOTOS"}, f"the sidebar has more than the stand-in drive: {names}"
        # Checked from the app's own list of what's mounted, not the sidebar's choice from it.
        # Not even a covered mount may be listed there: the sidebar would show it.
        pid = sandboxed_pid(a)
        drive_places = ("/mnt", "/media", "/run/media", f"/run/user/{os.geteuid()}/gvfs")
        for point, kind, source in mount_entries(Path(f"/proc/{pid}/mountinfo").read_bytes()):
            for place in drive_places:
                assert not within(point, place) or (point == place and kind == "tmpfs"), f"{point} ({kind} from {source}) is in the app's sandbox"
            assert not is_network(kind) or kernel_mount(point, kind), f"{point} ({kind} from {source}) is in the app's sandbox"
        bus = Path(f"/proc/{pid}/root/run/dbus/system_bus_socket")
        assert not (os.path.lexists(bus) and stat.S_ISSOCK(os.lstat(bus).st_mode)), "the real system bus's socket is visible in the app's sandbox"
        a.close()
    finally:
        disks.stop()


class Tracker:
    """The stand-in GVfs mount tracker, on a private session bus, with shares that are folders."""

    def __init__(self):
        self.bus = PrivateBus(name="gvfs")
        self.proc = subprocess.Popen(["/usr/bin/python3", "-B", str(ROOT / "tests/gvfs_tracker.py"), self.bus.address], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(SCRATCH / "stderr.log", "a"), text=True)
        assert self.proc.stdout.readline().strip() == "ok", "the stand-in tracker didn't start"

    def say(self, *lines):
        for line in lines:
            self.proc.stdin.write(line + "\n")
            self.proc.stdin.flush()
            answer = self.proc.stdout.readline().strip()
            assert answer == "ok", f"{line}: {answer}"

    def stop(self):
        self.proc.kill()
        self.proc.wait()
        self.bus.stop()


@check
def network_shares_browse_and_disconnect_from_the_sidebar(h):
    fs = fresh_fs()
    shares = SCRATCH / "shares"
    shutil.rmtree(shares, ignore_errors=True)
    tree(shares, {"nas/holiday.txt": "sun", "web/home/mike/index.html": "<p>"})
    gvfs = Tracker()
    try:
        a = App(h, fs, extra_env={"DBUS_SESSION_BUS_ADDRESS": gvfs.bus.address})
        s = a.wait(lambda s: not s["loading"] and place_flags(s, "Connect…") == {"connect"}, "listed")
        assert not any("|network" in p for p in s["places"]), "no shares yet"
        assert s["headings"][-1] == place_index(s, "Connect…"), "the Network heading, over the row for connecting"
        headings = len(s["headings"])
        # A share connected while the window's open shows under its own heading.
        gvfs.say(f"connect photos-on-nas smb-share {shares / 'nas'}")
        s = a.wait(lambda s: place_flags(s, "photos-on-nas") == {"network"}, "the share")
        assert len(s["headings"]) == headings and s["headings"][-1] == place_index(s, "photos-on-nas"), s["headings"]
        # An SFTP account's home is where GVfs says to open it.
        gvfs.say(f"connect example.org sftp {shares / 'web'} /home/mike")
        s = a.wait(lambda s: place_flags(s, "example.org") == {"network"}, "the second share")
        names = [p.split("|")[0] for p in s["places"]]
        assert names[-3:] == ["example.org", "photos-on-nas", "Connect…"], f"sorted by name, before Connect…: {names}"
        a.shot("network-sidebar")
        # A click opens it, like any folder.
        click_place(a, s, "photos-on-nas")
        s = a.wait(lambda s: s["dir"] == str(shares / "nas") and s["names"] == ["holiday.txt"], "the share's files")
        # Files in use keep it connected, and say so.
        gvfs.say(f"busy {shares / 'nas'}")
        click_place(a, s, "photos-on-nas", eject=True)
        s = a.wait(lambda s: "Couldn't disconnect “photos-on-nas”: files on it are in use" in s["notices"], "says it's busy", timeout=10)
        assert place_flags(s, "photos-on-nas") == {"network"}, "still there"
        assert not s["dir"].startswith(str(shares)), "the window let go of it first"
        gvfs.say(f"idle {shares / 'nas'}")
        # Disconnected from its menu.
        a.click(60, place_y(s, "photos-on-nas"), 0x111)
        assert a.wait(lambda s: s["menu"], "the share's menu")["menu_items"] == ["Open", "Open in new tab", "Disconnect"]
        menu_choose(a, "Disconnect")
        s = a.wait(lambda s: place_flags(s, "photos-on-nas") is None, "disconnected", timeout=10)
        # One that goes while it's shown, disconnected by something else, sends the window home.
        click_place(a, s, "example.org")
        a.wait(lambda s: s["dir"] == str(shares / "web/home/mike") and s["names"] == ["index.html"], "the other share, at its account's home")
        gvfs.say(f"gone {shares / 'web'}")
        s = a.wait(lambda s: not any("|network" in p for p in s["places"]) and not s["dir"].startswith(str(shares)), "gone, and the window with it")
        assert len(s["headings"]) == headings and s["headings"][-1] == place_index(s, "Connect…"), "the Network heading stays over Connect…"
        assert not any("disconnect" in n for n in s["notices"][1:]), s["notices"]
        assert a.alive()
        a.close()
    finally:
        gvfs.stop()


class Sftp:
    """A throwaway SFTP server on the sandbox's own loopback, reached through the real GVfs on a
    private bus. The client's key and its passphrase are made for each run; the server takes
    only that key. GVfs runs with the real home hidden, so the server's key is never added to a
    real known_hosts. GVfs's folders (gvfsd-fuse) need a FUSE mount, which only a namespace of
    their own allows here, so the window runs in that namespace too (see `wrap`).

    Addressed as [::ffff:127.0.0.1], loopback written as IPv6, which ssh doesn't count as this
    computer, so it asks about the server's key as it would of another."""

    PORT = 2222

    def __init__(self):
        self.root = SCRATCH / "sftp"
        shutil.rmtree(self.root, ignore_errors=True)
        self.share = self.root / "share"
        tree(self.share, {"docs/readme.txt": "hello"})
        self.ssh = self.root / "ssh"
        self.ssh.mkdir(parents=True)
        self.passphrase = "throwaway-" + os.urandom(6).hex()
        keygen = lambda f, pw: subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", pw, "-f", str(f)], check=True, capture_output=True)
        keygen(self.root / "hostkey", "")
        keygen(self.ssh / "id_ed25519", self.passphrase)
        self.authorized = self.root / "authorized_keys"
        shutil.copy(self.ssh / "id_ed25519.pub", self.authorized)
        conf = self.root / "sshd_config"
        conf.write_text(f"""Port {self.PORT}
ListenAddress 127.0.0.1
HostKey {self.root / "hostkey"}
AuthorizedKeysFile {self.authorized}
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
StrictModes no
PidFile {self.root / "sshd.pid"}
Subsystem sftp internal-sftp
AllowUsers {os.environ.get("USER") or subprocess.run(["id", "-un"], capture_output=True, text=True).stdout.strip()}
""")
        home = os.path.expanduser("~")
        hidden = [*host_root_or_exit(keep=[str(SCRATCH)], omit=[home, "/proc", "/dev"])[0], "--dev", "/dev", "--proc", "/proc", "--tmpfs", home, "--bind", str(SCRATCH), str(SCRATCH)]
        log = open(SCRATCH / "stderr.log", "a")
        self.sshd = subprocess.Popen(["bwrap", "--die-with-parent", *hidden, "/usr/bin/sshd", "-D", "-e", "-f", str(conf)], stdout=log, stderr=log)
        self.bus = PrivateBus(name="sftp-bus")
        self.run = self.root / "run"
        (self.run / "gvfs").mkdir(parents=True)
        # ssh refuses a config file it doesn't own, and in the sandbox root's files aren't root's.
        quiet = ["--tmpfs", "/etc/ssh/ssh_config.d"] if Path("/etc/ssh/ssh_config.d").is_dir() else []
        env = ["--setenv", "DBUS_SESSION_BUS_ADDRESS", self.bus.address, "--setenv", "XDG_RUNTIME_DIR", str(self.run)]
        self.gvfsd = subprocess.Popen(["bwrap", "--die-with-parent", *hidden, "--bind", str(self.ssh), f"{home}/.ssh", *quiet, *env, "/usr/lib/gvfsd", "--no-fuse"], stdout=log, stderr=log)
        for _ in range(200):
            if "org.gtk.vfs.Daemon" in self.bus.call("list").stdout:
                break
            time.sleep(0.05)
        else:
            raise AssertionError("GVfs didn't start")

    def wrap(self, cmd):
        """Runs the window where GVfs's folders are mounted: a namespace that can mount FUSE, with
        gvfsd-fuse started in it first. The window's own sandbox gets none of that power."""
        fuse = str(self.run / "gvfs")
        script = f"""DBUS_SESSION_BUS_ADDRESS={self.bus.address} XDG_RUNTIME_DIR={self.run} /usr/lib/gvfsd-fuse {fuse} -f 2>>{SCRATCH / "stderr.log"} &
for i in $(seq 100); do grep -q " {fuse} " /proc/self/mountinfo && break; sleep 0.05; done
exec setpriv --ambient-caps -all --inh-caps -all -- "$@"
"""
        return ["bwrap", "--die-with-parent", "--unshare-user", "--cap-add", "CAP_SYS_ADMIN", "--dev-bind", "/", "/", "--proc", "/proc", "--", "sh", "-c", script, "sh", *cmd]

    def add_plain_key(self):
        """A second key, with no passphrase, which ssh tries first: connecting again asks nothing."""
        subprocess.run(["ssh-keygen", "-q", "-t", "ecdsa", "-N", "", "-f", str(self.ssh / "id_ecdsa")], check=True, capture_output=True)
        with open(self.authorized, "a") as f:
            f.write((self.ssh / "id_ecdsa.pub").read_text())

    def stop(self):
        for p in (self.gvfsd, self.sshd):
            p.kill()
            p.wait()
        self.bus.stop()


SFTP_HOST = f"[::ffff:127.0.0.1]:{Sftp.PORT}"


@check
def connecting_to_a_server_from_the_path_bar(h):
    fs = fresh_fs()
    sftp = Sftp()
    try:
        a = App(h, fs, extra_env={"DBUS_SESSION_BUS_ADDRESS": sftp.bus.address}, wrap=sftp.wrap)
        s = a.wait(lambda s: not s["loading"] and place_flags(s, "Connect…") == {"connect"}, "the Connect to server row")
        assert s["headings"][-1] == place_index(s, "Connect…"), "under Network, with no shares yet"
        click_place(a, s, "Connect…")
        a.wait(lambda s: s["edit"] == "path:sftp://", "the path bar, ready for an address")
        a.type(f"{SFTP_HOST}{sftp.share}")
        a.key("Return")
        # The server's key isn't known: GVfs asks, in Gannet's own dialog.
        s = a.wait(lambda s: s["dialog"] == "server-question", "the server's key question", timeout=20)
        assert s["server"]["buttons"] == ["Log In Anyway", "Cancel Login"], s["server"]
        assert s["server"]["focus"] == "Button(1)", "Enter would cancel"
        a.shot("connect-host-key")
        time.sleep(0.5)
        a.key("Left", "Return")
        # Then the key's passphrase. A wrong one is asked again.
        s = a.wait(lambda s: s["dialog"] == "server-login", "the passphrase", timeout=20)
        assert s["server"]["fields"] == [["Password", "0 characters"]] and s["server"]["title"].startswith("Connect to"), s["server"]
        a.shot("connect-password")
        shots_in_the_smallest_window(a, "connect-password")
        time.sleep(0.5)
        a.type("wrong")
        a.key("Return")
        s = a.wait(lambda s: s["dialog"] == "server-login" and s["server"]["body"] == "That wasn't accepted. Try again.", "asked again", timeout=20)
        a.shot("connect-password-again")
        time.sleep(0.5)
        # Pasted, as from a password manager.
        subprocess.Popen(["wl-copy", "--", sftp.passphrase], env=a.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).wait(5)
        a.key("v", mods=["ctrl"])
        a.wait(lambda s: s["server"] and s["server"]["fields"] == [["Password", f"{len(sftp.passphrase)} characters"]], "pasted")
        a.key("Return")
        s = a.wait(lambda s: s["dir"].endswith(str(sftp.share)) and s["names"] == ["docs"] and not s["loading"], "the share, at the path typed", timeout=20)
        assert s["dir"].startswith(str(sftp.run / "gvfs")) and s["error"] is None and s["dialog"] == "", s
        assert not any("Connecting" in n or "Couldn't" in n for n in s["notices"]), s["notices"]
        share = next(p.split("|")[0] for p in s["places"] if "|network" in p)
        a.shot("connect-connected")
        recent = (Path(a.env["XDG_STATE_HOME"]) / "gannet/servers").read_text().split()
        assert recent == [f"sftp://{SFTP_HOST}{sftp.share}"], recent
        # Disconnected, then connected again at once from the recent servers, with nothing asked:
        # GVfs's folder gives I/O errors for a moment, which the window waits out.
        sftp.add_plain_key()
        click_place(a, s, share, eject=True)
        s = a.wait(lambda s: not any("|network" in p for p in s["places"]), "disconnected", timeout=10)
        a.key("l", mods=["ctrl"])
        a.type("sftp://")
        s = a.wait(lambda s: s["suggest"] and s["suggest"]["items"] == recent, "the recent server offered")
        a.shot("connect-recent")
        a.key("Down", "Return")
        s = a.wait(lambda s: s["dir"].endswith(str(sftp.share)) and not s["loading"] and (s["names"] or s["error"]), "connected again", timeout=20)
        assert s["names"] == ["docs"] and s["error"] is None, f"read straight after reconnecting: {s['error']}"
        # With no path, the account's home, as the sidebar opens a share: in the server's
        # sandbox that's this user's home, hidden behind an empty one.
        home = os.path.expanduser("~")
        a.key("l", mods=["ctrl"])
        a.key("a", mods=["ctrl"])
        a.type(f"sftp://{SFTP_HOST}")
        a.key("Return")
        s = a.wait(lambda s: s["dir"].endswith(home) and not s["loading"], "the account's home, not /", timeout=20)
        assert s["dir"].startswith(str(sftp.run / "gvfs")) and s["error"] is None, s
        # A kind of server whose GVfs package isn't installed says which package it needs.
        if not Path("/usr/share/gvfs/mounts/smb.mount").exists():
            a.key("l", mods=["ctrl"])
            a.key("a", mods=["ctrl"])
            a.type("smb://gannet-test.invalid/media/files")
            a.key("Return")
            a.wait(lambda s: any("smb:// needs the gvfs-smb package" in n for n in s["notices"]), "the package it needs", timeout=20)
        assert a.alive()
        a.close()
    finally:
        sftp.stop()


FM1 = ["org.freedesktop.FileManager1", "/org/freedesktop/FileManager1", "org.freedesktop.FileManager1"]


@check
def show_in_folder_starts_the_service_and_opens_the_items_selected(h):
    fs = fresh_fs()
    tree(fs, {"dl/a.txt": "a", "dl/b.txt": "b", "dl/.hidden": "h", "other/c": "c"})
    # Nobody owns the name, so the bus starts the service from its file, as a desktop's does.
    watch = App(h, None, launch=False)
    # Not --die-with-parent: dbus-daemon starts services through a helper that exits soon
    # after, which would take the service with it about one run in seven. The suite's
    # pkill clears it up instead.
    service = "[D-BUS Service]\nName=org.freedesktop.FileManager1\nExec=" + " ".join(sandboxed(["--file-manager-service"], die_with_parent=False)) + "\n"
    bus = PrivateBus({"com.aliasproject.Gannet.FileManager1.service": service}, env=watch.env)
    try:
        uris = [f"file://{quote(str(fs / 'dl/b.txt'))}", f"file://{quote(str(fs / 'dl/.hidden'))}"]
        r = bus.call("call", *FM1, "ShowItems", "ass", "2", *uris, "")
        assert r.returncode == 0, r.stderr
        h.wait_window(10)
        s = watch.wait(lambda s: s["dir"] == str(fs / "dl") and sorted(s["selected"]) == [".hidden", "b.txt"], "the folder, with both selected")
        assert s["hidden"], "a hidden item asked for by name shows"
        watch.shot("show-in-folder")
        # What Gannet can't do is refused, rather than answered as if done.
        r = bus.call("call", *FM1, "ShowItemProperties", "ass", "1", uris[0], "")
        assert r.returncode != 0 and "properties" in r.stderr, r.stderr
        r = bus.call("call", *FM1, "ShowItems", "ass", "1", f"file://{fs}/dl/missing", "")
        assert r.returncode != 0, "nothing to show is an error"
    finally:
        bus.stop()


@check
def set_as_background_goes_through_the_desktop_portal(h):
    fs = fresh_fs()
    (fs / "dl").mkdir()
    for name in ("sunset.png", "fail.png"):
        (fs / "dl" / name).write_bytes(png_bytes(8, 8))
    (fs / "dl/notes.txt").write_text("x")
    log = SCRATCH / "wallpaper.log"
    log.unlink(missing_ok=True)
    # The bus starts the stand-in portal when Gannet first asks it, as a desktop's starts the real one.
    service = f"[D-BUS Service]\nName=org.freedesktop.portal.Desktop\nExec=/usr/bin/python3 -B {ROOT / 'tests/wallpaper_portal.py'} {log}\n"
    bus = PrivateBus({"org.freedesktop.portal.Desktop.service": service})
    try:
        a = App(h, fs / "dl", extra_env={"DBUS_SESSION_BUS_ADDRESS": bus.address})
        a.wait(lambda s: s["names"] == ["fail.png", "notes.txt", "sunset.png"], "listed")

        def menu_on(row):
            a.click(ROW_X, row_y(row), 0x111)
            return a.wait(lambda s: s["menu"], "the menu")["menu_items"]

        # Only a picture has it, and only once the portal has said it can.
        deadline = time.monotonic() + 10
        while "Set as background" not in (items := menu_on(2)):
            assert time.monotonic() < deadline, f"never offered for a picture: {items}"
            a.key("Escape")
            a.wait(lambda s: not s["menu"], "the menu closes")
            time.sleep(0.2)
        assert items.index("Set as background") < items.index("-"), items
        a.shot("set-as-background-menu")
        menu_choose(a, "Set as background")
        a.wait(lambda s: not s["menu"], "chosen")
        a.wait(lambda s: log.exists() and log.read_text().splitlines() == [str(fs / "dl/sunset.png")], "the portal was handed the picture")
        assert a.state()["notices"] == []
        assert "Set as background" not in menu_on(1), "not for a text file"
        a.key("Escape")
        menu_on(0)
        menu_choose(a, "Set as background")
        a.wait(lambda s: s["notices"] == ["Couldn't set “fail.png” as the background"], "a refusal is shown")
        a.close()
    finally:
        bus.stop()


REGISTRYD = Path("/usr/lib/at-spi2-registryd")


class ScreenReader:
    """A screen reader's world on private buses: the accessibility bus with the real AT-SPI
    registry on it, a stand-in for at-spi-bus-launcher on the session bus that says where it
    is and whether a screen reader is on, and a scripted libatspi client (tests/a11y_client.py)."""

    def __init__(self):
        self.a11y = PrivateBus(name="a11y")
        # Without the bus's id, so the address still works once the bus is started again.
        address = self.a11y.address.split(",guid=")[0]
        launcher = f"[D-BUS Service]\nName=org.a11y.Bus\nExec=/usr/bin/python3 -B {ROOT / 'tests/a11y_bus.py'} {address}\n"
        self.session = PrivateBus({"org.a11y.Bus.service": launcher}, name="session")
        self.env = {"PATH": "/usr/bin", "LANG": "C.UTF-8", "HOME": str(SCRATCH / "client/home"), "DBUS_SESSION_BUS_ADDRESS": self.session.address, "AT_SPI_BUS_ADDRESS": address}
        self.registry = None
        self.start_registry()
        self.start_client()

    def start_client(self):
        self.client = subprocess.Popen(["python3", "-B", str(ROOT / "tests/a11y_client.py")], env=self.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(SCRATCH / "stderr.log", "a"), text=True)

    def restart_bus(self):
        """Stops the accessibility bus, and everything on it, and starts it again at the same address."""
        self.client.kill()
        self.client.wait()
        self.stop_registry()
        self.a11y.stop()
        self.a11y = PrivateBus(name="a11y")
        self.start_registry()
        self.start_client()

    def launcher_running(self):
        r = self.session.call("call", "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", "s", "org.a11y.Bus")
        assert r.returncode == 0, r.stderr
        return r.stdout.strip() == "b true"

    def start_registry(self):
        self.registry = subprocess.Popen([str(REGISTRYD)], env=self.env, stdout=subprocess.DEVNULL, stderr=open(SCRATCH / "stderr.log", "a"))
        deadline = time.monotonic() + 10
        while "org.a11y.atspi.Registry" not in self.a11y.call("list", "--no-pager").stdout:
            assert time.monotonic() < deadline, "the AT-SPI registry never started"
            time.sleep(0.05)

    def stop_registry(self):
        self.registry.kill()
        self.registry.wait()

    def ask(self, line):
        self.client.stdin.write(line + "\n")
        self.client.stdin.flush()
        out = json.loads(self.client.stdout.readline())
        assert "error" not in out, f"{line}: {out['error']}"
        return out["ok"]

    def until(self, line, pred, what, timeout=8):
        deadline = time.monotonic() + timeout
        while True:
            got = self.ask(line)
            if pred(got):
                return got
            assert time.monotonic() < deadline, f"{what}: {got}"
            time.sleep(0.1)

    def screen_reader(self, on, what="ScreenReaderEnabled"):
        """Turns the screen reader on or off, as Orca does when it starts and quits."""
        r = self.session.call("set-property", "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Status", what, "b", "true" if on else "false")
        assert r.returncode == 0, r.stderr

    def stop(self):
        self.client.kill()
        self.stop_registry()
        self.session.stop()
        self.a11y.stop()


@check
def a_screen_reader_can_read_and_drive_the_window(h):
    try:
        subprocess.run(["python3", "-c", "import gi; gi.require_version('Atspi', '2.0')"], check=True, capture_output=True)
    except subprocess.CalledProcessError:
        raise AssertionError("needs at-spi2-core and python-gobject")
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"docs/sub/x.txt": "x", "docs/a.txt": "a", "docs/b.txt": "b", "docs/c.txt": "c", "one/README.md": "1", "two/README.md": "2"})
    sr = ScreenReader()
    try:
        env = {"DBUS_SESSION_BUS_ADDRESS": sr.session.address}
        # Two recently used files of the same name, for the Recent view.
        data = Path(App(h, fs / "docs", launch=False, extra_env=env).env["XDG_DATA_HOME"])
        data.mkdir(parents=True, exist_ok=True)
        marks = "".join(f'<bookmark href="file://{fs / d}/README.md" added="{t}" modified="{t}" visited="{t}"/>' for d, t in [("one", "2026-01-01T00:00:00Z"), ("two", "2026-02-01T00:00:00Z")])
        (data / "recently-used.xbel").write_text(f'<?xml version="1.0"?><xbel version="1.0">{marks}</xbel>')
        a = App(h, fs / "docs", extra_env=env)
        a.wait(lambda s: s["names"] == ["sub", "a.txt", "b.txt", "c.txt"], "listed")
        # With no screen reader on, the window stays off the accessibility bus altogether.
        time.sleep(0.5)
        assert sr.ask("apps") == [], "registered with no screen reader on"
        # Nor does it start at-spi-bus-launcher by asking it: it says when it starts.
        assert not sr.launcher_running(), "the window started at-spi-bus-launcher"

        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered once a screen reader is on")
        t = sr.until("tree", lambda t: t["rows"] == ["sub", "a.txt", "b.txt", "c.txt"], "the rows")
        assert t["frame"] == "docs - Gannet" and not t["back_enabled"] and t["manages_descendants"], t
        assert "Home" in t["places"], t

        # Keyboard moves are heard, focus last, and the list names the row that has it.
        sr.ask("events")
        a.key("Down")
        a.wait(lambda s: s["cursor_shown"], "the cursor shows")
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:focused" and x["detail1"] == 1 for x in e), "focus is heard")
        assert [x["source"] for x in heard if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["sub"], heard
        assert any(x["type"] == "object:active-descendant-changed" for x in heard), heard
        assert sr.ask("tree")["focus"] == ["sub"]

        # A row a screen reader kept never answers for another file: in a new folder, it's gone.
        assert sr.ask("keep 1") == "a.txt"
        a.key("Return")
        a.wait(lambda s: s["names"] == ["x.txt"], "into the folder")
        t = sr.until("tree", lambda t: t["frame"] == "sub - Gannet", "the new folder's name")
        assert t["rows"] == ["x.txt"] and t["back_enabled"], t
        assert "error" in sr.ask("kept"), "a row from the last folder still answers"
        # Nor does the table: each folder's is a new one, named for it, so a screen reader
        # doesn't go on with the last one's count of rows.
        assert sr.ask('keep_part ["sub - Gannet", "sub@table"]') == "sub"
        a.key("BackSpace")
        sr.until("tree", lambda t: t["frame"] == "docs - Gannet", "back up")
        assert "error" in sr.ask("kept"), "the last folder's table still answers"
        a.key("Return")
        sr.until("tree", lambda t: t["frame"] == "sub - Gannet", "the folder again")

        # Up and Forward, through theirs.
        assert sr.ask('do ["sub", "Up"]') is True
        sr.until("tree", lambda t: t["frame"] == "docs - Gannet", "up")
        assert sr.ask('do ["docs", "Back"]') is True
        sr.until("tree", lambda t: t["frame"] == "sub - Gannet", "back where it was")
        assert sr.ask('do ["sub", "Forward"]') is True
        sr.until("tree", lambda t: t["frame"] == "docs - Gannet", "forward again")
        assert sr.ask('do ["docs", "Back"]') is True
        sr.until("tree", lambda t: t["frame"] == "sub - Gannet", "and back")

        # Back, through its action.
        sr.ask("events")
        assert sr.ask("press_back") is True
        a.wait(lambda s: s["names"] == ["sub", "a.txt", "b.txt", "c.txt"], "back")
        heard = sr.until("events", lambda e: any(x["type"] == "object:property-change:accessible-name" for x in e), "the window's new name is heard")
        assert sr.ask("tree")["frame"] == "docs - Gannet"

        # Through AT-SPI, selecting a row adds it to the selection, and moving the keyboard to
        # a row leaves the selection as it is: neither narrows a selection about to be deleted.
        a.key("Home")
        a.wait(lambda s: s["cursor"] == 0 and s["selected"] == ["sub"], "the first row")
        assert sr.ask("select_row 2") is True
        a.wait(lambda s: s["selected"] == ["sub", "b.txt"], "b.txt added through AT-SPI")
        assert sr.ask("focus_row 3") is True
        a.wait(lambda s: s["cursor"] == 3, "the cursor on c.txt")
        t = sr.until("tree", lambda t: t["focus"] == ["c.txt"], "focus on c.txt")
        assert t["selected"] == ["sub", "b.txt"] and a.state()["selected"] == ["sub", "b.txt"], t
        assert sr.ask("deselect_row 0") is True
        a.wait(lambda s: s["selected"] == ["b.txt"], "sub taken out through AT-SPI")
        sr.until("tree", lambda t: t["selected"] == ["b.txt"], "the selection heard")

        # The same row keeps its object as the folder is read again, and a new file is announced.
        assert sr.ask("keep 2") == "b.txt"
        sr.ask("events")
        (fs / "docs/bb.txt").write_text("new")
        a.wait(lambda s: "bb.txt" in s["names"], "the new file shows")
        heard = sr.until("events", lambda e: any(x["type"].startswith("object:children-changed:add") for x in e), "the new row is heard")
        assert [x["source"] for x in heard if x["type"].startswith("object:children-changed:add")] == ["docs"], heard
        assert not any(x["type"] == "object:state-changed:focused" for x in heard), f"the row with focus was announced again: {heard}"
        assert sr.ask("kept") == {"role": "table row", "name": "b.txt"}

        # While a dialog is open, what's behind it can't be used, as with the pointer: a request
        # about it answers false and does nothing.
        places = sr.ask("tree")["places"]
        a.key("a", mods=("ctrl",))
        a.key("F2")
        a.wait(lambda s: s["dialog"].startswith("rename-many"), "the dialog")
        assert sr.ask(f"select_place {places.index('Home')}") is False, "select_place"
        assert sr.ask("deselect_row 0") is False, "deselect_row"
        time.sleep(0.5)
        s = a.state()
        assert s["dir"] == str(fs / "docs") and s["dialog"].startswith("rename-many") and len(s["selected"]) == 5, s
        a.key("Escape")
        a.wait(lambda s: s["dialog"] == "", "the dialog closed")
        # Nor behind a menu, which stays open: it never acts on a selection changed under it.
        a.click(ROW_X, row_y(1), 0x111)
        a.wait(lambda s: s["menu"], "the menu")
        assert sr.ask("deselect_row 0") is False, "deselect_row"
        time.sleep(0.3)
        assert a.state()["menu"] and len(a.state()["selected"]) == 5, a.state()
        a.key("Escape")
        a.wait(lambda s: not s["menu"], "the menu closed")

        # A place opens when it's selected.
        assert sr.ask(f"select_place {places.index('Home')}") is True
        a.wait(lambda s: s["dir"] == str(SCRATCH / "client/home"), "home")

        # Leaving a place moves the sidebar's mark, which isn't announced: the keyboard is in
        # the list, and a screen reader would read out the sidebar on every Back.
        sr.until("tree", lambda t: t["frame"] == "home - Gannet", "home's name")
        sr.ask("events")
        a.key("Left", mods=("alt",))
        a.wait(lambda s: s["dir"] == str(fs / "docs"), "back from home")
        heard = sr.until("events", lambda e: any(x["type"] == "object:property-change:accessible-name" for x in e), "the window's new name is heard")
        time.sleep(0.3)
        heard += sr.ask("events")
        assert not [x for x in heard if x["source"] in places], f"the sidebar was announced: {heard}"

        # In Recent, two rows can share a name: each is still its own object, and selecting
        # the second selects that one, not the first.
        assert sr.ask(f"select_place {places.index('Recent')}") is True
        a.wait(lambda s: s["names"] == ["README.md", "README.md"], "Recent")
        assert sr.until("tree", lambda t: t["rows"] == ["README.md", "README.md"], "Recent's rows")["frame"] == "Recent - Gannet"
        assert sr.ask("select_row 1") is True
        assert sr.ask("focus_row 1") is True
        a.wait(lambda s: s["cursor"] == 1 and s["cursor_shown"] and s["selected"] == ["README.md"], "the second README.md selected")
        t = sr.until("tree", lambda t: t["focus"] != ["Files"], "focus on a row")
        assert t["focus_at"] == [1] and t["selected_at"] == [1], f"the wrong row, or both rows as one: {t}"

        # The registry starting again forgets every app: the window joins it again.
        sr.stop_registry()
        sr.start_registry()
        sr.until("apps", lambda x: x == ["Gannet"], "registered again after the registry restarted")

        # The accessibility bus going away ends the server, and the next change starts one on
        # the new bus.
        sr.restart_bus()
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered on the new accessibility bus")

        # A server that couldn't start, here for want of a registry, is tried again on the next
        # change.
        sr.screen_reader(False)
        sr.until("apps", lambda x: x == [], "gone once the screen reader is off")
        sr.stop_registry()
        sr.screen_reader(True)
        time.sleep(1)
        sr.start_registry()
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered once a start that failed is tried again")

        # Once the screen reader goes, so does the window from the bus; and back when it's on,
        # or when assistive technologies in general are.
        sr.screen_reader(False)
        sr.until("apps", lambda x: x == [], "gone once the screen reader is off")
        sr.screen_reader(True, "IsEnabled")
        sr.until("apps", lambda x: x == ["Gannet"], "back when assistive technologies are on")
        a.close()
    finally:
        sr.stop()


@check
def a_screen_reader_hears_pins_scrolled_places_and_search_results(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    pins = [f"Pin{i:02}" for i in range(26)]
    tree(fs, {f"pins/{n}/x": "x" for n in pins} | {"docs/one/README.md": "1", "docs/two/README.md": "2", "docs/a.txt": "a"})
    sr = ScreenReader()
    try:
        env = {"DBUS_SESSION_BUS_ADDRESS": sr.session.address}
        conf = bookmarks_file(App(h, fs / "docs", launch=False, extra_env=env))
        conf.parent.mkdir(parents=True, exist_ok=True)
        conf.write_text("".join((fs / "pins" / n).as_uri() + "\n" for n in pins))
        a = App(h, fs / "docs", extra_env=env)
        a.wait(lambda s: s["count"] == 3 and s["side_max"] > 0, "the pins don't fit")
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered")

        # Pins are places, by name. Those scrolled out of the sidebar aren't showing, and one a
        # screen reader moves to is scrolled into view.
        t = sr.until("tree", lambda t: "Pin25" in t["places"], "the pins")
        assert all(n in t["places"] for n in pins), t["places"]
        assert "Pin00" in t["places_showing"] and "Pin25" not in t["places_showing"], t["places_showing"]
        # They're counted all the same: a screen reader would count only those showing.
        n = str(len(t["places"]))
        assert t["places_size"] == n and t["places_set"] == [[str(i + 1), n] for i in range(len(t["places"]))], (t["places_size"], t["places_set"])
        sr.ask("events")
        assert sr.ask(f"focus_place {t['places'].index('Pin25')}") is True
        a.wait(lambda s: s["side_scroll"] > 0, "scrolled to the last pin")
        t = sr.until("tree", lambda t: "Pin25" in t["places_showing"], "the last pin showing")
        assert "Pin00" not in t["places_showing"], t["places_showing"]
        # And a screen reader that kept the places' states hears them change.
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:showing" for x in e), "showing heard")
        time.sleep(0.3)
        heard += sr.ask("events")
        shown = {x["source"]: x["detail1"] for x in heard if x["type"] == "object:state-changed:showing"}
        assert shown.get("Pin25") == 1 and shown.get("Pin00") == 0, shown

        # Search results come from many folders: each row is its own, and says where it is.
        a.key("f", mods=["ctrl"])
        a.type("README")
        a.wait(lambda s: s["found"] and s["found"]["complete"] and s["names"] == ["README.md", "README.md"], "found")
        t = sr.until("tree", lambda t: t["rows"] == ["README.md", "README.md"], "the results")
        # Each says where it is first, as the Location column comes first.
        assert [d.split(", ")[0] for d in t["descriptions"]] == ["docs/one", "docs/two"], t["descriptions"]
        assert sr.ask("select_row 1") is True and sr.ask("focus_row 1") is True
        a.wait(lambda s: s["cursor"] == 1 and s["selected"] == ["README.md"], "the second result")
        t = sr.until("tree", lambda t: t["focus_at"] == [1], "focus on the second result")
        assert t["selected_at"] == [1], t
        a.close()
    finally:
        sr.stop()


@check
def a_screen_reader_reads_columns_the_path_and_drives_and_hears_the_news(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"docs/a.txt": "aaaa", "docs/bb.txt": "b" * 2000, "docs/sub/x.txt": "x", "docs/dest/a.txt": "old"})
    media = SCRATCH / "media"
    shutil.rmtree(media, ignore_errors=True)
    tree(media, {"PHOTOS/beach.png": png_bytes(10, 10)})
    disks = StandIn(media)
    sr = ScreenReader()
    try:
        disks.say("drive Stick Kingston-1234", "fs sdb1 Stick PHOTOS")
        a = App(h, fs / "docs", extra_env={"DBUS_SESSION_BUS_ADDRESS": sr.session.address, **disks.env})
        a.wait(lambda s: s["names"] == ["dest", "sub", "a.txt", "bb.txt"] and place_flags(s, "PHOTOS") == {"eject"}, "listed, with the drive")
        time.sleep(0.5)
        assert sr.ask("apps") == [], "registered with no screen reader on"
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered once a screen reader is on")

        # The list is a table: its headings say which sorts it, and each row's cells read as shown.
        t = sr.until("table", lambda t: len(t["rows"]) == 4 and t["rows"][2][1] == "4 B" and t["rows"][1][1], "the table, sizes and counts known")
        assert (t["role"], t["row_role"]) == ("table", "table row"), t
        assert [(c["name"], c["role"], c["sort"], c["actions"]) for c in t["columns"]] == [("Name", "column header", "ascending", 1), ("Size", "column header", "none", 1), ("Modified", "column header", "none", 1)], t["columns"]
        # A folder's size is how many items it holds.
        assert [r[:2] for r in t["rows"]] == [["dest", "1 item"], ["sub", "1 item"], ["a.txt", "4 B"], ["bb.txt", "2.0 kB"]], t["rows"]
        assert all(r[2] for r in t["rows"]), "every row has a date"
        assert t["cell"] == {"role": "table cell", "position": [0, 2], "headings": ["Modified"], "parent": "dest"}, t["cell"]
        # A row says its other cells after its name.
        assert sr.ask("tree")["descriptions"][2] == f"4 B, {t['rows'][2][2]}"
        # Moving to a cell puts the cursor on its row.
        assert sr.ask("focus_cell 3 1") is True
        a.wait(lambda s: s["cursor"] == 3 and s["cursor_shown"], "the cursor on bb.txt")

        # A heading's action sorts by it, and the new order is announced.
        sr.ask("events")
        assert sr.ask("heading 1") is True
        a.wait(lambda s: s["sort"] == "Size" and s["desc"], "sorted by size, biggest first")
        t = sr.until("table", lambda t: t["columns"][1]["sort"] == "descending", "the Size heading says so")
        assert t["columns"][0]["sort"] == "none" and [r[0] for r in t["rows"]][2:] == ["bb.txt", "a.txt"], t
        heard = sr.until("events", lambda e: any(x["type"] == "object:announcement" for x in e), "the sort announced")
        assert [x["said"] for x in heard if x["type"] == "object:announcement"] == ["Sorted by size, descending"], heard
        # The rows are said to be in another order, so a screen reader asks the table again.
        assert any(x["type"] == "object:row-reordered" and x["source"] == "docs" for x in heard), heard
        a.key("1", mods=["ctrl"])
        a.wait(lambda s: s["sort"] == "Name" and not s["desc"], "back to by name")

        # The path bar is a list of links, the folder shown the current one, and a link goes there.
        p = sr.until("path", lambda p: p and p[-1]["name"] == "docs", "the path")
        assert all(x["role"] == "link" for x in p) and [x["current"] for x in p][-2:] == [None, "location"], p
        assert p[-1]["showing"] and p[-2]["name"] == fs.name, p
        assert sr.ask(f"crumb {len(p) - 2}") is True
        a.wait(lambda s: s["dir"] == str(fs) and s["selected"] == ["docs"], "up to the folder above, on the one come from")
        sr.until("path", lambda p: p[-1]["name"] == fs.name and p[-1]["current"] == "location" and p[-1]["showing"], "the path says where it is now, placed as drawn")
        a.key("Return")
        a.wait(lambda s: s["dir"] == str(fs / "docs") and s["count"] == 4, "back in docs")

        # The sidebar's sections have headings, and a drive's eject button is in it, named for it.
        side = sr.until("tree", lambda t: "PHOTOS" in t["places"], "the drive")["sidebar"]
        assert side[0] == ["heading", "Places", []] and ["heading", "Devices", []] in side, side
        assert side.index(["heading", "Devices", []]) < side.index(["list item", "PHOTOS", ["Eject PHOTOS"]]), side
        assert all(kids == [] for role, name, kids in side if name not in ("PHOTOS",)), "only drives that come out have one"
        assert sr.ask('do ["docs", "Places", "PHOTOS", "Eject PHOTOS"]') is True
        a.wait(lambda s: place_flags(s, "PHOTOS") is None, "ejected", timeout=10)
        sr.until("tree", lambda t: "PHOTOS" not in t["places"], "gone")

        # A notice is announced, and can be dismissed.
        sr.ask("events")
        a.key("l", mods=["ctrl"])
        a.type("nowhere")
        a.key("Return")
        a.wait(lambda s: s["notices"] == ["Enter a full path, starting with / or ~"], "the notice")
        heard = sr.until("events", lambda e: any(x["type"] == "object:announcement" for x in e), "the notice announced")
        assert [x["said"] for x in heard if x["type"] == "object:announcement"] == ["Enter a full path, starting with / or ~"], heard
        n = sr.until("notices", lambda n: n, "the notice in the panel")
        assert n == [{"role": "label", "name": "Enter a full path, starting with / or ~", "description": ""}, {"role": "button", "name": "Dismiss", "description": "Enter a full path, starting with / or ~"}], n
        a.shot("a11y-notice")
        assert sr.ask('do ["docs", "Notices", "Dismiss"]') is True
        a.wait(lambda s: s["notices"] == [], "dismissed")

        # A job that lasts long enough to show is a progress bar with a Stop button, and its end
        # is announced. This one waits on a question, as a big copy would on its bytes.
        go_to(a, "a.txt")
        a.key("c", mods=["ctrl"])
        time.sleep(0.1)
        a.key("l", mods=["ctrl"])
        a.type(str(fs / "docs/dest"))
        a.key("Return")
        a.wait(lambda s: s["dir"] == str(fs / "docs/dest"), "in dest")
        a.key("v", mods=["ctrl"])
        a.wait(lambda s: s["dialog"] == "conflict" and s["visible_jobs"] == 1, "the question, and the job showing")
        n = sr.until("notices", lambda n: len(n) == 2, "the job in the panel")
        assert [(x["role"], x["name"], x["description"]) for x in n] == [("progress bar", "Copying “a.txt” to dest", ""), ("button", "Stop", "Copying “a.txt” to dest")], n
        assert n[0]["value"][0] == 0.0, n
        a.shot("a11y-job")
        sr.ask("events")
        time.sleep(0.45)  # A new question ignores input for a moment.
        a.type("s")
        a.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0, "skipped, and done")
        heard = sr.until("events", lambda e: any(x["type"] == "object:announcement" for x in e), "the end announced")
        assert [x["said"] for x in heard if x["type"] == "object:announcement"] == ["Finished: Copying “a.txt” to dest"], heard
        assert sr.ask("notices") == []

        # An empty folder says so.
        go_to(a, "a.txt")
        a.key("Delete")
        a.wait(lambda s: s["count"] == 0 and s["jobs"] == 0, "dest emptied")
        assert sr.until("tree", lambda t: t["files_description"] == "This folder is empty", "the list says it's empty")
        a.close()
    finally:
        sr.stop()
        disks.stop()


@check
def a_screen_reader_reads_and_edits_the_text_fields(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"docs/apple.txt": "a", "docs/apricot.txt": "a", "docs/banana.txt": "b", "other/x.txt": "x"})
    sr = ScreenReader()

    def heard(kind, timeout=8):
        got = sr.until("events", lambda e: any(x["type"].startswith(kind) for x in e), f"{kind} heard", timeout)
        time.sleep(0.2)
        return got + sr.ask("events")

    def one(name):
        return next(f for f in sr.ask("fields") if f["name"].startswith(name))

    try:
        env = {"DBUS_SESSION_BUS_ADDRESS": sr.session.address}
        a = App(h, fs / "docs", extra_env=env)
        a.wait(lambda s: s["names"] == ["apple.txt", "apricot.txt", "banana.txt"], "listed")
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered")
        assert sr.ask("fields") == [], "no field shows until one's opened"

        # The filter box: its role, what it does, and focus moving into it.
        sr.ask("events")
        a.key("slash")
        a.wait(lambda s: s["edit"] == "filter:", "the filter box")
        e = heard("object:state-changed:focused")
        assert [x["source"] for x in e if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["Filter"], e
        assert any(x["type"].startswith("object:children-changed:add") and x["source"] == "docs - Gannet" for x in e), e
        f = one("Filter")
        assert (f["role"], f["description"], f["text"], f["editable"], f["single_line"], f["focused"]) == ("entry", "Filter this folder", "", True, True, True), f
        assert "Text" in f["interfaces"] and "EditableText" in f["interfaces"], f["interfaces"]

        # Typing is heard as text going in, and the caret moving after it.
        a.type("ap")
        a.wait(lambda s: s["names"] == ["apple.txt", "apricot.txt"], "filtered")
        e = heard("object:text-caret-moved")
        assert [x["text"] for x in e if x["type"].startswith("object:text-changed:insert")] == ["a", "p"], e
        assert [x["detail1"] for x in e if x["type"] == "object:text-caret-moved"][-1] == 2, e
        f = one("Filter")
        assert (f["text"], f["count"], f["caret"], f["selections"]) == ("ap", 2, 2, []), f
        # Each character has its box, left to right on the box's line.
        boxes, (fx, fy, fw, fh) = f["boxes"], f["rect"]
        assert len(boxes) == 2 and boxes[0][0] >= fx and boxes[0][0] + boxes[0][2] <= boxes[1][0] and boxes[1][0] + boxes[1][2] <= fx + fw, (boxes, f["rect"])
        assert all(b[2] > 0 and fy <= b[1] and b[1] + b[3] <= fy + fh for b in boxes), (boxes, f["rect"])

        # Changing it through AT-SPI is as typing: the list follows, and the change is heard.
        sr.ask("events")
        assert sr.ask("insert Filter 2 r") is True
        a.wait(lambda s: s["edit"] == "filter:apr" and s["names"] == ["apricot.txt"], "the filter typed into through AT-SPI")
        e = heard("object:text-changed:insert")
        assert [(x["text"], x["detail1"], x["detail2"]) for x in e if x["type"].startswith("object:text-changed:insert")] == [("r", 2, 1)], e
        assert sr.ask("delete Filter 0 3") is True
        a.wait(lambda s: s["edit"] == "filter:" and len(s["names"]) == 3, "the filter emptied through AT-SPI")
        e = heard("object:text-changed:delete")
        assert [(x["text"], x["detail1"]) for x in e if x["type"].startswith("object:text-changed:delete")] == [("apr", 0)], e

        # Ctrl+F in the box makes it a search: its name and description say so.
        sr.ask("events")
        a.key("f", mods=["ctrl"])
        e = heard("object:property-change:accessible-description")
        f = one("Search")
        assert (f["name"], f["description"]) == ("Search", "Search here and below"), f
        a.key("f", mods=["ctrl"])
        sr.until("fields", lambda fs: [x["name"] for x in fs] == ["Filter"], "a filter again")

        # Leaving the box with Down leaves it showing what it filters by, and moves focus out;
        # moving a screen reader to it opens it again.
        a.type("b")
        a.wait(lambda s: s["names"] == ["banana.txt"], "filtered to b")
        sr.ask("events")
        a.key("Down")
        a.wait(lambda s: s["edit"] == "none" and s["cursor_shown"], "in the list")
        e = heard("object:state-changed:focused")
        focus = [(x["source"], x["detail1"]) for x in e if x["type"] == "object:state-changed:focused"]
        assert ("banana.txt", 1) in focus and ("Filter", 0) in focus, focus
        f = one("Filter")
        assert (f["text"], f["focused"]) == ("b", False), f
        assert sr.ask("focus_field Filter") is True
        a.wait(lambda s: s["edit"] == "filter:b", "the box opened through AT-SPI")
        sr.until("fields", lambda fs: fs[0]["focused"], "the box focused")
        a.key("Escape")
        a.wait(lambda s: s["edit"] == "none" and len(s["names"]) == 3, "the filter ended")
        sr.until("fields", lambda fs: fs == [], "the box gone")

        # Renaming: the field says what's renamed, starts with the name's stem selected, and
        # reads by word.
        a.key("Home")
        a.wait(lambda s: s["cursor"] == 0 and s["cursor_shown"], "on apple.txt")
        sr.ask("events")
        a.key("F2")
        a.wait(lambda s: s["edit"] == "rename:apple.txt", "renaming")
        e = heard("object:state-changed:focused")
        assert [x["source"] for x in e if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["Rename apple.txt"], e
        f = one("Rename")
        assert (f["text"], f["selections"], f["caret"]) == ("apple.txt", [[0, 5]], 5), f
        assert sr.ask("word Rename 1") == ["apple.", 0, 6], "a word and what follows it up to the next"
        # A row's field is on its row, where it's drawn, and its characters are in it.
        (rx, ry, rw, rh) = f["rect"]
        assert row_y(0) - 20 < ry < row_y(0) < ry + rh and rx < ROW_X < rx + rw, (f["rect"], row_y(0))
        assert all(rx < b[0] and b[0] + b[2] < rx + rw and ry <= b[1] and b[1] + b[3] <= ry + rh for b in f["boxes"]), f
        # Pointing at it finds the field, on top of the list; beside it, the list.
        assert sr.ask(f"at {ROW_X} {row_y(0)}") == "Rename apple.txt"
        assert sr.ask(f"at {ROW_X} {row_y(1)}") == "docs"
        a.shot("a11y-rename-field")

        # Moving the caret and selecting through AT-SPI is heard, and typing then replaces
        # what's selected, as on the keyboard.
        sr.ask("events")
        assert sr.ask("caret Rename 0") is True
        e = heard("object:text-caret-moved")
        assert [x["detail1"] for x in e if x["type"] == "object:text-caret-moved"] == [0], e
        assert any(x["type"] == "object:text-selection-changed" for x in e), e
        assert sr.ask("select_text Rename 0 5") is True
        sr.until("fields", lambda fs: fs[0]["selections"] == [[0, 5]], "selected through AT-SPI")
        a.type("pear")
        a.wait(lambda s: s["edit"] == "rename:pear.txt", "typed over the selection")
        assert one("Rename")["text"] == "pear.txt"
        a.key("Return")
        a.wait(lambda s: "pear.txt" in s["names"], "renamed")
        sr.until("fields", lambda fs: fs == [], "the field gone")

        # A name that can't be used keeps the field, and a screen reader hears why, which is
        # the field's description too, and that it's not a name that will do.
        a.key("F2")
        a.wait(lambda s: s["edit"] == "rename:pear.txt", "renaming again")
        f = sr.until("fields", lambda fs: [x["name"] for x in fs] == ["Rename pear.txt"], "the field")[0]
        assert f["description"] == "" and not f["invalid"], f
        sr.ask("events")
        a.key("a", mods=["ctrl"])
        a.type("apricot.txt")
        a.key("Return")
        a.wait(lambda s: s["name_error"] == "“apricot.txt” is already in this folder", "refused")
        e = heard("object:announcement")
        assert announced(e) == ["“apricot.txt” is already in this folder"], e
        assert not any(x["type"] == "object:property-change:accessible-description" for x in e), "heard once, not twice"
        f = one("Rename")
        assert (f["text"], f["description"], f["invalid"], f["focused"]) == ("apricot.txt", "“apricot.txt” is already in this folder", True, True), f
        # Typed into, a new reason is heard as the description changes.
        sr.ask("events")
        a.type("/")
        a.wait(lambda s: s["name_error"] == "A name can't contain “/”", "a new reason")
        e = heard("object:property-change:accessible-description")
        assert [x["source"] for x in e if x["type"] == "object:property-change:accessible-description"] == ["Rename pear.txt"], e
        assert announced(e) == [], "not announced as well"
        assert one("Rename")["description"] == "A name can't contain “/”"
        a.key("Escape")
        sr.until("fields", lambda fs: fs == [], "the field gone")

        # A new folder's name, set whole through AT-SPI, then made with Enter.
        a.key("n", mods=["ctrl", "shift"])
        a.wait(lambda s: s["edit"] == "newfolder:New Folder", "naming a new folder")
        assert one("New folder")["selections"] == [[0, 10]]
        assert sr.ask("set_text New Report") is True
        a.wait(lambda s: s["edit"] == "newfolder:Report", "named through AT-SPI")
        a.key("Return")
        a.wait(lambda s: "Report" in s["names"], "the folder made")

        # The typed path: all of it selected to start with, and replaced through AT-SPI.
        a.key("l", mods=["ctrl"])
        a.wait(lambda s: s["edit"].startswith("path:"), "typing a path")
        f = one("Path")
        assert (f["text"], f["selections"], f["focused"]) == (str(fs / "docs"), [[0, len(str(fs / "docs"))]], True), f
        assert f["description"] == "Enter a full path, starting with / or ~, or a server's address, like sftp://nas", f
        assert sr.ask(f"set_text Path {fs / 'other'}") is True
        a.wait(lambda s: s["edit"] == f"path:{fs / 'other'}", "the path set through AT-SPI")
        sr.ask("events")
        a.key("Return")
        a.wait(lambda s: s["names"] == ["x.txt"], "went there")
        e = heard("object:children-changed:remove")
        assert any(x["source"] == "other - Gannet" or x["source"] == "docs - Gannet" for x in e if x["type"].startswith("object:children-changed:remove")), e
        assert sr.ask("fields") == []
        a.close()
    finally:
        sr.stop()


def a11y_find(node, name, role=None):
    """The first part of a dumped window with that name (and role), looking all the way down."""
    if node["name"] == name and role in (None, node["role"]):
        return node
    for c in node.get("children", []):
        found = a11y_find(c, name, role)
        if found:
            return found
    return None


def a11y_focus(node):
    """The names of the parts that have the keyboard."""
    out = [node["name"]] if "focused" in node["states"] else []
    for c in node.get("children", []):
        out += a11y_focus(c)
    return out


def a11y_window(h, sr, args, extra_env=None, launcher_started=False):
    """Starts one of Gannet's other windows on the screen reader's buses, with its standard
    output kept, as the window says there what was picked."""
    a = App(h, None, launch=False, extra_env={"DBUS_SESSION_BUS_ADDRESS": sr.session.address, **(extra_env or {})})
    a.proc = subprocess.Popen(sandboxed(args), env=a.env, stderr=open(SCRATCH / "stderr.log", "a"), stdout=subprocess.PIPE)
    h.wait_window(10)
    # With no screen reader on, it stays off the accessibility bus, and doesn't start
    # at-spi-bus-launcher by asking it.
    time.sleep(0.5)
    assert sr.ask("apps") == [], "registered with no screen reader on"
    assert launcher_started or not sr.launcher_running(), "the window started at-spi-bus-launcher"
    sr.ask("events")
    sr.screen_reader(True)
    sr.until("apps", lambda x: x == ["Gannet"], "registered once a screen reader is on")
    # A window that opens with the keyboard says it's active, or a screen reader already
    # running doesn't turn to it, and the window opens in silence.
    heard = sr.until("events", lambda e: any(x["type"] == "window:activate" for x in e), "the window said to be active")
    assert any(x["type"] == "object:state-changed:focused" and x["detail1"] == 1 for x in heard), heard
    return a


def said(a):
    out, _ = a.proc.communicate(timeout=10)
    return out.decode()


@check
def a_screen_reader_can_read_and_walk_the_preview_window(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"a.png": png_bytes(4, 3), "b.txt": "one\ntwo\nthree\n", "c.md": "# hi"})
    sr = ScreenReader()
    try:
        a = a11y_window(h, sr, ["--preview", str(fs / "a.png")])
        # The file's name, its kind and what's shown, as words, with the picture's size.
        w = sr.until("dump [\"Preview\"]", lambda w: "4 × 3" in (a11y_find(w, "a.png", "document frame") or {}).get("description", ""), "the picture described")
        assert w["role"] == "frame" and w["name"] == "a.png - Preview", w
        doc = a11y_find(w, "a.png", "document frame")
        assert doc["description"].startswith("Picture, 4 × 3"), doc
        assert [c["name"] for c in doc["children"]] == ["a.png", "Picture", doc["description"].removeprefix("Picture, ")], doc
        assert a11y_focus(w) == ["a.png"], a11y_focus(w)
        prev, nxt = a11y_find(w, "Previous file"), a11y_find(w, "Next file")
        assert "enabled" not in prev["states"] and "enabled" in nxt["states"] and nxt["action"] == "click", (prev, nxt)
        a.shot("a11y-preview")

        # Next, through its action: the window's new name and the file's are heard, and what
        # it shows is said as text.
        sr.ask("events")
        assert sr.ask("do [\"Preview\", \"Next file\"]") is True
        w = sr.until("dump [\"Preview\"]", lambda w: w["name"] == "b.txt - Preview" and "3 lines" in (a11y_find(w, "b.txt", "document frame") or {}).get("description", ""), "the next file")
        assert a11y_focus(w) == ["b.txt"], a11y_focus(w)
        heard = sr.until("events", lambda e: any(x["type"] == "object:property-change:accessible-name" and x["source"] == "b.txt" for x in e), "the new name heard where the keyboard is")
        # F7 in a text: caret mode is announced, and the keyboard goes to the caret's line,
        # which is read as the caret moves.
        sr.ask("events")
        a.key("F7")
        heard = sr.until("events", lambda e: any(x.get("said") == "Caret mode on" for x in e), "caret mode on heard")
        line = sr.ask("caret_line Preview")
        assert line and (line["role"], line["text"], line["caret"], line["focused"], line["editable"]) == ("paragraph", "one", 0, True, False), line
        a.key("Down")
        a.key("Right", mods=["shift"])
        heard = sr.until("events", lambda e: any(x["type"] == "object:text-selection-changed" for x in e), "the selection heard")
        assert any(x["type"] == "object:text-caret-moved" for x in heard), heard
        line = sr.ask("caret_line Preview")
        assert (line["text"], line["caret"], line["selections"]) == ("two", 1, [[0, 1]]), line
        a.key("F7")
        sr.until("events", lambda e: any(x.get("said") == "Caret mode off" for x in e), "caret mode off heard")
        assert sr.ask("caret_line Preview") is None
        sr.ask("do [\"Preview\", \"Next file\"]")
        w = sr.until("dump [\"Preview\"]", lambda w: w["name"] == "c.md - Preview", "the last file")
        assert "enabled" not in a11y_find(w, "Next file")["states"], w
        assert sr.ask("do [\"Preview\", \"Previous file\"]") is True
        sr.until("dump [\"Preview\"]", lambda w: w["name"] == "b.txt - Preview", "back a file")

        # Close closes it.
        assert sr.ask("do [\"Preview\", \"Close\"]") is True
        a.proc.wait(5)
        sr.until("apps", lambda x: x == [], "gone with the window")
    finally:
        sr.stop()


@check
def a_screen_reader_can_use_the_open_and_save_dialogs(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"docs/a.txt": "a", "docs/b.png": png_bytes(4, 4), "docs/sub/x.png": png_bytes(4, 4)})
    docs = fs / "docs"
    sr = ScreenReader()
    try:
        # Save: a dialog named for the request and the folder, with the name to save as where
        # the keyboard is, the file types, the file list as in the main window, and the buttons.
        a = a11y_window(h, sr, ["--choose", "save", "--title", "Save the report", "--folder", str(docs), "--name", "report.txt", "--filter", "Text", "--glob", "*.txt", "--filter", "All files", "--glob", "*"])
        w = sr.until("dump [\"Save the report\"]", lambda w: [r["name"] for r in a11y_find(w, "docs", "table")["children"]] == ["sub", "a.txt"], "the rows")
        assert w["role"] == "dialog" and w["name"] == "Save the report - docs", w
        name = a11y_find(w, "Name", "entry")
        assert name and "editable" in name["states"] and a11y_focus(w) == ["Name"], (name, a11y_focus(w))
        types = a11y_find(w, "File type", "list")
        assert [(t["name"], "selected" in t["states"]) for t in types["children"]] == [("Text", True), ("All files", False)], types
        assert "enabled" in a11y_find(w, "Save", "button")["states"] and a11y_find(w, "Cancel", "button"), w
        a.shot("a11y-chooser-save")
        # Picking a file type through the list shows its files.
        assert sr.ask("select [\"Save the report\", \"File type\", 1]") is True
        a.wait(lambda s: s["chooser"]["filter"] == 1 and s["names"] == ["sub", "a.txt", "b.png"], "every file")
        sr.until("dump [\"Save the report\"]", lambda w: "selected" in a11y_find(w, "All files")["states"], "the type picked heard")
        # A row moved to takes the keyboard from the name, as a click does.
        sr.ask("events")
        assert sr.ask("grab [\"Save the report\", \"docs\", \"a.txt\"]") is True
        a.wait(lambda s: not s["chooser"]["name_focused"] and s["cursor"] == 1, "the keyboard in the list")
        sr.until("dump [\"Save the report\"]", lambda w: a11y_focus(w) == ["a.txt"], "focus on a.txt")
        # The list's Name heading shares its name.
        assert sr.ask("grab [\"Save the report\", \"Name@entry\"]") is True
        a.wait(lambda s: s["chooser"]["name_focused"], "the keyboard back in the name")
        sr.until("dump [\"Save the report\"]", lambda w: a11y_focus(w) == ["Name"], "focus back on the name")
        # Saving onto a file that's there asks first, in an alert the screen reader hears, and
        # the Save dialog behind it can't be used.
        a.key("a", mods=("ctrl",))
        a.type("a.txt")
        sr.ask("events")
        assert sr.ask("do [\"Save the report\", \"Save\"]") is True
        a.wait(lambda s: s["dialog"] == "replace", "asked about replacing")
        ask = "Replace “a.txt”?"
        w = sr.until("dump [\"Save the report\"]", lambda w: a11y_find(w, ask, "alert"), "the alert")
        alert = a11y_find(w, ask, "alert")
        assert alert["description"] == "It's already in “docs”. Replacing it overwrites what's there." and [c["name"] for c in alert["children"]] == ["Replace", "Cancel"], alert
        assert "enabled" not in a11y_find(w, "File type", "list")["states"], "the bar is behind the alert"
        # The keyboard moving into it reads it; it isn't announced as well.
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:focused" and x["detail1"] == 1 for x in e), "the keyboard moving in")
        assert [x["source"] for x in heard if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["Cancel"] and announced(heard) == [], heard
        assert sr.ask("select [\"Save the report\", \"File type\", 0]") is False, "behind the alert"
        assert sr.ask(f"do {json.dumps(['Save the report', ask, 'Cancel'])}") is True
        a.wait(lambda s: s["dialog"] == "" and s["chooser"], "kept the dialog open")
        a.key("a", mods=("ctrl",))
        a.type("report.txt")
        # The name reads and edits as the main window's fields do: typing through AT-SPI
        # changes it, and the change is heard.
        f = sr.ask("fields")
        assert [(x["name"], x["text"], x["editable"], "EditableText" in x["interfaces"], len(x["boxes"])) for x in f] == [("Name", "report.txt", True, True, 10)], f
        assert all(b[2] > 0 for b in f[0]["boxes"]), f[0]["boxes"]
        sr.ask("events")
        assert sr.ask("insert Name 6 -final") is True
        a.wait(lambda s: s["chooser"]["name"] == "report-final.txt", "the name typed into through AT-SPI")
        heard = sr.until("events", lambda e: any(x["type"].startswith("object:text-changed:insert") for x in e), "the typing heard")
        assert [(x["text"], x["detail1"], x["source"]) for x in heard if x["type"].startswith("object:text-changed:insert")] == [("-final", 6, "Name")], heard
        # Save, through its action.
        assert sr.ask("do [\"Save the report\", \"Save\"]") is True
        out = said(a)
        assert out.startswith("accept\n") and f"uri {uri(docs / 'report-final.txt')}" in out, out

        # Open: what's picked is said, and Cancel cancels.
        sr.screen_reader(False)
        sr.until("apps", lambda x: x == [], "off")
        a = a11y_window(h, sr, ["--choose", "open", "--folder", str(docs)], launcher_started=True)
        w = sr.until("dump [\"Open File\"]", lambda w: a11y_find(w, "Choose a file to open", "label"), "what to do")
        assert w["role"] == "dialog" and "enabled" not in a11y_find(w, "Open", "button")["states"], w
        assert sr.ask("grab [\"Open File\", \"docs\", \"b.png\"]") is True
        a.wait(lambda s: s["cursor"] == 2 and s["cursor_shown"], "the cursor on b.png")
        sr.until("dump [\"Open File\"]", lambda w: a11y_find(w, "“b.png”", "label") and "enabled" in a11y_find(w, "Open", "button")["states"], "b.png picked, and Open usable")
        a.shot("a11y-chooser-open")
        assert sr.ask("do [\"Open File\", \"Cancel\"]") is True
        assert said(a) == "cancel\n"
    finally:
        sr.stop()


@check
def a_screen_reader_can_pick_an_app_in_open_with(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    share, _ = stand_in_apps()
    config = SCRATCH / "client/config"
    config.mkdir(parents=True, exist_ok=True)
    (config / "mimeapps.list").write_text("[Default Applications]\ntext/markdown=marked.desktop\n")
    (SCRATCH / "state.json.openwith").unlink(missing_ok=True)
    sr = ScreenReader()
    try:
        a = a11y_window(h, sr, ["--open-with", "--what", "“notes.md”", "--type", "text/markdown", "--offer-always"], {"XDG_DATA_DIRS": str(share)})
        title = "Open “notes.md” with"
        w = sr.until(f"dump {json.dumps([title])}", lambda w: a11y_find(w, "Apps", "list") and a11y_find(w, "Apps", "list")["children"], "the apps")
        assert w["role"] == "dialog" and w["name"] == title, w
        apps = a11y_find(w, "Apps", "list")["children"]
        assert [(x["role"], x["name"], x["description"]) for x in apps] == [("heading", "For Markdown document", ""), ("list item", "Marked", "Default"), ("list item", "Writer", ""), ("heading", "Other apps", ""), ("list item", "Paint", ""), ("list item", "Unzipper", "")], apps
        assert a11y_focus(w) == ["Marked"] and "selected" in apps[1]["states"], (a11y_focus(w), apps[1])
        search = a11y_find(w, "Search apps", "entry")
        assert search and "editable" in search["states"], search
        always = a11y_find(w, "Always use for Markdown document files", "check box")
        assert always and "checked" not in always["states"] and always["action"] == "toggle", always
        a.shot("a11y-open-with")

        # Moving to an app picks it, and the move is heard.
        sr.ask("events")
        assert sr.ask(f"grab {json.dumps([title, 'Apps', 'Writer'])}") is True
        wait_open_with(lambda s: s["picked"] == "writer.desktop", "Writer picked")
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:focused" and x["detail1"] == 1 for x in e), "focus heard")
        assert [x["source"] for x in heard if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["Writer"], heard
        # So does selecting one through the list.
        assert sr.ask(f"select {json.dumps([title, 'Apps', 4])}") is True
        wait_open_with(lambda s: s["picked"] == "paint.desktop", "Paint picked")
        assert sr.ask(f"select {json.dumps([title, 'Apps', 0])}") is False, "a heading can't be picked"
        # A search narrows the list, and the apps that went are heard going.
        sr.ask("events")
        a.type("wri")
        wait_open_with(lambda s: s["picked"] == "writer.desktop", "the search")
        w = sr.until(f"dump {json.dumps([title])}", lambda w: [x["name"] for x in a11y_find(w, "Apps", "list")["children"]] == ["For Markdown document", "Writer"], "the list narrowed")
        assert a11y_focus(w) == ["Writer"], a11y_focus(w)
        heard = sr.until("events", lambda e: any(x["type"].startswith("object:children-changed:remove") for x in e), "the apps going heard")
        a.key("Escape")
        wait_open_with(lambda s: s["search"] == "", "the search cleared")
        # Typing in the search through AT-SPI narrows the list as typing does, and is heard.
        sr.ask("events")
        assert sr.ask("set_text Search pai") is True
        wait_open_with(lambda s: s["search"] == "pai" and s["picked"] == "paint.desktop", "searched through AT-SPI")
        heard = sr.until("events", lambda e: any(x["type"].startswith("object:text-changed:insert") for x in e), "the typing heard")
        assert [x["text"] for x in heard if x["type"].startswith("object:text-changed:insert")] == ["pai"], heard
        f = sr.ask("fields")
        assert [(x["name"], x["text"], x["caret"], len(x["boxes"])) for x in f] == [("Search apps", "pai", 3, 3)], f
        assert all(b[2] > 0 for b in f[0]["boxes"]), f[0]["boxes"]
        assert sr.ask("delete Search 0 3") is True
        wait_open_with(lambda s: s["search"] == "", "the search emptied through AT-SPI")
        assert sr.ask(f"grab {json.dumps([title, 'Apps', 'Writer'])}") is True
        wait_open_with(lambda s: s["picked"] == "writer.desktop", "Writer picked again")
        # Always use it, then Open, through their actions. The keyboard stays on the app, as
        # Space ticks it, so the tick is announced.
        sr.ask("events")
        assert sr.ask(f"do {json.dumps([title, 'Always use for Markdown document files'])}") is True
        wait_open_with(lambda s: s["always"], "ticked")
        sr.until(f"dump {json.dumps([title])}", lambda w: "checked" in a11y_find(w, "Always use for Markdown document files")["states"], "the tick heard")
        heard = sr.until("events", lambda e: announced(e), "the tick announced")
        assert announced(heard) == ["Always use for Markdown document files, checked"], heard
        assert sr.ask(f"do {json.dumps([title, 'Open'])}") is True
        assert said(a) == "open writer.desktop\nalways\n"
    finally:
        sr.stop()


def find(o, role, name=None):
    """The first part in a dump of that role, and name if given."""
    if o["role"] == role and (name is None or o["name"] == name):
        return o
    for c in o.get("children", []):
        if (f := find(c, role, name)) is not None:
            return f
    return None


def announced(heard):
    return [x["said"] for x in heard if x["type"] == "object:announcement"]


@check
def a_screen_reader_can_use_menus_and_dialogs(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"docs/a.txt": "a", "docs/b.txt": "old", "other/b.txt": "new"})
    media = SCRATCH / "media"
    shutil.rmtree(media, ignore_errors=True)
    tree(media, {"SECRETS/diary.txt": "dear diary"})
    disks = StandIn(media)
    sr = ScreenReader()
    try:
        disks.say("drive Stick Kingston-1234", "luks sdb2 Stick hunter2 SECRETS")
        a = App(h, fs / "docs", extra_env={"DBUS_SESSION_BUS_ADDRESS": sr.session.address, **disks.env})
        a.wait(lambda s: s["names"] == ["a.txt", "b.txt"], "listed")
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered")
        w = " - Gannet"

        # The menu: its items, with their shortcuts, and the one the keyboard is on. What's
        # behind it can't be used.
        a.key("Down")
        a.wait(lambda s: s["cursor_shown"], "the cursor on a.txt")
        sr.ask("events")
        a.key("Menu")
        a.wait(lambda s: s["menu"], "the menu")
        d = sr.until(f'dump ["{w}"]', lambda d: find(d, "menu") is not None, "the menu")
        menu = find(d, "menu")
        items = {i["name"]: i for i in menu["children"]}
        assert items["Copy"]["role"] == "menu item" and items["Copy"]["description"] == "Ctrl+C" and items["Copy"]["action"] == "click", items["Copy"]
        assert [i["role"] for i in menu["children"]].count("separator") == 2, "where each group ends"
        assert "Undo" not in items and "Paste" not in items, "what's done to a file, not in the folder"
        assert "focused" in items["Open"]["states"], "the keyboard is on the first item"
        files = find(d, "table", "docs")
        assert "enabled" not in files["states"] and all("enabled" not in r["states"] for r in files["children"]), "the list is behind the menu"
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:focused" and x["detail1"] == 1 for x in e), "focus moves into the menu")
        assert [x["source"] for x in heard if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["Open"], heard
        assert sr.ask("focus_row 1") is False, "a row behind the menu"
        assert "enabled" not in find(d, "column header", "Name")["states"] and all("enabled" not in c["states"] for c in find(d, "list", "Path")["children"]), "the headings and path bar are behind it too"
        assert sr.ask("heading 0") is False and sr.ask("crumb 0") is False, "nor can they be used"
        # With nothing selected, the folder's menu: Sort by is a menu of its own, which opens.
        a.key("Escape")
        a.wait(lambda s: not s["menu"], "closed")
        a.key("Escape")
        a.wait(lambda s: s["selected"] == [], "nothing selected")
        a.key("Menu")
        a.wait(lambda s: s["menu"] and s["menu_items"][0] == "Paste", "the folder's menu")
        d = sr.until(f'dump ["{w}"]', lambda d: find(d, "menu item", "Paste") is not None, "the folder's menu")
        sort = find(d, "menu", "Sort by")
        assert "expandable" in sort["states"] and "expanded" not in sort["states"], sort
        assert sr.ask(f'do ["{w}", "", "Sort by"]') is True
        a.wait(lambda s: s["submenu"] == ["Name", "Size", "Modified"] and s["submenu_at"] == "Name", "its submenu, on the sort in use")
        d = sr.until(f'dump ["{w}"]', lambda d: "expanded" in find(d, "menu", "Sort by")["states"], "expanded")
        name = find(d, "radio menu item", "Name")
        assert "checked" in name["states"] and "checked" not in find(d, "radio menu item", "Size")["states"], name
        a.shot("a11y-menu-sort-by")
        a.key("Left")
        a.wait(lambda s: s["menu"] and s["submenu"] is None, "only the submenu closed")
        # Moving to an item picks it, and its action chooses it.
        assert sr.ask(f'grab ["{w}", "", "Show hidden files"]') is True
        sr.until(f'dump ["{w}"]', lambda d: "focused" in find(d, "menu item", "Show hidden files")["states"], "picked")
        assert sr.ask(f'do ["{w}", "", "Show hidden files"]') is True
        a.wait(lambda s: s["hidden"] and not s["menu"], "chosen, and the menu closed")
        t = sr.until("tree", lambda t: t["focus"] == ["a.txt"], "the keyboard back on the row")
        a.shot("a11y-menu-chosen")
        # a.txt selected again, as it was before the folder's menu.
        a.key("space", mods=["ctrl"])
        a.wait(lambda s: s["selected"] == ["a.txt"], "a.txt selected again")

        # A confirmation is an alert: what it asks, what it says under that, its buttons and the
        # one Enter presses, which has the keyboard. The keyboard moving into it reads it, so it
        # isn't announced as well, which read it twice.
        sr.ask("events")
        a.key("Delete", mods=("shift",))
        a.wait(lambda s: s["dialog"] == "delete", "asks")
        ask = "Delete “a.txt” for good?"
        d = sr.until(f'dump ["{w}"]', lambda d: find(d, "alert") is not None, "the alert")
        alert = find(d, "alert")
        assert alert["name"] == ask and alert["description"] == "This can't be undone." and "modal" in alert["states"], alert
        buttons = {b["name"]: b for b in alert["children"]}
        assert list(buttons) == ["Delete", "Cancel"], buttons
        assert {"focused", "default", "enabled"} <= set(buttons["Cancel"]["states"]) and "default" not in buttons["Delete"]["states"], buttons
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:focused" and x["detail1"] == 1 for x in e), "the keyboard moving in")
        assert [x["source"] for x in heard if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["Cancel"], heard
        assert announced(heard) == [], announced(heard)
        assert any(x["type"] == "object:state-changed:sensitive" and x["detail1"] == 0 and x["source"] == "docs" for x in heard), f"the list was said to be unavailable: {heard}"
        a.shot("a11y-delete-alert")
        assert sr.ask("focus_row 1") is False and sr.ask("select_row 1") is False, "behind the alert"
        assert sr.ask(f'do ["{w}", "{ask}", "Cancel"]') is True
        a.wait(lambda s: s["dialog"] == "", "cancelled")
        t = sr.until("tree", lambda t: t["focus"] == ["a.txt"], "the keyboard back on the row")
        assert (fs / "docs/a.txt").exists()
        a.key("Delete", mods=("shift",))
        a.wait(lambda s: s["dialog"] == "delete", "asks again")
        sr.until(f'dump ["{w}"]', lambda d: find(d, "alert") is not None, "the alert")
        # The next dialog's buttons are new objects, though they take these ones' places: a
        # screen reader that kept one read the clash under this alert's name.
        assert sr.ask(f'keep_part ["{w}", "{ask}", "Cancel"]') == "Cancel"
        assert sr.ask(f'do ["{w}", "{ask}", "Delete"]') is True
        a.wait(lambda s: s["dialog"] == "" and s["names"] == ["b.txt"], "deleted")

        # The clash a paste meets asks whether to replace, with a box to answer the rest the
        # same way.
        a.key("l", mods=("ctrl",))
        a.type(str(fs / "other"))
        a.key("Return")
        a.wait(lambda s: s["names"] == ["b.txt"] and s["dir"] == str(fs / "other"), "the other folder")
        a.key("Down")
        a.key("c", mods=("ctrl",))
        time.sleep(0.1)
        a.key("Left", mods=("alt",))
        a.wait(lambda s: s["dir"] == str(fs / "docs"), "back")
        sr.ask("events")
        a.key("v", mods=("ctrl",))
        a.wait(lambda s: s["dialog"] == "conflict", "the clash")
        ask = "“b.txt” is already here"
        d = sr.until(f'dump ["{w}"]', lambda d: find(d, "alert", ask) is not None, "the clash's alert")
        alert = find(d, "alert", ask)
        assert [c["name"] for c in alert["children"]] == ["Do the same for the rest", "Replace", "Skip", "Keep both", "Cancel"], alert
        assert alert["description"] == "Replace trashes the old one. Keep both renames the new one.", alert
        check_box = find(alert, "check box")
        assert "checked" not in check_box["states"] and check_box["action"] == "toggle", check_box
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:focused" and x["detail1"] == 1 for x in e), "the keyboard moving in")
        assert [x["source"] for x in heard if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["Skip"] and announced(heard) == [], heard
        assert "error" in sr.ask("kept"), "the last alert's Cancel answers for the clash's Skip"
        # For a moment it takes no answer, but it isn't said to be unavailable: "grayed" would be
        # read, and its end never heard.
        assert all("enabled" in c["states"] for c in alert["children"]), alert
        a.shot("a11y-clash")
        time.sleep(0.45)  # A new clash takes no answer for a moment.
        sr.ask("events")
        assert sr.ask(f'do ["{w}", "{ask}", "Do the same for the rest"]') is True
        sr.until(f'dump ["{w}"]', lambda d: "checked" in find(d, "check box")["states"], "ticked")
        # The keyboard is on Skip, and a screen reader only reads a tick of the part with the
        # keyboard, so it's announced.
        heard = sr.until("events", lambda e: announced(e), "the tick announced")
        assert announced(heard) == ["Do the same for the rest, checked"], heard
        assert sr.ask(f'do ["{w}", "{ask}", "Replace"]') is True
        a.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0, "replaced")
        assert (fs / "docs/b.txt").read_text() == "new"

        # The rename dialog's fields are entries, and its names say what they become.
        (fs / "docs/c.txt").write_text("c")
        a.wait(lambda s: "c.txt" in s["names"], "c.txt")
        a.key("a", mods=("ctrl",))
        a.key("F2")
        a.wait(lambda s: s["dialog"].startswith("rename-many"), "the rename dialog")
        a.type(".txt")
        # Replace, through EditableText, which gives it the keyboard as clicking it does.
        assert sr.ask("set_text Replace .md") is True
        d = sr.until(f'dump ["{w}"]', lambda d: find(d, "dialog", "Rename 2 items") is not None and "focused" in find(d, "entry", "Replace with")["states"], "the rename dialog")
        dialog = find(d, "dialog", "Rename 2 items")
        assert [(c["role"], c["name"]) for c in dialog["children"]] == [("entry", "Find"), ("entry", "Replace with"), ("list", "Names"), ("button", "Rename"), ("button", "Cancel")], dialog
        assert [(n["name"], n["description"]) for n in find(dialog, "list", "Names")["children"]] == [("b.txt", "becomes “b.md”"), ("c.txt", "becomes “c.md”")]
        assert dialog["description"] == "2 items will be renamed", dialog
        a.shot("a11y-rename-many")
        assert sr.ask(f'do ["{w}", "Rename 2 items", "Rename"]') is True
        a.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0 and s["names"] == ["b.md", "c.md"], "renamed")

        # The drive-unlock prompt: the passphrase, which is never read out, has the keyboard,
        # and a wrong one is announced. It can be typed over AT-SPI, as dictation or a password
        # filler would, but never cut out or pasted in that way.
        s = a.wait(lambda s: place_flags(s, "8.0 GB Volume") == {"locked", "eject"}, "the locked drive")
        click_place(a, s, "8.0 GB Volume")
        a.wait(lambda s: s["dialog"] == "unlock", "asked for the passphrase")
        ask = "Unlock “8.0 GB Volume”"
        d = sr.until(f'dump ["{w}"]', lambda d: find(d, "dialog", ask) is not None, "the prompt")
        dialog = find(d, "dialog", ask)
        assert dialog["description"] == "It's encrypted. Type its passphrase to open it.", dialog
        phrase = find(dialog, "password text")
        assert phrase["name"] == "Passphrase" and {"focused", "editable"} <= set(phrase["states"]), phrase
        sr.ask("events")
        # Each waits for the last to show, as offsets are counted in the text as last shown.
        def dots(text, caret, what):
            sr.until("fields", lambda f: any(x["name"] == "Passphrase" and x["text"] == text and x["caret"] == caret for x in f), what)
        assert sr.ask("set_text Passphrase nape") is True, "typed over AT-SPI"
        dots("••••", 4, "set")
        assert sr.ask("insert Passphrase 4 x") is True
        dots("•••••", 5, "inserted")
        assert sr.ask("delete Passphrase 1 2") is True
        dots("••••", 1, "deleted")
        assert sr.ask("caret Passphrase 4") is True
        dots("••••", 4, "the caret moved")
        assert sr.ask("caret Passphrase 1") is True
        dots("••••", 1, "the caret back")
        assert sr.ask("cut Passphrase 0 4") is False and sr.ask("paste Passphrase 0") is False, "never cut out or pasted in"
        a.type("o")
        a.key("Return")
        a.wait(lambda s: s["dialog"] == "unlock-again", "told it's wrong", timeout=10)
        heard = sr.until("events", lambda e: "That passphrase isn't right. Try again." in announced(e), "the wrong passphrase announced")
        assert not any(w in t for t in announced(heard) for w in ("nope", "nape", "npex", "nopex")), heard
        # Announced only: as a description change too, it was read twice, and a screen reader
        # reading the changes in turn could end on an "Unlocking…" that was over.
        assert not any(x["type"] == "object:property-change:accessible-description" and x["source"] == ask for x in heard), heard
        a.shot("a11y-unlock-wrong")
        assert sr.ask("set_text Passphrase hunter2") is True
        assert sr.ask(f'do ["{w}", "{ask}", "Unlock"]') is True
        a.wait(lambda s: s["dialog"] == "" and s["dir"] == str(media / "SECRETS"), "unlocked and opened", timeout=10)
        a.close()
    finally:
        sr.stop()
        disks.stop()


@check
def pin_and_drive_menus_open_from_the_keyboard_and_a_screen_reader(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"docs/a.txt": "a", "pins/Projects/p": "p", "pins/Notes/n": "n"})
    media = SCRATCH / "media"
    shutil.rmtree(media, ignore_errors=True)
    tree(media, {"PHOTOS/beach.png": png_bytes(10, 10)})
    disks = StandIn(media)
    sr = ScreenReader()
    try:
        disks.say("drive Stick Kingston-1234", "fs sdb1 Stick PHOTOS")
        env = {"DBUS_SESSION_BUS_ADDRESS": sr.session.address, **disks.env}
        conf = bookmarks_file(App(h, fs / "docs", launch=False, extra_env=env))
        conf.parent.mkdir(parents=True, exist_ok=True)
        conf.write_text("".join((fs / "pins" / n).as_uri() + "\n" for n in ["Projects", "Notes"]))
        a = App(h, fs / "docs", extra_env=env)
        s = a.wait(lambda s: s["names"] == ["a.txt"] and "Notes" in s["places"] and place_flags(s, "PHOTOS") == {"eject"}, "listed, with the pins and the drive")
        assert s["side_focus"] == -1

        # F6 gives the sidebar the keyboard, on the first place, as the folder showing isn't
        # one. Up and Down move along it, and Shift+F10 opens a pin's menu under it.
        a.key("Down")
        a.wait(lambda s: s["cursor_shown"], "the cursor on a.txt")
        a.key("F6")
        a.wait(lambda s: s["side_focus"] == 0, "the sidebar has the keyboard")
        # Home can't be unpinned.
        a.key("Menu")
        assert a.wait(lambda s: s["menu"], "Home's menu")["menu_items"] == ["Open", "Open in new tab"]
        a.key("Escape")
        a.wait(lambda s: not s["menu"], "closed")
        projects = place_index(s, "Projects")
        a.key(*["Down"] * projects)
        a.wait(lambda s: s["side_focus"] == projects, "on the pin")
        a.shot("sidebar-keyboard")
        a.key("F10", mods=("shift",))
        assert a.wait(lambda s: s["menu"], "the pin's menu")["menu_items"] == ["Open", "Open in new tab", "Unpin"]
        a.shot("pin-menu-from-the-keyboard")
        a.key("Down", "Down", "Return")
        s = a.wait(lambda s: "Projects" not in s["places"] and not s["menu"], "unpinned")
        assert "Projects" not in conf.read_text() and (fs / "pins/Projects/p").exists()
        assert s["side_focus"] == projects, "the keyboard stays in the sidebar"
        # A drive's menu, by the Menu key: Open mounts it.
        photos = place_index(s, "PHOTOS")
        a.key("End")
        a.wait(lambda s: s["side_focus"] == len(s["places"]) - 1, "the last place")
        a.key(*["Up"] * (len(s["places"]) - 1 - photos))
        a.wait(lambda s: s["side_focus"] == photos, "on the drive")
        a.key("Menu")
        assert a.wait(lambda s: s["menu"], "the drive's menu")["menu_items"] == ["Open", "Unmount", "Eject", "Format…"]
        a.shot("drive-menu-from-the-keyboard")
        a.key("Return")
        a.wait(lambda s: "mounted" in place_flags(s, "PHOTOS") and s["dir"] == str(media / "PHOTOS"), "mounted and opened", timeout=10)
        # Escape gives the keyboard back to the list.
        a.key("Escape")
        a.wait(lambda s: s["side_focus"] == -1, "back to the list")

        # A screen reader hears the place the keyboard is on.
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered")
        sr.until("tree", lambda t: "PHOTOS" in t["places"], "the places")
        sr.ask("events")
        a.key("F6")
        t = sr.until("tree", lambda t: t["place_focus"] == ["PHOTOS"], "the keyboard on the drive showing")
        assert t["focus"] == [], t
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:focused" and x["detail1"] == 1 for x in e), "the focus heard")
        assert [x["source"] for x in heard if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["PHOTOS"], heard
        a.key("Escape")
        sr.until("tree", lambda t: t["place_focus"] == [], "back to the list")

        # A place with a menu has a second action that opens it, and one without, as Connect… is,
        # has only Open.
        t = sr.ask("tree")
        connect, notes, photos = (t["places"].index(n) for n in ["Connect…", "Notes", "PHOTOS"])
        assert sr.ask(f"place_actions {connect}") == [["activate", "Open", "Open", ""]]
        assert sr.ask(f"place_actions {notes}") == [["activate", "Open", "Open", ""], ["menu", "Show menu", "Show menu", "Shift+F10"]]
        assert len(sr.ask(f"place_actions {photos}")) == 2
        assert sr.ask(f"place_do {connect} 1") is False
        sr.ask("events")
        assert sr.ask(f"place_do {notes} 1") is True
        assert a.wait(lambda s: s["menu"], "the pin's menu")["menu_items"] == ["Open", "Open in new tab", "Unpin"]
        # Read as it opens, from its first item, as the list's menu is.
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:focused" and x["detail1"] == 1 for x in e), "focus moves into the menu")
        assert [x["source"] for x in heard if x["type"] == "object:state-changed:focused" and x["detail1"] == 1] == ["Open"], heard
        a.shot("a11y-pin-menu")
        w = " - Gannet"
        assert sr.ask(f'do ["{w}", "", "Unpin"]') is True
        a.wait(lambda s: "Notes" not in s["places"] and not s["menu"], "unpinned")
        assert conf.read_text().strip() == ""
        # And a drive's: Unmount.
        t = sr.until("tree", lambda t: "Notes" not in t["places"], "the pin gone")
        photos = t["places"].index("PHOTOS")
        assert sr.ask(f"place_do {photos} 1") is True
        assert a.wait(lambda s: s["menu"], "the drive's menu")["menu_items"] == ["Open", "Open in new tab", "Unmount", "Eject", "Format…"]
        assert sr.ask(f'do ["{w}", "", "Unmount"]') is True
        a.wait(lambda s: place_flags(s, "PHOTOS") == {"eject"}, "unmounted", timeout=10)
        a.close()
    finally:
        sr.stop()
        disks.stop()


PORTAL = ["org.freedesktop.impl.portal.desktop.gannet", "/org/freedesktop/portal/desktop", "org.freedesktop.impl.portal.FileChooser"]


class Portal:
    """Gannet's file chooser backend on a private bus, started by the bus from its service
    file, as xdg-desktop-portal's calls would start it."""

    def __init__(self, h, extra_env=None):
        self.h = h
        self.watch = App(h, None, launch=False, extra_env=extra_env)
        # Not --die-with-parent, for the same reason as the "Show in folder" service.
        service = "[D-BUS Service]\nName=org.freedesktop.impl.portal.desktop.gannet\nExec=" + " ".join(sandboxed(["--file-chooser-service"], die_with_parent=False)) + "\n"
        self.bus = PrivateBus({"org.freedesktop.impl.portal.desktop.gannet.service": service}, env=self.watch.env)
        self.n = 0

    def ask(self, method, title, **options):
        """Starts a request, which is answered when the window closes, and waits for the window."""
        self.n += 1
        # The last window's state would otherwise pass for this one's.
        self.watch.state_file.unlink(missing_ok=True)
        args = []
        for k, (sig, *v) in options.items():
            args += [k, sig, *[str(x) for x in v]]
        cmd = ["busctl", f"--address={self.bus.address}", "--timeout=60", "--json=short", "call", *PORTAL, method, "osssa{sv}", f"/org/freedesktop/portal/desktop/request/1_1/t{self.n}", "test.app", "", title, str(len(options)), *args]
        self.call = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.h.wait_window(10)
        return self.watch

    def answer(self):
        out, err = self.call.communicate(timeout=20)
        assert self.call.returncode == 0, err
        data = json.loads(out)["data"]
        results = {k: v["data"] for k, v in data[1].items()}
        return data[0], results

    def stop(self):
        if getattr(self, "call", None) and self.call.poll() is None:
            self.call.kill()
        self.bus.stop()


def ay(path):
    """A path as the portal sends it: bytes ending in a NUL."""
    b = str(path).encode() + b"\0"
    return ("ay", len(b), *b)


def uri(p):
    return f"file://{quote(str(p))}"


def center(r):
    return r[0] + r[2] // 2, r[1] + r[3] // 2


def bar(a, part):
    """The middle of a part of the chooser's bar, once it's drawn at the window's full size."""
    s = a.wait(lambda s: s["chooser"]["accept"][0] + s["chooser"]["accept"][2] == 1280 - 14, "the bar at full size")
    return center(s["chooser"][part])


@check
def open_and_save_dialogs_for_other_programs(h):
    fs = fresh_fs()
    tree(fs, {"docs/a.txt": "a", "docs/b.png": png_bytes(4, 4), "docs/c.PNG": png_bytes(4, 4), "docs/sub/x.png": png_bytes(4, 4), "docs/notes.md": "# hi"})
    docs = fs / "docs"
    p = Portal(h)
    try:
        # Open: the filter shows pictures and folders, and switching it shows the rest.
        a = p.ask("OpenFile", "Open a picture", multiple=("b", "true"), current_folder=ay(docs),
                  filters=("a(sa(us))", 2, "Pictures", 2, 0, "*.png", 1, "image/jpeg", "All files", 1, 0, "*"))
        s = a.wait(lambda s: s["dir"] == str(docs) and not s["loading"] and s["chooser"], "the chooser on docs")
        assert s["names"] == ["sub", "b.png", "c.PNG"], s["names"]
        assert s["chooser"]["filter"] == 0 and not s["chooser"]["can_accept"], s["chooser"]
        assert not any(pl.split("|")[0] == "Trash" for pl in s["places"]), "no Trash in a chooser"
        a.shot("chooser-open")
        a.click(*bar(a, "filter_box"))
        a.wait(lambda s: s["menu"], "the file-type list")
        a.shot("chooser-filter-menu")
        a.key("Down")
        a.key("Return")
        s = a.wait(lambda s: s["chooser"]["filter"] == 1 and s["names"] == ["sub", "a.txt", "b.png", "c.PNG", "notes.md"], "every file")
        a.key("Down", "Down", "Down")
        a.key("Down", mods=["shift"])
        s = a.wait(lambda s: s["selected"] == ["b.png", "c.PNG"] and s["chooser"]["can_accept"], "two picked")
        a.shot("chooser-open-picked")
        a.key("Return")
        code, r = p.answer()
        assert code == 0 and r["uris"] == [uri(docs / "b.png"), uri(docs / "c.PNG")], (code, r)
        assert r["current_filter"] == ["All files", [[0, "*"]]], r

        # Escape cancels.
        a = p.ask("OpenFile", "Open", current_folder=ay(docs))
        a.wait(lambda s: s["dir"] == str(docs) and s["chooser"], "a second chooser")
        a.key("Escape")
        assert p.answer() == (1, {}), "cancelled"

        # In a Save dialog, / is part of the name, and Ctrl+F still searches below.
        a = p.ask("SaveFile", "Save", current_folder=ay(docs), current_name=("s", "new.txt"))
        a.wait(lambda s: s["chooser"] and s["chooser"]["name_focused"] and not s["loading"], "a save chooser to search from")
        a.type("/")
        a.wait(lambda s: "/" in s["chooser"]["name"] and s["edit"] == "none", "/ typed into the name")
        a.key("f", mods=["ctrl"])
        a.type("x.png")
        s = a.wait(lambda s: s["searching"] and s["found"] and s["found"]["complete"] and s["names"] == ["x.png"], "found from the dialog")
        assert s["locations"] == ["docs/sub"], s["locations"]
        a.shot("chooser-search")
        a.key("Escape")
        a.wait(lambda s: not s["searching"] and s["found"] is None, "the search ended")
        a.key("Escape")
        assert p.answer() == (1, {}), "cancelled from a search"

        # A folder opens on Enter, and Enter on a file picks it.
        a = p.ask("OpenFile", "Open", current_folder=ay(docs))
        a.wait(lambda s: s["dir"] == str(docs) and s["names"][0] == "sub", "the folder")
        a.key("Down")
        a.key("Return")
        a.wait(lambda s: s["dir"] == str(docs / "sub") and s["names"] == ["x.png"], "into sub")
        a.key("Down")
        a.key("Return")
        code, r = p.answer()
        assert code == 0 and r["uris"] == [uri(docs / "sub/x.png")], (code, r)

        # Folders: only folders show, and with none picked, it's the folder showing.
        a = p.ask("OpenFile", "Pick a folder", directory=("b", "true"), current_folder=ay(docs))
        s = a.wait(lambda s: s["dir"] == str(docs) and not s["loading"] and s["chooser"], "a folder chooser")
        assert s["names"] == ["sub"], s["names"]
        a.shot("chooser-folder")
        a.click(*bar(a, "accept"))
        code, r = p.answer()
        assert code == 0 and r["uris"] == [uri(docs)], (code, r)

        # Save: the name is ready to type over before its extension.
        a = p.ask("SaveFile", "Save the report", current_folder=ay(docs), current_name=("s", "report.final.txt"), accept_label=("s", "_Export"))
        s = a.wait(lambda s: s["dir"] == str(docs) and s["chooser"] and s["chooser"]["name_focused"], "a save chooser")
        assert s["chooser"]["name"] == "report.final.txt", s["chooser"]
        a.shot("chooser-save")
        a.type("summary")
        a.wait(lambda s: s["chooser"]["name"] == "summary.txt", "typed over the stem")
        a.key("Return")
        code, r = p.answer()
        assert code == 0 and r["uris"] == [uri(docs / "summary.txt")], (code, r)
        assert not (docs / "summary.txt").exists(), "the program saves it, not Gannet"

        # Saving over a file asks first, and Cancel is the default.
        a = p.ask("SaveFile", "Save", current_folder=ay(docs), current_name=("s", "a.txt"))
        a.wait(lambda s: s["chooser"] and s["chooser"]["name"] == "a.txt" and not s["loading"], "a save chooser on a.txt")
        a.key("Return")
        a.wait(lambda s: s["dialog"] == "replace", "asked about replacing")
        a.shot("chooser-replace")
        a.key("Return")
        a.wait(lambda s: s["dialog"] == "" and s["chooser"], "Enter kept it")
        a.key("Return")
        a.wait(lambda s: s["dialog"] == "replace", "asked again")
        a.key("Left")
        a.key("Return")
        code, r = p.answer()
        assert code == 0 and r["uris"] == [uri(docs / "a.txt")], (code, r)
        assert (docs / "a.txt").read_text() == "a", "nothing written"

        # A file clicked while saving gives its name, and a folder's name goes into it.
        a = p.ask("SaveFile", "Save", current_folder=ay(docs), current_name=("s", "new.txt"))
        s = a.wait(lambda s: s["chooser"] and not s["loading"] and s["names"], "a save chooser")
        a.click(ROW_X, row_y(s["names"].index("notes.md")))
        s = a.wait(lambda s: s["chooser"]["name"] == "notes.md" and not s["chooser"]["name_focused"], "the file's name")
        a.key("Tab")
        a.wait(lambda s: s["chooser"]["name_focused"], "Tab goes back to the name")
        a.key("a", mods=["ctrl"])
        a.type("sub")
        a.key("Return")
        s = a.wait(lambda s: s["dir"] == str(docs / "sub") and s["chooser"]["name"] == "new.txt", "into the folder, with the name back")
        a.key("Return")
        code, r = p.answer()
        assert code == 0 and r["uris"] == [uri(docs / "sub/new.txt")], (code, r)

        # Several files: pick a folder, and saving over one asks first.
        names = ("aay", 2, 6, *b"a.txt\0", 8, *b"new.bin\0")
        a = p.ask("SaveFiles", "Save attachments", current_folder=ay(docs), files=names)
        s = a.wait(lambda s: s["dir"] == str(docs) and s["chooser"] and not s["loading"], "a chooser for several")
        assert s["names"] == ["sub"] and s["chooser"]["can_accept"], s
        a.shot("chooser-save-files")
        a.key("Return")
        a.wait(lambda s: s["dialog"] == "replace", "asked about a.txt")
        a.key("Left")
        a.key("Return")
        code, r = p.answer()
        assert code == 0 and r["uris"] == [uri(docs / "a.txt"), uri(docs / "new.bin")], (code, r)

        # Closing the request closes the window.
        a = p.ask("OpenFile", "Open", current_folder=ay(docs))
        a.wait(lambda s: s["chooser"], "a chooser")
        r = p.bus.call("call", PORTAL[0], f"/org/freedesktop/portal/desktop/request/1_1/t{p.n}", "org.freedesktop.impl.portal.Request", "Close")
        assert r.returncode == 0, r.stderr
        code, _ = p.answer()
        assert code == 2, code
    finally:
        p.stop()


def stand_in_apps():
    """Installed apps of our own, which only log what they're asked to open, in a data folder
    with the real file-type database. Returns the folder for XDG_DATA_DIRS, and the log."""
    share = SCRATCH / "share"
    shutil.rmtree(share, ignore_errors=True)
    (share / "applications").mkdir(parents=True)
    (share / "mime").symlink_to("/usr/share/mime")
    bin_dir = SCRATCH / "appbin"
    bin_dir.mkdir(exist_ok=True)
    log = SCRATCH / "apps.log"
    log.unlink(missing_ok=True)
    for id, name, code, mimes in [("marked", "Marked", "%F", "text/markdown"), ("writer", "Writer", "%f", "text/plain"), ("unzipper", "Unzipper", "%U", "application/zip"), ("paint", "Paint", "%F", "image/png")]:
        prog = bin_dir / f"app-{id}"
        prog.write_text(f'#!/bin/sh\necho "{id} $*" >> {log}\n')
        prog.chmod(0o755)
        (share / f"applications/{id}.desktop").write_text(f"[Desktop Entry]\nType=Application\nName={name}\nExec={prog} {code}\nMimeType={mimes};\n")
    return share, log


def open_with_state():
    try:
        return json.loads((SCRATCH / "state.json.openwith").read_text())
    except (OSError, ValueError):
        return {}


def wait_open_with(pred, what, timeout=6):
    end = time.monotonic() + timeout
    s = {}
    while time.monotonic() < end:
        s = open_with_state()
        if s and pred(s):
            return s
        time.sleep(0.01)
    raise AssertionError(f"timed out waiting for {what}: {json.dumps(s)[:1500]}")


def wait_for_log(log, lines, what):
    end = time.monotonic() + 5
    while time.monotonic() < end and not (log.exists() and log.read_text().splitlines() == lines):
        time.sleep(0.02)
    assert log.exists() and log.read_text().splitlines() == lines, f"{what}: {log.read_text() if log.exists() else 'nothing'}"


@check
def open_with_picks_another_app_and_can_make_it_the_default(h):
    fs = fresh_fs()
    tree(fs, {"notes.md": "# hi", "photos.zip": b"PK\x05\x06" + bytes(18)})
    share, log = stand_in_apps()
    config = SCRATCH / "client/config"
    config.mkdir(parents=True, exist_ok=True)
    (config / "mimeapps.list").write_text("[Default Applications]\ntext/markdown=marked.desktop\n")
    (SCRATCH / "state.json.openwith").unlink(missing_ok=True)
    a = App(h, fs, extra_env={"XDG_DATA_DIRS": str(share)})
    a.wait(lambda s: s["names"] == ["notes.md", "photos.zip"], "listed")

    def open_with(row):
        (SCRATCH / "state.json.openwith").unlink(missing_ok=True)
        a.click(ROW_X, row_y(row), 0x111)
        items = a.wait(lambda s: s["menu"], "the menu")["menu_items"]
        assert items.index("Open with…") == items.index("Open") + 1, items
        menu_choose(a, "Open with…")
        h.wait_window(10)

    # The type's apps first, its default marked, then the rest.
    open_with(0)
    s = wait_open_with(lambda s: s["rows"], "the apps")
    assert s["title"] == "Open “notes.md” with", s
    assert s["rows"] == ["# For Markdown document", "marked.desktop|Marked|default", "writer.desktop|Writer", "# Other apps", "paint.desktop|Paint", "unzipper.desktop|Unzipper"], s["rows"]
    assert s["picked"] == "marked.desktop" and s["can_always"], s
    a.shot("open-with")
    a.type("wri")
    s = wait_open_with(lambda s: s["search"] == "wri" and s["picked"] == "writer.desktop", "the search")
    assert s["rows"] == ["# For Markdown document", "writer.desktop|Writer"], s["rows"]
    a.shot("open-with-search")
    # Escape clears the search, Space ticks "Always use it", and Enter opens.
    a.key("Escape")
    wait_open_with(lambda s: s["search"] == "" and len(s["rows"]) == 6 and s["picked"] == "writer.desktop", "the search cleared")
    a.key("space")
    wait_open_with(lambda s: s["always"], "Always use it ticked")
    a.shot("open-with-always")
    a.key("Return")
    wait_for_log(log, [f"writer {fs / 'notes.md'}"], "opened with Writer")
    assert (config / "mimeapps.list").read_text() == "[Default Applications]\ntext/markdown=writer.desktop;\n", (config / "mimeapps.list").read_text()
    s = a.wait(lambda s: s["notices"] == [], "no complaint")

    # Now it's the default. Escape closes it without opening anything.
    open_with(0)
    s = wait_open_with(lambda s: s["rows"], "the apps again")
    assert s["rows"][1] == "writer.desktop|Writer|default" and s["picked"] == "writer.desktop", s["rows"]
    a.key("Escape")
    a.wait(lambda s: not s["menu"], "back in the list")
    time.sleep(0.5)
    assert len(log.read_text().splitlines()) == 1, log.read_text()

    # An archive extracts when opened, but Open With hands it to another app.
    open_with(1)
    s = wait_open_with(lambda s: s["rows"], "the apps for a zip")
    assert s["rows"][:2] == ["# For Zip archive", "unzipper.desktop|Unzipper"], s["rows"]
    a.shot("open-with-archive")
    a.key("Return")
    wait_for_log(log, [f"writer {fs / 'notes.md'}", f"unzipper {uri(fs / 'photos.zip')}"], "opened with Unzipper")
    time.sleep(0.3)
    s = a.state()
    assert s["names"] == ["notes.md", "photos.zip"] and s["jobs"] == 0, s
    a.close()


@check
def a_long_name_in_open_withs_title_takes_two_lines(h):
    """Open with… on a file whose name is too long for the title's line: it takes two, the search
    field and the list move down by that line, the buttons stay, and typing still finds an app. At
    1x and 2x; the screenshots show it."""
    fs = fresh_fs()
    long = "holiday-photos-from-the-coast-" * 3 + "the-end.md"
    tree(fs, {long: "# hi", "notes.md": "# hi"})
    share, _ = stand_in_apps()
    for scale in (1, 2):
        a = App(h, fs, extra_env={"XDG_DATA_DIRS": str(share)})
        try:
            if scale == 2:
                a.sway("output * scale 2")
            a.wait(lambda s: s["count"] == 2 and s["targets"]["row_h"] == scale * ROW, "listed")
            got = {}
            # The long name sorts first.
            for name, key in (("notes.md", "End"), (long, "Home")):
                a.key(key)
                a.wait(lambda s: s["selected"] == [name], f"{name} selected")
                (SCRATCH / "state.json.openwith").unlink(missing_ok=True)
                a.key("Menu")
                a.wait(lambda s: s["menu_at"] == "Open", "the menu, on its first item")
                a.key("Down")
                a.wait(lambda s: s["menu_at"] == "Open with…", "Open with… picked")
                a.key("Return")
                h.wait_window(10)
                s = wait_open_with(lambda s: s["rows"] and s["targets"]["app_h"] == scale * 44, "the apps")
                assert s["title"] == f"Open “{name}” with", s
                got[name] = s["targets"]
                a.shot(f"open-with-title-{'long' if name == long else 'short'}-{scale}x")
                a.type("wri")
                wait_open_with(lambda s: s["picked"] == "writer.desktop", "the search")
                a.key("Escape")
                wait_open_with(lambda s: s["search"] == "", "the search cleared")
                a.key("Escape")
                a.wait(lambda s: not s["menu"], "back in the list")
                time.sleep(0.5)
            short, longer = got["notes.md"], got[long]
            assert short["title_lines"] == ["Open “notes.md” with"], short
            first, second = longer["title_lines"]
            assert f"Open “{long}” with" in (first + second, f"{first} {second}"), longer
            line = scale * 26
            assert longer["search"][1] - short["search"][1] == line and longer["list"][1] - short["list"][1] == line, f"{scale}x: {short} then {longer}"
            assert (longer["open"], longer["cancel"]) == (short["open"], short["cancel"]), f"{scale}x: {short} then {longer}"
        finally:
            if scale == 2:
                a.sway("output * scale 1")
            a.close()


@check
def other_programs_open_with_goes_through_the_app_chooser_portal(h):
    share, _ = stand_in_apps()
    p = Portal(h, extra_env={"XDG_DATA_DIRS": str(share)})
    iface = "org.freedesktop.impl.portal.AppChooser"

    def ask(n, choices, **options):
        (SCRATCH / "state.json.openwith").unlink(missing_ok=True)
        args = []
        for k, (sig, v) in options.items():
            args += [k, sig, str(v)]
        handle = f"/org/freedesktop/portal/desktop/request/1_1/a{n}"
        cmd = ["busctl", f"--address={p.bus.address}", "--timeout=60", "--json=short", "call", PORTAL[0], PORTAL[1], iface, "ChooseApplication", "ossasa{sv}", handle, "test.app", "", str(len(choices)), *choices, str(len(options)), *args]
        p.call = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        h.wait_window(10)
        return handle

    try:
        # Only the program's own list, in its order, starting on the one it last chose.
        handle = ask(1, ["marked", "writer", "not.installed"], content_type=("s", "text/markdown"), filename=("s", "notes.md"), last_choice=("s", "writer"))
        s = wait_open_with(lambda s: s["rows"], "the apps")
        assert s["title"] == "Open “notes.md” with", s
        assert s["rows"] == ["# For Markdown document", "marked|Marked", "writer|Writer"] and s["picked"] == "writer" and not s["can_always"], s
        a = p.watch
        a.shot("open-with-portal")
        # The program finds another app while the window is open.
        r = p.bus.call("call", PORTAL[0], PORTAL[1], iface, "UpdateChoices", "oas", handle, "3", "marked", "writer", "paint")
        assert r.returncode == 0, r.stderr
        s = wait_open_with(lambda s: len(s["rows"]) == 4, "the new list")
        assert s["rows"][3] == "paint|Paint" and s["picked"] == "writer", s
        a.key("Down")
        wait_open_with(lambda s: s["picked"] == "paint", "Paint")
        a.key("Return")
        code, results = p.answer()
        assert code == 0 and results == {"choice": "paint"}, (code, results)

        # Escape cancels.
        ask(2, ["marked"], content_type=("s", "text/markdown"))
        wait_open_with(lambda s: s["rows"] == ["# For Markdown document", "marked|Marked"], "the app")
        a.key("Escape")
        assert p.answer() == (1, {}), "cancelled"
    finally:
        p.stop()


@check
def long_copies_show_progress_and_cancel(h):
    fs = fresh_fs()
    tree(fs, {"dst/x": ""})
    # A big sparse file on tmpfs takes real time to copy, so the panel has time to show.
    big = fs / "big.bin"
    with open(big, "wb") as f:
        f.truncate(4 << 30)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2)
    a.type("big")
    a.wait(lambda s: s["selected"] == ["big.bin"])
    a.key("c", mods=["ctrl"])
    time.sleep(0.1)
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "dst"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "dst"))
    a.key("v", mods=["ctrl"])
    s = a.wait(lambda s: s["visible_jobs"] == 1, "progress panel shows", timeout=10)
    a.shot("progress")
    # The UI answers during the copy.
    a.key("h", mods=["ctrl"])
    a.wait(lambda s: s["hidden"], "keys work during a copy")
    a.key("period", mods=["ctrl"])
    s = a.wait(lambda s: s["jobs"] == 0, "cancelled", timeout=20)
    assert any("Stopped" in n for n in s["notices"]), s["notices"]
    leftovers = [p.name for p in (fs / "dst").iterdir()]
    assert leftovers == ["x"], leftovers
    a.close()


def AppWithSmallDisk(h, start, disk, extra_env=None):
    """A window with a 4 MiB disk of its own at `disk`, which the test can't see from outside."""
    disk.mkdir(exist_ok=True)
    return App(h, start, extra_env=extra_env, bwrap_extra=("--size", str(4 << 20), "--tmpfs", str(disk)))


def megabytes(fs, folder, n):
    """`n` files of 1 MiB in `folder`, so a few of them fill the small disk."""
    for i in range(n):
        p = fs / folder / f"part{i}.bin"
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(os.urandom(1 << 20))


def paste_into(a, folder, copy=True):
    a.key("a", mods=["ctrl"])
    a.key("c" if copy else "x", mods=["ctrl"])
    time.sleep(0.1)
    a.key("l", mods=["ctrl"])
    a.type(str(folder))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(folder) and not s["loading"], f"at {folder}")
    a.key("v", mods=["ctrl"])


@check
def a_copy_too_big_for_the_disk_never_starts(h):
    fs = fresh_fs()
    disk = SCRATCH / "smalldisk"
    megabytes(fs, "src/Life Is Strange", 6)
    a = AppWithSmallDisk(h, fs / "src", disk)
    a.wait(lambda s: s["count"] == 1)
    paste_into(a, disk)
    s = a.wait(lambda s: s["jobs"] == 0 and s["notices"], "refused")
    a.shot("copy-wont-fit")
    assert len(s["notices"]) == 1, s["notices"]
    assert re.fullmatch(r"“Life Is Strange” needs 6\.3 MB, but “smalldisk” only has [0-9.]+ [kM]B free", s["notices"][0]), s["notices"]
    time.sleep(0.3)
    assert a.state()["names"] == [], "nothing was started"
    a.close()


def zip_of_zeros(path, size, claims=None):
    """A zip of one file of `size` zeros, whose index says it holds `claims` bytes when given.
    Its own header still says `size`, as a zip changed by hand to look smaller would."""
    import zipfile
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("zeros", bytes(size))
    if claims is not None:
        b = bytearray(path.read_bytes())
        central = b.index(b"PK\x01\x02")
        struct.pack_into("<I", b, central + 24, claims)
        path.write_bytes(bytes(b))


@check
def an_archive_that_plainly_wont_fit_is_refused_before_it_starts(h):
    fs = fresh_fs()
    disk = SCRATCH / "smalldisk"
    zip_of_zeros(fs / "big.zip", 8 << 20)
    zip_of_zeros(fs / "fits.zip", 1 << 20)
    zip_of_zeros(fs / "liar.zip", 8 << 20, claims=1024)
    # Keeps 256 KiB free there, rather than the 1 GiB that would refuse anything on 4 MiB.
    a = AppWithSmallDisk(h, fs, disk, extra_env={"GANNET_EXTRACT_KEEP_FREE": str(256 << 10)})
    a.wait(lambda s: s["count"] == 3)
    paste_into(a, disk)
    a.wait(lambda s: s["jobs"] == 0 and s["names"] == ["big.zip", "fits.zip", "liar.zip"], "the zips on the small disk")
    a.type("big")
    a.wait(lambda s: s["selected"] == ["big.zip"])
    a.key("Return")
    s = a.wait(lambda s: s["jobs"] == 0 and s["notices"], "refused")
    a.shot("extract-wont-fit")
    assert len(s["notices"]) == 1, s["notices"]
    assert re.fullmatch(r"Extracting “big\.zip” needs 8\.4 MB, but “smalldisk” only has [0-9.]+ [kM]B free", s["notices"][0]), s["notices"]
    assert s["names"] == ["big.zip", "fits.zip", "liar.zip"], s["names"]
    # The first Escape lets go of the selection, the second of the notice.
    a.key("Escape")
    a.key("Escape")
    a.wait(lambda s: not s["notices"])
    # One that fits extracts as ever.
    time.sleep(1.0)  # So the name typed before has run out.
    a.type("fits")
    a.wait(lambda s: s["selected"] == ["fits.zip"])
    a.key("Return")
    s = a.wait(lambda s: "fits" in s["names"] and s["selected"] == ["fits"] and not s["jobs"], "extracted")
    assert s["notices"] == [], s["notices"]
    # One whose index says 1 kB still starts, and is stopped as the disk fills, leaving nothing.
    time.sleep(1.0)  # So the name typed before has run out.
    a.type("liar")
    a.wait(lambda s: s["selected"] == ["liar.zip"])
    a.key("Return")
    s = a.wait(lambda s: s["jobs"] == 0 and s["notices"], "stopped as it unpacked", timeout=20)
    a.shot("extract-liar-stopped")
    # bsdtar writes 4 MiB faster than the 50ms the space left is checked on, so the disk can fill first.
    assert s["notices"] in (["liar.zip: Stopped: unpacking would leave less than 262 kB free on this disk, so nothing was extracted"], ["liar.zip: There isn't enough space on the disk, so nothing was extracted"]), s["notices"]
    assert s["names"] == ["fits", "big.zip", "fits.zip", "liar.zip"], s["names"]
    a.close()


@check
def a_copy_that_fills_the_disk_is_undone_even_in_a_merge(h):
    fs = fresh_fs()
    disk = SCRATCH / "smalldisk"
    tree(fs, {"old/data/old.txt": "was here", "old/data/kept/inside.txt": "also here"})
    megabytes(fs, "new/data", 3)
    megabytes(fs, "new/data/kept", 1)
    megabytes(fs, "new/data/new folder", 2)
    megabytes(fs, "big/Big Folder", 6)
    # Skips the check before starting, so the copies fill the disk partway.
    a = AppWithSmallDisk(h, fs / "big", disk, extra_env={"GANNET_SKIP_SPACE_CHECK": "1"})
    a.wait(lambda s: s["count"] == 1)
    paste_into(a, disk)
    s = a.wait(lambda s: s["jobs"] == 0 and s["notices"], "filled and undone")
    a.shot("copy-filled")
    assert s["notices"] == ["Couldn't copy “Big Folder”: there isn't enough space in “smalldisk”. Nothing was copied"], s["notices"]
    assert s["names"] == [], s["names"]
    a.key("Escape")
    a.wait(lambda s: not s["notices"])
    # A folder that was there before keeps everything it had.
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "old"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "old") and s["count"] == 1)
    paste_into(a, disk)
    a.wait(lambda s: s["jobs"] == 0 and s["names"] == ["data"], "the folder that will be merged into")
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "new"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "new") and s["count"] == 1)
    paste_into(a, disk)
    a.wait(lambda s: s["dialog"] == "conflict", "asks about the folder")
    time.sleep(0.45)  # A new conflict ignores input for a moment.
    a.type("a")  # For every folder: "kept" clashes too.
    a.key("Left")
    a.key("Return")  # Merge.
    s = a.wait(lambda s: s["jobs"] == 0 and s["notices"], "merge filled and undone")
    assert s["notices"] == ["Couldn't copy “data”: there isn't enough space in “smalldisk”. Nothing was copied"], s["notices"]
    a.key("Escape")
    a.key("l", mods=["ctrl"])
    a.type(str(disk / "data"))
    a.key("Return")
    s = a.wait(lambda s: s["dir"] == str(disk / "data") and not s["loading"], "in the merged folder")
    assert sorted(s["names"]) == ["kept", "old.txt"], s["names"]
    a.key("l", mods=["ctrl"])
    a.type(str(disk / "data/kept"))
    a.key("Return")
    s = a.wait(lambda s: s["dir"] == str(disk / "data/kept") and not s["loading"], "in the folder inside")
    assert s["names"] == ["inside.txt"], s["names"]
    a.close()


@check
def a_move_that_fills_the_other_disk_leaves_the_originals(h):
    fs = fresh_fs()
    disk = SCRATCH / "smalldisk"
    megabytes(fs, "src/Life/maps", 3)
    megabytes(fs, "src/Life", 3)
    before = sorted(str(p.relative_to(fs)) for p in (fs / "src").rglob("*"))
    a = AppWithSmallDisk(h, fs / "src", disk, extra_env={"GANNET_SKIP_SPACE_CHECK": "1"})
    a.wait(lambda s: s["count"] == 1)
    paste_into(a, disk, copy=False)
    s = a.wait(lambda s: s["jobs"] == 0 and s["notices"], "filled and undone")
    a.shot("move-filled")
    assert s["notices"] == ["Couldn't move “Life”: there isn't enough space in “smalldisk”. Nothing was moved"], s["notices"]
    assert s["names"] == [], s["names"]
    assert sorted(str(p.relative_to(fs)) for p in (fs / "src").rglob("*")) == before, "the originals are all there"
    # Without the skip, the same move is refused before it starts.
    a.close()
    a = AppWithSmallDisk(h, fs / "src", disk)
    a.wait(lambda s: s["count"] == 1)
    paste_into(a, disk, copy=False)
    s = a.wait(lambda s: s["jobs"] == 0 and s["notices"], "refused")
    assert s["notices"][0].startswith("“Life” needs 6.3 MB, but “smalldisk” only has "), s["notices"]
    assert sorted(str(p.relative_to(fs)) for p in (fs / "src").rglob("*")) == before
    a.close()


@check
def failures_are_visible(h):
    fs = fresh_fs()
    tree(fs, {"ok.txt": "fine", "locked.txt": "secret", "ro/x": ""})
    (fs / "locked.txt").chmod(0)
    (fs / "ro").chmod(0o500)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 3)
    a.key("a", mods=["ctrl"])
    a.key("c", mods=["ctrl"])
    time.sleep(0.1)
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "ro"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "ro"))
    a.key("v", mods=["ctrl"])
    s = a.wait(lambda s: s["jobs"] == 0 and len(s["notices"]) >= 2, "each failure reported")
    a.shot("failures")
    assert any("You don't have permission" in n for n in s["notices"]), s["notices"]
    assert [p.name for p in (fs / "ro").iterdir()] == ["x"]
    # They stay until dismissed.
    time.sleep(0.5)
    n = len(a.state()["notices"])
    assert n >= 2
    a.key("Escape")
    a.wait(lambda s: len(s["notices"]) == n - 1, "escape dismisses one")
    a.close()
    (fs / "ro").chmod(0o755)
    (fs / "locked.txt").chmod(0o644)


@check
def closing_during_a_job_asks_first(h):
    fs = fresh_fs()
    tree(fs, {"dst/x": ""})
    with open(fs / "big.bin", "wb") as f:
        f.truncate(4 << 30)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2)
    a.type("big")
    a.wait(lambda s: s["selected"] == ["big.bin"])
    a.key("c", mods=["ctrl"])
    time.sleep(0.1)
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "dst"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "dst"))
    a.key("v", mods=["ctrl"])
    a.wait(lambda s: s["jobs"] == 1, "running")
    a.key("q", mods=["ctrl"])
    a.wait(lambda s: s["dialog"] == "quit", "asks before closing")
    assert a.alive()
    a.key("Escape")
    a.wait(lambda s: s["dialog"] == "", "keep working")
    a.key("q", mods=["ctrl"])
    a.wait(lambda s: s["dialog"] == "quit")
    a.type("s")
    a.proc.wait(20)
    assert [p.name for p in (fs / "dst").iterdir()] == ["x"], "nothing half-copied stays"


@check
def keyboard_works_after_being_unplugged(h):
    fs = fresh_fs()
    tree(fs, {".h": "", "a": ""})
    # No held keyboard here: each wtype is a plug and an unplug, like a KVM switch.
    h2 = Headless("/tmp/gne2e-h3", keep_keyboard=False)
    try:
        a = App(h2, fs)
        a.wait(lambda s: s["count"] == 1)
        # The first keys of a fresh keyboard can beat the rebind, so send them until one lands.
        for want in (True, False):
            end = time.monotonic() + 6
            while a.state().get("hidden") != want and time.monotonic() < end:
                a.key("h", mods=["ctrl"])
                time.sleep(0.2)
            assert a.state().get("hidden") == want, f"key ignored after replug, wanted hidden={want}"
    finally:
        a.close()
        h2.stop()


@check
def regressions_from_review(h):
    fs = fresh_fs()
    for i in range(300):
        (fs / f"a{i:03}").touch()
    tree(fs, {"z-small/one": "", "z-small/two": "", "z-small/three": ""})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 301)
    # A stale selection anchor used to crash on Shift in a smaller folder.
    a.key("End")
    a.wait(lambda s: s["cursor"] == 300, "at the bottom")
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "z-small"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "z-small") and s["count"] == 3)
    a.key("Down", mods=["shift"])
    time.sleep(0.2)
    assert a.alive(), "shift in a smaller folder must not crash"
    s = a.state()
    assert len(s["selected"]) <= 2, s["selected"]
    a.key("BackSpace")
    a.wait(lambda s: s["dir"] == str(fs))
    # A folder change mustn't show a cursor or move the view.
    a.close()
    a = App(h, fs)
    s = a.wait(lambda s: s["count"] == 301 and not s["cursor_shown"])
    a.move(ROW_X, row_y(3))
    a.scroll(20)
    s = a.wait(lambda s: s["scroll"] > 1000, "scrolled")
    at = s["scroll"]
    (fs / "a000-new").touch()
    a.wait(lambda s: s["count"] == 302, "change seen")
    time.sleep(0.2)
    s = a.state()
    assert s["scroll"] == at and not s["cursor_shown"], f"view moved: {s['scroll']} from {at}, cursor {s['cursor_shown']}"
    # Going in and back with no cursor selects nothing.
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "z-small"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "z-small"))
    a.key("Left", mods=["alt"])
    s = a.wait(lambda s: s["dir"] == str(fs))
    assert s["selected"] == [], s["selected"]
    # A replaced folder: F5 finds the new one, and changes in it are noticed.
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "z-small"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "z-small") and s["count"] == 3)
    shutil.rmtree(fs / "z-small")
    (fs / "z-small").mkdir()
    a.key("F5")
    a.wait(lambda s: s["count"] == 0 and not s["loading"], "reloaded")
    time.sleep(0.1)
    (fs / "z-small/appeared").touch()
    a.wait(lambda s: s["names"] == ["appeared"], "watch follows the new folder")
    a.close()


@check
def repeated_letters_walk_and_the_top_row_counts(h):
    fs = fresh_fs()
    tree(fs, {"apple": "", "avocado": "", "banana": ""})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 3)
    a.type("a")
    a.wait(lambda s: s["selected"] == ["apple"], "the top row counts when no cursor shows")
    a.type("a")
    a.wait(lambda s: s["selected"] == ["avocado"], "same letter goes on to the next")
    a.type("a")
    a.wait(lambda s: s["selected"] == ["apple"], "and wraps")
    a.close()


@check
def slow_reloads_keep_things_steady(h):
    fs = fresh_fs()
    (fs / "big").mkdir()
    for i in range(3000):
        (fs / "big" / f"f{i:04}").touch()
    # Named on the command line, and not read yet when the first rows arrive.
    a = App(h, fs / "big" / "f0005", {"GANNET_SLOW_READ_MS": "15"})
    s = a.wait(lambda s: s["dir"] == str(fs / "big") and s["selected"] == ["f0005"] and not s["loading"], "named file gets the cursor", timeout=15)
    # A reload keeps showing everything while it reads.
    (fs / "big/new").touch()
    seen_partial = False
    end = time.monotonic() + 8
    while time.monotonic() < end:
        s = a.state()
        if s.get("loading"):
            seen_partial = True
            assert s["count"] >= 3000 and s["selected"] == ["f0005"], f"reload shrank the view: {s['count']}, {s['selected']}"
        if seen_partial and not s.get("loading") and s.get("count") == 3001:
            break
        time.sleep(0.005)
    assert a.state()["count"] == 3001 and a.state()["selected"] == ["f0005"]
    a.close()
    # Constant writes can't keep a slow folder from ever finishing.
    a = App(h, fs / "big", {"GANNET_SLOW_READ_MS": "15"})
    stop = time.monotonic() + 12
    done = False
    n = 0
    while time.monotonic() < stop and not done:
        (fs / "big" / f"w{n % 3}").write_text(str(n))
        n += 1
        time.sleep(0.02)
        s = a.state()
        done = bool(s) and not s["loading"] and s["count"] >= 3000
    assert done, "never settled under constant writes"
    a.close()


@check
def odd_arguments(h):
    fs = fresh_fs()
    tree(fs, {"folder/file.txt": ""})
    # A file: its folder, with the file selected.
    a = App(h, fs / "folder/file.txt")
    a.wait(lambda s: s["dir"] == str(fs / "folder") and s["selected"] == ["file.txt"], "file argument")
    a.close()
    # A folder name that isn't UTF-8.
    raw = str(fs).encode() + b"/caf\xe9"
    os.mkdir(raw)
    a = App(h, raw.decode("utf-8", "surrogateescape"))
    a.wait(lambda s: s["count"] == 0 and not s["loading"] and not s["error"], "non-UTF-8 argument")
    assert a.alive()
    a.close()


@check
def f10_in_a_tiny_window(h):
    fs = fresh_fs()
    tree(fs, {"a": ""})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1)
    a.sway("output HEADLESS-1 resolution 200x60")
    time.sleep(0.3)
    a.key("F10")
    time.sleep(0.3)
    assert a.alive(), "F10 in a tiny window"
    a.key("Escape")
    a.sway("output HEADLESS-1 resolution 1280x800")
    time.sleep(0.2)
    assert a.alive()
    a.close()


def settings_file(a):
    return Path(a.env["XDG_CONFIG_HOME"]) / "gannet/config.toml"


def write_settings(conf, text):
    """Writes the settings file as an editor saves it: a new file renamed over the old."""
    conf.parent.mkdir(parents=True, exist_ok=True)
    temp = conf.with_name(".config.toml.new")
    temp.write_text(text)
    temp.rename(conf)


def all_44(rects):
    return bool(rects) and all(w >= 44 and h >= 44 for _, _, w, h in rects)


@check
def dialog_buttons_menus_and_suggestions_are_44_by_default(h):
    """With the default setting, a question's and a conflict's buttons, Open With's buttons, menu
    items and path suggestions are 44 px tall, in light and dark and at twice the scale. A menu
    taller than the window scrolls, with an arrow at the edge it goes on past."""
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "dst/a.txt": "B", "Projects/x": "", "Programs/p": "", "notes.md": "# hi", **{f"many/d{i}/f": "" for i in range(20)}})
    share, _ = stand_in_apps()
    shutil.rmtree(SCRATCH / "client/home/.local/state/aliasos", ignore_errors=True)
    gtk = SCRATCH / "client/config/gtk-4.0"
    try:
        for theme in ("light", "dark"):
            if theme == "dark":
                gtk.mkdir(parents=True, exist_ok=True)
                (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
            for scale in (1, 2):
                tag = f"{theme}-{scale}x"
                a = App(h, fs / "src", extra_env={"XDG_DATA_DIRS": str(share)})
                try:
                    if scale == 2:
                        a.sway("output * scale 2")
                    s = a.wait(lambda s: s["names"] == ["a.txt"] and s["targets"]["row_h"] == scale * ROW, "listed")
                    assert (s["base"] == 0xfafafa) == (theme == "light"), f"{tag}: {s['base']:06x}"
                    assert not s["targets"]["large"]
                    # The list's menu, from the keyboard: 44 an item, and its last item in the
                    # window. A menu taller than the window scrolling is in the unit test
                    # a_long_menu_in_a_short_window_keeps_44_px_items_and_scrolls.
                    a.key("Menu")
                    s = a.wait(lambda s: s["menu"] and s["targets"]["menu"], "the menu")
                    items = s["targets"]["menu"]
                    assert all(h == scale * 44 for _, _, _, h in items), items
                    a.shot(f"targets-44-menu-{tag}")
                    a.key("End")
                    # The window is 800 device pixels tall at either scale: the last item ends in it.
                    a.wait(lambda s: s["menu"] and s["targets"]["menu"] and s["targets"]["menu"][-1][1] + s["targets"]["menu"][-1][3] <= 800, "scrolled to the end")
                    a.shot(f"targets-44-menu-end-{tag}")
                    a.key("Escape")
                    a.wait(lambda s: not s["menu"], "the menu closed")
                    # A question.
                    a.key("Down")
                    a.wait(lambda s: s["selected"] == ["a.txt"], "selected")
                    a.key("Delete", mods=["shift"])
                    a.wait(lambda s: s["dialog"] == "delete", "asks first")
                    a.shot(f"targets-44-question-{tag}")
                    a.key("Escape")
                    a.wait(lambda s: s["dialog"] == "", "asked no more")
                    # A conflict.
                    a.key("c", mods=["ctrl"])
                    time.sleep(0.1)
                    a.key("l", mods=["ctrl"])
                    a.wait(lambda s: s["edit"].startswith("path:"), "the path bar")
                    a.key("a", mods=["ctrl"])
                    a.type(str(fs / "dst"))
                    a.key("Return")
                    a.wait(lambda s: s["dir"] == str(fs / "dst") and s["edit"] == "none", "in dst")
                    a.key("v", mods=["ctrl"])
                    a.wait(lambda s: s["dialog"] == "conflict", "conflict question")
                    a.shot(f"targets-44-conflict-{tag}")
                    time.sleep(0.45)  # A new conflict ignores input for a moment.
                    a.key("Escape")
                    a.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0, "the paste stopped")
                    assert (fs / "dst/a.txt").read_text() == "B", "nothing replaced"
                    # The path's suggestions.
                    a.key("l", mods=["ctrl"])
                    a.wait(lambda s: s["edit"].startswith("path:"), "the path bar")
                    a.key("a", mods=["ctrl"])
                    a.type(f"{fs}/Pro")
                    a.wait(lambda s: suggested(s) == [f"{fs}/Programs/", f"{fs}/Projects/"], "suggested")
                    a.key("Down")
                    a.wait(lambda s: s["suggest"]["at"] == 0, "picked")
                    a.shot(f"targets-44-suggest-{tag}")
                    # Eight and the count: at twice the scale, taller than the room, so they
                    # scroll to keep the one picked in view.
                    a.key("a", mods=["ctrl"])
                    a.type(f"{fs}/many/")
                    a.wait(lambda s: len(suggested(s)) == 8 and s["suggest"]["more"] == 12, "eight, and 12 more")
                    a.key(*["Down"] * 8)
                    a.wait(lambda s: s["suggest"]["at"] == 7, "the last picked")
                    a.shot(f"targets-44-suggest-many-{tag}")
                    a.key("Escape")
                    a.key("Escape")
                    a.wait(lambda s: s["edit"] == "none", "the field put away")
                    # Open With, from the menu.
                    a.key("l", mods=["ctrl"])
                    a.wait(lambda s: s["edit"].startswith("path:"), "the path bar")
                    a.key("a", mods=["ctrl"])
                    a.type(str(fs))
                    a.key("Return")
                    s = a.wait(lambda s: s["dir"] == str(fs) and "notes.md" in s["names"] and s["edit"] == "none", "in the top folder")
                    (SCRATCH / "state.json.openwith").unlink(missing_ok=True)
                    # The pointer's place is out of the output's 1280 x 800, whatever its scale.
                    a.click(ROW_X * scale, row_y(s["names"].index("notes.md")) * scale, 0x111)
                    menu_choose(a, "Open with…")
                    h.wait_window(10)
                    wait_open_with(lambda s: s["rows"], "the apps")
                    a.shot(f"targets-44-open-with-{tag}")
                    a.key("Escape")
                    time.sleep(0.3)
                finally:
                    if scale == 2:
                        a.sway("output * scale 1")
                    a.close()
    finally:
        shutil.rmtree(gtk, ignore_errors=True)


@check
def the_rest_of_the_targets_are_44_by_default(h):
    """With the default setting, a conflict's "Do the same for the rest" row, Open With's search,
    "Always use this app" row and apps, Empty Trash and Quick View's Open are 44 px tall, in light
    and dark and at twice the scale (ALI-2669)."""
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "dst/a.txt": "B", "notes.md": "# hi", "doomed.txt": "bye"})
    (fs / "blob.xyz").write_bytes(bytes(range(256)))
    share, _ = stand_in_apps()
    shutil.rmtree(SCRATCH / "client/home/.local/state/aliasos", ignore_errors=True)
    gtk = SCRATCH / "client/config/gtk-4.0"

    def go(a, path):
        a.key("l", mods=["ctrl"])
        a.wait(lambda s: s["edit"].startswith("path:"), "the path bar")
        a.key("a", mods=["ctrl"])
        a.type(str(path))
        a.key("Return")
        return a.wait(lambda s: s["dir"] == str(path) and s["edit"] == "none" and not s["loading"], f"in {path}")

    def tall(r, t, what):
        assert r and r[3] == t and r[2] >= t, f"{what}: {r}, not {t} tall"

    try:
        for theme in ("light", "dark"):
            if theme == "dark":
                gtk.mkdir(parents=True, exist_ok=True)
                (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
            for scale in (1, 2):
                tag = f"{theme}-{scale}x"
                t = 44 * scale
                a = App(h, fs / "src", extra_env={"XDG_DATA_DIRS": str(share), "LANG": "C.UTF-8"})
                try:
                    if scale == 2:
                        a.sway("output * scale 2")
                    s = a.wait(lambda s: s["names"] == ["a.txt"] and s["targets"]["row_h"] == scale * ROW, "listed")
                    assert (s["base"] == 0xfafafa) == (theme == "light"), f"{tag}: {s['base']:06x}"
                    assert not s["targets"]["large"]
                    # A conflict: "Do the same for the rest" is a 44 px row.
                    a.key("Down")
                    a.wait(lambda s: s["selected"] == ["a.txt"], "selected")
                    a.key("c", mods=["ctrl"])
                    time.sleep(0.1)
                    go(a, fs / "dst")
                    a.key("v", mods=["ctrl"])
                    s = a.wait(lambda s: s["dialog"] == "conflict" and s["targets"]["dialog_line"], "conflict question")
                    tall(s["targets"]["dialog_line"], t, f"{tag}: the check row")
                    a.shot(f"targets-rest-conflict-{tag}")
                    time.sleep(0.45)  # A new conflict ignores input for a moment.
                    # The whole row ticks the box: a click at its far end, past the label.
                    x, y, w, hh = s["targets"]["dialog_line"]
                    a.click(x + w - 2, y + hh // 2)
                    a.wait(lambda s: s["targets"]["dialog_ticked"], f"{tag}: ticked from the row's end")
                    a.click(x + w - 2, y + 2)
                    a.wait(lambda s: not s["targets"]["dialog_ticked"], f"{tag}: and unticked")
                    a.key("Escape")
                    a.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0, "the paste stopped")
                    assert (fs / "dst/a.txt").read_text() == "B", "nothing replaced"
                    # Open With: its search, "Always use this app", its apps and its buttons.
                    s = go(a, fs)
                    (SCRATCH / "state.json.openwith").unlink(missing_ok=True)
                    a.click(ROW_X * scale, row_y(s["names"].index("notes.md")) * scale, 0x111)
                    menu_choose(a, "Open with…")
                    h.wait_window(10)
                    # The window can first draw at 1x, before it hears its output's scale.
                    w = wait_open_with(lambda s: s["rows"] and "targets" in s and s["targets"]["open"][3] == t, "the apps, at the output's scale")
                    wt = w["targets"]
                    tall(wt["search"], t, f"{tag}: the search field")
                    tall(wt["open"], t, f"{tag}: Open")
                    assert wt["app_h"] == t, f"{tag}: an app's row is {wt['app_h']}"
                    assert w["can_always"], f"{tag}: Open With from the menu offers Always use this app"
                    tall(wt["always"], t, f"{tag}: Always use this app")
                    a.shot(f"targets-rest-open-with-{tag}")
                    a.key("Escape")
                    time.sleep(0.3)
                    # Quick View's Open, under a file it can't show.
                    a.wait(lambda s: s["edit"] == "none" and not s["menu"], "back in the list")
                    a.type("blob")
                    a.wait(lambda s: s["selected"] == ["blob.xyz"], "the blob")
                    a.key("space")
                    a.wait(lambda s: preview_of(s).get("name") == "blob.xyz" and preview_of(s).get("state") == "info", "Quick View")
                    end = time.monotonic() + 5
                    while True:
                        try:
                            open_r = json.loads(a.preview_file.read_text())["targets"]["info_open"]
                        except (OSError, ValueError, KeyError):
                            open_r = None
                        if open_r or time.monotonic() > end:
                            break
                        time.sleep(0.02)
                    tall(open_r, t, f"{tag}: Quick View's Open")
                    a.shot(f"targets-rest-quick-view-{tag}")
                    a.key("Escape")
                    a.wait(lambda s: s["preview"] is None, "Quick View closed")
                    # The Trash bar's Empty Trash.
                    shutil.rmtree(Path(a.env["XDG_DATA_HOME"]) / "Trash", ignore_errors=True)
                    time.sleep(1.0)  # So "doomed" starts a new search, not one going on from "blob".
                    a.type("doomed")
                    a.wait(lambda s: s["selected"] == ["doomed.txt"], "doomed")
                    a.key("Delete")
                    a.wait(lambda s: "doomed.txt" not in s["names"] and s["jobs"] == 0, "trashed")
                    s = go(a, Path(a.env["XDG_DATA_HOME"]) / "Trash/files")
                    s = a.wait(lambda s: s["names"] == ["doomed.txt"] and s["targets"]["empty_trash"], "the Trash bar")
                    tall(s["targets"]["empty_trash"], t, f"{tag}: Empty Trash")
                    a.shot(f"targets-rest-trash-{tag}")
                    # Put back for the next round.
                    a.key("z", mods=["ctrl"])
                    a.wait(lambda s: s["jobs"] == 0 and (fs / "doomed.txt").exists(), "restored")
                finally:
                    if scale == 2:
                        a.sway("output * scale 1")
                    a.close()
    finally:
        shutil.rmtree(gtk, ignore_errors=True)


@check
def the_trash_headings_fit_a_narrow_window(h):
    """In a window 640 x 400, at 1x and at twice the scale, in light and dark, the Trash's
    "Original location" heading is shortened to its column instead of running on under "Size",
    and a screen reader still hears it whole (ALI-3114). The unit check
    the_trash_headings_stay_in_their_columns_when_narrow checks the pixels at every width."""
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"home/a-file-with-a-rather-long-name.txt": "a", "home/deep/er/still/notes.md": "n"})
    data = SCRATCH / "client/data"
    shutil.rmtree(data / "Trash", ignore_errors=True)
    trash_by_hand(data, fs / "home/a-file-with-a-rather-long-name.txt")
    trash_by_hand(data, fs / "home/deep/er/still/notes.md")
    shutil.rmtree(SCRATCH / "client/home/.local/state/aliasos", ignore_errors=True)
    gtk = SCRATCH / "client/config/gtk-4.0"
    sr = ScreenReader()
    try:
        for theme in ("light", "dark"):
            if theme == "dark":
                gtk.mkdir(parents=True, exist_ok=True)
                (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
            for scale in (1, 2):
                tag = f"{theme}-{scale}x"
                a = App(h, data / "Trash/files", extra_env={"DBUS_SESSION_BUS_ADDRESS": sr.session.address})
                try:
                    a.sway(f"output * mode {640 * scale}x{400 * scale}")
                    a.sway(f"output * scale {scale}")
                    s = a.wait(lambda s: sorted(s["names"]) == ["a-file-with-a-rather-long-name.txt", "notes.md"] and s["targets"]["row_h"] == scale * ROW, "the Trash, at the scale")
                    s = a.wait(lambda s: (s["base"] == 0xfafafa) == (theme == "light"), f"{tag}: the {theme} theme")
                    time.sleep(0.4)
                    a.shot(f"trash-headings-640-{tag}")
                    if (theme, scale) == ("light", 1):
                        sr.screen_reader(True)
                        sr.until("apps", lambda x: x == ["Gannet"], "registered once a screen reader is on")
                        t = sr.until("table", lambda t: len(t["rows"]) == 2, "the Trash's table")
                        names = [c["name"] for c in t["columns"]]
                        assert names == ["Name", "Original location", "Size", "Deleted"], names
                finally:
                    a.sway("output * scale 1")
                    a.sway("output * mode 1280x800")
                    a.close()
    finally:
        shutil.rmtree(gtk, ignore_errors=True)
        sr.stop()


@check
def the_context_menu_is_what_can_be_done_to_the_files_or_in_the_folder(h):
    """Right-clicking a file shows what can be done to it, and empty space what can be done in the
    folder, in groups with a line between them. Sort by opens a submenu, from the pointer and the
    keyboard, with the sort in use checked. In light and dark, at 1x and 2x (ALI-3112)."""
    fs = fresh_fs()
    tree(fs, {"a.txt": "aaaa", "b.txt": "bb", "c.txt": "cccccc"})
    gtk = SCRATCH / "client/config/gtk-4.0"
    files = ["Open", "Open with…", "Preview", "Compress to ZIP", "-", "Cut", "Copy", "Rename", "-", "Move to Trash", "Delete for good"]
    folder = ["Paste", "New folder", "-", "Sort by", "Show hidden files", "-", "Reload", "New tab", "New window"]
    centre = lambda r: (r[0] + r[2] // 2, r[1] + r[3] // 2)
    try:
        for theme in ("light", "dark"):
            if theme == "dark":
                gtk.mkdir(parents=True, exist_ok=True)
                (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
            for scale in (1, 2):
                tag = f"{theme}-{scale}x"
                shutil.rmtree(SCRATCH / "client/state/gannet", ignore_errors=True)
                a = App(h, fs)
                try:
                    if scale == 2:
                        a.sway("output * scale 2")
                    s = a.wait(lambda s: s["names"] == ["a.txt", "b.txt", "c.txt"] and s["targets"]["row_h"] == scale * ROW, "listed")
                    assert (s["base"] == 0xfafafa) == (theme == "light"), f"{tag}: {s['base']:06x}"
                    # A file: what can be done to it. The pointer's place is in the output's
                    # 1280 x 800, whatever its scale.
                    a.click(ROW_X * scale, row_y(1) * scale, 0x111)
                    s = a.wait(lambda s: s["menu"] and s["selected"] == ["b.txt"], "the file's menu")
                    assert s["menu_items"] == files, s["menu_items"]
                    assert all(r[3] == 44 * scale for r in s["targets"]["menu"]), s["targets"]["menu"]
                    a.shot(f"context-menu-file-{tag}")
                    # End picks Delete for good, scrolling to it in the 400 px tall window at 2x.
                    a.key("End")
                    a.wait(lambda s: s["menu_at"] == "Delete for good", "Delete for good picked")
                    a.shot(f"context-menu-file-end-{tag}")
                    a.key("Escape")
                    a.wait(lambda s: not s["menu"], "closed")
                    # Empty space: what can be done in the folder, with nothing selected.
                    a.click(ROW_X * scale, row_y(8) * scale, 0x111)
                    s = a.wait(lambda s: s["menu"] and s["selected"] == [], "the folder's menu")
                    # Open in terminal joins the last group where xdg-terminal-exec is installed.
                    assert [i for i in s["menu_items"] if i != "Open in terminal"] == folder, s["menu_items"]
                    a.shot(f"context-menu-folder-{tag}")
                    # The pointer on Sort by opens its submenu beside it, with Name checked.
                    sort = s["targets"]["menu"][folder.index("Sort by") - 1]
                    a.move(*centre(sort))
                    s = a.wait(lambda s: s["submenu"] == ["Name", "Size", "Modified"], "the submenu")
                    sub = s["targets"]["submenu"]
                    # Level with it, on the right, or on the left where the right has no room.
                    beside = sub[0][0] >= sort[0] + sort[2] - 8 * scale or sub[0][0] + sub[0][2] <= sort[0] + 8 * scale
                    assert sub[0][1] == sort[1] and beside, (sort, sub)
                    a.move(*centre(sub[1]))
                    a.wait(lambda s: s["submenu_at"] == "Size", "Size picked")
                    a.shot(f"context-menu-sort-by-{tag}")
                    a.click(*centre(sub[1]))
                    s = a.wait(lambda s: not s["menu"] and s["sort"] == "Size", "sorted by size")
                    assert s["names"] == ["c.txt", "a.txt", "b.txt"], s["names"]
                    # From the keyboard: Right opens it on the sort in use, Left closes only it.
                    a.key("Menu")
                    a.wait(lambda s: s["menu"] and s["menu_at"] == "Paste", "the menu, from the keyboard")
                    a.key("Down", "Down")
                    a.wait(lambda s: s["menu_at"] == "Sort by", "over the separator")
                    a.key("Right")
                    a.wait(lambda s: s["submenu_at"] == "Size", "the submenu, on Size")
                    a.shot(f"context-menu-sort-by-keys-{tag}")
                    a.key("Left")
                    a.wait(lambda s: s["menu"] and s["submenu"] is None and s["menu_at"] == "Sort by", "only the submenu closed")
                    a.key("Right", "Up", "Return")
                    a.wait(lambda s: not s["menu"] and s["sort"] == "Name", "sorted by name")
                finally:
                    if scale == 2:
                        a.sway("output * scale 1")
                    a.close()
    finally:
        shutil.rmtree(gtk, ignore_errors=True)


@check
def the_open_and_save_dialogs_menu_is_split_like_the_lists(h):
    """An Open or Save dialog's menu has the list's groups, separators and Sort by submenu,
    holding only what a dialog can do, and sorts through the submenu from the pointer and the
    keyboard. In light and dark (ALI-3119)."""
    fs = fresh_fs()
    tree(fs, {"docs/a.txt": "aaaa", "docs/b.txt": "bb", "docs/c.txt": "cccccc"})
    docs = fs / "docs"
    gtk = SCRATCH / "client/config/gtk-4.0"
    files = ["Open", "Preview", "-", "Rename", "-", "Move to Trash"]
    folder = ["New folder", "-", "Sort by", "Show hidden files", "-", "Reload"]
    by_name, by_size = ["a.txt", "b.txt", "c.txt"], ["c.txt", "a.txt", "b.txt"]
    # No theme left by another check, so the GTK setting picks light or dark.
    shutil.rmtree(SCRATCH / "client", ignore_errors=True)
    try:
        for theme in ("light", "dark"):
            if theme == "dark":
                gtk.mkdir(parents=True, exist_ok=True)
                (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
            p = Portal(h)
            try:
                for method, opts in (("OpenFile", {}), ("SaveFile", {"current_name": ("s", "new.txt")})):
                    tag = f"{'open' if method == 'OpenFile' else 'save'}-{theme}"
                    a = p.ask(method, "Pick", current_folder=ay(docs), **opts)
                    s = a.wait(lambda s: s["dir"] == str(docs) and not s["loading"] and s["chooser"] and s["names"] == by_name, f"{tag}: listed")
                    assert (s["base"] == 0xfafafa) == (theme == "light"), f"{tag}: {s['base']:06x}"
                    bar(a, "accept")
                    # A file: what a dialog can do to it, in 44 px rows.
                    a.click(ROW_X, row_y(1), 0x111)
                    s = a.wait(lambda s: s["menu"] and s["selected"] == ["b.txt"], f"{tag}: the file's menu")
                    assert s["menu_items"] == files, (tag, s["menu_items"])
                    assert all(r[3] == 44 for r in s["targets"]["menu"]), s["targets"]["menu"]
                    a.shot(f"chooser-menu-file-{tag}")
                    a.key("Escape")
                    a.wait(lambda s: not s["menu"], f"{tag}: closed")
                    # Empty space: what can be done in the folder.
                    a.click(ROW_X, row_y(8), 0x111)
                    s = a.wait(lambda s: s["menu"] and s["selected"] == [], f"{tag}: the folder's menu")
                    assert s["menu_items"] == folder, (tag, s["menu_items"])
                    assert all(r[3] == 44 for r in s["targets"]["menu"]), s["targets"]["menu"]
                    a.shot(f"chooser-menu-folder-{tag}")
                    # The pointer on Sort by opens its submenu beside it, and sorts from there.
                    sort = s["targets"]["menu"][folder.index("Sort by") - 1]
                    a.move(*center(sort))
                    s = a.wait(lambda s: s["submenu"] == ["Name", "Size", "Modified"], f"{tag}: the submenu")
                    sub = s["targets"]["submenu"]
                    assert sub[0][1] == sort[1] and all(r[3] == 44 for r in sub), (sort, sub)
                    a.move(*center(sub[1]))
                    a.wait(lambda s: s["submenu_at"] == "Size", f"{tag}: Size picked")
                    a.shot(f"chooser-menu-sort-by-{tag}")
                    a.click(*center(sub[1]))
                    a.wait(lambda s: not s["menu"] and s["names"] == by_size, f"{tag}: sorted by size")
                    # From the keyboard: Right opens it on the sort in use, Left closes only it,
                    # and Up and Enter sort by name again.
                    a.click(ROW_X, row_y(8), 0x111)
                    a.wait(lambda s: s["menu"] and s["selected"] == [], f"{tag}: the menu again")
                    a.key("Down", "Down")
                    a.wait(lambda s: s["menu_at"] == "Sort by", f"{tag}: over the separator")
                    a.key("Right")
                    a.wait(lambda s: s["submenu_at"] == "Size", f"{tag}: the submenu, on Size")
                    a.shot(f"chooser-menu-sort-by-keys-{tag}")
                    a.key("Left")
                    a.wait(lambda s: s["menu"] and s["submenu"] is None and s["menu_at"] == "Sort by", f"{tag}: only the submenu closed")
                    a.key("Right", "Up", "Return")
                    a.wait(lambda s: not s["menu"] and s["names"] == by_name, f"{tag}: sorted by name")
                    a.key("Escape")
                    assert p.answer() == (1, {}), f"{tag}: cancelled"
            finally:
                p.stop()
    finally:
        shutil.rmtree(gtk, ignore_errors=True)


@check
def larger_targets_from_the_settings_file_without_a_restart(h):
    fs = fresh_fs()
    tree(fs, {"docs/inner/" + n: "x" * i for i, n in enumerate(["a.txt", "b.txt", "c.txt", "d.txt"])})
    conf = settings_file(App(h, fs, launch=False))
    write_settings(conf, '# Bigger rows and buttons\ntargets = "large"\n\n[other]\ntargets = "normal"\n')
    try:
        a = App(h, fs / "docs/inner")
        s = a.wait(lambda s: s["count"] == 4 and s["targets"]["large"], "read at start")
        t = s["targets"]
        assert t["nav"] == [[6, 0, 44, 44], [50, 0, 44, 44], [94, 0, 44, 44]], t["nav"]
        assert all_44(t["crumbs"]) and all_44(t["places"]), t
        assert t["row_h"] >= 44 and t["header"][3] >= 44, t
        # A click near the bottom of the second row is on that row, not the third.
        list_y = BAR + t["header"][3]
        a.click(ROW_X, list_y + t["row_h"] + t["row_h"] - 3)
        a.wait(lambda s: s["selected"] == ["b.txt"], "the second row, 44 tall")
        a.shot("targets-large")
        # The list's menu keeps its 44 px items, and fits in the window.
        a.click(ROW_X, list_y + 4, button=0x111)
        s = a.wait(lambda s: s["menu"] and s["targets"]["menu"], "the menu")
        items = s["targets"]["menu"]
        assert items[-1][1] + items[-1][3] <= 800 and all(h == 44 for _, _, _, h in items), items
        a.key("Escape")
        a.wait(lambda s: not s["menu"])
        a.sway("output HEADLESS-1 resolution 1280x900")
        time.sleep(0.3)
        a.click(ROW_X, list_y + 4, button=0x111)
        s = a.wait(lambda s: s["menu"] and s["targets"]["menu"] and all_44(s["targets"]["menu"]), "the menu at 44 an item")
        a.shot("targets-large-menu")
        a.key("Escape")
        selected = a.wait(lambda s: not s["menu"])["selected"]
        # A dialog's buttons grow, and it grows to hold them.
        a.key("Delete", mods=["shift"])
        a.wait(lambda s: s["dialog"] == "delete", "asks first")
        a.shot("targets-large-dialog")
        a.key("Escape")
        a.wait(lambda s: s["dialog"] == "", "asked no more")
        a.sway("output HEADLESS-1 resolution 1280x800")
        time.sleep(0.3)
        # Back to the default, with no restart: today's sizes again, but Back, Forward and Up
        # stay 44 apart.
        write_settings(conf, "targets = 'normal'\n")
        s = a.wait(lambda s: not s["targets"]["large"], "the change seen")
        t = s["targets"]
        assert t["row_h"] == ROW and t["header"][3] == HEAD and t["nav"][2] == [94, 0, 44, 44], t
        assert all(r[3] == 30 for r in t["places"]), t["places"]
        a.shot("targets-default")
        # And on again, from a file that's deleted and written anew.
        conf.unlink()
        conf.write_text('targets = "large"\n')
        a.wait(lambda s: s["targets"]["large"] and s["targets"]["row_h"] >= 44, "on again")
        assert a.state()["selected"] == selected, "nothing else changed"
        a.close()
    finally:
        conf.unlink(missing_ok=True)
        h.cmd.call(0, b"output HEADLESS-1 resolution 1280x800")


def png_bytes(w, h, rgb=(40, 120, 200), text=None, exif=None, claim=None):
    """A real PNG, made by hand so these checks need nothing installed. `rgb` may be a function
    of the row, for a picture with something in it."""
    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))
    rows = bytearray()
    for y in range(h):
        c = rgb(y) if callable(rgb) else rgb
        rows += b"\0" + bytes(c) * w
    out = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", *(claim or (w, h)), 8, 2, 0, 0, 0))
    for key, value in (text or {}).items():
        out += chunk(b"tEXt", key.encode() + b"\0" + str(value).encode())
    if exif:
        out += chunk(b"eXIf", exif)
    return out + chunk(b"IDAT", zlib.compress(bytes(rows), 1)) + chunk(b"IEND", b"")


def write_images(fs):
    def bands(y):
        return (200, 60, 60) if y % 200 < 100 else (60, 60, 200)
    (fs / "big.png").write_bytes(png_bytes(3000, 2000, bands))
    (fs / "small.png").write_bytes(png_bytes(40, 20))
    good = png_bytes(64, 64)
    (fs / "broken.png").write_bytes(good[:len(good) // 2])
    (fs / "claims.png").write_bytes(png_bytes(64, 64, claim=(60000, 60000)))
    (fs / "notes.txt").write_text("not a picture")


def preview_of(s):
    return s["preview"] or {}


def go_to(a, name):
    """Puts the cursor on a file by typing its name, which is also how it's used."""
    a.type(name.split(".")[0])
    return a.wait(lambda s: s["selected"] == [name], f"cursor on {name}")


@check
def space_previews_images_and_walks_the_folder(h):
    fs = fresh_fs()
    write_images(fs)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 5, "listing")
    go_to(a, "big.png")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "image", "the big image")
    assert (preview_of(s)["w"], preview_of(s)["h"]) == (3000, 2000), s["preview"]
    assert preview_of(s)["size"] == (fs / "big.png").stat().st_size
    a.wait(lambda s: preview_of(s)["scaled"], "the smooth copy for fitting it to the popup")
    a.shot("preview-big")
    # On through the folder, including the ones that can't be shown.
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "broken.png" and preview_of(s)["state"] == "message", "a damaged image")
    assert "damaged" in preview_of(s)["message"], s["preview"]
    assert s["selected"] == ["broken.png"]
    a.shot("preview-message")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "claims.png" and preview_of(s)["state"] == "message", "a huge image")
    assert "too large" in preview_of(s)["message"], s["preview"]
    a.key("Right")
    s = a.wait(lambda s: preview_of(s).get("name") == "notes.txt" and preview_of(s)["state"] == "text", "a text file")
    assert preview_of(s)["kind"] == "text/plain", s["preview"]
    a.key("Right")
    s = a.wait(lambda s: preview_of(s).get("name") == "small.png" and preview_of(s)["state"] == "image", "a small image")
    assert not preview_of(s)["scaled"], "shown at its own size, so nothing to shrink"
    a.key("Up")
    a.wait(lambda s: preview_of(s).get("name") == "notes.txt", "back again")
    # The list's cursor followed the window, and moving it moves the window.
    s = a.state()
    assert s["selected"] == ["notes.txt"], s["selected"]
    a.focus_list()
    a.key("Down")
    a.wait(lambda s: s["selected"] == ["small.png"] and preview_of(s).get("name") == "small.png", "the window follows the list")
    a.key("Up")
    a.wait(lambda s: preview_of(s).get("name") == "notes.txt", "and back")
    # Space in the list closes it, as Space and Escape in the window do, and none of them
    # touches the selection or anything else.
    a.key("space")
    s = a.wait(lambda s: s["preview"] is None, "Space in the list closes")
    assert s["selected"] == ["notes.txt"]
    a.key("space")
    a.wait(lambda s: s["preview"], "open again")
    a.key("space")
    s = a.wait(lambda s: s["preview"] is None, "Space in the window closes")
    a.key("space")
    a.wait(lambda s: s["preview"], "open again")
    a.key("Escape")
    s = a.wait(lambda s: s["preview"] is None, "Escape closes")
    assert s["selected"] == ["notes.txt"], "Escape only closed the window"
    assert sorted(p.name for p in fs.iterdir()) == ["big.png", "broken.png", "claims.png", "notes.txt", "small.png"]
    assert a.alive()
    a.close()


@check
def photos_either_side_are_ready_before_a_step(h):
    fs = fresh_fs()
    for i, name in enumerate("abcd"):
        (fs / f"{name}.png").write_bytes(png_bytes(3000, 2000, (40 * i, 90, 160)))
    (fs / "e.gif").write_bytes(png_bytes(64, 64))
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 5, "listing")
    go_to(a, "a.png")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "image" and preview_of(s)["ahead"] == ["b.png"], "the next one ready")
    p = preview_of(s)
    assert (p["w"], p["h"]) == (3000, 2000) and p["pixels"][0] <= p["rect"][2], "only a copy to fit is held"
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "b.png" and sorted(preview_of(s)["ahead"]) == ["a.png", "c.png"], "both sides ready")
    assert preview_of(s)["state"] == "image" and preview_of(s)["size"] == (fs / "b.png").stat().st_size
    a.shot("preview-ahead")
    # They're read again when the window's another size.
    h.cmd.call(0, b'[app_id="com.aliasproject.Gannet.Preview"] resize set 700 500')
    s = a.wait(lambda s: preview_of(s)["rect"][2] == 700 and preview_of(s)["pixels"][0] <= 700 and sorted(preview_of(s)["ahead"]) == ["a.png", "c.png"], "all three fitted to the new size")
    # One that's changed since is read again, never shown as it was.
    (fs / "c.png").write_bytes(png_bytes(2400, 1800, (200, 30, 30)))
    size = (fs / "c.png").stat().st_size
    time.sleep(0.3)
    a.key("Down")
    a.wait(lambda s: preview_of(s).get("name") == "c.png" and preview_of(s)["state"] == "image" and preview_of(s)["size"] == size and preview_of(s)["w"] == 2400, "the new picture")
    # A key held down stops on the right one, and zooming reads the whole picture.
    for k in ("Up", "Up", "Down", "Down", "Down"):
        a.key(k)
    a.wait(lambda s: s["selected"] == ["d.png"] and preview_of(s).get("name") == "d.png" and preview_of(s)["state"] == "image", "where the keys stopped")
    a.key("plus")
    a.wait(lambda s: preview_of(s)["zoom"] and preview_of(s)["pixels"] == [3000, 2000], "every pixel, to zoom into")
    a.key("0")
    a.wait(lambda s: preview_of(s)["zoom"] is None and preview_of(s)["scaled"], "fitted again")
    a.close()


def preview_pid(a):
    for pid in hl_tree(a.proc.pid):
        try:
            if Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")[1:2] == [b"--preview"]:
                return pid
        except OSError:
            pass
    return None


@check
def any_file_says_what_it_is_and_opens_in_its_app(h):
    fs = fresh_fs()
    (fs / "a-archive.zip").write_bytes(b"PK\x03\x04" + b"\0" * 100)
    (fs / "b-no-extension").write_bytes(b"PK\x03\x04" + b"\0" * 100)
    (fs / "c-blob.xyz").write_bytes(bytes(range(256)))
    bin_dir = SCRATCH / "fakebin"
    bin_dir.mkdir(exist_ok=True)
    log = SCRATCH / "opened.log"
    log.unlink(missing_ok=True)
    opener = bin_dir / "xdg-open"
    opener.write_text(f'#!/bin/sh\necho "$1" >> {log}\ncase "$1" in *.xyz) exit 3;; esac\nexit 0\n')
    opener.chmod(0o755)
    a = App(h, fs, path_prefix=str(bin_dir), extra_env={"LANG": "C.UTF-8"})
    a.wait(lambda s: s["count"] == 3, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "info", "the archive")
    assert preview_of(s)["kind"] == "application/zip" and preview_of(s)["message"] == "Zip archive", s["preview"]
    a.shot("preview-any-file")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "b-no-extension" and preview_of(s)["state"] == "info", "known by its contents")
    assert preview_of(s)["kind"] == "application/zip", s["preview"]
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "c-blob.xyz" and preview_of(s)["state"] == "info", "unknown bytes")
    assert preview_of(s)["kind"] == "application/octet-stream", s["preview"]
    # An archive is extracted from the list, not opened from here, so Enter only says so.
    a.key("Up", "Up")
    a.wait(lambda s: preview_of(s).get("name") == "a-archive.zip", "back to the archive")
    a.key("Return")
    a.wait(lambda s: any("from the list" in n for n in json.loads(a.preview_file.read_text())["notices"]), "says to open it from the list", timeout=5)
    assert not log.exists(), log.read_text()
    assert not (fs / "a-archive").exists(), "nothing extracted"
    # Enter, or the Open button, opens anything else in its app and leaves the preview up. A zip
    # without the ending isn't one Gannet unpacks.
    a.key("Down")
    a.wait(lambda s: preview_of(s).get("name") == "b-no-extension", "the unnamed zip")
    a.key("Return")
    end = time.monotonic() + 5
    while time.monotonic() < end and not log.exists():
        time.sleep(0.02)
    assert log.read_text().strip() == str(fs / "b-no-extension"), log.read_text()
    assert a.state()["preview"], "still previewing"
    a.key("Down")
    a.wait(lambda s: preview_of(s).get("name") == "c-blob.xyz" and preview_of(s)["state"] == "info", "the blob")
    x, y, w, h_ = a.preview_window()
    # The button sits below the picture and two lines of words, in the middle.
    a.click(x + w // 2, y + 533)
    a.wait(lambda s: any("c-blob.xyz" in n for n in json.loads(a.preview_file.read_text())["notices"]), "a failure shows in the window", timeout=5)
    assert "c-blob.xyz" in log.read_text()
    a.shot("preview-open-failed")
    a.close()


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-y", *map(str, args)], check=True, capture_output=True)


def doc_of(s):
    return preview_of(s).get("doc") or {}


@check
def text_and_markdown_show_as_documents(h):
    fs = fresh_fs()
    (fs / "a-notes.txt").write_bytes(b"first line\r\nsecond\tline\r\n" + "日本語のテキスト\n".encode() + b"x" * 400 + b"\n")
    (fs / "b-readme.md").write_text("# Gannet\n\nA *fast* file manager with **bold** ideas and `code`.\n\n- one\n- two\n  1. nested\n\n> A quote.\n\n```\nfn main() {}\n```\n\n---\n\nThe end, see [the site](https://example.com).\n")
    (fs / "c-long.log").write_bytes(b"".join(b"%06d a line of a long log file\n" % i for i in range(6000)))
    (fs / "d-binary.dat").write_bytes(b"MZ\0\0" + bytes(range(256)) * 4)
    (fs / "e-late-zero.txt").write_bytes(b"text " * 2000 + b"\0" + b"more")
    a = App(h, fs, extra_env={"LANG": "C.UTF-8"})
    a.wait(lambda s: s["count"] == 5, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "text" and doc_of(s).get("lines", 0) > 0, "the text, laid out")
    d = doc_of(s)
    assert d["text"].startswith("first line\nsecond\tline\n"), d
    assert d["lines"] >= 5, f"the long line wraps: {d}"
    assert not d["cut"], d
    a.shot("preview-text")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "b-readme.md" and preview_of(s)["state"] == "markdown" and doc_of(s).get("lines", 0) > 0, "the Markdown")
    assert preview_of(s)["kind"] == "text/markdown", s["preview"]
    assert doc_of(s)["text"].startswith("GannetA "), doc_of(s)
    a.shot("preview-markdown")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "c-long.log" and doc_of(s).get("lines", 0) > 0, "the long file")
    d = doc_of(s)
    assert d["cut"] and d["height"] > 20000, f"only the first 128 kB: {d}"
    assert d["scroll"] == 0
    # Page Down, the wheel and End scroll it; the arrows still go to other files.
    a.key("Next")
    s = a.wait(lambda s: doc_of(s).get("scroll", 0) > 300, "a page down")
    paged = doc_of(s)["scroll"]
    x, y, w, h_ = a.preview_window()
    a.move(x + w // 2, y + h_ // 2)
    a.scroll(3)
    s = a.wait(lambda s: doc_of(s).get("scroll", 0) > paged, "the wheel")
    a.key("End")
    s = a.wait(lambda s: doc_of(s)["scroll"] >= doc_of(s)["height"] - h_, "the end")
    a.shot("preview-text-end")
    a.key("Home")
    a.wait(lambda s: doc_of(s)["scroll"] == 0, "back to the top")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "d-binary.dat" and preview_of(s)["state"] == "info", "binary isn't text")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "e-late-zero.txt" and preview_of(s)["state"] == "text", "a zero far in is still text")
    assert a.alive()
    a.close()


# A theme as aliasOS ships it (themes/aliasos/colors.toml), with the keys Gannet reads.
ALIASOS_THEME = """accent = "#7F96A1"
foreground = "#D8DDE0"
background = "#131A1F"
selection_foreground = "#D8DDE0"
selection_background = "#1B2328"
color1 = "#B9827B"
color2 = "#93A58D"
color3 = "#C8B893"
color5 = "#A398AA"
color8 = "#46525A"
"""

def screen_pixel(a, name):
    """Takes a picture of the screen, and gives a function from a point in the window to its colour."""
    a.shot(name)
    ppm = SCRATCH / f"{name}.ppm"
    subprocess.run(["grim", "-t", "ppm", str(ppm)], env=a.env, capture_output=True, timeout=10)
    data = ppm.read_bytes()
    size = re.match(rb"P6\s+(\d+)\s+(\d+)\s+255\s", data)
    w, px = int(size[1]), data[size.end():]
    return lambda x, y: px[(y * w + x) * 3] << 16 | px[(y * w + x) * 3 + 1] << 8 | px[(y * w + x) * 3 + 2]


@check
def a_selected_row_stands_out_more_than_a_hovered_one_in_aliasos_themes(h):
    """Four of aliasOS's themes have a selection about as faint as a hovered row, so it's made
    stronger, in the list and in the sidebar."""
    fs = fresh_fs()
    tree(fs, {f"f{i}.txt": "" for i in range(4)})
    client = SCRATCH / "client"
    tables = json.loads((ROOT / "design/tokens.json").read_text())["tables"]
    themes = {r["name"]: r["value"] for t in tables if t["name"] == "shipped-themes" for r in t["rows"]}
    light = lambda c: sum(c >> k & 255 for k in (16, 8, 0))
    for name in ("aliasos", "aliasos-amber", "aliasos-azure", "aliasos-teal"):
        theme = themes[name]
        if client.exists():
            shutil.rmtree(client)
        cur = client / "home/.local/state/aliasos/current/theme"
        cur.mkdir(parents=True)
        (cur / "colors.toml").write_text("".join(
            f'{key} = "{theme[cell]}"\n' for key, cell in (("background", "background"), ("foreground", "foreground"), ("accent", "accent"),
                                                          ("selection_background", "selection"), ("selection_foreground", "selection-foreground"))))
        a = App(h, fs)
        try:
            a.wait(lambda s: s["count"] == 4, "listing")
            a.click(ROW_X, row_y(1))
            a.wait(lambda s: s["selected"] == ["f1.txt"], "one selected")
            a.move(ROW_X, row_y(2))
            time.sleep(0.3)
            # Between the name and the date, where a row has only its background.
            pixel = screen_pixel(a, f"selection-{name}")
            selected, hovered, plain = (pixel(ROW_X + 250, row_y(i)) for i in (1, 2, 3))
            assert plain == int(theme["background"][1:], 16), f"{name}: the window is #{plain:06x}"
            assert light(plain) < light(hovered) < light(selected), f"{name}: plain #{plain:06x}, hovered #{hovered:06x}, selected #{selected:06x}"
            # Home in the sidebar, shown, with Recent hovered. A place's right end has only its
            # background too.
            home = a.state()["targets"]["places"][0]
            a.click(home[0] + 60, home[1] + home[3] // 2)
            s = a.wait(lambda s: s["dir"] != str(fs) and not s["loading"], "Home")
            home, recent, trash = s["targets"]["places"][:3]
            a.move(recent[0] + 60, recent[1] + recent[3] // 2)
            time.sleep(0.3)
            pixel = screen_pixel(a, f"selection-{name}-sidebar")
            selected, hovered, plain = (pixel(r[0] + r[2] - 20, r[1] + r[3] // 2) for r in (home, recent, trash))
            assert light(plain) < light(hovered) < light(selected), f"{name}'s sidebar: plain #{plain:06x}, hovered #{hovered:06x}, selected #{selected:06x}"
        finally:
            a.close()
    shutil.rmtree(client)


@check
def a_dialogs_long_message_wraps_instead_of_losing_its_middle(h):
    """With a name that has spaces and one that has none, at 1x, at 2x and in the smallest window."""
    for stem in ("Receipts and letters from the year we moved to the coast", "receipts_and_letters_" * 4 + "from_the_coast"):
        for scale, small in ((1, False), (2, False), (1, True)):
            fs = fresh_fs()
            archive = f"{stem}.tar.zst"
            zip_bomb(fs / archive, 512 << 20)
            if small:
                h.cmd.call(0, b"output HEADLESS-1 resolution 480x320")
            a = App(h, fs, extra_env={"GANNET_EXTRACT_ASK_AFTER": str(1 << 20)})
            tag = f"{scale}x{', smallest window' if small else ''}, {stem[:12]}"
            try:
                if scale == 2:
                    a.sway("output * scale 2")
                a.wait(lambda s: s["names"] == [archive] and s["targets"]["row_h"] == scale * ROW, "listed")
                a.key("Home")
                a.wait(lambda s: s["selected"] == [archive])
                a.key("Return")
                s = a.wait(lambda s: s["dialog"] == "expands" and s["targets"]["dialog"], "the question")
                d = s["targets"]["dialog"]
                a.shot(f"long-message-{scale}x{'-small' if small else ''}{'' if ' ' in stem else '-unspaced'}")
                assert d["message"][0] == "Keep going or Stop?" and len(d["message"]) >= 3, f"{tag}: {d}"
                said = "".join(d["message"][1:]).replace(" ", "")
                assert said.startswith(f"“{archive}”is".replace(" ", "")) and said.endswith("sofar.") and "…" not in said, f"{tag}: {d}"
                # The last line ends above the buttons, which are in the dialog.
                x, y, w, hh = d["rect"]
                assert y + scale * (12 + 26 * (len(d["title"]) + len(d["message"]))) <= min(b[1] for b in d["buttons"]), f"{tag}: {d}"
                assert all(by + bh <= y + hh for _, by, _, bh in d["buttons"]), f"{tag}: {d}"
                time.sleep(0.45)  # A new question ignores input for a moment.
                a.key("Escape")
                a.wait(lambda s: not s["dialog"] and not s["jobs"], "stopped")
            finally:
                a.sway("output HEADLESS-1 scale 1 resolution 1280x800")
                a.close()


# Code's colours in each theme, as design/tokens.json has them: comment, string, keyword, number.
CODE_COLOURS = {"light": (0x696C6F, 0x3A7B37, 0xA626A4, 0x916421), "aliasos": (0x808A90, 0x93A58D, 0xA398AA, 0xC8B893)}


def preview_colours(a, name):
    """Takes a picture of the screen, and gives every colour in the preview window, by how many
    pixels have it."""
    a.shot(name)
    ppm = SCRATCH / f"{name}.ppm"
    subprocess.run(["grim", "-t", "ppm", str(ppm)], env=a.env, capture_output=True, timeout=10)
    data = ppm.read_bytes()
    # P6, then width, height and the most a value can be, each after whitespace, then one
    # whitespace byte and the pixels, whose first bytes may look like whitespace too.
    fields, at = [], 0
    while len(fields) < 4:
        while data[at:at + 1].isspace():
            at += 1
        start = at
        while not data[at:at + 1].isspace():
            at += 1
        fields.append(data[start:at])
    assert fields[0] == b"P6" and fields[3] == b"255", fields
    w, hgt = int(fields[1]), int(fields[2])
    px = data[at + 1:]
    assert len(px) == w * hgt * 3, (len(px), w, hgt)
    x0, y0, pw, ph = a.preview_window()
    counts = {}
    for y in range(max(y0, 0), min(y0 + ph, hgt)):
        row = px[(y * w + x0) * 3:(y * w + min(x0 + pw, w)) * 3]
        for i in range(0, len(row), 3):
            c = row[i] << 16 | row[i + 1] << 8 | row[i + 2]
            counts[c] = counts.get(c, 0) + 1
    return counts


def drawn_in(seen, colour):
    """How many pixels are in a colour, or within a step or two of it, as a glyph's solid middle is."""
    near = lambda c: all(abs((c >> k & 255) - (colour >> k & 255)) <= 6 for k in (16, 8, 0))
    return sum(n for c, n in seen.items() if near(c))


@check
def code_is_coloured_in_light_and_dark_themes(h):
    fs = fresh_fs()
    (fs / "a-main.rs").write_text(
        "// Quick View colours code.\n/* A block comment\n   over two lines. */\nfn main() {\n"
        "    let name = \"Gannet\";\n    let count: u32 = 42 + 0x1f;\n"
        "    if count > 1 {\n        println!(\"{name} {count}\");\n    }\n}\n")
    (fs / "b-fence.md").write_text(
        "# Code\n\nA fence that names its language is coloured:\n\n```rust\nfn main() {\n"
        "    let s = \"Hello from a fenced block\"; // greet whoever reads it\n    return 1_000_000;\n}\n```\n\nOne that doesn't, isn't:\n\n```\nfn plain() {}\n```\n")
    (fs / "c-page.php").write_text(
        "<!-- A page -->\n<h1 class=\"<?= $cls ?>\">Hello</h1>\n<?php\n#[Route('/home')]\n"
        "function home(int $n): string {\n    $html = <<<EOT\n      <p>$n items</p>\n      EOT;\n"
        "    return $html; # done\n}\n?>\n<p>Bye</p>\n")
    client = SCRATCH / "client"
    for theme in ("light", "aliasos"):
        if client.exists():
            shutil.rmtree(client)
        if theme == "aliasos":
            cur = client / "home/.local/state/aliasos/current/theme"
            cur.mkdir(parents=True)
            (cur / "colors.toml").write_text(ALIASOS_THEME)
        a = App(h, fs)
        a.wait(lambda s: s["count"] == 3, "listing")
        a.key("space")
        comment, string, keyword, number = CODE_COLOURS[theme]
        a.wait(lambda s: preview_of(s).get("name") == "a-main.rs" and doc_of(s).get("lines", 0) > 0, "the Rust file")
        seen = preview_colours(a, f"code-rust-{theme}")
        for what, colour in (("comment", comment), ("string", string), ("keyword", keyword), ("number", number)):
            assert drawn_in(seen, colour) > 10, f"{theme}: no {what} colour #{colour:06x} in the Rust file"
        a.key("Down")
        a.wait(lambda s: preview_of(s).get("name") == "b-fence.md" and preview_of(s)["state"] == "markdown" and doc_of(s).get("lines", 0) > 0, "the Markdown")
        seen = preview_colours(a, f"code-fence-{theme}")
        for what, colour in (("comment", comment), ("string", string), ("keyword", keyword), ("number", number)):
            assert drawn_in(seen, colour) > 3, f"{theme}: no {what} colour #{colour:06x} in the fence"
        a.key("Down")
        a.wait(lambda s: preview_of(s).get("name") == "c-page.php" and doc_of(s).get("lines", 0) > 0, "the PHP page")
        a.shot(f"code-php-{theme}")
        a.close()
    shutil.rmtree(client)


@check
def text_in_a_preview_can_be_selected_and_copied(h):
    fs = fresh_fs()
    env = "DB_HOST=localhost\nDB_PASS=hunter2\n\tindented\n" + "long " * 200 + "\nlast\n"
    (fs / "a.env").write_text(env)
    (fs / "b-notes.md").write_text("# Notes\n\nSome *fine* words.\n\n| Key | Value |\n|---|---|\n| a | 1 |\n")
    a = App(h, fs, extra_env={"LANG": "C.UTF-8"})
    a.wait(lambda s: s["count"] == 2, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("name") == "a.env" and len(doc_of(s).get("line_starts", [])) > 4, "the .env, laid out")
    starts = doc_of(s)["line_starts"]
    wx, wy, _, _ = a.preview_window()
    at = lambda line: (wx + starts[line][0] + 1, wy + starts[line][1])

    def pasted():
        a.key("c", mods=["ctrl"])
        time.sleep(0.2)
        return wl_tool(a, ["wl-paste", "-n", "-t", "text/plain;charset=utf-8"]).stdout.decode()

    # A drag from the first line's start to the third's takes the first two lines.
    a.move(*at(0))
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.03)
    a.move(at(1)[0] + 40, at(1)[1])
    a.move(*at(2))
    h.pointer(f"button {BTN_LEFT} 0")
    s = a.wait(lambda s: doc_of(s).get("selected") == "DB_HOST=localhost\nDB_PASS=hunter2\n", "the first two lines selected")
    a.shot("preview-text-selected")
    got = pasted()
    assert got == "DB_HOST=localhost\nDB_PASS=hunter2\n", repr(got)[:300]
    # A triple click takes the long line whole, though it wraps on screen.
    for _ in range(3):
        a.click(*at(3))
    s = a.wait(lambda s: doc_of(s).get("selected") == "long " * 200, "the wrapped line")
    got = pasted()
    assert got == "long " * 200, repr(got)[:300]
    # Ctrl+A takes it all, tab and all.
    a.key("a", mods=["ctrl"])
    a.wait(lambda s: doc_of(s).get("selected") == env, "everything")
    got = pasted()
    assert got == env, repr(got)[:300]
    # Markdown copies as it reads, its table's cells apart by tabs.
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "b-notes.md" and doc_of(s).get("lines", 0) > 0, "the Markdown")
    assert doc_of(s)["selected"] == "", "nothing carried over from the last file"
    a.key("a", mods=["ctrl"])
    a.wait(lambda s: doc_of(s).get("selected"), "everything")
    a.shot("preview-markdown-selected")
    got = pasted()
    assert got == "Notes\n\nSome fine words.\n\nKey\tValue\na\t1\n", repr(got)[:300]
    assert a.alive()
    a.close()


@check
def caret_mode_selects_part_of_a_line_from_the_keyboard(h):
    fs = fresh_fs()
    (fs / "a.env").write_text("DB_HOST=localhost\nDB_PASS=hunter2\n\tindented\n")
    (fs / "b-notes.md").write_text("# Notes\n\n| Key | Value |\n|---|---|\n| host | db1 |\n")

    def run(theme):
        a = App(h, fs, extra_env={"LANG": "C.UTF-8"})
        s = a.wait(lambda s: s["count"] == 2, "listing")
        assert (s["base"] == 0xfafafa) == (theme == "light"), f"{theme}: {s['base']:06x}"
        a.key("space")
        a.wait(lambda s: preview_of(s).get("name") == "a.env" and len(doc_of(s).get("line_starts", [])) > 2, "the .env, laid out")

        def pasted():
            a.key("c", mods=["ctrl"])
            time.sleep(0.2)
            return wl_tool(a, ["wl-paste", "-n", "-t", "text/plain;charset=utf-8"]).stdout.decode()

        # F7 puts the caret at the start; the keys take it to the password, and Shift+End
        # selects it.
        a.key("F7")
        a.wait(lambda s: doc_of(s).get("caret") == [0, 0], "the caret at the start")
        a.shot(f"preview-caret-{theme}")
        a.key("Down")
        a.key("Right", mods=["ctrl"])
        a.key("Right")
        a.key("End", mods=["shift"])
        a.wait(lambda s: doc_of(s).get("selected") == "hunter2", "the password selected from the keyboard")
        a.shot(f"preview-caret-selected-{theme}")
        got = pasted()
        assert got == "hunter2", repr(got)
        # Escape turns caret mode off, and the window stays.
        a.key("Escape")
        s = a.wait(lambda s: doc_of(s).get("caret") is None, "caret mode off")
        assert preview_of(s).get("name") == "a.env" and doc_of(s)["selected"] == "hunter2", s["preview"]
        # In a Markdown table, a row from Home to End copies cell by cell.
        a.key("Down")
        a.wait(lambda s: preview_of(s).get("name") == "b-notes.md" and doc_of(s).get("lines", 0) > 0, "the Markdown")
        a.key("F7")
        a.wait(lambda s: (doc_of(s).get("caret") or [None])[0] == 0, "the caret at the heading")
        a.key("Down")
        a.key("Down")
        a.key("End", mods=["shift"])
        a.wait(lambda s: doc_of(s).get("selected") == "host\tdb1", "the row")
        a.shot(f"preview-caret-table-{theme}")
        got = pasted()
        assert got == "host\tdb1", repr(got)
        assert a.alive()
        a.close()

    # The built-in themes, light then dark, whatever theme an earlier check left.
    shutil.rmtree(SCRATCH / "client/home/.local/state/aliasos", ignore_errors=True)
    run("light")
    gtk = SCRATCH / "client/config/gtk-4.0"
    gtk.mkdir(parents=True, exist_ok=True)
    try:
        (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
        run("dark")
    finally:
        shutil.rmtree(gtk)


@check
def markdown_tables_show_as_tables(h):
    fs = fresh_fs()
    # A menu as one is often written, with nothing over its second column, and a table with
    # aligned columns.
    (fs / "menu.md").write_text(
        "# Dinner Menu\n\n"
        "| Course | |\n|---|---|\n"
        "| Starter | Roasted tomato soup with basil oil and grilled sourdough |\n"
        "| Main | Pan-seared salmon with lemon butter, crushed new potatoes and green beans |\n"
        "| Side | Garden salad |\n"
        "| Dessert | Dark chocolate tart with *salted* caramel and **vanilla** cream |\n"
        "| Drinks | `Sparkling water`, [house wine](https://example.com), ~~beer~~ |\n\n"
        "## Shopping\n\n"
        "| Item | Qty | Price |\n|:--|:-:|--:|\n| Salmon fillets | 4 | 23.80 |\n| Potatoes | 1 kg | 2.10 |\n| Dark chocolate | 2 | 5.00 |\n\n"
        "That's everything.\n"
    )
    a = App(h, fs, extra_env={"LANG": "C.UTF-8"})
    a.wait(lambda s: s["count"] == 1, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "markdown" and doc_of(s).get("lines", 0) > 0, "the Markdown, laid out")
    a.shot("preview-table")
    d = doc_of(s)
    # Both tables: six rows and four, each cell's words on its row's line when there's room.
    assert d["table_lines"] == 10, d
    assert 0 < d["table_right"] < d["width"], d
    # Narrow, the long cells wrap inside their column rather than run past the window.
    a.resize_preview(380, 600)
    s = a.wait(lambda s: 0 < doc_of(s).get("width", 0) < 400, "laid out narrow")
    a.shot("preview-table-narrow")
    d = doc_of(s)
    assert d["table_lines"] > 10, f"long cells wrap: {d}"
    assert d["table_right"] <= d["width"], f"the table fits the window: {d}"
    assert a.alive()
    a.close()


@check
def animations_move(h):
    fs = fresh_fs()
    ffmpeg("-f", "lavfi", "-i", "testsrc=size=120x90:rate=10", "-t", "1", fs / "a-moving.gif")
    ffmpeg("-f", "lavfi", "-i", "testsrc=size=120x90:rate=10", "-t", "1", "-plays", "0", "-f", "apng", fs / "b-moving.png")
    ffmpeg("-f", "lavfi", "-i", "testsrc=size=120x90:rate=10", "-t", "1", "-c:v", "libwebp_anim", "-loop", "0", fs / "c-moving.webp")
    (fs / "d-still.png").write_bytes(png_bytes(40, 30))
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 4, "listing")
    a.key("space")
    for name in ("a-moving.gif", "b-moving.png", "c-moving.webp"):
        s = a.wait(lambda s: preview_of(s).get("name") == name and preview_of(s)["state"] == "image", name)
        assert preview_of(s)["frames"] == 10 and (preview_of(s)["w"], preview_of(s)["h"]) == (120, 90), s["preview"]
        seen = {preview_of(a.state())["frame"]}
        end = time.monotonic() + 3
        while len(seen) < 4 and time.monotonic() < end:
            seen.add(preview_of(a.state())["frame"])
            time.sleep(0.02)
        assert len(seen) >= 4, f"{name} should move: {seen}"
        a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "d-still.png" and preview_of(s)["state"] == "image", "a still one")
    assert preview_of(s)["frames"] == 1, s["preview"]
    a.close()


@check
def sound_plays_with_its_controls(h):
    fs = fresh_fs()
    ffmpeg("-f", "lavfi", "-i", "sine=frequency=440:duration=20", "-c:a", "libmp3lame", fs / "a-tone.mp3")
    ffmpeg("-f", "lavfi", "-i", "sine=frequency=330:duration=20", "-c:a", "flac", fs / "b-tone.flac")
    ffmpeg("-f", "lavfi", "-i", "sine=frequency=220:duration=20", "-c:a", "libvorbis", fs / "c-tone.ogg")
    a = App(h, fs, extra_env={"LANG": "C.UTF-8"})
    a.wait(lambda s: s["count"] == 3, "listing")
    a.key("space")
    for name, kind in (("a-tone.mp3", "audio/mpeg"), ("b-tone.flac", "audio/flac"), ("c-tone.ogg", "audio/")):
        s = a.wait(lambda s: preview_of(s).get("name") == name and preview_of(s)["state"] == "sound" and video_of(s).get("position", 0) > 0.3, f"{name} playing", timeout=10)
        assert preview_of(s)["kind"].startswith(kind), s["preview"]
        assert abs(video_of(s)["duration"] - 20) < 1, video_of(s)
        if name == "a-tone.mp3":
            a.shot("preview-sound")
            a.key("p")
            a.wait(lambda s: video_of(s).get("paused"), "paused")
            # The window says so at once, and the player's last report of where it stopped comes
            # up to a quarter of a second later. Then it doesn't move at all.
            held = [None, 0]
            def still(s):
                v, now = video_of(s), time.monotonic()
                if not v["paused"] or v["position"] != held[0]:
                    held[:] = [v["position"], now]
                return now - held[1] > 0.5
            a.wait(still, "it stops", timeout=3)
            time.sleep(0.5)
            v = video_of(a.wait(lambda s: "position" in video_of(s), "its state"))
            assert v["paused"] and v["position"] == held[0], f"it stays paused at {held[0]}: {v}"
            a.key("m")
            a.wait(lambda s: video_of(s).get("muted"), "muted")
            a.shot("preview-sound-paused-muted")
            a.key("m")
            a.wait(lambda s: not video_of(s).get("muted"), "sound back")
        a.key("Down")
    assert a.alive()
    a.close()


@check
def a_folder_says_what_it_holds(h):
    fs = fresh_fs()
    tree(fs, {"box/a": "x" * 1000, "box/.hidden": "y" * 10, "box/inner/b": "z" * 5000, "box/inner/deeper/c": "w" * 100, "empty": None})
    a = App(h, fs, extra_env={"LANG": "C.UTF-8"})
    a.wait(lambda s: s["count"] == 2, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("name") == "box" and (preview_of(s).get("folder") or {}).get("done"), "counted")
    assert preview_of(s)["folder"] == {"items": 3, "bytes": 6110, "done": True, "incomplete": False}, s["preview"]
    assert preview_of(s)["kind"] == "inode/directory", s["preview"]
    a.shot("preview-folder")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "empty" and (preview_of(s).get("folder") or {}).get("done"), "the empty one")
    assert preview_of(s)["folder"]["items"] == 0
    a.close()


def make_pdf(path, pages, password=None):
    ps = path.with_suffix(".ps")
    ps.write_text("%!PS\n/Helvetica findfont 48 scalefont setfont\n1 1 " + str(pages) + " { /n exch def 72 650 moveto (Page ) show n 4 string cvs show showpage } for\n")
    extra = [f"-sOwnerPassword=o{password}", f"-sUserPassword={password}"] if password else []
    subprocess.run(["ps2pdf", *extra, str(ps), str(path)], check=True, capture_output=True)
    ps.unlink()


def plain_pdf(path, rotate=0):
    """A one-page PDF written by hand, all in plain ASCII, as some programs write them."""
    content = b"BT /F1 24 Tf 72 700 Td (Hello) Tj ET"
    objs = [b"<< /Type /Catalog /Pages 2 0 R >>", b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /CropBox [0 0 300 400] /Rotate %d /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>" % rotate,
            b"<< /Length %d >>\nstream\n" % len(content) + content + b"\nendstream", b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"]
    out, offsets = b"%PDF-1.4\n", []
    for i, o in enumerate(objs):
        offsets.append(len(out))
        out += b"%d 0 obj\n" % (i + 1) + o + b"\nendobj\n"
    xref = len(out)
    out += b"xref\n0 %d\n0000000000 65535 f \n" % (len(objs) + 1) + b"".join(b"%010d 00000 n \n" % o for o in offsets)
    out += b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (len(objs) + 1, xref)
    path.write_bytes(out)


def pdf_of(s):
    return preview_of(s).get("pdf") or {}


def drawn(s):
    """The pages drawn, with whether each worked."""
    return {i: ok for i, _, ok in pdf_of(s).get("drawn", [])}


@check
def pdfs_draw_their_pages_as_they_scroll(h):
    fs = fresh_fs()
    make_pdf(fs / "a-long.pdf", 12)
    make_pdf(fs / "b-locked.pdf", 2, password="secret")
    make_pdf(fs / "c-broken.pdf", 3)
    data = (fs / "c-broken.pdf").read_bytes()
    (fs / "c-broken.pdf").write_bytes(data[: len(data) // 3])
    plain_pdf(fs / "d-plain.pdf")
    plain_pdf(fs / "e-turned.pdf", rotate=90)
    a = App(h, fs, extra_env={"LANG": "C.UTF-8"})
    a.wait(lambda s: s["count"] == 5, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "pdf" and drawn(s).get(0), "the first page", timeout=10)
    assert pdf_of(s)["pages"] == 12, s["preview"]
    assert preview_of(s)["kind"] == "application/pdf"
    assert not drawn(s).get(8), "pages far down aren't drawn yet"
    a.shot("preview-pdf")
    a.key("End")
    s = a.wait(lambda s: drawn(s).get(11), "the last page, once scrolled to", timeout=10)
    assert 0 not in drawn(s), f"pages far up are let go: {pdf_of(s)}"
    a.shot("preview-pdf-end")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "b-locked.pdf" and preview_of(s)["state"] == "message", "locked", timeout=10)
    assert "password" in preview_of(s)["message"], s["preview"]
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "c-broken.pdf" and preview_of(s)["state"] == "message", "broken", timeout=10)
    assert "can't be read" in preview_of(s)["message"], s["preview"]
    # All plain words, and cropped: still a PDF, not text.
    for name in ("d-plain.pdf", "e-turned.pdf"):
        a.key("Down")
        s = a.wait(lambda s: preview_of(s).get("name") == name and drawn(s).get(0), name, timeout=10)
        assert preview_of(s)["state"] == "pdf", s["preview"]
    a.shot("preview-pdf-turned")
    assert a.alive()
    a.close()


@check
def thumbnailers_show_what_nothing_else_can(h):
    fs = fresh_fs()
    (fs / "a-drawing.svg").write_text('<svg xmlns="http://www.w3.org/2000/svg" width="300" height="200"><rect width="300" height="200" fill="#c33"/><circle cx="150" cy="100" r="70" fill="#fff"/></svg>')
    (fs / "src.png").write_bytes(png_bytes(320, 240, rgb=(30, 160, 90)))
    subprocess.run(["cjxl", "--quiet", str(fs / "src.png"), str(fs / "b-photo.jxl")], check=True, capture_output=True)
    subprocess.run(["heif-enc", "-q", "50", "-o", str(fs / "c-photo.heic"), str(fs / "src.png")], check=True, capture_output=True)
    (fs / "src.png").unlink()
    # An office document carries its own picture, which is what its thumbnailer shows.
    import zipfile
    with zipfile.ZipFile(fs / "d-letter.odt", "w") as z:
        z.writestr(zipfile.ZipInfo("mimetype"), "application/vnd.oasis.opendocument.text")
        z.writestr("META-INF/manifest.xml", '<?xml version="1.0"?><manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.text"/></manifest:manifest>')
        z.writestr("Thumbnails/thumbnail.png", png_bytes(181, 256, rgb=(200, 200, 60)))
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 4, "listing")
    a.key("space")
    for name, w, h_, by in (("a-drawing.svg", 300, 200, "glycin-thumbnailer"), ("b-photo.jxl", 320, 240, "glycin-thumbnailer"), ("c-photo.heic", 320, 240, "glycin-thumbnailer"), ("d-letter.odt", 181, 256, "gsf-office-thumbnailer")):
        s = a.wait(lambda s: preview_of(s).get("name") == name and preview_of(s)["state"] in ("image", "info", "message"), name, timeout=15)
        p = preview_of(s)
        assert p["state"] == "image" and p["by"] == by, p
        assert abs(p["w"] * h_ - p["h"] * w) <= max(w, h_), f"{name} keeps its shape: {p}"
        if name == "a-drawing.svg":
            a.shot("preview-svg")
        a.key("Down")
    a.close()


def png_info(path):
    """A PNG's width, height and text entries."""
    data = path.read_bytes()
    w, h = struct.unpack(">II", data[16:24])
    text, at = {}, 8
    while at + 8 <= len(data):
        size, kind = struct.unpack(">I4s", data[at:at + 8])
        if kind == b"tEXt":
            key, _, value = data[at + 8:at + 8 + size].partition(b"\0")
            text[key.decode()] = value.decode()
        at += 12 + size
    return w, h, text


def thumbs_of(s):
    return {name: (w, h) for name, w, h in s["thumbs"]["shown"]}


@check
def pictures_and_videos_show_thumbnails_in_their_rows(h):
    fs = fresh_fs()
    cache = SCRATCH / "client/cache"
    normal, fail = cache / "thumbnails/normal", cache / "thumbnails/fail/gannet"
    # Red over blue, so the row's picture has something in it to see.
    (fs / "a-photo.png").write_bytes(png_bytes(400, 300, lambda y: (220, 50, 50) if y < 150 else (50, 50, 220)))
    (fs / "b-broken.png").write_bytes(png_bytes(400, 300)[:300])
    make_video(fs / "c-clip.mp4", seconds=3, size="320x240", audio=False)
    (fs / "d-notes.txt").write_text("words")
    (fs / "e-drawing.svg").write_text('<svg xmlns="http://www.w3.org/2000/svg" width="300" height="200"><rect width="300" height="200" fill="#c33"/><circle cx="150" cy="100" r="70" fill="#fff"/></svg>')
    # Another program's thumbnail, already made: it's used rather than made again.
    (fs / "f-cached.png").write_bytes(png_bytes(800, 600, (200, 200, 200)))
    cache_thumbnail(cache, fs / "f-cached.png", 256, 192, int((fs / "f-cached.png").stat().st_mtime))
    (fs / "folder.png").mkdir()
    a = App(h, fs)
    want = {"a-photo.png", "c-clip.mp4", "e-drawing.svg", "f-cached.png"}
    s = a.wait(lambda s: s["count"] == 7 and set(thumbs_of(s)) >= want and s["thumbs"]["waiting"] == 0, "thumbnails in the rows", timeout=30)
    shown = thumbs_of(s)
    assert set(shown) == want, f"no picture for a broken file, text or a folder: {shown}"
    assert all(size == (20, 20) for size in shown.values()), shown
    a.shot("list-thumbnails")
    # Each is in the shared cache at the normal size, saying what it's of. The broken one is noted,
    # so it isn't tried again, and the one another program made isn't made again.
    def uri(name):
        return "file://" + quote(str(fs / name), safe="!$&'()*+,-./:=@_~")

    def cached(folder, name):
        return folder / (hashlib.md5(uri(name).encode()).hexdigest() + ".png")

    made = {}
    for name in ("a-photo.png", "c-clip.mp4", "e-drawing.svg"):
        thumb = cached(normal, name)
        w, h_, text = png_info(thumb)
        assert max(w, h_) == 128 and text["Thumb::URI"] == uri(name) and text["Thumb::MTime"] == str(int((fs / name).stat().st_mtime)), (name, w, h_, text)
        assert stat.S_IMODE(thumb.stat().st_mode) == 0o600
        made[thumb] = thumb.stat().st_mtime_ns
    assert png_info(cached(normal, "a-photo.png"))[:2] == (128, 96), "keeps its shape"
    assert len(list(normal.iterdir())) == 3, sorted(p.name for p in normal.iterdir())
    assert [p.name for p in fail.iterdir()] == [cached(fail, "b-broken.png").name]
    a.close()
    # Next time they all come from the cache, and nothing's made again.
    a = App(h, fs)
    a.wait(lambda s: set(thumbs_of(s)) == want and s["thumbs"]["waiting"] == 0, "from the cache", timeout=10)
    assert {p: p.stat().st_mtime_ns for p in made} == made, "nothing made again"
    # A picture that changes gets a new thumbnail.
    photo = fs / "a-photo.png"
    photo.write_bytes(png_bytes(300, 300, (40, 200, 40)))
    later = int(time.time()) + 5
    os.utime(photo, (later, later))
    thumb = cached(normal, "a-photo.png")
    end = time.monotonic() + 10
    while time.monotonic() < end and png_info(thumb)[2].get("Thumb::MTime") != str(later):
        time.sleep(0.05)
    assert png_info(thumb)[:2] == (128, 128), "made again from the new picture"
    a.close()


@check
def a_crash_in_the_preview_closes_only_the_preview_and_closing_the_list_closes_both(h):
    fs = fresh_fs()
    tree(fs, {"a": "x", "b": "y"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2, "listing")
    a.key("space")
    a.wait(lambda s: s["preview"], "the preview window")
    pid = preview_pid(a)
    assert pid, "a process of its own"
    os.kill(pid, signal.SIGKILL)
    s = a.wait(lambda s: s["previewing"] is None, "the list notices")
    assert any("stopped unexpectedly" in n for n in s["notices"]), s["notices"]
    assert a.alive()
    a.focus_list()
    a.key("space")
    a.wait(lambda s: s["preview"], "a new one opens")
    pid = preview_pid(a)
    a.focus_list()
    a.key("q", mods=["ctrl"])
    a.proc.wait(5)
    end = time.monotonic() + 3
    while time.monotonic() < end and Path(f"/proc/{pid}").exists():
        time.sleep(0.02)
    assert not Path(f"/proc/{pid}").exists(), "the preview went with the list"


@check
def ctrl_space_selects_and_typing_still_jumps(h):
    fs = fresh_fs()
    tree(fs, {"apple": "", "my file": "", "pear": ""})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 3, "listing")
    a.key("space", mods=["ctrl"])
    s = a.wait(lambda s: s["selected"] == ["apple"], "Ctrl+Space selects")
    assert s["preview"] is None
    a.key("Down", mods=["ctrl"])
    a.key("Down", mods=["ctrl"])
    a.key("space", mods=["ctrl"])
    s = a.wait(lambda s: s["selected"] == ["apple", "pear"], "and picks a second, skipping the middle")
    assert s["preview"] is None
    a.key("space", mods=["ctrl"])
    a.wait(lambda s: s["selected"] == ["apple"], "and unpicks it")
    a.type("pe")
    a.wait(lambda s: s["selected"] == ["pear"], "letters still jump to a name")
    # Select all, then look at something: the selection survives both opening and walking.
    a.key("Escape")
    a.key("a", mods=["ctrl"])
    a.wait(lambda s: len(s["selected"]) == 3, "select all")
    a.key("space")
    a.wait(lambda s: s["preview"], "popup")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") != "pear" or s["cursor"] != 0, "walking")
    assert len(s["selected"]) == 3, s["selected"]
    a.close()


@check
def zooming_and_panning_a_preview(h):
    fs = fresh_fs()
    (fs / "wide.png").write_bytes(png_bytes(4000, 3000, lambda y: (y % 256, 80, 160)))
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1, "listing")
    a.key("space")
    a.wait(lambda s: preview_of(s).get("state") == "image" and preview_of(s)["scaled"], "fitted")
    # Fit is the floor: smaller than that shows nothing more.
    a.key("minus")
    time.sleep(0.05)
    assert preview_of(a.state())["zoom"] is None
    a.key("plus")
    s = a.wait(lambda s: preview_of(s)["zoom"] is not None, "zoomed in")
    first = preview_of(s)["zoom"]
    a.key("plus")
    a.wait(lambda s: preview_of(s)["zoom"] > first, "further in")
    for _ in range(9):
        a.key("plus")
    s = a.wait(lambda s: preview_of(s)["zoom"] >= 1, "past its own size")
    a.wait(lambda s: not preview_of(s)["scaled"] and preview_of(s)["pixels"] == [4000, 3000], "drawn from the real pixels at this size")
    a.shot("preview-zoomed")
    # Shift+arrows pan, and don't move to another file.
    a.key("Right", mods=["shift"])
    s = a.wait(lambda s: preview_of(s)["pan"][0] < 0, "panned with the keyboard")
    assert preview_of(s)["name"] == "wide.png"
    pan = preview_of(s)["pan"][0]
    # The mouse drags it, and a click on it doesn't close it.
    x0, y0, _, _ = a.preview_window()
    a.move(x0 + 480, y0 + 360)
    h.pointer("button 272 1")
    a.move(x0 + 580, y0 + 360)
    s = a.wait(lambda s: preview_of(s)["pan"][0] > pan, "dragged")
    h.pointer("button 272 0")
    time.sleep(0.03)
    pan = preview_of(a.state())["pan"][0]
    a.move(x0 + 740, y0 + 360)
    time.sleep(0.05)
    assert preview_of(a.state())["pan"][0] == pan, "the drag ended with the button"
    a.click(x0 + 480, y0 + 360)
    time.sleep(0.05)
    assert a.state()["preview"], "a click on the window leaves it open"
    a.key("0")
    a.wait(lambda s: preview_of(s)["zoom"] is None and preview_of(s)["pan"] == [0, 0] and preview_of(s)["scaled"], "0 fits again")
    # The mouse's back and forward buttons step through the folder.
    (a.fs / "x.png").write_bytes(png_bytes(40, 40))
    a.wait(lambda s: s["count"] == 2, "a second file")
    a.click(x0 + 480, y0 + 360, button=0x114)
    a.wait(lambda s: preview_of(s).get("name") == "x.png", "forward")
    a.click(x0 + 480, y0 + 360, button=0x113)
    a.wait(lambda s: preview_of(s).get("name") == "wide.png", "back")
    a.close()


@check
def an_open_preview_follows_a_theme_swap(h):
    fs = fresh_fs()
    client = SCRATCH / "client"
    if client.exists():
        shutil.rmtree(client)
    (fs / "a.png").write_bytes(png_bytes(200, 100))
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1, "listing")
    a.key("space")
    a.wait(lambda s: preview_of(s).get("state") == "image", "open")
    cur = client / "home/.local/state/aliasos/current"
    cur.mkdir(parents=True)
    next_dir = cur / "next-theme"
    next_dir.mkdir()
    (next_dir / "colors.toml").write_text('background = "#112233"\nforeground = "#ddeeff"\naccent = "#ff8800"\n')
    os.rename(next_dir, cur / "theme")
    s = a.wait(lambda s: s["base"] == 0x112233, "the theme arrives")
    assert preview_of(s).get("state") == "image", "and the window stays open through it"
    a.wait(lambda s: json.loads(a.preview_file.read_text())["base"] == 0x112233, "in the preview window too")
    a.shot("preview-dark")
    a.close()


@check
def the_preview_fills_its_window_through_a_folder(h):
    fs = fresh_fs()
    (fs / "a-wide.png").write_bytes(png_bytes(2000, 500))
    (fs / "b-tall.png").write_bytes(png_bytes(500, 2000))
    (fs / "c-small.png").write_bytes(png_bytes(40, 20))
    (fs / "d-notes.txt").write_text("not a picture")
    a = App(h, fs, extra_env={"GANNET_SLOW_PREVIEW_MS": "300"})
    a.wait(lambda s: s["count"] == 4, "listing")
    rect = lambda s: preview_of(s)["rect"]
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "image", "wide image")
    assert rect(s) == [0, 0, 960, 720], "the whole window"
    assert a.preview_window()[2:] == (960, 720), "as the window rule sized it"
    a.shot("static-wide")
    for name, state in (("b-tall.png", "image"), ("c-small.png", "image"), ("d-notes.txt", "text")):
        a.key("Down")
        s = a.wait(lambda s: preview_of(s).get("name") == name, f"moved to {name}")
        s = a.wait(lambda s: preview_of(s)["state"] == state, name)
        assert rect(s) == [0, 0, 960, 720], f"showing {name}"
        a.shot(f"static-{name.split('.')[0]}")
    # The window can be resized, and what's in it follows.
    a.resize_preview(640, 480)
    a.wait(lambda s: rect(s) == [0, 0, 640, 480], "resized")
    a.close()


@check
def a_job_can_be_stopped_while_previewing(h):
    fs = fresh_fs()
    tree(fs, {"dst/x": ""})
    with open(fs / "big.bin", "wb") as f:
        f.truncate(4 << 30)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2)
    a.type("big")
    a.wait(lambda s: s["selected"] == ["big.bin"])
    a.key("c", mods=["ctrl"])
    time.sleep(0.1)
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "dst"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "dst"))
    a.key("v", mods=["ctrl"])
    a.wait(lambda s: s["jobs"] == 1, "the copy starts", timeout=10)
    a.key("space")
    a.wait(lambda s: s["preview"], "the preview window")
    # The list is still there to use.
    a.focus_list()
    a.key("period", mods=["ctrl"])
    s = a.wait(lambda s: s["jobs"] == 0, "the copy ends", timeout=20)
    assert not (fs / "dst/big.bin").exists(), "Ctrl+. stopped it, rather than it finishing"
    assert s["preview"], "and the preview stays"
    a.close()


def make_video(path, seconds=6, size="1280x720", rate=30, audio=True):
    cmd = ["ffmpeg", "-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i", f"testsrc2=size={size}:rate={rate}"]
    if audio:
        cmd += ["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"]
    cmd += ["-t", str(seconds), "-c:v", "libx264", "-preset", "ultrafast"]
    if audio:
        cmd += ["-c:a", "aac"]
    subprocess.run(cmd + [str(path)], check=True, capture_output=True)


def video_of(s):
    return preview_of(s).get("video") or {}


@check
def a_video_plays_in_the_popup_and_answers_its_controls(h):
    fs = fresh_fs()
    make_video(fs / "clip.mp4", seconds=20)
    (fs / "next.png").write_bytes(png_bytes(40, 20))
    log = SCRATCH / "bench.log"
    a = App(h, fs, extra_env={"GANNET_BENCH_LOG": str(log)})
    a.wait(lambda s: s["count"] == 2, "listing")
    go_to(a, "clip.mp4")
    before = log.read_text().count("\n")
    started = time.monotonic()
    a.key("space")
    s = a.wait(lambda s: video_of(s).get("shown", 0) >= 1, "the first frame", timeout=10)
    print(f"      first frame after {(time.monotonic() - started) * 1000:.0f} ms", flush=True)
    assert preview_of(s)["state"] == "video"
    # It's moving, at about the right speed.
    first = a.wait(lambda s: video_of(s).get("position", 0) > 0.3, "playback")
    time.sleep(2)
    later = a.state()
    played = video_of(later)["position"] - video_of(first)["position"]
    shown = video_of(later)["shown"] - video_of(first)["shown"]
    assert 1.5 < played < 2.6, played
    assert shown > played * 30 * 0.85, f"{shown} frames in {played:.2f} s"
    assert abs(video_of(later)["duration"] - 20) < 0.5
    assert preview_of(later)["w"] > 0 and preview_of(later)["w"] * 720 == preview_of(later)["h"] * 1280 or abs(preview_of(later)["w"] / preview_of(later)["h"] - 16 / 9) < 0.01, later["preview"]
    a.shot("video-playing")
    busy = [int(l.split()[1]) for l in log.read_text().splitlines()[before:] if l.startswith("busy ")]
    worst = max(busy, default=0)
    print(f"      longest UI stall during playback: {worst / 1000:.1f} ms", flush=True)
    assert worst < 16_000, f"the UI stalled for {worst} us"
    # The keyboard: pause and resume.
    a.key("p")
    s = a.wait(lambda s: video_of(s)["paused"], "paused")
    held = a.wait(lambda s: True)
    time.sleep(0.2)
    shown_then = video_of(a.state())["shown"]
    time.sleep(0.4)
    assert video_of(a.state())["shown"] == shown_then, "no frames while paused"
    a.shot("video-paused")
    a.key("Return")
    a.wait(lambda s: not video_of(s)["paused"] and video_of(s)["shown"] > shown_then, "playing again")
    # Seeking and volume with the keyboard.
    at = video_of(a.state())["position"]
    a.key("Right", mods=["shift"])
    a.wait(lambda s: video_of(s)["position"] > at + 3, "seeked forward")
    assert preview_of(a.state())["name"] == "clip.mp4", "Shift+arrow doesn't change file"
    a.key("Down", mods=["shift"])
    a.wait(lambda s: video_of(s)["volume"] == 95, "volume down")
    a.key("Up", mods=["shift"])
    a.wait(lambda s: video_of(s)["volume"] == 100, "volume up")
    a.key("m")
    a.wait(lambda s: video_of(s)["muted"], "muted")
    a.key("m")
    a.wait(lambda s: not video_of(s)["muted"], "unmuted")
    # The mouse: the frame is the whole window, with the footer at the bottom.
    wx, wy, _, _ = a.preview_window()
    x, y, w, h_ = preview_of(a.state())["rect"]
    x, y = x + wx, y + wy
    foot = y + h_ - 16
    a.click(x + w // 2, y + h_ // 2)
    a.wait(lambda s: video_of(s)["paused"], "a click on the picture pauses")
    a.click(x + 23, foot)
    a.wait(lambda s: not video_of(s)["paused"], "the play button resumes")
    a.click(x + 180, foot)
    a.wait(lambda s: video_of(s)["position"] < 8, "a click near the start of the bar seeks there")
    # The volume bar is 70 wide and ends 29 from the right: the play icon's 24 px margin, plus
    # the half of its knob that overhangs the end at full volume.
    a.click(x + w - 30, foot)
    a.wait(lambda s: video_of(s)["volume"] > 90, "the end of the volume bar")
    a.click(x + w - 29 - 35, foot)
    a.wait(lambda s: 30 < video_of(s)["volume"] < 70, "the middle of the volume bar")
    # The speaker's 44 px target sits 2 px left of the volume bar.
    a.click(x + w - 29 - 70 - 2 - 22, foot)
    a.wait(lambda s: video_of(s)["muted"], "the speaker mutes")
    # Going to the next file stops it, and closing frees everything.
    a.key("Down")
    a.wait(lambda s: preview_of(s).get("name") == "next.png" and preview_of(s)["state"] == "image", "next file")
    end = time.monotonic() + 3
    while players(a) and time.monotonic() < end:
        time.sleep(0.01)
    assert not players(a), "moving on stops the player"
    assert mapped_video(a.proc.pid) == 0, "and hands its memory back"
    # A resize mid-play asks for frames of the new size.
    a.key("Up")
    a.wait(lambda s: video_of(s).get("shown", 0) > 2, "playing again")
    w_before = preview_of(a.state())["w"]
    a.resize_preview(640, 480)
    a.wait(lambda s: preview_of(s)["w"] < w_before, "smaller frames after a resize")
    a.key("space")
    a.wait(lambda s: s["preview"] is None, "closed")
    end = time.monotonic() + 3
    while players(a) and time.monotonic() < end:
        time.sleep(0.01)
    assert not players(a), "closing stops the player"
    assert a.alive()
    a.close()


def players(a):
    found = []
    for pid in hl_tree(a.proc.pid):
        try:
            if Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")[1:2] == [b"--video-helper"]:
                found.append(pid)
        except OSError:
            pass
    return found


def mapped_video(pid):
    count = 0
    for p in hl_tree(pid):
        try:
            count += Path(f"/proc/{p}/maps").read_text().count("memfd:alias-playback-frames")
        except OSError:
            pass
    return count


@check
def the_player_is_really_jailed(h):
    fs = fresh_fs()
    make_video(fs / "clip.mp4", seconds=20)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1, "listing")
    assert not players(a), "no player until something plays"
    a.key("space")
    a.wait(lambda s: video_of(s).get("shown", 0) > 2, "playing", timeout=10)
    pid = players(a)[0]
    status = Path(f"/proc/{pid}/status").read_text()
    assert re.search(r"^Seccomp:\s+2$", status, re.M), "filter on"
    assert re.search(r"^NoNewPrivs:\s+1$", status, re.M)
    assert re.search(r"^CapEff:\s+0+$", status, re.M), "no capabilities"
    for ns in ("net", "mnt", "pid", "user"):
        assert os.readlink(f"/proc/{pid}/ns/{ns}") != os.readlink(f"/proc/self/ns/{ns}"), f"own {ns} namespace"
    a.close()
    # Each thing a takeover would want, tried in a real jail by a real player.
    def attempt(what):
        env = {"PATH": "/usr/bin"}
        return subprocess.run([str(BIN), "--video-jail-try", what], capture_output=True, env=env, timeout=20).returncode

    assert attempt("thread") == 41, "threads work, as libmpv needs them"
    home = os.path.expanduser("~")
    for what in (f"see:{home}", "see:/etc/passwd", f"see:/run/user/{os.getuid()}", "see:/proc/self", "write-usr", "network"):
        assert attempt(what) == 40, f"{what} should be refused"
    assert attempt("see:/usr/lib") == 1, "and the check can tell the difference"
    for what in ("exec", "fork", "exec-memory", "make-executable"):
        assert attempt(what) == 128 + signal.SIGSYS, f"{what} should kill it, got {attempt(what)}"


@check
def a_video_keeps_playing_through_a_stream_of_resizes(h):
    """Dragging a window edge. Once killed the player, by way of a script mpv runs by itself."""
    fs = fresh_fs()
    make_video(fs / "clip.mp4", seconds=40)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1, "listing")
    a.key("space")
    a.wait(lambda s: video_of(s).get("shown", 0) > 2, "playing", timeout=10)
    # Nothing in there but libmpv's own workers: no script threads to go wrong.
    pid = players(a)[0]
    threads = [Path(f"/proc/{pid}/task/{t}/comm").read_text().strip() for t in os.listdir(f"/proc/{pid}/task")]
    assert not [t for t in threads if t.startswith("lua")], threads
    sizes = [(960 - i * 6, 720 - i * 3) for i in range(70)] + [(540 + i * 6, 510 + i * 3) for i in range(70)]
    for w, h_ in sizes * 2:
        a.resize_preview(w, h_)
        s = a.state()
        assert preview_of(s).get("state") == "video", s["preview"]
    shown = video_of(a.state())["shown"]
    a.wait(lambda s: video_of(s)["shown"] > shown + 10, "still playing afterwards")
    assert players(a), "the same player is still there"
    a.close()


@check
def quick_key_presses_build_on_each_other(h):
    fs = fresh_fs()
    make_video(fs / "clip.mp4", seconds=30)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1, "listing")
    a.key("space")
    a.wait(lambda s: video_of(s).get("shown", 0) > 2, "playing", timeout=10)
    # Volume, faster than the reports come back, then two quick taps of pause, many times over.
    a.key("Down", "Down", "Down", "Down", "Down", "Down", mods=["shift"])
    a.wait(lambda s: video_of(s)["volume"] == 70, "six steps down", timeout=2)
    for _ in range(8):
        a.key("p", "p")
        time.sleep(0.09)
    time.sleep(0.5)
    s = a.state()
    assert not video_of(s)["paused"], "an even number of presses ends up playing"
    assert video_of(s)["volume"] == 70, "and the volume stayed"
    shown = video_of(s)["shown"]
    a.wait(lambda s: video_of(s)["shown"] > shown + 3, "really playing")
    a.close()


@check
def a_video_stops_on_its_last_frame(h):
    """It ends paused on its last frame, with the player still there, and play starts it again."""
    fs = fresh_fs()
    make_video(fs / "clip.mp4", seconds=2)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1, "listing")
    a.key("space")
    s = a.wait(lambda s: video_of(s).get("ended") and video_of(s)["paused"], "paused at the end", timeout=10)
    assert video_of(s)["position"] > 1.8, f"on the last frame: {s['preview']}"
    assert preview_of(s)["state"] == "video" and players(a), "still showing it, with the player there"
    time.sleep(0.3)
    shown = video_of(a.state())["shown"]
    time.sleep(0.5)
    assert video_of(a.state())["shown"] == shown, "no frames once it has ended"
    a.key("p")
    a.wait(lambda s: not video_of(s)["ended"] and not video_of(s)["paused"] and video_of(s)["position"] < 1.5 and video_of(s)["shown"] > shown, "playing from the start again")
    a.close()


@check
def a_pause_before_the_file_has_loaded_still_counts(h):
    """A real jailed player, told to pause before it has had time to load anything."""
    fs = fresh_fs()
    make_video(fs / "clip.mp4", seconds=10)
    env = {"PATH": "/usr/bin"}  # No sound socket.
    p = subprocess.Popen([str(BIN), "--video-jail-run", str(fs / "clip.mp4"), "pause"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, text=True)
    time.sleep(1.6)
    p.kill()
    out = p.communicate()[0]
    p.wait()
    # The jail is still shutting down, and there's nothing to clean up but that.
    states = re.findall(r"position: ([0-9.]+).*?paused: (true|false)", out)
    assert states and states[-1][1] == "true", f"it should have stayed paused: {out[-400:]}"
    assert float(states[-1][0]) < 0.3, f"and it shouldn't have played: {states[-1]}"
    assert "frame" in out, "showing the first frame"


@check
def a_video_tagged_srgb_keeps_its_colours(h):
    """libmpv's CPU renderer once drew a video tagged with the sRGB transfer lighter, through zimg."""
    fs = fresh_fs()
    env = {"PATH": "/usr/bin"}  # No sound socket.
    for trc in ("iec61966-2-1", "bt709"):
        clip = fs / f"{trc}.mp4"
        # A flat dark blue-grey, where a lift shows most, in limited-range BT.709 like a camera's.
        # The tags go on the frames too, or the encoder writes the frames' own, untagged transfer.
        ffmpeg("-f", "lavfi", "-i", "color=c=0x0C161E:size=320x180:rate=30", "-t", "2",
               "-vf", f"scale=out_color_matrix=bt709:out_range=tv,format=yuv420p,setparams=color_trc={trc}:color_primaries=bt709",
               "-c:v", "libx264", "-preset", "ultrafast", "-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", trc, "-color_range", "tv", clip)
        tagged = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=color_transfer", "-of", "csv=p=0", str(clip)],
                                check=True, capture_output=True, text=True).stdout.strip()
        assert tagged == trc, f"the clip should be tagged {trc}, not {tagged}"
        decoded = subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-i", str(clip), "-frames:v", "1", "-vf", "scale=in_color_matrix=bt709:in_range=tv,format=rgb24", "-f", "rawvideo", "-"],
                                 check=True, capture_output=True).stdout
        at = (90 * 320 + 160) * 3
        want = tuple(decoded[at:at + 3])
        p = subprocess.Popen([str(BIN), "--video-jail-run", str(clip)], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, text=True)
        # A few frames, however long a busy machine takes to start the player.
        drawn, seen = [], []
        killer = threading.Timer(15, p.kill)
        killer.start()
        try:
            for line in p.stdout:
                seen.append(line)
                drawn += re.findall(r"middle=([0-9a-f]{6})", line)
                if len(drawn) >= 5:
                    break
        finally:
            killer.cancel()
            p.kill()
            p.communicate()
        assert drawn, f"no frames from {trc}: {''.join(seen)[-400:]}"
        got = tuple(bytes.fromhex(drawn[-1]))
        assert max(abs(g - w) for g, w in zip(got, want)) <= 2, f"{trc}: drawn #{bytes(got).hex()}, ffmpeg decodes #{bytes(want).hex()}"


@check
def a_video_still_being_written_keeps_playing(h):
    fs = fresh_fs()
    clip = fs / "recording.mp4"
    make_video(clip, seconds=20)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1, "listing")
    a.key("space")
    a.wait(lambda s: video_of(s).get("position", 0) > 1, "playing", timeout=10)
    shown = video_of(a.state())["shown"]
    for _ in range(4):
        with open(clip, "ab") as f:
            f.write(b"\0" * 4096)
        time.sleep(0.5)
    s = a.state()
    assert video_of(s)["position"] > 2, f"went back to the start: {s['preview']}"
    assert video_of(s)["shown"] > shown, "and it's the same player, still counting"
    a.close()


@check
def a_heic_photo_isnt_treated_as_a_video(h):
    fs = fresh_fs()
    (fs / "photo.heic").write_bytes(b"\0\0\0\x18ftypheic\0\0\0\0mif1heic" + b"\0" * 200)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "info", "what it is")
    assert preview_of(s)["kind"].startswith("image/hei"), s["preview"]
    a.close()


@check
def files_that_wont_play_say_why(h):
    fs = fresh_fs()
    good = fs / "good.mp4"
    make_video(good, seconds=2)
    data = good.read_bytes()
    (fs / "a-cut-short.mp4").write_bytes(data[:600])
    (fs / "b-rubbish.mp4").write_bytes(b"\0\0\0\x20ftypisom" + os.urandom(4000))
    subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo", "-t", "1", "-c:a", "aac", str(fs / "c-sound-only.m4a")], check=True, capture_output=True)
    good.unlink()
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 3, "listing")
    a.key("space")
    for name, words in (("a-cut-short.mp4", "can't be played"), ("b-rubbish.mp4", "can't be played")):
        s = a.wait(lambda s: preview_of(s).get("name") == name and preview_of(s)["state"] == "message", name, timeout=10)
        assert words in preview_of(s)["message"], s["preview"]
        a.key("Down")
    # No picture, so it plays as sound, and says what it is.
    s = a.wait(lambda s: preview_of(s).get("name") == "c-sound-only.m4a" and preview_of(s)["state"] == "sound", "sound only", timeout=10)
    assert preview_of(s)["kind"].startswith("audio/"), s["preview"]
    assert a.alive()
    a.close()


@check
def video_says_what_it_needs_when_a_program_is_missing(h):
    fs = fresh_fs()
    make_video(fs / "clip.mp4", seconds=2)
    make_pdf(fs / "report.pdf", 1)
    # Everything else on the PATH, but no bubblewrap.
    bin_dir = SCRATCH / "no-bwrap"
    shutil.rmtree(bin_dir, ignore_errors=True)
    bin_dir.mkdir()
    for tool in ("fc-match", "xdg-open"):
        if shutil.which(tool):
            os.symlink(shutil.which(tool), bin_dir / tool)
    a = App(h, fs, bwrap_extra=("--setenv", "PATH", str(bin_dir)))
    a.wait(lambda s: s["count"] == 2, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "message", "a clear message", timeout=10)
    assert "bubblewrap" in preview_of(s)["message"], s["preview"]
    a.shot("video-no-bwrap")
    a.key("Down")
    s = a.wait(lambda s: preview_of(s).get("name") == "report.pdf" and preview_of(s)["state"] == "message", "a PDF says so too", timeout=10)
    assert "bubblewrap" in preview_of(s)["message"], s["preview"]
    a.close()
    shutil.rmtree(bin_dir, ignore_errors=True)


@check
def a_sideways_photo_comes_out_upright(h):
    fs = fresh_fs()
    # Big-endian TIFF with one tag, Orientation = 6: a quarter turn clockwise.
    exif = b"MM\0\x2a\0\0\0\x08\0\x01" + b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0"
    (fs / "phone.png").write_bytes(png_bytes(300, 100, exif=exif))
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 1, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "image", "the photo")
    assert (preview_of(s)["w"], preview_of(s)["h"]) == (100, 300), s["preview"]
    a.close()


def cache_thumbnail(a_cache, path, w, h, mtime, size="large"):
    uri = "file://" + quote(str(path), safe="!$&'()*+,-./:=@_~")
    folder = a_cache / "thumbnails" / size
    folder.mkdir(parents=True, exist_ok=True)
    (folder / (hashlib.md5(uri.encode()).hexdigest() + ".png")).write_bytes(png_bytes(w, h, (0, 200, 0), text={"Thumb::MTime": mtime, "Thumb::URI": uri}))


@check
def a_cached_thumbnail_shows_first_unless_its_out_of_date(h):
    fs = fresh_fs()
    photo = fs / "my photo (1).png"
    stale = fs / "stale.png"
    photo.write_bytes(png_bytes(800, 600))
    stale.write_bytes(png_bytes(800, 600))
    cache = SCRATCH / "client/cache"
    shutil.rmtree(cache / "thumbnails", ignore_errors=True)
    cache_thumbnail(cache, photo, 128, 96, int(photo.stat().st_mtime))
    cache_thumbnail(cache, stale, 128, 96, int(stale.stat().st_mtime) - 100)
    # The list would make an up-to-date one for its row, which the preview would rightly show.
    (cache / "thumbnails/normal").mkdir(mode=0o500)
    a = App(h, fs, extra_env={"GANNET_SLOW_PREVIEW_MS": "500"})
    a.wait(lambda s: s["count"] == 2, "listing")
    a.key("space")
    s = a.wait(lambda s: preview_of(s).get("state") == "thumbnail", "the thumbnail, at once")
    assert (preview_of(s)["w"], preview_of(s)["h"]) == (128, 96), s["preview"]
    a.shot("preview-thumbnail")
    s = a.wait(lambda s: preview_of(s)["state"] == "image", "the real one replaces it")
    assert preview_of(s)["w"] == 800
    # An out-of-date thumbnail would show the wrong picture, so it never appears.
    a.key("Down")
    seen = set()
    end = time.monotonic() + 3
    while time.monotonic() < end:
        p = preview_of(a.state())
        if p.get("name") == "stale.png":
            seen.add(p["state"])
            if p["state"] == "image":
                break
        time.sleep(0.005)
    assert "image" in seen and "thumbnail" not in seen, seen
    shutil.rmtree(cache / "thumbnails", ignore_errors=True)
    a.close()


def helpers(a):
    """This app's running decoder processes, however far along."""
    found = []
    for pid in hl_tree(a.proc.pid):
        try:
            if Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")[1:2] == [b"--preview-helper"]:
                found.append(pid)
        except OSError:
            pass
    return found


def mapped_previews(pid):
    """How many images a process has mapped."""
    count = 0
    for p in hl_tree(pid):
        try:
            count += Path(f"/proc/{p}/maps").read_text().count("memfd:gannet-preview")
        except OSError:
            pass
    return count


@check
def the_decoder_is_locked_down_and_moving_on_frees_everything(h):
    fs = fresh_fs()
    # Big enough that the decoder is still at it when we go and look.
    (fs / "a-huge.png").write_bytes(png_bytes(9000, 9000, lambda y: (y % 256, (y >> 8) % 256, 90)))
    (fs / "b-small.png").write_bytes(png_bytes(50, 50))
    log = SCRATCH / "bench.log"
    a = App(h, fs, extra_env={"GANNET_BENCH_LOG": str(log)})
    a.wait(lambda s: s["count"] == 2, "listing")
    assert not helpers(a), "no decoder until something's previewed"
    assert mapped_previews(a.proc.pid) == 0
    before = log.read_text().count("\n")
    a.key("space")
    # Catch it running, and read how it's fenced in.
    limits = fds = None
    end = time.monotonic() + 5
    while time.monotonic() < end and limits is None:
        for pid in helpers(a):
            try:
                text = Path(f"/proc/{pid}/limits").read_text()
                status = Path(f"/proc/{pid}/status").read_text()
                if re.search(r"Max open files\s+3\s+3", text) and re.search(r"^Seccomp:\s+2$", status, re.M):
                    limits, fds = text, os.listdir(f"/proc/{pid}/fd")
                    no_new_privs = re.search(r"^NoNewPrivs:\s+1$", status, re.M)
            except OSError:
                pass
    assert limits, "never saw a locked-down decoder"
    assert sorted(fds) == ["0", "1", "2"], fds
    assert no_new_privs, "the sandbox can't be undone by running something privileged"
    assert re.search(r"Max core file size\s+0\s+0", limits), limits
    assert re.search(r"Max cpu time\s+20\s+20", limits), limits
    # The window answers while it works: the state updates and nothing's blocked.
    s = a.wait(lambda s: preview_of(s).get("state") == "image", "the huge image", timeout=20)
    a.wait(lambda s: preview_of(s)["scaled"], "the smooth copy", timeout=20)
    assert mapped_previews(a.proc.pid) >= 1, "the pixels are mapped"
    assert not helpers(a), "the decoder is finished and gone"
    busy = [int(l.split()[1]) for l in log.read_text().splitlines()[before:] if l.startswith("busy ")]
    worst = max(busy, default=0)
    print(f"      longest UI stall opening a {9000 * 9000 // 1000000} MP image: {worst / 1000:.1f} ms", flush=True)
    assert worst < 50_000, f"the UI stalled for {worst} us"
    # Moving on hands the memory back.
    a.key("Down")
    a.wait(lambda s: preview_of(s).get("name") == "b-small.png" and preview_of(s)["state"] == "image", "the next file")
    a.key("Escape")
    a.wait(lambda s: s["preview"] is None, "closed")
    end = time.monotonic() + 2
    while mapped_previews(a.proc.pid) and time.monotonic() < end:
        time.sleep(0.01)
    assert mapped_previews(a.proc.pid) == 0, "nothing still mapped after closing"
    # Leaving mid-decode kills the decoder rather than letting it finish.
    a.focus_list()
    a.key("Up")
    a.wait(lambda s: s["cursor"] == 0, "back on the huge one")
    a.key("space")
    end = time.monotonic() + 5
    while not helpers(a) and time.monotonic() < end:
        time.sleep(0.001)
    assert helpers(a), "never saw it start"
    a.key("Escape")
    end = time.monotonic() + 2
    while helpers(a) and time.monotonic() < end:
        time.sleep(0.005)
    assert not helpers(a), "closing stops the decoder"
    assert a.alive()
    a.close()


@check
def the_real_decoder_cant_do_what_a_takeover_would_want(h):
    """A real decoder process, locked down the real way, trying each thing itself."""
    def attempt(what):
        return subprocess.run([str(BIN), "--preview-helper-try", what], stdin=subprocess.DEVNULL, capture_output=True, env={}, cwd="/", timeout=20).returncode

    assert attempt("nothing") == 41, "it gets this far"
    assert attempt("fstat-is-fine") == 41
    for what in ("open", "stat-path", "statx-path"):
        assert attempt(what) == 40, f"{what} should be refused"
    for what in ("socket", "exec", "fork", "thread", "exec-memory", "make-executable", "signal-another"):
        assert attempt(what) == -signal.SIGSYS, f"{what} should kill it, got {attempt(what)}"
    assert attempt("out-of-memory") == -signal.SIGABRT, "running out of memory still reads as that"
    # A stricter limit from whatever started the app isn't a reason to refuse.
    for limit in ("-v 2000000", "-t 10", "-f 100000"):
        r = subprocess.run(["sh", "-c", f'ulimit {limit}; exec "{BIN}" --preview-helper-try nothing'], stdin=subprocess.DEVNULL, capture_output=True, env={}, cwd="/", timeout=20)
        assert r.returncode == 41, f"under ulimit {limit}: {r.returncode}"


@check
def the_sandboxed_decoder_reads_real_files_up_to_the_limit(h):
    fs = fresh_fs()
    near_limit = fs / "near-limit.png"
    near_limit.write_bytes(png_bytes(12000, 12000, lambda y: (y % 256, (y >> 8) % 256, 90)))
    out = fs / "out"
    with open(near_limit, "rb") as i, open(out, "wb") as o:
        r = subprocess.run([str(BIN), "--preview-helper"], stdin=i, stdout=o, stderr=subprocess.PIPE, env={}, cwd="/", timeout=60)
    assert r.returncode == 0, (r.returncode, r.stderr[-300:])
    assert out.stat().st_size == 12 + 12000 * 12000 * 4
    out.unlink()
    # Short of memory for real, under a limit from whatever started the app. It's only a soft
    # limit, so this also shows the decoder keeps it rather than raising it.
    with open(near_limit, "rb") as i:
        r = subprocess.run(["sh", "-c", f'ulimit -S -v 300000; exec "{BIN}" --preview-helper'], stdin=i, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env={}, cwd="/", timeout=60)
    assert r.returncode in (5, -signal.SIGABRT), f"reads as too large either way, got {r.returncode}"
    near_limit.unlink()
    # Past the limit, with the pixels not even there.
    (fs / "past.png").write_bytes(png_bytes(64, 64, claim=(13000, 13000)))
    with open(fs / "past.png", "rb") as i:
        r = subprocess.run([str(BIN), "--preview-helper"], stdin=i, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env={}, cwd="/", timeout=20)
    assert r.returncode == 5, r.returncode


@check
def odd_things_to_preview(h):
    fs = fresh_fs()
    tree(fs, {"folder/inside": "", "locked.png": "x", "ok.png": ""})
    (fs / "ok.png").write_bytes(png_bytes(30, 30))
    os.mkfifo(fs / "pipe")
    os.symlink(fs / "ok.png", fs / "shortcut.png")
    os.symlink(fs / "nowhere", fs / "dangling.png")
    (fs / "empty").write_bytes(b"")
    os.chmod(fs / "locked.png", 0)
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 7, "listing")
    a.key("space")
    # Words for what's wrong, a picture, or what the thing is.
    want = {
        "folder": ("info", "inode/directory"),
        "dangling.png": ("message", "no longer here"),
        "empty": ("info", "application/x-zerosize"),
        "locked.png": ("message", "permission"),
        "ok.png": ("image", None),
        "pipe": ("info", "inode/fifo"),
        "shortcut.png": ("image", None),
    }
    try:
        for i, (name, (state, words)) in enumerate(want.items()):
            if i:
                a.key("Down")
            s = a.wait(lambda s: preview_of(s).get("name") == name and preview_of(s)["state"] in ("image", "message", "info"), name)
            p = preview_of(s)
            assert p["state"] == state, p
            if state == "message":
                assert words in p["message"], p
            if state == "info":
                assert p["kind"] == words, p
    finally:
        os.chmod(fs / "locked.png", 0o600)
    assert a.alive()
    a.close()


@check
def a_file_deleted_while_previewing_and_a_tiny_window(h):
    fs = fresh_fs()
    (fs / "a.png").write_bytes(png_bytes(500, 500))
    (fs / "b.png").write_bytes(png_bytes(60, 60))
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2, "listing")
    a.key("space")
    a.wait(lambda s: preview_of(s).get("state") == "image", "first file")
    (fs / "a.png").unlink()
    a.wait(lambda s: preview_of(s).get("name") == "b.png", "moves on to what's still there")
    a.wait(lambda s: preview_of(s)["state"] == "image", "and shows it")
    # Resizing down to almost nothing and back, with every key that does arithmetic.
    a.resize_preview(60, 20)
    time.sleep(0.3)
    a.key("plus")
    a.key("minus")
    a.key("Right", mods=["shift"])
    a.key("0")
    time.sleep(0.2)
    assert a.alive() and a.state()["preview"], "tiny window"
    a.resize_preview(960, 720)
    time.sleep(0.3)
    assert a.alive() and a.state()["preview"]
    (fs / "b.png").unlink()
    a.wait(lambda s: s["preview"] is None, "nothing left to show")
    a.close()


@check
def exits_cleanly_when_the_compositor_goes(h):
    fs = fresh_fs()
    tree(fs, {"a": ""})
    # A compositor of its own, since this kills it.
    h2 = Headless("/tmp/gne2e-h2")
    try:
        a = App(h2, fs)
        a.wait(lambda s: s["count"] == 1)
        h2.stop()
        a.proc.wait(5)
    finally:
        try:
            h2.stop()
        except Exception:
            pass


BTN_LEFT = 272


def row_of(a, name):
    return a.state()["names"].index(name)


def press_and_carry(a, h, name, x, y, below=0):
    """Presses on a row and carries it to x, y, with the button still down. `below` is how far
    the list sits under where it usually starts, as the Trash's strip moves it."""
    a.move(ROW_X, row_y(row_of(a, name)) + below)
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.03)
    a.move(ROW_X + 20, row_y(row_of(a, name)) + below + 2)
    a.move(x, y)
    a.wait(lambda s: s["drag"] not in ("", "pressed"), "dragging")


def release(a, h):
    h.pointer(f"button {BTN_LEFT} 0")
    time.sleep(0.03)


def holding(a, *mods):
    """Holds keys for a moment, for a drop to read. Returns the process to wait on."""
    cmd = ["wtype"]
    for m in mods:
        cmd += ["-M", m]
    cmd += ["-s", "700"]
    for m in mods:
        cmd += ["-m", m]
    return subprocess.Popen(cmd, env=a.env)


@check
def drag_moves_files_onto_a_folder_and_undo_brings_them_back(h):
    fs = fresh_fs()
    tree(fs, {"d/keep": "k", "a.txt": "A", "b.txt": "B", "c.txt": "C"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 4)
    # One row: pressing it selects it, and dragging takes only it.
    press_and_carry(a, h, "a.txt", ROW_X, row_y(row_of(a, "d")))
    s = a.wait(lambda s: s["drag"] == "Move “a.txt” to d", "says what the drop will do")
    a.shot("drag-over-folder")
    release(a, h)
    a.wait(lambda s: s["drag"] == "" and s["jobs"] == 0 and s["count"] == 3, "moved")
    assert (fs / "d/a.txt").read_text() == "A" and not (fs / "a.txt").exists()
    a.key("z", mods=["ctrl"])
    a.wait(lambda s: s["count"] == 4 and s["jobs"] == 0, "undone")
    assert (fs / "a.txt").read_text() == "A" and not (fs / "d/a.txt").exists()


@check
def dragging_one_selected_row_takes_the_whole_selection(h):
    fs = fresh_fs()
    tree(fs, {"d/keep": "k", "a.txt": "A", "b.txt": "B", "c.txt": "C"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 4)
    a.click(ROW_X, row_y(row_of(a, "a.txt")))
    a.key("Down", mods=["shift"])
    a.wait(lambda s: sorted(s["selected"]) == ["a.txt", "b.txt"], "two selected")
    press_and_carry(a, h, "b.txt", ROW_X, row_y(row_of(a, "d")))
    a.wait(lambda s: s["drag"] == "Move 2 items to d", "carries both")
    a.shot("drag-several")
    release(a, h)
    a.wait(lambda s: s["jobs"] == 0 and s["count"] == 2, "moved both")
    assert (fs / "d/a.txt").exists() and (fs / "d/b.txt").exists() and (fs / "c.txt").exists()


@check
def a_click_in_a_selection_narrows_it_on_release(h):
    fs = fresh_fs()
    tree(fs, {"a.txt": "A", "b.txt": "B", "c.txt": "C"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 3)
    a.click(ROW_X, row_y(0))
    a.key("Down", mods=["shift"])
    a.wait(lambda s: len(s["selected"]) == 2)
    a.move(ROW_X, row_y(1))
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.05)
    assert len(a.state()["selected"]) == 2, "the press keeps the selection, in case it's a drag"
    release(a, h)
    a.wait(lambda s: s["selected"] == ["b.txt"], "narrowed")
    assert a.state()["drag"] == ""


@check
def a_box_selects_the_rows_it_touches(h):
    fs = fresh_fs()
    tree(fs, {f"f{i}.txt": "x" for i in range(6)})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 6)
    a.move(BESIDE_X, row_y(1))
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.03)
    a.move(BESIDE_X - 200, row_y(3))
    s = a.wait(lambda s: s["drag"] == "band" and s["selected"] == ["f1.txt", "f2.txt", "f3.txt"], "selects as it goes")
    a.shot("band")
    a.move(BESIDE_X - 200, row_y(2))
    a.wait(lambda s: s["selected"] == ["f1.txt", "f2.txt"], "and lets go of rows it leaves")
    release(a, h)
    a.wait(lambda s: s["drag"] == "" and s["selected"] == ["f1.txt", "f2.txt"], "kept")
    # Escape puts back what was selected before the press.
    a.move(BESIDE_X, row_y(4))
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.03)
    a.move(BESIDE_X, row_y(5))
    a.wait(lambda s: s["drag"] == "band" and s["selected"] == ["f4.txt", "f5.txt"], "replaces it")
    a.key("Escape")
    a.wait(lambda s: s["drag"] == "" and s["selected"] == ["f1.txt", "f2.txt"], "put back")
    release(a, h)
    assert a.state()["selected"] == ["f1.txt", "f2.txt"]
    # Ctrl adds.
    a.move(BESIDE_X, row_y(5))
    k = holding(a, "ctrl")
    time.sleep(0.2)  # The press has to come after the key.
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.03)
    a.move(BESIDE_X, row_y(4))
    a.wait(lambda s: s["drag"] == "band" and s["selected"] == ["f1.txt", "f2.txt", "f4.txt", "f5.txt"], "adds")
    release(a, h)
    k.wait(5)
    a.wait(lambda s: s["drag"] == "" and len(s["selected"]) == 4, "kept")
    # From below the rows, upwards.
    a.move(BESIDE_X, row_y(8))
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.03)
    assert a.state()["selected"] == [], "the press still clears"
    a.move(BESIDE_X, row_y(5))
    a.wait(lambda s: s["drag"] == "band" and s["selected"] == ["f5.txt"], "from empty space")
    release(a, h)
    # A press and release beside a name is still a click.
    a.click(BESIDE_X, row_y(2))
    a.wait(lambda s: s["drag"] == "" and s["selected"] == ["f2.txt"], "a click selects")
    # On the name, a drag still carries the file.
    press_and_carry(a, h, "f1.txt", ROW_X + 200, row_y(4))
    assert a.state()["drag"] not in ("band", "pressed")
    a.key("Escape")
    release(a, h)
    assert sorted(p.name for p in fs.iterdir()) == [f"f{i}.txt" for i in range(6)], "nothing moved"


@check
def a_box_scrolls_past_the_end_of_the_list(h):
    fs = fresh_fs()
    tree(fs, {f"f{i:03}.txt": "x" for i in range(200)})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 200)
    a.move(BESIDE_X, row_y(2))
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.03)
    a.move(BESIDE_X, row_y(5))
    a.wait(lambda s: s["drag"] == "band")
    a.move(BESIDE_X, 790)
    s = a.wait(lambda s: len(s["selected"]) > 60 and s["selected"][0] == "f002.txt", "keeps going, from where it started", timeout=10)
    a.shot("band-scrolled")
    release(a, h)
    n = len(a.wait(lambda s: s["drag"] == "")["selected"])
    time.sleep(0.2)
    assert len(a.state()["selected"]) == n, "the scrolling stopped with it"


@check
def a_small_wobble_is_a_click_not_a_drag(h):
    fs = fresh_fs()
    tree(fs, {"d/keep": "k", "a.txt": "A"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2)
    y = row_y(row_of(a, "a.txt"))
    a.move(ROW_X, y)
    h.pointer(f"button {BTN_LEFT} 1")
    a.move(ROW_X + 3, y + 2)
    assert a.state()["drag"] == "pressed"
    release(a, h)
    assert (fs / "a.txt").exists()
    a.wait(lambda s: s["drag"] == "" and s["selected"] == ["a.txt"], "just selected")


@check
def the_keys_held_at_the_drop_decide(h):
    fs = fresh_fs()
    tree(fs, {"d/keep": "k", "a.txt": "A", "b.txt": "B"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 3)
    # Ctrl copies.
    press_and_carry(a, h, "a.txt", ROW_X, row_y(row_of(a, "d")))
    a.wait(lambda s: s["drag"].startswith("Move "), "moves with no keys")
    held = holding(a, "ctrl")
    a.wait(lambda s: s["drag"] == "Copy “a.txt” to d", "Ctrl says copy")
    release(a, h)
    held.wait(5)
    a.wait(lambda s: s["jobs"] == 0 and (fs / "d/a.txt").exists(), "copied")
    assert (fs / "a.txt").read_text() == "A"
    # Ctrl+Shift links.
    press_and_carry(a, h, "b.txt", ROW_X, row_y(row_of(a, "d")))
    held = holding(a, "ctrl", "shift")
    a.wait(lambda s: s["drag"] == "Link “b.txt” in d", "Ctrl+Shift says link")
    a.shot("drag-link")
    release(a, h)
    held.wait(5)
    a.wait(lambda s: s["jobs"] == 0 and (fs / "d/b.txt").is_symlink(), "linked")
    assert os.readlink(fs / "d/b.txt") == str(fs / "b.txt") and (fs / "b.txt").read_text() == "B"


@check
def another_disk_copies_unless_shift_moves(h):
    fs = fresh_fs()
    disk = fs / "disk"
    tree(fs, {"disk/.placeholder": "", "a.txt": "A", "b.txt": "B"})
    a = AppWithDisk(h, fs, disk)
    a.wait(lambda s: s["count"] == 3)
    press_and_carry(a, h, "a.txt", ROW_X, row_y(row_of(a, "disk")))
    a.wait(lambda s: s["drag"] == "Copy “a.txt” to disk", "copies across disks")
    release(a, h)
    a.wait(lambda s: s["jobs"] == 0 and s["drag"] == "", "copied")
    assert (fs / "a.txt").exists(), "the source stays"
    press_and_carry(a, h, "b.txt", ROW_X, row_y(row_of(a, "disk")))
    held = holding(a, "shift")
    a.wait(lambda s: s["drag"] == "Move “b.txt” to disk", "Shift says move")
    release(a, h)
    held.wait(5)
    a.wait(lambda s: s["jobs"] == 0 and s["count"] == 2, "moved")
    assert not (fs / "b.txt").exists(), "the source goes"
    # A folder reached through a symlink is on the disk it really lives on, whatever its path says.
    (fs / "link").symlink_to(disk)
    a.key("l", mods=["ctrl"])
    a.type(str(fs / "link"))
    a.key("Return")
    a.wait(lambda s: s["dir"] == str(fs / "link") and "a.txt" in s["names"], "in the other disk, through a symlink")
    home = Path(a.env["HOME"])
    (home / "a.txt").unlink(missing_ok=True)
    time.sleep(0.5)
    press_and_carry(a, h, "a.txt", 60, BAR + 8 + SIDEBAR_HEADING + 15)
    a.wait(lambda s: s["drag"].startswith("Copy “a.txt” to"), "its real disk decides")
    release(a, h)
    a.wait(lambda s: s["jobs"] == 0 and s["drag"] == "", "copied")
    assert (home / "a.txt").exists() and "a.txt" in a.state()["names"], "the source stays"


@check
def escape_or_nowhere_cancels_a_drag(h):
    fs = fresh_fs()
    tree(fs, {"d/keep": "k", "a.txt": "A"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2)
    # Escape, and the release that follows it does nothing.
    press_and_carry(a, h, "a.txt", ROW_X, row_y(row_of(a, "d")))
    a.key("Escape")
    a.wait(lambda s: s["drag"] == "", "cancelled")
    release(a, h)
    time.sleep(0.1)
    assert (fs / "a.txt").exists() and not (fs / "d/a.txt").exists()
    # Empty space below the rows.
    press_and_carry(a, h, "a.txt", ROW_X, row_y(5))
    a.wait(lambda s: s["drag"] == "“a.txt”", "no target says no action")
    release(a, h)
    a.wait(lambda s: s["drag"] == "", "ended")
    # A file isn't a folder.
    tree(fs, {"z.txt": "Z"})
    a.wait(lambda s: s["count"] == 3)
    press_and_carry(a, h, "a.txt", ROW_X, row_y(row_of(a, "z.txt")))
    a.wait(lambda s: s["drag"] == "“a.txt”", "a file is no target")
    release(a, h)
    a.wait(lambda s: s["drag"] == "", "ended")
    assert (fs / "a.txt").exists() and (fs / "z.txt").read_text() == "Z"
    assert a.state()["jobs"] == 0 and a.state()["dialog"] == ""


@check
def a_folder_cant_be_dropped_on_itself(h):
    fs = fresh_fs()
    tree(fs, {"d/inner/keep": "k", "e/keep": "k"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2)
    y = row_y(row_of(a, "d"))
    a.move(ROW_X, y)
    h.pointer(f"button {BTN_LEFT} 1")
    a.move(ROW_X + 30, y)
    a.wait(lambda s: s["drag"] == "“d”", "its own row is no target")
    release(a, h)
    a.wait(lambda s: s["drag"] == "", "ended")
    assert (fs / "d/inner/keep").exists() and a.state()["notices"] == []


@check
def dropping_on_the_sidebar_moves_there_and_trash_really_trashes(h):
    fs = fresh_fs()
    tree(fs, {"work/a.txt": "A", "work/b.txt": "B"})
    a = App(h, fs / "work")
    a.wait(lambda s: s["count"] == 2)
    home = Path(a.env["HOME"])
    (home / "a.txt").unlink(missing_ok=True)
    shutil.rmtree(Path(a.env["XDG_DATA_HOME"]) / "Trash", ignore_errors=True)
    # Home is the first place.
    home_y = BAR + 8 + SIDEBAR_HEADING + 15
    press_and_carry(a, h, "a.txt", 60, home_y)
    a.wait(lambda s: s["drag"] == f"Move “a.txt” to {home.name}" or s["drag"] == f"Copy “a.txt” to {home.name}", "over Home")
    a.shot("drag-over-place")
    release(a, h)
    a.wait(lambda s: s["jobs"] == 0 and s["count"] == 1, "left this folder")
    assert (home / "a.txt").read_text() == "A"
    # Trash goes through the real operation, so an info file goes with it.
    data = Path(a.env["XDG_DATA_HOME"])
    press_and_carry(a, h, "b.txt", 60, place_y(a.state(), "Trash"))
    a.wait(lambda s: s["drag"] == "Move “b.txt” to Trash", "over Trash")
    # Ctrl asks for a copy, so Trash stops being a target while it's held.
    held = holding(a, "ctrl")
    a.wait(lambda s: s["drag"] == "“b.txt”", "Ctrl over Trash does nothing")
    held.wait(5)
    a.wait(lambda s: s["drag"] == "Move “b.txt” to Trash", "over Trash again")
    release(a, h)
    a.wait(lambda s: s["jobs"] == 0 and s["count"] == 0, "trashed")
    assert (data / "Trash/files/b.txt").exists()
    assert (data / "Trash/info/b.txt.trashinfo").exists(), "Trash's two folders stay paired"


@check
def dragging_out_of_the_trash_only_copies(h):
    fs = fresh_fs()
    tree(fs, {"work/out-of-trash.txt": "T"})
    a = App(h, fs / "work")
    a.wait(lambda s: s["count"] == 1)
    (Path(a.env["HOME"]) / "out-of-trash.txt").unlink(missing_ok=True)
    shutil.rmtree(Path(a.env["XDG_DATA_HOME"]) / "Trash", ignore_errors=True)
    a.click(ROW_X, row_y(0))
    a.key("Delete")
    a.wait(lambda s: s["count"] == 0 and s["jobs"] == 0, "trashed")
    data = Path(a.env["XDG_DATA_HOME"])
    time.sleep(0.5)  # So the press below isn't a double-click on that name.
    a.click(60, place_y(a.state(), "Trash"))
    a.wait(lambda s: s["dir"].endswith("Trash/files") and "out-of-trash.txt" in s["names"], "in the Trash")
    # The Trash's strip, with its Empty Trash, sits between the toolbar and the list.
    press_and_carry(a, h, "out-of-trash.txt", 60, BAR + 8 + SIDEBAR_HEADING + 15, below=TRASH_STRIP)
    held = holding(a, "shift")
    a.wait(lambda s: s["drag"].startswith("Copy “out-of-trash.txt” to"), "copies even with Shift")
    release(a, h)
    held.wait(5)
    a.wait(lambda s: s["jobs"] == 0, "done")
    assert (data / "Trash/files/out-of-trash.txt").exists() and (data / "Trash/info/out-of-trash.txt.trashinfo").exists()
    assert (Path(a.env["HOME"]) / "out-of-trash.txt").read_text() == "T"


@check
def conflicts_in_a_drag_ask_like_paste(h):
    fs = fresh_fs()
    tree(fs, {"d/a.txt": "old", "a.txt": "new"})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2)
    press_and_carry(a, h, "a.txt", ROW_X, row_y(row_of(a, "d")))
    release(a, h)
    a.wait(lambda s: s["dialog"] == "conflict", "asks")
    time.sleep(0.5)  # The dialog ignores keys at first, so a stray press can't answer it.
    a.key("Escape")
    a.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0, "cancelled")
    assert (fs / "d/a.txt").read_text() == "old" and (fs / "a.txt").read_text() == "new"

# Two windows tile side by side, so a drag can leave one and reach the other.
OTHER_X = 640


def two_windows(h, fs):
    """Windows on fs/src and fs/dst. The second has the keyboard."""
    a = App(h, fs / "src")
    a.wait(lambda s: s["count"] > 0, "the first window")
    b = App(h, fs / "dst", state_name="state2.json")
    b.wait(lambda s: s["dir"] == str(fs / "dst"), "the second window")
    time.sleep(0.3)  # The first window has to take its new size.
    return a, b


def carry_out(a, h, name, x, y):
    """Presses on a row in the left window and carries it out of the window, button down."""
    a.move(ROW_X, row_y(row_of(a, name)))
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.03)
    a.move(ROW_X + 20, row_y(row_of(a, name)) + 2)
    a.wait(lambda s: s["drag"] not in ("", "pressed"), "dragging")
    a.move(OTHER_X - 20, 500)
    a.move(OTHER_X + 20, 500)
    a.wait(lambda s: s["drag"] == "out", "handed to the compositor")
    a.move(x, y)


DRAGSOURCE = ROOT / "tests/dragsource.py"


def browser_drag(h, a, fs, address, picture=None, over=None):
    """Drags from a stand-in browser (tests/dragsource.py), on the right, into the window `a`,
    which is on the left, holding over `over` (x, y) before letting go. Returns the state seen
    while over it."""
    cmd = ["python3", "-B", str(DRAGSOURCE), address] + ([str(picture)] if picture else [])
    env = dict(a.env, GSK_RENDERER="cairo", GDK_BACKEND="wayland", GTK_A11Y="none")
    source = subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=open(SCRATCH / "stderr.log", "a"), text=True)
    try:
        assert source.stdout.readline().strip() == "ready", "the drag source started"
        time.sleep(0.4)  # The window on the left has to take its new size.
        x, y = over or (300, 400)
        a.move(OTHER_X + 300, 400)
        h.pointer(f"button {BTN_LEFT} 1")
        time.sleep(0.05)
        for step in (OTHER_X + 280, OTHER_X + 200, OTHER_X - 20, x + 20):
            a.move(step, 400)
            time.sleep(0.03)
        a.move(x, y)
        seen = a.wait(lambda s: s["drag"] != "", "the drag arrives")
        time.sleep(0.1)
        seen = a.state()
        release(a, h)
        time.sleep(0.3)
        return seen
    finally:
        source.terminate()
        source.wait(timeout=5)


@check
def a_picture_dragged_from_a_browser_is_saved_and_a_link_or_nothing_is_named(h):
    fs = fresh_fs()
    tree(fs, {"keep.txt": "k"})
    shot = SCRATCH / "columns-source.png"
    shot.write_bytes(png_bytes(12, 8))
    a = App(h, fs)
    a.wait(lambda s: s["names"] == ["keep.txt"], "the folder")
    seen = browser_drag(h, a, fs, "https://github.com/omacom/folio/raw/main/docs/columns.png?raw=true", shot)
    assert place_flags(seen, "Trash") == {"off"}, "the Trash is dimmed for a picture"
    s = a.wait(lambda s: "columns.png" in s["names"], "saved", timeout=10)
    assert (fs / "columns.png").read_bytes() == shot.read_bytes(), "the picture itself"
    assert s["selected"] == ["columns.png"], "and selected"
    assert place_flags(s, "Trash") == set(), "the Trash is back once it's over"
    # Again: a new name, never over the first.
    browser_drag(h, a, fs, "https://github.com/omacom/folio/raw/main/docs/columns.png?raw=true", shot)
    a.wait(lambda s: "columns (2).png" in s["names"], "saved beside it", timeout=10)
    # Only a link: nothing to save, and it says why.
    browser_drag(h, a, fs, "https://example.com/a/page")
    s = a.wait(lambda s: any("held a link" in n for n in s["notices"]), "says it's a link")
    assert sorted(s["names"]) == ["columns (2).png", "columns.png", "keep.txt"], s["names"]
    # Nothing usable: no file, no picture, no web address.
    browser_drag(h, a, fs, "about:blank")
    s = a.wait(lambda s: any("Couldn't get any files" in n for n in s["notices"]), "says nothing came")
    assert sorted(s["names"]) == ["columns (2).png", "columns.png", "keep.txt"], s["names"]
    assert a.alive()
    a.close()


@check
def recent_lists_used_files_newest_first_and_shows_them_in_their_folders(h):
    fs = fresh_fs()
    tree(fs, {"a/old.txt": "o", "b/new.txt": "n", "a/middle.txt": "m", "keep.txt": "k"})
    a = App(h, fs, launch=False)
    data = Path(a.env["XDG_DATA_HOME"])
    data.mkdir(parents=True, exist_ok=True)
    listed = data / "recently-used.xbel"

    def write_list(entries):
        marks = "".join(f'<bookmark href="file://{p}" added="{t}" modified="{t}" visited="{t}"/>' for p, t in entries)
        # Apps write a new list and rename it over the old one.
        part = data / "recently-used.xbel.part"
        part.write_text(f'<?xml version="1.0"?><xbel version="1.0">{marks}</xbel>')
        part.rename(listed)

    entries = [(fs / "a/old.txt", "2026-01-01T00:00:00Z"), (fs / "b/new.txt", "2026-03-01T00:00:00Z"), (fs / "gone.txt", "2026-04-01T00:00:00Z"), (fs / "a/middle.txt", "2026-02-01T00:00:00Z")]
    write_list(entries)
    a = App(h, fs)
    s = a.wait(lambda s: sorted(s["names"]) == ["a", "b", "keep.txt"], "the folder")
    assert "Recent" in s["places"], s["places"]
    click_place(a, s, "Recent")
    s = a.wait(lambda s: s["dir"] == str(listed) and s["names"] == ["new.txt", "middle.txt", "old.txt"], "newest first, the missing file left out")
    a.shot("recent")
    # Another app uses a file: Recent follows the list as it changes.
    write_list(entries + [(fs / "keep.txt", "2026-05-01T00:00:00Z")])
    a.wait(lambda s: s["names"] == ["keep.txt", "new.txt", "middle.txt", "old.txt"], "the newly used file on top")
    # Show in folder goes to where the file is, with it selected; Back comes back.
    a.click(ROW_X, row_y(2), 0x111)
    menu_choose(a, "Show in folder")
    a.wait(lambda s: s["dir"] == str(fs / "a") and s["selected"] == ["middle.txt"], "middle.txt in its folder")
    a.key("Left", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(listed), "back in Recent")
    # A rename is refused: Recent only lists files.
    a.key("F2")
    a.wait(lambda s: any("Recent only lists files" in n for n in s["notices"]), "says it only lists")
    assert (fs / "a/middle.txt").exists() and a.alive()
    a.close()


@check
def a_plain_drag_moves_to_another_window_on_the_same_disk(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "src/b.txt": "B", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    carry_out(a, h, "a.txt", OTHER_X + 400, 500)
    b.wait(lambda s: s["drag"] == "Move to dst", "the other window says it will move")
    b.shot("drag-between-windows")
    release(a, h)
    b.wait(lambda s: s["jobs"] == 0 and "a.txt" in s["names"], "arrived")
    a.wait(lambda s: s["drag"] == "" and s["names"] == ["b.txt"], "gone from the first")
    assert (fs / "dst/a.txt").read_text() == "A" and not (fs / "src/a.txt").exists()
    assert b.state()["drag"] == ""


@check
def ctrl_copies_to_another_window(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    a.move(300, 600)
    time.sleep(0.1)
    held = holding(a, "ctrl")
    time.sleep(0.1)
    carry_out(a, h, "a.txt", OTHER_X + 400, 500)
    b.wait(lambda s: s["drag"] == "Copy to dst", "says it will copy")
    release(a, h)
    held.wait(5)
    b.wait(lambda s: s["jobs"] == 0 and "a.txt" in s["names"], "arrived")
    assert (fs / "dst/a.txt").read_text() == "A" and (fs / "src/a.txt").read_text() == "A"


@check
def ctrl_and_shift_link_in_another_window(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    a.move(300, 600)
    time.sleep(0.1)
    held = holding(a, "ctrl", "shift")
    time.sleep(0.1)
    carry_out(a, h, "a.txt", OTHER_X + 400, 500)
    b.wait(lambda s: s["drag"] == "Link in dst", "says it will link")
    release(a, h)
    held.wait(5)
    b.wait(lambda s: s["jobs"] == 0 and "a.txt" in s["names"], "arrived")
    assert (fs / "dst/a.txt").is_symlink() and (fs / "src/a.txt").read_text() == "A"


@check
def another_window_on_another_disk_copies_unless_shift_moves(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "src/b.txt": "B", "disk/.placeholder": ""})
    a = App(h, fs / "src")
    a.wait(lambda s: s["count"] == 2, "the first window")
    b = AppWithDisk2(h, fs / "disk")
    b.wait(lambda s: s["dir"] == str(fs / "disk"), "the second window")
    time.sleep(0.3)
    # Shift first: a press with Shift held extends a selection, and nothing's selected yet.
    a.move(300, 600)
    time.sleep(0.1)
    held = holding(a, "shift")
    time.sleep(0.1)
    carry_out(a, h, "a.txt", OTHER_X + 400, 500)
    b.wait(lambda s: s["drag"] == "Move to disk", "Shift says move")
    release(a, h)
    held.wait(5)
    b.wait(lambda s: s["jobs"] == 0 and "a.txt" in s["names"], "arrived")
    a.wait(lambda s: s["drag"] == "" and "a.txt" not in s["names"], "gone from the first")
    assert not (fs / "src/a.txt").exists(), "the source goes"
    carry_out(a, h, "b.txt", OTHER_X + 400, 500)
    b.wait(lambda s: s["drag"] == "Copy to disk", "copies across disks")
    release(a, h)
    b.wait(lambda s: s["jobs"] == 0 and "b.txt" in s["names"], "arrived")
    a.wait(lambda s: s["drag"] == "", "the first window is free")
    assert (fs / "src/b.txt").read_text() == "B", "the source stays"


@check
def shift_moves_to_another_window_and_it_can_be_undone(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "src/b.txt": "B", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    # Keyboard focus follows the pointer here, so hold Shift once it's in the first window.
    a.move(300, 600)
    time.sleep(0.1)
    held = holding(a, "shift")
    time.sleep(0.1)
    carry_out(a, h, "a.txt", OTHER_X + 400, 500)
    b.wait(lambda s: s["drag"] == "Move to dst", "says it will move")
    release(a, h)
    held.wait(5)
    b.wait(lambda s: s["jobs"] == 0 and "a.txt" in s["names"], "arrived")
    a.wait(lambda s: s["drag"] == "" and s["names"] == ["b.txt"], "gone from the first")
    assert (fs / "dst/a.txt").read_text() == "A" and not (fs / "src/a.txt").exists()
    # The window that did the work can undo it, once a click has given it the keyboard.
    b.click(OTHER_X + 410, 600)
    time.sleep(0.1)
    b.key("z", mods=["ctrl"])
    b.wait(lambda s: s["jobs"] == 0 and "a.txt" not in s["names"], "undone")
    assert (fs / "src/a.txt").read_text() == "A"


@check
def a_drag_can_land_on_a_folder_in_another_window(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "dst/inner/keep": "k", "dst/z.txt": "Z"})
    a, b = two_windows(h, fs)
    carry_out(a, h, "a.txt", OTHER_X + 400, row_y(row_of(b, "inner")))
    b.wait(lambda s: s["drag"] == "Move to inner", "over the folder")
    release(a, h)
    b.wait(lambda s: s["jobs"] == 0 and (fs / "dst/inner/a.txt").exists(), "in the folder")
    assert (fs / "dst/inner/a.txt").read_text() == "A"


@check
def several_files_go_together_to_another_window(h):
    fs = fresh_fs()
    tree(fs, {"src/a b.txt": "A", "src/c#d.txt": "C", "src/é.txt": "E", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    # Keyboard focus follows the pointer here.
    a.click(ROW_X, row_y(0))
    time.sleep(0.1)
    a.key("a", mods=["ctrl"])
    a.wait(lambda s: len(s["selected"]) == 3, "all selected")
    time.sleep(0.5)
    carry_out(a, h, "c#d.txt", OTHER_X + 400, 500)
    release(a, h)
    b.wait(lambda s: s["jobs"] == 0 and len(s["names"]) == 4, "all arrived")
    for name, text in (("a b.txt", "A"), ("c#d.txt", "C"), ("é.txt", "E")):
        assert (fs / "dst" / name).read_text() == text, name
        assert not (fs / "src" / name).exists(), "a plain drag moves on the same disk"


@check
def releasing_outside_any_target_moves_nothing(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    # The other window's path bar takes nothing.
    carry_out(a, h, "a.txt", OTHER_X + 400, 20)
    time.sleep(0.1)
    assert b.state()["drag"] == ""
    release(a, h)
    a.wait(lambda s: s["drag"] == "", "the drag ends")
    time.sleep(0.2)
    assert (fs / "src/a.txt").exists() and not (fs / "dst/a.txt").exists()
    assert a.state()["jobs"] == 0 and b.state()["jobs"] == 0


@check
def a_drag_can_come_back_and_land_in_its_own_window(h):
    fs = fresh_fs()
    tree(fs, {"src/d/keep": "k", "src/a.txt": "A", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    carry_out(a, h, "a.txt", OTHER_X + 400, 500)
    b.wait(lambda s: s["drag"] == "Move to dst", "over the other window")
    a.move(ROW_X, row_y(row_of(a, "d")))
    a.wait(lambda s: s["drag"] == "Move “a.txt” to d", "back over its own window")
    b.wait(lambda s: s["drag"] == "", "the other window lets go")
    release(a, h)
    a.wait(lambda s: s["drag"] == "" and s["jobs"] == 0 and (fs / "src/d/a.txt").exists(), "moved")
    assert not (fs / "dst/a.txt").exists()
    # And the pointer works normally afterwards.
    a.move(ROW_X, row_y(0))
    a.click(ROW_X, row_y(0))
    a.wait(lambda s: s["selected"] == ["d"], "clicks work again")


@check
def dropping_back_where_they_came_from_does_nothing(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "A", "src/b.txt": "B", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    carry_out(a, h, "a.txt", OTHER_X + 400, 500)
    a.move(ROW_X, row_y(5))
    a.wait(lambda s: s["drag"] == "“a.txt”", "its own folder is no target")
    release(a, h)
    a.wait(lambda s: s["drag"] == "", "ended")
    time.sleep(0.2)
    assert sorted(os.listdir(fs / "src")) == ["a.txt", "b.txt"]
    assert a.state()["dialog"] == "" and a.state()["jobs"] == 0


@check
def a_conflict_from_another_window_asks_in_the_window_doing_the_work(h):
    fs = fresh_fs()
    tree(fs, {"src/a.txt": "new", "dst/a.txt": "old"})
    a, b = two_windows(h, fs)
    carry_out(a, h, "a.txt", OTHER_X + 400, 500)
    b.wait(lambda s: s["drag"] == "Move to dst", "over the other window")
    release(a, h)
    b.wait(lambda s: s["dialog"] == "conflict", "asks")
    a.wait(lambda s: s["drag"] == "", "the first window is free")
    assert (fs / "dst/a.txt").read_text() == "old" and (fs / "src/a.txt").read_text() == "new"
    # The dialog ignores keys at first, and a click gives this window the keyboard.
    time.sleep(0.5)
    b.click(OTHER_X + 410, 700)
    time.sleep(0.1)
    b.key("Escape")
    b.wait(lambda s: s["dialog"] == "" and s["jobs"] == 0, "cancelled")
    assert (fs / "dst/a.txt").read_text() == "old" and (fs / "src/a.txt").read_text() == "new"


def bookmarks_file(a):
    return Path(a.env["XDG_CONFIG_HOME"]) / "gtk-3.0/bookmarks"


def press(a, h, x, y):
    a.move(x, y)
    h.pointer(f"button {BTN_LEFT} 1")
    time.sleep(0.03)


@check
def folders_pin_to_the_sidebar_by_dragging_and_reorder_there(h):
    fs = fresh_fs()
    tree(fs, {"work/Projects/p": "p", "work/Notes/n": "n", "work/a.txt": "A"})
    shutil.rmtree(SCRATCH / "client/config/gtk-3.0", ignore_errors=True)
    a = App(h, fs / "work")
    a.wait(lambda s: s["count"] == 3)
    # After a check with two windows, this one has to take the whole screen first.
    time.sleep(0.3)
    # A remote bookmark another app wrote, which Gannet doesn't show and has to keep.
    conf = bookmarks_file(a)
    conf.parent.mkdir(parents=True, exist_ok=True)
    conf.write_text("sftp://server/srv Server\n")
    s = a.wait(lambda s: "Trash" in [p.split("|")[0] for p in s["places"]])
    below_trash = place_y(s, "Trash") + 15 + SIDEBAR_GAP // 2
    # A file has nowhere to go between places.
    press_and_carry(a, h, "a.txt", 60, below_trash)
    a.wait(lambda s: s["drag"] == "“a.txt”", "a file isn't pinned")
    release(a, h)
    # A folder dropped just below Trash is pinned there.
    press_and_carry(a, h, "Projects", 60, below_trash)
    a.wait(lambda s: s["drag"] == "Pin “Projects”", "says it will pin")
    a.shot("pin-a-folder")
    release(a, h)
    s = a.wait(lambda s: "Projects" in s["places"] and s["drag"] == "", "pinned")
    assert s["headings"][1] == place_index(s, "Projects"), "under a heading of its own"
    assert (fs / "work/Projects/p").exists(), "the folder stays where it is"
    # The next one lands below it: near the bottom edge of the pin, not on it.
    press_and_carry(a, h, "Notes", 60, place_y(s, "Projects") + 12)
    a.wait(lambda s: s["drag"] == "Pin “Notes”", "says it will pin below")
    release(a, h)
    s = a.wait(lambda s: "Notes" in s["places"], "pinned second")
    assert place_index(s, "Notes") == place_index(s, "Projects") + 1
    text = conf.read_text()
    assert text.startswith("sftp://server/srv Server\n") and text.count("file://") == 2, text
    a.shot("pins-in-the-sidebar")
    # Alt and a number follow the sidebar, pins included.
    a.key(str(place_index(s, "Notes") + 1), mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs / "work/Notes"), "Alt opens the pin")
    a.key("Left", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs / "work"), "back")
    # Escape puts a carried pin back.
    press(a, h, 60, place_y(s, "Projects"))
    a.move(60, place_y(s, "Projects") + 10)
    a.move(60, place_y(s, "Notes") + 12)
    a.wait(lambda s: s["drag"] == "pin to 2", "carrying the first pin below the second")
    a.shot("pin-reorder")
    a.key("Escape")
    a.wait(lambda s: s["drag"] == "", "Escape ends it")
    release(a, h)
    assert conf.read_text() == text, "nothing changed"
    assert a.state()["dir"] == str(fs / "work"), "and the release doesn't open it"
    # A click opens a pin.
    a.click(60, place_y(s, "Projects"))
    a.wait(lambda s: s["dir"] == str(fs / "work/Projects"), "a click opens it")
    a.key("Left", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs / "work"), "back")
    a.close()

    # Two windows share the pins, and one that changes them changes the other.
    tree(fs, {"src/Extra/e": "e", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    s = b.wait(lambda s: "Projects" in s["places"] and "Notes" in s["places"], "the other window has the pins")
    sa = a.wait(lambda s: "Notes" in s["places"])
    press(a, h, 60, place_y(sa, "Notes"))
    a.move(60, place_y(sa, "Notes") - 10)
    a.move(60, place_y(sa, "Projects") - 5)
    a.wait(lambda s: s["drag"] == "pin to 0", "carrying the second pin above the first")
    release(a, h)
    reordered = lambda s: place_index(s, "Notes") < place_index(s, "Projects")
    a.wait(reordered, "reordered here")
    b.wait(reordered, "and in the other window")
    assert conf.read_text().startswith("sftp://server/srv Server\n")
    # A folder dragged from one window to between the other's places is pinned there.
    sb = b.state()
    carry_out(a, h, "Extra", OTHER_X + 60, place_y(sb, "Projects") + 12)
    b.wait(lambda s: s["drag"] == "Pin to the sidebar", "the other window says it will pin")
    b.shot("pin-from-another-window")
    release(a, h)
    b.wait(lambda s: "Extra" in s["places"], "pinned in the other window")
    a.wait(lambda s: "Extra" in s["places"] and s["drag"] == "", "and in this one")
    assert (fs / "src/Extra/e").exists(), "the folder stays where it was"
    # Unpinning from a pin's menu leaves its folder and the other bookmarks alone.
    sa = a.state()
    y = place_y(sa, "Projects")
    a.click(60, y, button=BTN_LEFT + 1)
    assert a.wait(lambda s: s["menu"], "the pin's menu")["menu_items"] == ["Open", "Open in new tab", "Unpin"]
    a.shot("pin-menu")
    # The third item, Unpin: menu items are 44 px tall.
    a.click(80, y + 4 + 2 * 44 + 22)
    b.wait(lambda s: "Projects" not in s["places"], "unpinned in the other window too")
    assert (fs / "work/Projects/p").exists()
    assert conf.read_text().startswith("sftp://server/srv Server\n")
    a.close()
    b.close()


@check
def a_long_sidebar_scrolls_and_drags_near_its_edges_scroll_it(h):
    fs = fresh_fs()
    pins = [f"Pin{i:02}" for i in range(1, 26)]
    tree(fs, {f"pins/{n}/x": "x" for n in pins} | {"work/Late/l": "l", "work/a.txt": "A"})
    a = App(h, fs / "work")
    a.wait(lambda s: s["count"] == 2)
    # After a check with two windows, this one has to take the whole screen first.
    time.sleep(0.3)
    conf = bookmarks_file(a)
    conf.parent.mkdir(parents=True, exist_ok=True)
    conf.write_text("".join((fs / "pins" / n).as_uri() + "\n" for n in pins))
    s = a.wait(lambda s: "Pin25" in [p.split("|")[0] for p in s["places"]] and s["side_max"] > 0, "the pins don't fit")
    bottom = 800 - 26
    assert place_y(s, "Pin25") > bottom, "the last pin is below the window's edge"
    a.shot("sidebar-long-top")
    # The wheel over the sidebar scrolls it, and not the list.
    a.move(60, 400)
    a.scroll(2)
    s = a.wait(lambda s: s["side_scroll"] > 0, "the wheel scrolls the sidebar")
    assert s["scroll"] == 0
    a.scroll(50)
    s = a.wait(lambda s: s["side_scroll"] == s["side_max"], "to the end")
    assert place_y(s, "Pin25") + 15 <= bottom, "the last pin is in full view"
    a.shot("sidebar-long-bottom")
    # A click lands on the place drawn there, scrolled.
    a.click(60, place_y(s, "Pin25"))
    a.wait(lambda s: s["dir"] == str(fs / "pins/Pin25"), "a click opens the pin scrolled to")
    a.key("Left", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs / "work"), "back")
    # Alt and a number bring a place scrolled out of view back into it.
    digit = place_index(s, "Pin01") + 1
    assert digit <= 9, digit
    a.key(str(digit), mods=["alt"])
    s = a.wait(lambda s: s["dir"] == str(fs / "pins/Pin01"), "Alt opens the first pin")
    assert place_y(s, "Pin01") - 15 - SIDEBAR_HEADING >= BAR, "with it and its heading in view"
    a.key("Left", mods=["alt"])
    a.wait(lambda s: s["dir"] == str(fs / "work"), "back")
    a.move(60, 400)
    a.scroll(-50)
    a.wait(lambda s: s["side_scroll"] == 0, "back at the top")
    # A folder held near the bottom edge scrolls the sidebar to the end. Just below the last
    # pin, which was out of view, it's pinned.
    press_and_carry(a, h, "Late", 60, bottom - 4)
    s = a.wait(lambda s: s["side_scroll"] == s["side_max"], "the drag scrolled it to the end")
    a.move(60, place_y(s, "Pin25") + 12)
    a.wait(lambda s: s["drag"] == "Pin “Late”", "says it will pin below the last")
    a.shot("sidebar-drag-scrolled")
    release(a, h)
    s = a.wait(lambda s: "Late" in [p.split("|")[0] for p in s["places"]] and s["drag"] == "", "pinned")
    assert place_index(s, "Late") == place_index(s, "Pin25") + 1, s["places"]
    # A pin carried up to the top edge scrolls it back, and goes first. With no drives or
    # shares below the pins, the new last pin is just past the end, so it's scrolled to first.
    a.move(60, 400)
    a.scroll(50)
    s = a.wait(lambda s: s["side_scroll"] == s["side_max"] and place_y(s, "Late") + 15 <= bottom, "the new pin in view")
    press(a, h, 60, place_y(s, "Late"))
    a.move(60, place_y(s, "Late") - 10)
    a.move(60, BAR + 4)
    a.wait(lambda s: s["side_scroll"] == 0 and s["drag"] == "pin to 0", "carried to the top")
    a.shot("sidebar-pin-carried-up")
    release(a, h)
    s = a.wait(lambda s: place_index(s, "Late") == place_index(s, "Pin01") - 1, "it's the first pin")
    a.close()

    # A drag from another window, held still at the edge, scrolls the sidebar it's over.
    tree(fs, {"src/Extra/e": "e", "dst/keep": "k"})
    a, b = two_windows(h, fs)
    b.wait(lambda s: s["side_max"] > 0 and s["side_scroll"] == 0, "the other window's sidebar doesn't fit either")
    carry_out(a, h, "Extra", OTHER_X + 60, bottom - 4)
    s = b.wait(lambda s: s["side_scroll"] == s["side_max"], "the drag scrolled the other window's sidebar")
    a.move(OTHER_X + 60, place_y(s, "Pin25") + 12)
    b.wait(lambda s: s["drag"] == "Pin to the sidebar", "says it will pin below the last")
    b.shot("sidebar-drag-from-another-window")
    release(a, h)
    s = b.wait(lambda s: "Extra" in [p.split("|")[0] for p in s["places"]], "pinned there")
    assert place_index(s, "Extra") == place_index(s, "Pin25") + 1, s["places"]
    a.close()
    b.close()


class InputMethod:
    """The stand-in input method (bench/harness/ime). Each call returns what it's been told."""

    def __init__(self, a):
        tool = Path(__file__).resolve().parent.parent / "target/ime/release/ime"
        assert tool.exists(), "run: (cd bench/harness/ime && CARGO_TARGET_DIR=../../../target/ime cargo build --release)"
        self.proc = subprocess.Popen([str(tool)], env=a.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1)
        assert self.answer() == "ok\n"

    def answer(self):
        # One line for each line sent, so nothing's left in Python's buffer for select to miss.
        ready, _, _ = select.select([self.proc.stdout], [], [], 5)
        assert ready, "the stand-in input method didn't answer"
        return self.proc.stdout.readline()

    def call(self, *parts):
        self.proc.stdin.write("\t".join(map(str, parts)) + "\n")
        return json.loads(self.answer())

    def step(self, composing="", cursor=None, commit="", delete=(0, 0)):
        begin, end = cursor or (len(composing.encode()),) * 2
        return self.call("step", composing, begin, end, commit, *delete)

    def wait(self, pred, what, timeout=6):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            s = self.call("state")
            if pred(s):
                return s
            time.sleep(0.01)
        raise AssertionError(f"timed out waiting for the input method to hear {what}: {s}")

    def close(self):
        self.proc.kill()
        self.proc.wait()


def magenta(a):
    """Where the input method's window is on screen, as x, y, w, h, or None."""
    ppm = SCRATCH / "ime.ppm"
    subprocess.run(["grim", "-t", "ppm", str(ppm)], env=a.env, capture_output=True, timeout=10)
    head, size, depth, px = ppm.read_bytes().split(b"\n", 3)
    w, _ = map(int, size.split())
    at = [i // 3 for i in range(0, len(px) - 2, 3) if px[i:i + 3] == b"\xff\x00\xff"]
    if not at:
        return None
    xs, ys = [i % w for i in at], [i // w for i in at]
    return min(xs), min(ys), max(xs) - min(xs) + 1, max(ys) - min(ys) + 1


@check
def an_input_method_types_a_name_and_a_filter(h):
    """Japanese typed into Rename and the filter through an input method: what's being composed
    shows in the field without changing it, its window opens by the caret, and what's committed
    is typed. It's told of the field, and that there's none once it closes. At 1x and 2x."""
    for scale in (1, 2):
        fs = fresh_fs()
        tree(fs, {"report.txt": "x", "other.txt": "y"})
        a = App(h, fs)
        ime = None
        try:
            if scale == 2:
                a.sway("output * scale 2")
            a.wait(lambda s: s["count"] == 2 and s["targets"]["row_h"] == scale * ROW, "listed")
            ime = InputMethod(a)
            assert not ime.call("state")["active"], "nothing to type in yet"
            a.key("End")
            a.wait(lambda s: s["selected"] == ["report.txt"], "picked")
            a.key("F2")
            told = ime.wait(lambda t: t["active"], "of the rename field")
            assert (told["text"], {told["cursor"], told["anchor"]}, told["purpose"]) == ("report.txt", {0, 6}, "Normal"), told

            ime.step("にほん", cursor=(0, 9))
            s = a.wait(lambda s: s["composing"] == "にほん", "composing")
            assert s["edit"] == "rename:report.txt", s["edit"]
            time.sleep(0.2)
            a.shot(f"ime-rename-composing-{scale}x")
            # The compositor puts the window under the caret, both in logical pixels.
            cx, cy, _, ch = (v / scale for v in a.state()["targets"]["caret"])
            x, y, w, _ = (v / scale for v in magenta(a))
            assert w == 120 and abs(x - cx) <= 2 and abs(y - (cy + ch)) <= 2, f"{scale}x: window at {x},{y}, caret at {cx},{cy} {ch} tall"

            ime.step(commit="日本")
            s = a.wait(lambda s: s["edit"] == "rename:日本.txt" and s["composing"] is None, "committed over the stem")
            told = ime.wait(lambda t: t["text"] == "日本.txt", "the new text")
            assert (told["cursor"], told["anchor"], told["cause"]) == (6, 6, "InputMethod"), told
            # Taken back and typed again, as some input methods correct a word.
            ime.step(commit="本日", delete=(6, 0))
            a.wait(lambda s: s["edit"] == "rename:本日.txt", "corrected")
            a.key("Return")
            a.wait(lambda s: "本日.txt" in s["names"] and s["edit"] == "none", "renamed")
            assert (fs / "本日.txt").read_text() == "x"
            ime.wait(lambda t: not t["active"], "that the field closed")

            # With no field open, what it sends goes nowhere.
            ime.step("にほん", commit="日本")
            time.sleep(0.2)
            s = a.state()
            assert s["composing"] is None and s["edit"] == "none" and s["filter"] == "", s

            # The filter narrows once it's committed, not while it's composed.
            a.key("f", mods=("ctrl",))
            ime.wait(lambda t: t["active"] and t["text"] == "", "of the filter")
            ime.step("ほん")
            s = a.wait(lambda s: s["composing"] == "ほん", "composing in the filter")
            assert s["count"] == 2, s["count"]
            a.shot(f"ime-filter-composing-{scale}x")
            ime.step(commit="本")
            a.wait(lambda s: s["filter"] == "本" and s["names"] == ["本日.txt"], "filtered")
        finally:
            if ime:
                ime.close()
            if scale == 2:
                a.sway("output * scale 1")
            a.close()


@check
def composing_survives_a_click_and_ends_with_the_window(h):
    """A click while composing keeps what's on screen: a rename uses it. Another window taking the
    keyboard ends the composing, and coming back, the input method works again."""
    fs = fresh_fs()
    tree(fs, {"report.txt": "x", "sub": None})
    a = App(h, fs)
    ime = InputMethod(a)
    b = None
    try:
        a.wait(lambda s: s["count"] == 2, "listed")
        a.key("End")
        a.wait(lambda s: s["selected"] == ["report.txt"], "picked")
        a.key("F2")
        ime.wait(lambda t: t["active"], "of the field")
        ime.step("にほん")
        a.wait(lambda s: s["composing"] == "にほん", "composing")
        a.click(BESIDE_X, 600)
        a.wait(lambda s: "にほん.txt" in s["names"], "renamed to what showed")
        ime.wait(lambda t: not t["active"], "that the field closed")

        a.key("f", mods=("ctrl",))
        ime.wait(lambda t: t["active"], "of the filter")
        ime.step("に")
        a.wait(lambda s: s["composing"] == "に", "composing in the filter")
        b = App(h, fs / "sub", state_name="state2.json")
        a.wait(lambda s: s["composing"] is None, "over once the other window has the keyboard")
        ime.wait(lambda t: not t["active"], "that no field has the keyboard")
        b.close()
        b = None
        ime.wait(lambda t: t["active"], "of the filter again")
        ime.step(commit="日")
        a.wait(lambda s: s["filter"] == "日", "typed after coming back")
    finally:
        ime.close()
        if b:
            b.close()
        a.close()


@check
def an_input_method_types_in_open_withs_search(h):
    fs = fresh_fs()
    tree(fs, {"notes.md": "# hi"})
    share, _ = stand_in_apps()
    a = App(h, fs, extra_env={"XDG_DATA_DIRS": str(share)})
    ime = InputMethod(a)
    try:
        a.wait(lambda s: s["count"] == 1, "listed")
        a.key("Home")
        a.key("Menu")
        a.wait(lambda s: s["menu_at"] == "Open", "the menu")
        (SCRATCH / "state.json.openwith").unlink(missing_ok=True)
        a.key("Down")
        a.wait(lambda s: s["menu_at"] == "Open with…", "Open with… picked")
        a.key("Return")
        h.wait_window(10)
        wait_open_with(lambda s: s["rows"], "the apps")
        ime.wait(lambda t: t["active"], "of the search field")
        ime.step("wri")
        s = wait_open_with(lambda s: s["composing"] == "wri", "composing")
        assert s["search"] == "", s
        a.shot("ime-open-with-composing")
        ime.step(commit="wri")
        wait_open_with(lambda s: s["search"] == "wri" and s["composing"] is None and s["picked"] == "writer.desktop", "searched")
        a.key("Escape")
        a.key("Escape")
    finally:
        ime.close()
        a.close()


@check
def an_input_method_types_in_the_path_a_new_folder_and_a_save_dialog(h):
    fs = fresh_fs()
    tree(fs, {"日本/a.txt": "x"})
    a = App(h, fs)
    ime = InputMethod(a)
    try:
        a.wait(lambda s: s["count"] == 1, "listed")
        a.key("l", mods=("ctrl",))
        ime.wait(lambda t: t["active"] and t["text"].rstrip("/") == str(fs), "of the path")
        a.key("End")
        a.type("/")
        ime.step("にほん")
        a.wait(lambda s: s["composing"] == "にほん", "composing in the path")
        ime.step(commit="日本")
        a.wait(lambda s: s["edit"].endswith("/日本"), "in the path")
        a.key("Return")
        a.wait(lambda s: s["dir"] == str(fs / "日本") and s["names"] == ["a.txt"], "went there")
        ime.wait(lambda t: not t["active"], "that the path closed")
        a.key("n", mods=("ctrl", "shift"))
        ime.wait(lambda t: t["active"] and t["text"] == "New Folder", "of the new folder's name")
        ime.step("しゃしん")
        a.wait(lambda s: s["composing"] == "しゃしん", "composing a folder's name")
        ime.step(commit="写真")
        a.wait(lambda s: s["edit"] == "newfolder:写真", "named")
        a.key("Return")
        a.wait(lambda s: "写真" in s["names"], "made")
        assert (fs / "日本/写真").is_dir()
        a.close()
        a = App(h, None, args=["--choose", "save", "--folder", str(fs), "--name", "report.txt"])
        a.wait(lambda s: s["chooser"] and s["chooser"]["name_focused"], "the Save dialog")
        ime.wait(lambda t: t["active"] and t["text"] == "report.txt", "of the name to save as")
        a.key("a", mods=("ctrl",))
        ime.step("ほん")
        a.wait(lambda s: s["composing"] == "ほん", "composing the name")
        a.shot("ime-save-composing")
        ime.step(commit="本.txt")
        a.wait(lambda s: s["chooser"]["name"] == "本.txt", "the name to save as")
    finally:
        ime.close()
        a.close()


@check
def an_input_method_is_never_told_a_passphrase(h):
    """A locked drive's passphrase: the input method hears it's a password, never what's in it,
    and can still type there. It shows as dots, composed or not."""
    fs = fresh_fs()
    media = SCRATCH / "media"
    shutil.rmtree(media, ignore_errors=True)
    tree(media, {"SECRETS/diary.txt": "dear diary"})
    disks = StandIn(media)
    a = ime = None
    try:
        disks.say("drive Stick Kingston-1234", "luks sdb2 Stick hunter2 SECRETS")
        a = App(h, fs, extra_env={**disks.env})
        s = a.wait(lambda s: place_flags(s, "8.0 GB Volume") == {"locked", "eject"}, "the locked volume")
        ime = InputMethod(a)
        click_place(a, s, "8.0 GB Volume")
        a.wait(lambda s: s["dialog"] == "unlock", "asked for the passphrase")
        told = ime.wait(lambda t: t["active"], "of the passphrase field")
        # Hidden text and sensitive data, as the protocol numbers them.
        assert told["purpose"] == "Password" and told["hint"] == "ContentHint(HiddenText | SensitiveData)", told
        a.type("hunt")
        ime.step("er")
        a.wait(lambda s: s["composing"] == "er", "composing a passphrase")
        a.shot("ime-passphrase-composing")
        ime.step(commit="er")
        a.type("2")
        time.sleep(0.2)
        told = ime.call("state")
        assert (told["text"], told["cursor"], told["anchor"]) == ("", 0, 0), told
        a.key("Return")
        a.wait(lambda s: s["dialog"] == "" and s["dir"] == str(media / "SECRETS"), "unlocked with what was typed", timeout=10)
    finally:
        if ime:
            ime.close()
        if a:
            a.close()
        disks.stop()


@check
def dead_keys_and_compose_type_accents(h):
    fs = fresh_fs()
    tree(fs, {"a.txt": "x"})
    a = App(h, fs)
    try:
        a.wait(lambda s: s["count"] == 1, "listed")
        a.key("f", mods=("ctrl",))
        a.wait(lambda s: s["edit"] == "filter:", "the filter")
        a.key("dead_acute", "e")
        a.wait(lambda s: s["edit"] == "filter:é", "an accent from a dead key")
        a.key("Multi_key", "n", "asciitilde", "x")
        a.wait(lambda s: s["edit"] == "filter:éñx", "and from Compose")
        # A key in no sequence is itself, and Escape ends one without closing the field.
        a.key("dead_acute", "Escape", "z", "dead_acute", "t")
        a.wait(lambda s: s["edit"] == "filter:éñxzt", "typing after one left unfinished")
        # Holding the last key of a sequence doesn't repeat it; holding any other key does.
        hold = lambda *keys: subprocess.run(["wtype", *keys, "-s", "900"], env=a.env, capture_output=True, timeout=10)
        hold("-k", "dead_acute", "-P", "o", "-s", "900", "-p", "o")
        a.wait(lambda s: s["edit"] == "filter:éñxztó", "one accented letter from a held key")
        hold("-P", "w", "-s", "900", "-p", "w")
        a.wait(lambda s: s["edit"].startswith("filter:éñxztóww"), "a plain held key repeats")
    finally:
        a.close()


def tip_of(s):
    return (s.get("tooltip") or {}).get("text")


def names(o):
    """The name of a part in a dump, and of everything in it."""
    return [o["name"], *(n for c in o.get("children", []) for n in names(c))]


@check
def tooltips_name_the_icons_and_give_cut_names_whole(h):
    fs = fresh_fs()
    media, shares = SCRATCH / "media", SCRATCH / "shares"
    for d in (media, shares):
        shutil.rmtree(d, ignore_errors=True)
    long_name = "a" + "-holiday-photos-from-the-coast" * 5 + ".txt"
    long_drive = "The family photo archive drive"
    tree(fs, {long_name: "x", "short.txt": "x"})
    tree(media, {"PHOTOS/a.txt": "x", "ARCHIVE/b.txt": "x"})
    tree(shares, {"nas/holiday.txt": "sun"})
    disks, gvfs = StandIn(media), Tracker()
    try:
        disks.say("drive Stick Kingston-1234", "fs sdb1 Stick PHOTOS", "mount sdb1")
        a = App(h, fs, extra_env={**disks.env, "DBUS_SESSION_BUS_ADDRESS": gvfs.bus.address})
        gvfs.say(f"connect nas smb-share {shares / 'nas'}")
        s = a.wait(lambda s: s["count"] == 2 and place_flags(s, "PHOTOS") == {"mounted", "eject"} and place_flags(s, "nas") == {"network"}, "listed")
        nav, ejects = s["targets"]["nav"], s["targets"]["ejects"]
        # It waits for the pointer to rest.
        a.move(*middle(nav[2]))
        assert tip_of(a.state()) is None, "not at once"
        a.wait(lambda s: tip_of(s) == "Up (Alt+Up)", "Up's")
        a.shot("tooltip-up")
        a.move(*middle(nav[0]))
        a.wait(lambda s: tip_of(s) == "Back (Alt+Left)", "Back's, straight after", timeout=0.3)
        # Escape hides it and nothing else.
        a.key("Escape")
        s = a.wait(lambda s: tip_of(s) is None, "hidden by Escape")
        assert s["dir"] == str(fs), s["dir"]
        a.move(*middle(ejects[0]))
        a.wait(lambda s: tip_of(s) == "Eject PHOTOS", "the drive's")
        a.shot("tooltip-eject")
        a.move(*middle(ejects[1]))
        a.wait(lambda s: tip_of(s) == "Disconnect nas", "the share's")
        a.shot("tooltip-disconnect")
        # A name that's cut shows whole over its row, and one that fits has none.
        a.move(ROW_X + 100, row_y(0))
        s = a.wait(lambda s: tip_of(s) == long_name, "the long name")
        x, y, w, t_h = s["tooltip"]["rect"]
        assert y == row_y(0) - ROW // 2 and x + w <= 1280, s["tooltip"]
        a.shot("tooltip-name")
        # It takes two lines, so it's over the next row too, and stays while the pointer's on it.
        a.move(ROW_X, row_y(1))
        time.sleep(0.5)
        assert tip_of(a.state()) == long_name, "still up with the pointer on it"
        a.move(ROW_X, row_y(8))
        a.wait(lambda s: tip_of(s) is None, "gone once the pointer's off it")
        a.move(ROW_X, row_y(1))
        time.sleep(0.6)
        assert tip_of(a.state()) is None, "none for a short name"
        # The keyboard shows it too.
        a.key("Home")
        a.wait(lambda s: tip_of(s) == long_name, "from the keyboard")
        a.key("Down")
        a.wait(lambda s: tip_of(s) is None, "gone with the cursor")
        # A long name in the sidebar.
        (fs / long_drive).mkdir()
        pins = SCRATCH / "client/config/gtk-3.0"
        pins.mkdir(parents=True, exist_ok=True)
        (pins / "bookmarks").write_text(f"file://{str(fs / long_drive).replace(' ', '%20')}\n")
        s = a.wait(lambda s: any(p.split("|")[0] == long_drive for p in s["places"]), "pinned")
        a.move(70, place_y(s, long_drive))
        a.wait(lambda s: tip_of(s) == long_drive, "the pin's")
        a.shot("tooltip-place")
        # A notice's close button.
        disks.say("busy sdb1")
        s = a.state()
        a.click(*middle(s["targets"]["ejects"][0]))
        s = a.wait(lambda s: s["notices"], "it's busy", timeout=10)
        a.move(*middle(s["targets"]["closes"][0]))
        a.wait(lambda s: tip_of(s) == "Dismiss", "the notice's")
        a.shot("tooltip-dismiss")
        a.click(*middle(s["targets"]["closes"][0]))
        s = a.wait(lambda s: not s["notices"], "dismissed")
        assert tip_of(s) is None, s["tooltip"]
        assert a.alive()
        a.close()
    finally:
        disks.stop()
        gvfs.stop()


@check
def a_screen_reader_plays_and_mutes_the_preview(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    make_video(fs / "clip.mp4", seconds=20)
    sr = ScreenReader()
    try:
        a = a11y_window(h, sr, ["--preview", str(fs / "clip.mp4")])

        def button(name):
            w = sr.until('dump ["Preview"]', lambda w: a11y_find(w, name) is not None, name, timeout=10)
            assert a11y_find(w, name)["action"] == "click", w

        # Each is named for what it does now, as its tooltip is, and does it.
        for before, after in [("Pause", "Play"), ("Mute", "Unmute"), ("Unmute", "Mute"), ("Play", "Pause")]:
            button(before)
            assert sr.ask(f'do ["Preview", "{before}"]') is True
            button(after)
    finally:
        sr.stop()


@check
def tooltips_in_the_preview_say_what_its_buttons_do_now(h):
    fs = fresh_fs()
    make_video(fs / "clip.mp4", seconds=20)
    a = App(h, fs)
    preview_tip = lambda: tip_of(json.loads(a.preview_file.read_text()))

    def until(text):
        a.wait(lambda s: preview_tip() == text, text)

    try:
        a.wait(lambda s: s["count"] == 1, "listing")
        go_to(a, "clip.mp4")
        a.key("space")
        s = a.wait(lambda s: video_of(s).get("shown", 0) >= 1, "playing", timeout=10)
        wx, wy, _, _ = a.preview_window()
        x, y, w, h_ = preview_of(s)["rect"]
        x, foot = x + wx, y + wy + h_ - 16
        a.move(x + 23, foot)
        until("Pause (P)")
        a.shot("tooltip-pause")
        a.click(x + 23, foot)
        a.wait(lambda s: video_of(s)["paused"] and preview_tip() is None, "paused, and the click hid it")
        a.move(x + w - 29 - 70 - 2 - 22, foot)
        until("Mute (M)")
        a.move(x + 23, foot)
        until("Play (P)")
        a.key("Escape")
        a.wait(lambda s: preview_tip() is None, "hidden by Escape")
        assert a.state()["previewing"] is not None, "which left the preview open"
        a.key("Escape")
        a.wait(lambda s: s["previewing"] is None, "closed by the next")
    finally:
        a.close()


@check
def tabs_hold_several_folders_in_one_window(h):
    """Design A of ALI-3266: by the keyboard, the pointer and the menus, in light and dark."""
    fs = fresh_fs()
    tree(fs, {**{f"docs/f{i:02}.txt": "x" for i in range(40)}, "coast/photos/sea.txt": "s", "hills/photos/rock.txt": "r", "new.txt": "n"})
    gtk = SCRATCH / "client/config/gtk-4.0"
    # The built-in themes, whatever theme an earlier check left.
    shutil.rmtree(SCRATCH / "client/home/.local/state/aliasos", ignore_errors=True)
    BTN_MIDDLE = 0x112
    tab = lambda s, i: s["targets"]["tab_rects"][i]
    tabs = lambda s: s["targets"]["tabs"]
    front = lambda s: s["targets"]["tab"]
    row = lambda s, name: s["targets"]["header"][1] + s["targets"]["header"][3] + s["names"].index(name) * ROW + ROW // 2
    try:
        a = App(h, fs)
        s = a.wait(lambda s: s["names"] == ["coast", "docs", "hills", "new.txt"], "listed")
        one = s["targets"]["header"]
        assert s["base"] == 0xfafafa, "light"
        assert tabs(s) == [fs.name] and s["targets"]["tab_rects"] == [], "no bar with one tab"
        a.shot("tabs-one")
        # A middle click opens a folder behind this one.
        a.click(ROW_X, row(s, "docs"), BTN_MIDDLE)
        s = a.wait(lambda s: tabs(s) == [fs.name, "docs"], "docs in a tab")
        assert front(s) == 0 and s["dir"] == str(fs), s["dir"]
        assert s["targets"]["header"][1] == one[1] + 44, "the bar is over the headings"
        assert all(r[3] == 44 and r[2] >= 120 for r in s["targets"]["tab_rects"]) and s["targets"]["new_tab"][2:] == [44, 44]
        a.shot("tabs-two")
        # A middle click on a file does nothing.
        a.click(ROW_X, row(s, "new.txt"), BTN_MIDDLE)
        # Ctrl+Tab shows it. It keeps its place and selection while another is in front.
        a.key("Tab", mods=["ctrl"])
        s = a.wait(lambda s: s["dir"].endswith("/docs") and s["count"] == 40, "docs in front")
        assert len(tabs(s)) == 2
        a.key("End")
        s = a.wait(lambda s: s["selected"] == ["f39.txt"] and s["scroll"] > 0, "at the end")
        scroll = s["scroll"]
        a.click(*middle(tab(s, 0)))
        a.wait(lambda s: s["dir"] == str(fs) and s["count"] == 4, "back in the first")
        a.key("Tab", mods=["ctrl"])
        s = a.wait(lambda s: s["dir"].endswith("/docs") and not s["loading"] and s["selected"] == ["f39.txt"], "as it was left")
        assert s["scroll"] == scroll, (s["scroll"], scroll)
        a.shot("tabs-came-back")
        # Files dropped on a tab go to its folder.
        x, y = middle(tab(s, 0))
        a.move(ROW_X, row(s, "f39.txt") - int(scroll))
        h.pointer("button 272 1")
        a.move(ROW_X + 20, row(s, "f39.txt") - int(scroll) - 4)
        a.move(x, y)
        a.wait(lambda s: s["drag"] == f"Move “f39.txt” to {fs.name}", "says what the drop will do")
        a.shot("tabs-drop")
        # Not on the tab of the folder it's in.
        a.move(*middle(tab(s, 1)))
        a.wait(lambda s: not s["drag"].startswith("Move"), "nowhere to go")
        a.move(x, y)
        a.wait(lambda s: s["drag"].startswith("Move"), "over it again")
        h.pointer("button 272 0")
        a.wait(lambda s: s["count"] == 39 and s["jobs"] == 0, "moved")
        assert (fs / "f39.txt").read_text() == "x"
        # Ctrl+T, and folders of one name say where each is.
        a.key("t", mods=["ctrl"])
        s = a.wait(lambda s: tabs(s) == [fs.name, "docs", "docs"] and front(s) == 2, "a new tab")
        a.key("w", mods=["ctrl"])
        a.wait(lambda s: len(tabs(s)) == 2, "closed")
        a.key("Tab", mods=["ctrl", "shift"])
        s = a.wait(lambda s: s["dir"] == str(fs) and s["count"] == 5, "the first again")
        a.click(ROW_X, row(s, "coast"))
        a.wait(lambda s: s["selected"] == ["coast"], "coast picked")
        a.key("Return")
        s = a.wait(lambda s: s["names"] == ["photos"], "in coast")
        # From the folder's menu.
        a.click(ROW_X, row(s, "photos"), 0x111)
        s = a.wait(lambda s: s["menu"], "the folder's menu")
        assert s["menu_items"][:2] == ["Open", "Open in new tab"], s["menu_items"]
        a.shot("tabs-folder-menu")
        a.click(*middle(s["targets"]["menu"][1]))
        a.wait(lambda s: len(tabs(s)) == 3, "a third")
        a.key("Left", mods=["alt"])
        s = a.wait(lambda s: s["dir"] == str(fs), "back, in this tab")
        a.click(ROW_X, row(s, "hills"))
        a.wait(lambda s: s["selected"] == ["hills"], "hills picked")
        a.key("Return")
        a.wait(lambda s: s["names"] == ["photos"] and s["dir"].endswith("hills"), "in hills")
        a.key("Home")
        # Ctrl+Enter opens what's selected in a tab.
        a.key("Return", mods=["ctrl"])
        s = a.wait(lambda s: tabs(s) == ["hills", "docs", "photos · coast", "photos · hills"], "told apart")
        # Carried along the bar.
        a.move(*middle(tab(s, 3)))
        h.pointer("button 272 1")
        a.wait(lambda s: front(s) == 3, "pressing shows it")
        for x in (tab(s, 2)[0] + 90, tab(s, 1)[0] + 60, tab(s, 0)[0] + 60):
            a.move(x, tab(s, 0)[1] + 20)
        a.shot("tabs-carried")
        h.pointer("button 272 0")
        s = a.wait(lambda s: tabs(s) == ["photos · hills", "hills", "docs", "photos · coast"] and front(s) == 0, "moved to the front")
        # Its menu, and the ones under the pointer.
        a.click(*middle(tab(s, 1)), 0x111)
        s = a.wait(lambda s: s["menu"], "a tab's menu")
        assert [i for i in s["menu_items"] if i != "-"] == ["New tab", "Reopen closed tab", "Move left", "Move right", "Close tab", "Close other tabs"]
        a.shot("tabs-menu")
        a.key("Escape")
        a.wait(lambda s: not s["menu"], "closed")
        r = tab(s, 2)
        a.move(r[0] + r[2] - 22, r[1] + 22)
        a.wait(lambda s: tip_of(s) == "Close tab", "its tooltip")
        a.shot("tabs-close-tooltip")
        a.click(r[0] + r[2] - 22, r[1] + 22)
        s = a.wait(lambda s: tabs(s) == ["photos · hills", "hills", "photos · coast"] and front(s) == 0, "docs closed")
        a.click(*middle(tab(s, 1)), BTN_MIDDLE)
        a.wait(lambda s: tabs(s) == ["photos · hills", "photos · coast"], "hills closed")
        a.key("t", mods=["ctrl", "shift"])
        a.wait(lambda s: tabs(s) == ["photos · hills", "hills", "photos · coast"] and front(s) == 1 and s["dir"].endswith("hills"), "hills again")
        # A place in the sidebar.
        a.click(60, place_y(s, "Home"), BTN_MIDDLE)
        s = a.wait(lambda s: len(tabs(s)) == 4 and front(s) == 1, "Home in a tab")
        # More than fit.
        for _ in range(8):
            a.click(60, place_y(s, "Home"), BTN_MIDDLE)
        s = a.wait(lambda s: len(tabs(s)) == 12, "twelve")
        a.key("Tab", mods=["ctrl", "shift"])
        a.key("Tab", mods=["ctrl", "shift"])
        s = a.wait(lambda s: front(s) == 11, "round to the last")
        assert tab(s, 11)[0] + tab(s, 11)[2] <= s["targets"]["new_tab"][0], "in view"
        a.shot("tabs-scrolled")
        a.move(SIDE + 22, tab(s, 0)[1] + 22)
        a.wait(lambda s: tip_of(s) == "Earlier tabs", "the arrow's tooltip")
        a.click(SIDE + 22, tab(s, 0)[1] + 22)
        a.wait(lambda n: tab(n, 0)[0] > tab(s, 0)[0], "scrolled back")
        # Ctrl+W down to the last tab, then the window.
        for n in range(11, 0, -1):
            a.key("w", mods=["ctrl"])
            a.wait(lambda s: len(tabs(s)) == n, f"{n} left")
        a.key("w", mods=["ctrl"])
        a.proc.wait(5)
        a.close()

        # Dark, at twice the scale, and in the smallest window.
        gtk.mkdir(parents=True, exist_ok=True)
        (gtk / "settings.ini").write_text("[Settings]\ngtk-application-prefer-dark-theme=1\n")
        a = App(h, fs)
        a.wait(lambda s: s["count"] == 5 and s["base"] != 0xfafafa, "listed, dark")
        a.key("t", mods=["ctrl"])
        a.key("t", mods=["ctrl"])
        a.wait(lambda s: len(tabs(s)) == 3, "three")
        a.shot("tabs-dark")
        a.sway("output * scale 2")
        s = a.wait(lambda s: tab(s, 0)[3] == 88, "twice the scale")
        a.shot("tabs-dark-2x")
    finally:
        a.sway("output * scale 1")
        a.close()
        shutil.rmtree(gtk, ignore_errors=True)


@check
def a_screen_reader_reads_switches_and_closes_tabs(h):
    assert REGISTRYD.exists(), "needs at-spi2-core"
    fs = fresh_fs()
    tree(fs, {"docs/a.txt": "a", "music/b.txt": "b"})
    sr = ScreenReader()
    a = None
    try:
        a = App(h, fs, extra_env={"DBUS_SESSION_BUS_ADDRESS": sr.session.address})
        a.wait(lambda s: s["names"] == ["docs", "music"], "listed")
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered")
        w = " - Gannet"
        assert find(sr.ask(f'dump ["{w}"]'), "page tab list") is None, "no bar with one tab"
        a.key("Down")
        a.wait(lambda s: s["cursor_shown"], "on docs")
        sr.ask("events")
        # Opened behind: it says so, as nothing else moves.
        a.key("Return", mods=["ctrl"])
        heard = sr.until("events", lambda e: announced(e), "told")
        assert announced(heard) == ["Opened docs in a new tab"], heard
        d = sr.until(f'dump ["{w}"]', lambda d: find(d, "page tab list") is not None, "the tabs")
        bar = find(d, "page tab list")
        assert [(t["name"], t["role"], "selected" in t["states"]) for t in bar["children"]] == [(fs.name, "page tab", True), ("docs", "page tab", False)], bar
        # Shown and closed through the tree.
        assert sr.ask(f'do ["{w}", "Tabs", "docs"]') is True
        a.wait(lambda s: s["names"] == ["a.txt"], "docs in front")
        d = sr.until(f'dump ["{w}"]', lambda d: [t["name"] for t in find(d, "page tab list")["children"] if "selected" in t["states"]] == ["docs"], "docs selected")
        assert sr.ask(f'do ["{w}", "New tab"]') is True
        a.wait(lambda s: s["targets"]["tabs"] == [fs.name, "docs", "docs"], "a new one")
        assert sr.ask(f'do ["{w}", "Tabs", "{fs.name}", "Close {fs.name}"]') is True
        s = a.wait(lambda s: s["targets"]["tabs"] == ["docs", "docs"], "closed")
        assert s["targets"]["tab"] == 1, s["targets"]["tab"]
        # A screen reader moving to a tab shows it, as moving to a place does.
        assert sr.ask(f'grab ["{w}", "Tabs", "docs"]') is True
        a.wait(lambda s: s["targets"]["tab"] == 0, "the first shown")
        a.key("w", mods=["ctrl"])
        a.wait(lambda s: len(s["targets"]["tabs"]) == 1, "one left")
        sr.until(f'dump ["{w}"]', lambda d: find(d, "page tab list") is None, "the bar went")
        assert a.alive()
    finally:
        if a:
            a.close()
        sr.stop()


def pane_files(fs):
    """A folder of each kind of thing the pane shows."""
    for name, size, look in [("a-hills.jpg", "1600x1000", "gradients=c0=0x1d3557:c1=0xe9c46a:x0=0:y0=0:x1=1600:y1=1000"), ("b-tall.png", "600x1200", "gradients=c0=0x2a9d8f:c1=0x264653"), ("c-wide.jpg", "2400x600", "gradients=c0=0xe76f51:c1=0xf4a261")]:
        ffmpeg("-f", "lavfi", "-i", f"{look}:size={size}:duration=1:speed=0.00001", "-frames:v", "1", fs / name)
    make_video(fs / "d-clip.mp4", seconds=6, size="640x360")
    tree(fs, {
        "e-notes.md": "# Trip notes\n\nPack the **big** tent.\n\n- stove\n- map\n\n" + "\n\n".join(f"Line {i} of the plan." for i in range(80)),
        "f-folder/one.txt": "1", "f-folder/two.txt": "22",
        "g-data.bin": bytes(range(256)) * 40,
    })
    for f in fs.iterdir():
        os.utime(f, (1_700_000_000, 1_700_000_000))


def middle(r):
    return r[0] + r[2] // 2, r[1] + r[3] // 2


def full_size(s):
    """Listed, and as big as the compositor makes it, which the first frame can be too early for."""
    b = s["pane"]["button"]
    return s["count"] == 7 and b[0] + b[2] == 1272


@check
def the_preview_pane_follows_the_selection(h):
    fs = fresh_fs()
    pane_files(fs)
    a = App(h, fs)
    try:
        s = a.wait(full_size, "the folder")
        assert not s["pane"]["on"] and s["pane"]["rect"] == [0, 0, 0, 0] and s["in_pane"] is None, f"off at first: {s['pane']}"
        a.shot("pane-off")
        a.click(*middle(s["pane"]["button"]))
        s = a.wait(lambda s: s["pane"]["shows"] and s["pane"]["about"] == "here", "the folder itself, with nothing selected")
        assert s["pane"]["name"] == fs.name and s["pane"]["details"] == ["Type: Folder", "Holds: 7 items"], s["pane"]
        assert s["pane"]["rect"][0] + s["pane"]["rect"][2] == 1280 and s["pane"]["rect"][2] == 320, s["pane"]
        a.shot("pane-folder-itself")
        for i, (name, state, details) in enumerate([
            ("f-folder", "info", ["Type: Folder", "Holds: 2 items, 3 B in all"]),
            ("a-hills.jpg", "image", ["Type: JPEG image", "Dimensions: 1600 × 1000"]),
            ("b-tall.png", "image", ["Type: PNG image", "Dimensions: 600 × 1200"]),
            ("c-wide.jpg", "image", ["Dimensions: 2400 × 600"]),
            ("d-clip.mp4", "still", ["Type: MPEG-4 video"]),
            ("e-notes.md", "markdown", ["Type: Markdown document"]),
            ("g-data.bin", "info", ["Size: 10.2 kB"]),
        ]):
            a.key("Down") if i else a.click(ROW_X, row_y(0))
            s = a.wait(lambda s: s["pane"]["name"] == name and s["in_pane"]["state"] == state and all(d in s["pane"]["details"] for d in details), f"{name} as {state} with {details}")
            a.shot(f"pane-{state}-{name}")
        assert s["preview"] is None, "no window of its own"
        # Several at once: how many, their size and what they are.
        a.click(ROW_X, row_y(1))
        a.key("Down", "Down", mods=["shift"])
        s = a.wait(lambda s: s["pane"]["about"] == "several" and s["in_pane"]["w"] == 3, "a stack of three pictures")
        assert s["pane"]["name"] == "3 items selected" and "Types: 2 × JPEG image" in s["pane"]["details"], s["pane"]
        a.shot("pane-several")
        # Nothing selected is the folder again.
        a.click(BESIDE_X - 200, row_y(12))
        a.wait(lambda s: s["pane"]["about"] == "here", "the folder again")
        # A file written again is read again.
        a.click(ROW_X, row_y(6))
        a.wait(lambda s: s["pane"]["name"] == "g-data.bin", "the data")
        (fs / "g-data.bin").write_bytes(b"now it is text\n")
        a.wait(lambda s: s["in_pane"]["state"] == "text" and "Size: 15 B" in s["pane"]["details"], "its new contents")
        # Alt+P hides it, and then nothing's held.
        a.key("p", mods=["alt"])
        a.wait(lambda s: not s["pane"]["shows"] and s["in_pane"] is None and s["pane"]["about"] == "", "gone")
        assert a.alive()
    finally:
        a.close()


@check
def the_preview_panes_line_drags_and_is_remembered(h):
    fs = fresh_fs()
    pane_files(fs)
    a = App(h, fs)
    try:
        a.wait(full_size, "the folder")
        a.key("p", mods=["alt"])
        s = a.wait(lambda s: s["pane"]["shows"], "the pane")
        x, y, w, hh = s["pane"]["rect"]
        a.click(ROW_X, row_y(1))
        a.wait(lambda s: s["in_pane"]["state"] == "image", "a picture")
        a.move(x + 1, y + 200)
        a.h.pointer("button 272 1")
        a.move(x - 99, y + 210)
        s = a.wait(lambda s: s["pane"]["rect"][2] == w + 100, "100 wider")
        assert s["pane"]["rect"][0] + s["pane"]["rect"][2] == 1280
        a.shot("pane-dragging")
        a.move(200, y + 210)
        s = a.wait(lambda s: s["pane"]["rect"][2] == 1280 - SIDE - 240, "as wide as leaves the list 240")
        assert s["pane"]["columns"] == [0, 0], f"the narrow list is names alone: {s['pane']}"
        a.shot("pane-widest")
        a.move(1279, y + 210)
        a.wait(lambda s: s["pane"]["rect"][2] == 220, "no narrower than 220")
        a.move(1280 - 400, y + 210)
        a.h.pointer("button 272 0")
        s = a.wait(lambda s: abs(s["pane"]["rect"][2] - 400) < 3, "about 400")
        kept = s["pane"]["rect"][2]
        a.close()
        a = App(h, fs)
        s = a.wait(lambda s: full_size(s) and s["pane"]["shows"], "still on in a new window")
        assert s["pane"]["rect"][2] == kept, f"its width too: {s['pane']}"
        # A double click puts it back.
        a.move(s["pane"]["rect"][0] + 3, 300)
        for _ in range(2):
            a.h.pointer("button 272 1")
            a.h.pointer("button 272 0")
        a.wait(lambda s: s["pane"]["rect"][2] == 320, "back to 320")
        # The keyboard: F6 to the sidebar, the line, what's showing, and the list.
        a.click(ROW_X, row_y(5))
        a.wait(lambda s: s["in_pane"]["state"] == "markdown", "the notes")
        a.key("F6")
        a.wait(lambda s: s["side_focus"] >= 0, "the sidebar")
        a.key("F6")
        a.wait(lambda s: s["pane"]["focus"] == "Line", "the line")
        a.key("Left", "Left")
        a.wait(lambda s: s["pane"]["rect"][2] == 352, "two steps wider")
        a.shot("pane-line-focus")
        a.key("Home")
        a.wait(lambda s: s["pane"]["rect"][2] == 320, "back")
        a.key("F6")
        a.wait(lambda s: s["pane"]["focus"] == "Body", "the notes have the keyboard")
        a.key("Down", "Down")
        a.wait(lambda s: s["in_pane"]["doc"]["scroll"] > 0 and s["cursor"] == 5, "they scroll, and the list doesn't move")
        a.shot("pane-body-focus")
        a.key("Escape")
        s = a.wait(lambda s: s["pane"]["focus"] is None, "the list")
        before = s["in_pane"]["doc"]["scroll"]
        a.move(1100, 300)
        a.scroll(3)
        a.wait(lambda s: s["in_pane"]["doc"]["scroll"] > before and s["scroll"] == 0, "the wheel scrolls what it's over")
        # With no room it hides, and comes back with it.
        a.sway("floating enable, resize set 600 600")
        s = a.wait(lambda s: s["pane"]["on"] and not s["pane"]["shows"], "hidden in a narrow window")
        a.shot("pane-no-room")
        a.sway("resize set 660 600")
        a.wait(lambda s: s["pane"]["shows"] and s["pane"]["rect"][2] >= 220, "back")
        a.shot("pane-narrow")
        assert a.alive()
    finally:
        a.close()


@check
def videos_in_the_pane_wait_for_play(h):
    fs = fresh_fs()
    pane_files(fs)
    a = App(h, fs)
    try:
        a.wait(full_size, "the folder")
        a.key("p", mods=["alt"])
        a.click(ROW_X, row_y(4))
        s = a.wait(lambda s: s["in_pane"]["state"] == "still" and s["pane"]["play"], "a still")
        # The list's own small thumbnail at first, then one as big as the pane needs.
        a.wait(lambda s: s["in_pane"]["w"] >= 280, "a sharp still")
        time.sleep(0.5)
        assert a.state()["in_pane"]["state"] == "still", "it doesn't start on its own"
        a.shot("pane-sharp-still")
        a.click(*middle(s["pane"]["play"]))
        s = a.wait(lambda s: s["in_pane"]["state"] == "video" and s["in_pane"]["video"]["position"] > 0.3, "playing")
        assert "Length: 0:06" in s["pane"]["details"], s["pane"]
        a.shot("pane-playing")
        a.key("space")
        a.wait(lambda s: s["in_pane"]["video"]["paused"], "Space pauses it, as it has the keyboard")
        # Moving on stops it, and coming back is the still again.
        a.key("Escape", "Down")
        a.wait(lambda s: s["in_pane"]["state"] == "markdown", "the notes")
        a.key("Up")
        a.wait(lambda s: s["in_pane"]["state"] == "still", "the still")
        # Space in the list still opens the window, and the pane stays quiet.
        a.key("space")
        a.wait(lambda s: s["preview"] and s["preview"]["state"] == "video" and s["in_pane"]["state"] == "still", "the window plays it")
        a.key("Escape")
        a.wait(lambda s: s["preview"] is None, "closed")
        assert a.alive()
    finally:
        a.close()


@check
def stepping_in_the_pane_never_shows_a_blurry_picture(h):
    """Photos and videos both, with a small thumbnail of each already cached to tempt it."""
    fs = fresh_fs()
    for i in range(3):
        ffmpeg("-f", "lavfi", "-i", "testsrc2=size=4000x3000", "-frames:v", "1", fs / f"a{i}.jpg")
        make_video(fs / f"b{i}.mp4", seconds=12, size="1920x1080", audio=False)
    a = App(h, fs)
    try:
        a.wait(lambda s: s["count"] == 6 and len(s["thumbs"]["shown"]) == 6, "the folder, with its thumbnails", timeout=20)
        a.key("p", mods=["alt"])
        a.wait(lambda s: s["pane"]["shows"], "the pane")
        a.key("Down")
        a.wait(lambda s: s["in_pane"]["state"] == "image", "the first")
        blurry, slowest = [], 0
        # Down through them all, then back up.
        for key in ["Down"] * 5 + ["Up"] * 5:
            time.sleep(0.6)  # A look at it.
            was = a.state()["pane"]["name"]
            # Watched from the moment of the press, or a flash could be over before it's looked for.
            pressed = subprocess.Popen(["wtype", "-k", key], env=a.env)
            start = time.monotonic()
            while True:
                s = a.state()
                p = s.get("in_pane")
                if p and s["pane"]["name"] != was and not s["pane"]["standing_in"]:
                    if p["state"] == "thumbnail" or (p["state"] == "still" and p["w"] < 280):
                        blurry.append(s["pane"]["name"])
                    if p["state"] == "image" or (p["state"] == "still" and p["w"] >= 280):
                        break
                assert time.monotonic() - start < 5, s.get("in_pane")
            pressed.wait()
            slowest = max(slowest, time.monotonic() - start)
        print(f"      slowest step {slowest * 1000:.0f} ms", flush=True)
        assert not blurry, f"blurry first: {blurry}"
        assert a.alive()
    finally:
        a.close()


@check
def a_screen_reader_uses_the_preview_pane(h):
    fs = fresh_fs()
    pane_files(fs)
    sr = ScreenReader()
    a = None
    try:
        a = App(h, fs, extra_env={"DBUS_SESSION_BUS_ADDRESS": sr.session.address})
        a.wait(full_size, "the folder")
        sr.screen_reader(True)
        sr.until("apps", lambda x: x == ["Gannet"], "registered")
        w = f"{fs.name} - Gannet"
        d = sr.until(f'dump ["{w}"]', lambda d: find(d, "toggle button"), "its button")
        assert "checked" not in find(d, "toggle button")["states"]
        assert sr.ask(f'do ["{w}", "Preview pane"]') is True
        a.wait(lambda s: s["pane"]["shows"], "shown")
        a.click(ROW_X, row_y(1))
        a.wait(lambda s: s["in_pane"]["state"] == "image", "a picture")
        d = sr.until(f'dump ["{w}", "Preview"]', lambda d: "Dimensions: 1600 × 1000" in names(d), "its details")
        assert "a-hills.jpg" in names(d), names(d)
        assert sr.ask(f'grab ["{w}", "Preview pane size"]') is True
        a.wait(lambda s: s["pane"]["focus"] == "Line", "the line has the keyboard")
        # Its value is the pane's width, and setting it sizes the pane.
        now, least, most = sr.ask(f'value ["{w}", "Preview pane size"]')
        assert (now, least) == (320, 220) and most > 320, (now, least, most)
        assert sr.ask(f'set_value ["{w}", "Preview pane size", 400]') is True
        a.wait(lambda s: s["pane"]["rect"][2] == 400, "400 wide")
        sr.until(f'value ["{w}", "Preview pane size"]', lambda v: v[0] == 400, "said to be 400")
        # A window too narrow for it: the button is dimmed, and nothing says it was turned off.
        sr.ask("events")
        a.sway("floating enable, resize set 600 600")
        a.wait(lambda s: s["pane"]["on"] and not s["pane"]["shows"], "hidden")
        heard = sr.until("events", lambda e: any(x["type"] == "object:state-changed:sensitive" and x["source"] == "Preview pane" and x["detail1"] == 0 for x in e), "the button dimmed")
        time.sleep(0.3)
        heard += sr.ask("events")
        assert not [x for x in announced(heard) if x.startswith("Preview pane")], announced(heard)
        a.sway("resize set 1280 800")
        a.wait(lambda s: s["pane"]["shows"], "back")
        sr.until(f'dump ["{w}"]', lambda d: "enabled" in find(d, "toggle button")["states"], "the button usable again")
        assert sr.ask(f'do ["{w}", "Preview pane"]') is True
        sr.until("events", lambda e: "Preview pane off" in announced(e), "pressing it is said")
        assert sr.ask(f'do ["{w}", "Preview pane"]') is True
        a.wait(lambda s: s["pane"]["shows"], "on again")
        a.key("Escape", "Down", "Down", "Down")
        a.wait(lambda s: s["in_pane"]["state"] == "still", "a still")
        assert sr.until(f'do ["{w}", "Preview", "Play"]', lambda r: r is True, "Play") is True
        a.wait(lambda s: s["in_pane"]["state"] == "video", "playing")
        assert sr.until(f'do ["{w}", "Preview", "Pause"]', lambda r: r is True, "Pause") is True
        a.wait(lambda s: s["in_pane"]["video"]["paused"], "paused")
        assert a.alive()
    finally:
        if a:
            a.close()
        sr.stop()


def seen(a, *texts, what=None):
    """Waits for each text to have been drawn, as it looks from left to right."""
    for t in texts:
        a.wait(lambda s: t in s["drawn"], what or f"{t!r} drawn")


@check
def right_to_left_names_are_in_order_everywhere_they_show(h):
    fs = fresh_fs()
    # Each name, and how it looks from left to right, worked out by hand from UAX #9.
    names = {
        "تقرير 2026.pdf": "pdf.2026 ريرقت",
        "סיכום פגישה.docx": "docx.השיגפ םוכיס",
        "IMG_12 שלום.jpg": "IMG_12 םולש.jpg",
        "עותק (2).txt": "txt.(2) קתוע",
        # One that says to draw what's after it backwards, to end in "exe.jpg". It isn't obeyed.
        "חשבון \u202egpj.exe": "gpj.exe\ufffd ןובשח",
    }
    tree(fs, {**{n: n for n in names}, "plain-\u202egpj.exe": "", "מסמכים/אב/x.txt": "", "מסמכים/y.md": "", "zz-last.txt": ""})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 8, "listing")
    seen(a, *names.values(), "םיכמסמ")
    a.shot("rtl-list")
    s = a.state()
    # What a screen reader or another program is given is still the name as it's read.
    assert set(names) < set(s["names"]), s["names"]
    assert not any("plain" in d for d in s["drawn"]), "a name with no right-to-left letters is drawn as ever"

    # In a question, beside English, and the list is as it was once it's answered.
    at = s["names"].index("تقرير 2026.pdf")
    a.click(ROW_X, row_y(at))
    a.key("Delete", mods=["shift"])
    a.wait(lambda s: s["dialog"], "the question")
    seen(a, "Delete “pdf.2026 ريرقت” for good?")
    a.shot("rtl-dialog")
    a.key("Escape")
    a.wait(lambda s: not s["dialog"], "gone")

    # In the preview window.
    a.click(ROW_X, row_y(a.state()["names"].index("עותק (2).txt")))
    a.key("space")
    a.wait(lambda s: s["preview"], "its preview")
    end = time.monotonic() + 5
    while "txt.(2) קתוע" not in json.loads(a.preview_file.read_text())["drawn"]:
        assert time.monotonic() < end, f"its title in the preview: {a.preview_file.read_text()}"
        time.sleep(0.02)
    a.shot("rtl-preview")
    a.key("Escape")
    a.wait(lambda s: s["previewing"] is None, "the preview closed")

    # In the folder's crumb, a tab and a tab beside one of the same name, and a search's places.
    a.click(ROW_X, row_y(a.state()["names"].index("מסמכים")))
    a.key("Return", mods=["ctrl"])
    a.wait(lambda s: s["targets"]["tabs"] == ["fs", "מסמכים"], "its tab")
    a.key("Return")
    a.wait(lambda s: s["dir"].endswith("מסמכים") and s["count"] == 2, "in it")
    a.shot("rtl-crumb")
    a.key("f", mods=["ctrl"])
    a.type("x")
    s = a.wait(lambda s: s["names"] == ["x.txt"] and s["found"]["complete"], "found")
    seen(a, "םיכמסמ/בא")
    a.shot("rtl-search")
    a.key("Escape")
    a.wait(lambda s: not s["searching"], "the folder again")

    # In the path bar, the outermost folder is on the left. What it suggests is a name.
    a.key("l", mods=["ctrl"])
    a.wait(lambda s: s["edit"], "the path bar")
    a.key("End")
    a.type("/")
    a.wait(lambda s: s["suggest"], "what it suggests")
    seen(a, f"{fs}/םיכמסמ/", "בא")
    a.key("Down")
    a.wait(lambda s: s["suggest"]["at"] == 0, "the one it suggests")
    seen(a, f"{fs}/םיכמסמ/בא/")
    a.shot("rtl-path")
    assert a.alive()
    a.close()


@check
def a_rename_to_a_mixed_name_shows_it_in_order_while_typing_and_after(h):
    fs = fresh_fs()
    tree(fs, {"old.txt": "x", "other.txt": ""})
    a = App(h, fs)
    a.wait(lambda s: s["count"] == 2, "listing")
    a.click(ROW_X, row_y(0))
    a.key("F2")
    a.wait(lambda s: s["edit"] == "rename:old.txt", "renaming")
    # Over the stem, which is what's selected.
    a.type("דוח שנתי 2026")
    s = a.wait(lambda s: s["edit"] == "rename:דוח שנתי 2026.txt", "typed")
    seen(a, "txt.2026 יתנש חוד")
    # The caret's where the next letter goes: after the number, with the extension on its left.
    # So it's inside the field, off its left edge, and left of where the name starts.
    x, y, w, field_h = s["targets"]["name_field"]
    caret = a.wait(lambda s: s["targets"]["caret"], "the caret")["targets"]["caret"]
    assert x + 8 < caret[0] < x + 150, (s["targets"]["name_field"], caret)
    a.shot("rtl-rename")
    a.key("Home")
    a.wait(lambda s: s["targets"]["caret"][0] > caret[0] + 60, "its start is on the right")
    a.key("Return")
    s = a.wait(lambda s: s["edit"] == "none" and "דוח שנתי 2026.txt" in s["names"], "renamed")
    assert (fs / "דוח שנתי 2026.txt").read_text() == "x" and not (fs / "old.txt").exists()
    a.shot("rtl-renamed")
    a.close()


@check
def a_right_to_left_name_too_long_for_its_row_is_cut_in_order(h):
    fs = fresh_fs()
    words = "אבגדה"
    long_name = " ".join([words] * 22) + ".pdf"
    assert len(long_name.encode()) <= 255
    tree(fs, {long_name: "", "b.txt": ""})
    a = App(h, fs)
    a.sway("floating enable, resize set 700 500")
    s = a.wait(lambda s: s["count"] == 2 and any("…" in d for d in s["drawn"]), "cut")
    # Its end is on the left, where the extension is, and its start on the right.
    for d in (d for d in s["drawn"] if "…" in d):
        left, right = d.split("…")
        assert left.startswith("pdf.הדגבא ") and right.endswith(" הדגבא") and len(right) > len(left), d
        whole = " ".join([words[::-1]] * 22)
        assert whole.startswith(left.removeprefix("pdf.")) and whole.endswith(right), d
    a.shot("rtl-cut")
    a.close()


def main():
    # Off the desktop's session and accessibility buses, or not at all.
    isolate()
    want = sys.argv[1] if len(sys.argv) > 1 else ""
    assert BIN.exists(), "run: CARGO_TARGET_DIR=target/bench cargo build --release -p gannet --features bench"
    SCRATCH.mkdir(exist_ok=True)
    (SCRATCH / "stderr.log").write_text("")
    h = Headless("/tmp/gne2e-h")
    failed = 0
    try:
        for t in TESTS:
            if want not in t.__name__:
                continue
            # The scratch folders are reused, so every check starts with no folder sorts saved.
            shutil.rmtree(SCRATCH / "client/state/gannet", ignore_errors=True)
            # Nor any pins: they're in GTK's bookmarks file, which every window shares.
            shutil.rmtree(SCRATCH / "client/config/gtk-3.0", ignore_errors=True)
            # Nor any settings, so every check but the one that sets them has the default sizes.
            shutil.rmtree(SCRATCH / "client/config/gannet", ignore_errors=True)
            # Nor thumbnails, which the list makes of any picture or video it shows.
            shutil.rmtree(SCRATCH / "client/cache/thumbnails", ignore_errors=True)
            try:
                t(h)
                print(f"ok    {t.__name__}", flush=True)
            except Exception as e:
                failed += 1
                print(f"FAIL  {t.__name__}: {e}", flush=True)
            subprocess.run(["pkill", "-f", str(BIN)], capture_output=True)
            time.sleep(0.05)
    finally:
        h.stop()
    print((SCRATCH / "stderr.log").read_text()[-2000:], end="")
    print("failed" if failed else "all passed", failed)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
