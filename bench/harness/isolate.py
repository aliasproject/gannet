"""Keeps a test run away from the desktop's own buses.

Every harness that starts a bus, a screen reader or a toolkit app (tests/e2e.py,
tests/orca_tour.py, bench/run.py, bench/bakeoff/run.py) calls `isolate()` first. Outside the sandbox, it records the real session's
bus sockets and runs the script again inside bubblewrap, where:

- /run/user/$UID is an empty tmpfs, and XDG_RUNTIME_DIR points at it, so anything that
  starts a bus or an at-spi-bus-launcher puts its socket there and never replaces the
  desktop's `at-spi/bus_0` or `bus`;
- /tmp/.X11-unix is empty, DISPLAY and WAYLAND_DISPLAY are unset, and the network is
  unshared, so nothing reaches Xwayland, even through its abstract socket;
- DBUS_SESSION_BUS_ADDRESS points nowhere and AT_SPI_BUS_ADDRESS is unset;
- the host's drives and network shares (/mnt, /media, /run/media and any other mount outside
  the system's folders, or any network, FUSE or autofs one) are empty tmpfs, and the system
  bus's socket is /dev/null (`host_root`). The folders above them, / and /run always among
  them, are listed once, as the sandbox is made: something made in one during the run stays
  in the sandbox's copy of it.

Everything else is the host's own, writable as it is outside: the tools need the real
filesystem. So the run can still reach the real home, /tmp, /var and the other system
folders, the device nodes in /dev that the user may open, and the rest of /run, such as
other daemons' sockets. Only the scratch folders the harnesses make should be written to;
the app itself runs in a second sandbox where everything but its scratch folder is
read-only, with the real home and the same drives and shares hidden too.

Inside, it checks that the sandbox is really there and stops the run if it isn't. When the
run ends, the outer half checks the real sockets again, and fails the run loudly if any was
replaced, removed or added, even when every check passed.

  python3 -B bench/harness/isolate.py --self-test
"""
import os, re, shutil, signal, socket, stat, subprocess, sys, tempfile, time
from pathlib import Path

MARK = "GANNET_ISOLATED"
NOWHERE = "unix:path=/nonexistent"


def real_runtime():
    """The desktop's runtime folder, where its session bus and accessibility bus live."""
    return Path(os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.geteuid()}")


def fingerprint(runtime):
    """Each bus socket in `runtime` with its inode and times. A replaced socket has a new inode."""
    out = {}
    paths = [runtime / "bus", runtime / "at-spi"]
    try:
        paths += sorted((runtime / "at-spi").iterdir())
    except OSError:
        pass  # Not there, or gone while being listed.
    for p in paths:
        try:
            st = os.lstat(p)
        except FileNotFoundError:
            continue
        out[str(p)] = (st.st_ino, st.st_mtime_ns, st.st_ctime_ns)
    return out


def changes(before, after):
    """What happened to the sockets between two fingerprints, one line each."""
    out = []
    for p in sorted(set(before) | set(after)):
        if p not in after:
            out.append(f"{p} was removed")
        elif p not in before:
            out.append(f"{p} appeared")
        elif before[p][0] != after[p][0]:
            out.append(f"{p} was replaced (inode {before[p][0]} -> {after[p][0]})")
        elif before[p] != after[p]:
            out.append(f"{p} changed")
    return out


def problems():
    """Why this process isn't safely sandboxed; empty when it is."""
    uid = os.geteuid()
    out = []
    rt = os.environ.get("XDG_RUNTIME_DIR", "")
    for p in (f"/run/user/{uid}/bus", f"/run/user/{uid}/at-spi", f"/run/user/{uid}/wayland-0", f"/run/user/{uid}/wayland-1"):
        if os.path.lexists(p):
            out.append(f"the desktop's {p} is visible")
    if rt and rt != f"/run/user/{uid}":
        # Anywhere else may be a real runtime folder left over from somewhere.
        out.append(f"XDG_RUNTIME_DIR is {rt}, not the sandbox's empty /run/user/{uid}")
    if os.path.isdir("/tmp/.X11-unix") and any(Path("/tmp/.X11-unix").iterdir()):
        out.append("X11 sockets in /tmp/.X11-unix are visible")
    for k in ("DISPLAY", "WAYLAND_DISPLAY", "AT_SPI_BUS_ADDRESS"):
        if os.environ.get(k):
            out.append(f"{k} is set")
    if os.environ.get("DBUS_SESSION_BUS_ADDRESS", NOWHERE) != NOWHERE:
        out.append("DBUS_SESSION_BUS_ADDRESS points at a bus")
    return out


# Filesystems that reach another machine, or a daemon that may, and the automounter that
# mounts them on first use.
NETWORK_FS = {"cifs", "smb3", "smbfs", "nfs", "nfs4", "ceph", "glusterfs", "9p", "afs", "davfs", "ncpfs", "sshfs", "autofs"}


def is_network(kind):
    return kind in NETWORK_FS or kind == "fuse" or kind.startswith("fuse.")


def _unescape(s):
    """mountinfo writes a space, tab, newline or backslash in a path as an octal escape."""
    return re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), s)


def within(path, root):
    """Whether `path` is `root` or somewhere under it."""
    return path == root or path.startswith(root.rstrip("/") + "/")


def mount_entries(text=None):
    """Every mount in mountinfo (this process's by default), in its order: point, filesystem
    type and source."""
    if text is None:
        text = Path("/proc/self/mountinfo").read_bytes()
    out = []
    for line in text.decode(errors="surrogateescape").splitlines():
        f = line.split()
        sep = f.index("-")
        out.append((_unescape(f[4]), f[sep + 1], _unescape(f[sep + 2])))
    return out


def visible_mounts(text=None):
    """The mounts that can be reached. One covered by a later mount at or above its point, as a
    tmpfs over /mnt covers the shares under it, is still listed in mountinfo, but is left out."""
    entries = mount_entries(text)
    return [m for i, m in enumerate(entries) if not any(within(m[0], later[0]) for later in entries[i + 1:])]


# Where the system mounts removable drives and network shares.
DRIVE_PLACES = ("/mnt", "/media", "/run/media")
# Mounts in these, and / and /home themselves, are the system's own, which the app and the
# tools need. Any other mount is a drive or a share someone put there.
SYSTEM = ("/usr", "/etc", "/var", "/proc", "/sys", "/dev", "/run", "/tmp", "/boot", "/efi", "/nix", "/opt", "/snap", "/bin", "/sbin", "/lib", "/lib64")
SYSTEM_BUS = "/run/dbus/system_bus_socket"


class Places:
    """What `host_places` leaves out of a sandbox, and what it lets back in.

    - `hidden`: places to leave empty, each with its mount type ("" for a plain folder);
    - `restored`: `keep` paths inside a hidden place, bound back in over it;
    - `inner`: places inside a restored path to leave empty again, as `hidden`."""

    def __init__(self, hidden, restored, inner):
        self.hidden, self.restored, self.inner = hidden, restored, inner


def host_places(keep=(), omit=(), mounts=None, lexists=os.path.lexists, realpath=os.path.realpath):
    """The host's places to leave out of a sandbox: /mnt, /media, /run/media and the runtime
    folder's gvfs, any other mount outside the system's own folders (SYSTEM), and any network,
    FUSE or autofs mount wherever it is, so a share mounted somewhere unusual is left out too.
    Nothing under `omit`, which the caller replaces itself, is listed.

    A `keep` path never stops a place being hidden: one that's inside a hidden place, like a
    checkout under /mnt, is bound back in over it on its own (`restored`), with any mount
    inside it that has to be hidden covered again (`inner`). Its own mount is all that comes
    back with it: never the drive place, nor any other mount, around it.

    A drive place that's a symlink, as /mnt is on Fedora Atomic, is hidden where it leads.
    Mount points come from mountinfo, and the places are only looked at themselves, with
    lstat and realpath: no share is ever opened, listed or looked inside, as an automounted
    one would connect if it were. `lexists` and `realpath` are there for the self-test."""
    if mounts is None:
        mounts = visible_mounts()
    kinds = {point: kind for point, kind, _ in mounts}
    found = {}
    for place in DRIVE_PLACES:
        if lexists(place):
            target = realpath(place)
            if target != "/":
                found.setdefault(target, kinds.get(target, ""))
    gvfs = f"/run/user/{os.geteuid()}/gvfs"
    if gvfs in kinds:
        found[gvfs] = kinds[gvfs]
    for point, kind, _ in mounts:
        if point == "/" or any(within(point, p) for p in ("/proc", "/sys", "/dev")):
            continue
        if is_network(kind) or not (point == "/home" or any(within(point, p) for p in SYSTEM)):
            found.setdefault(point, kind)
    candidates = sorted((p, k) for p, k in found.items() if not any(within(p, o) for o in omit))

    def outermost(places):
        # By path, so a place comes before those inside it, which go with it.
        out = []
        for p, k in places:
            if not any(within(p, q) for q, _ in out):
                out.append((p, k))
        return out

    hidden = outermost(candidates)
    restored = [k for k in keep if any(within(k, h) for h, _ in hidden)]
    inner = outermost([(p, k) for p, k in candidates if any(within(p, r) and p != r for r in restored)])
    return Places(hidden, restored, inner)


def cover(place, kind):
    """The bwrap arguments that leave `place`, a mount of type `kind`, empty: a tmpfs over a
    folder, /dev/null over anything else, since bwrap can't mount a tmpfs on a file. A share
    or an automount point is taken to be a folder; any other place is looked at with lstat,
    itself only, never anything under it."""
    if kind and is_network(kind):
        return ["--tmpfs", place]
    try:
        folder = stat.S_ISDIR(os.lstat(place).st_mode)
    except OSError:
        folder = True
    return ["--tmpfs", place] if folder else ["--ro-bind", "/dev/null", place]


def restore_args(places, bind="--ro-bind"):
    """The arguments that bind `places.restored` back in, then cover `places.inner` again."""
    out = []
    for path in places.restored:
        out.extend([bind, path, path])
    for place, kind in places.inner:
        out.extend(cover(place, kind))
    return out


def host_root(bind="--ro-bind", keep=(), omit=()):
    """bwrap arguments that build the sandbox's / from the host's, in place of `bind / /`, with
    the host's drives and network shares (`host_places`) empty and the system bus's socket
    /dev/null, so nothing reaches it whatever DBUS_SYSTEM_BUS_ADDRESS says. Returns them and
    the places left empty.

    Covering a place with a tmpfs isn't enough: what's mounted under it would still be in the
    sandbox's mountinfo, and the app's sidebar lists drives from there. So the folders above
    each place are made afresh, with everything else in them bound one by one, and the place
    itself is never bound. `omit` are places the caller fills itself, like a tmpfs home, left
    out the same way, so nothing mounted under them comes in either.

    The folders above the places, / and /run always among them, are listed once, when this
    is called. Something made in one of them afterwards, before or while the sandbox runs,
    lands in the sandbox's own copy of that folder and isn't seen outside, and the reverse;
    something removed before bwrap starts is skipped (the binds are the -try kind)."""
    places = host_places(keep, omit)
    hidden = dict(places.hidden)
    nulled = [SYSTEM_BUS] if os.path.lexists(SYSTEM_BUS) and not any(within(SYSTEM_BUS, k) for k in [*omit, *hidden]) else []
    out = []

    def build(path):
        if path in omit:
            return
        if path in hidden:
            out.extend(cover(path, hidden[path]))
        elif path in nulled:
            out.extend(["--ro-bind", "/dev/null", path])
        elif not any(within(h, path) for h in [*omit, *hidden, *nulled]):
            out.extend([bind + "-try", path, path])
        else:
            # Only the folders above a place left out are listed, never the place itself.
            if path != "/":
                out.extend(["--dir", path])
            for name in sorted(os.listdir(path)):
                child = os.path.join(path, name)
                if os.path.islink(child):
                    out.extend(["--symlink", os.readlink(child), child])
                else:
                    build(child)

    build("/")
    out.extend(restore_args(places, bind))
    return out, list(hidden)


def sandbox_command(argv):
    uid = os.geteuid()
    if not os.path.isdir(f"/run/user/{uid}"):
        # bwrap would have to make it on the real disk, and can't. That's a machine with no
        # logind session (ssh, a container), where the harnesses' headless sway can't run either.
        sys.exit(f"refusing to run: /run/user/{uid} doesn't exist, so there's no runtime folder to cover with the sandbox's own")
    bwrap = shutil.which("bwrap") or "/usr/bin/bwrap"
    # Only covered if it's there: bwrap would otherwise make it on the real /tmp, owned by
    # this user, and Xwayland refuses a /tmp/.X11-unix it doesn't trust.
    x11 = ["--tmpfs", "/tmp/.X11-unix"] if os.path.isdir("/tmp/.X11-unix") else []
    # The tools need the real filesystem, but not the host's drives, shares or system bus. The
    # checkout is kept, even inside a drive place, as the harnesses run from it. The folder the
    # run started in isn't: they use absolute paths only.
    root, _ = host_root("--dev-bind", keep=[str(Path(__file__).resolve().parents[2])], omit=["/proc", f"/run/user/{uid}"])
    return [bwrap, "--die-with-parent", "--unshare-pid", "--unshare-net", *root, "--proc", "/proc",
            "--perms", "0700", "--tmpfs", f"/run/user/{uid}", *x11,
            "--setenv", MARK, "1", "--setenv", "XDG_RUNTIME_DIR", f"/run/user/{uid}",
            "--setenv", "DBUS_SESSION_BUS_ADDRESS", NOWHERE, "--setenv", "DBUS_SYSTEM_BUS_ADDRESS", NOWHERE,
            "--unsetenv", "DISPLAY", "--unsetenv", "WAYLAND_DISPLAY", "--unsetenv", "AT_SPI_BUS_ADDRESS",
            "--unsetenv", "DBUS_STARTER_ADDRESS", "--unsetenv", "DBUS_STARTER_BUS_TYPE", *argv]


def _sandboxed_processes(bwrap_pid):
    """The processes running inside the sandbox: bwrap's descendants that aren't bwrap."""
    out, todo = [], [bwrap_pid]
    while todo:
        pid = todo.pop()
        try:
            for task in os.listdir(f"/proc/{pid}/task"):
                with open(f"/proc/{pid}/task/{task}/children") as f:
                    todo += [int(c) for c in f.read().split()]
            if pid != bwrap_pid:
                with open(f"/proc/{pid}/comm") as f:
                    if f.read().strip() != "bwrap":
                        out.append(pid)
        except OSError:
            pass
    return out


def run_guarded(argv, runtime=None):
    """Runs argv in the sandbox, then fails if the real sockets changed. Returns the exit code.
    The sandbox only keeps argv off the desktop's buses and display: files, the real home
    among them, are as writable as they are outside it."""
    runtime = runtime or real_runtime()
    before = fingerprint(runtime)
    # bwrap has its own session, so the terminal's Ctrl-C doesn't reach it: bwrap would die at
    # once and take the sandbox with it, cutting off the harness's cleanup. The signal is passed
    # to what runs inside instead, and the check comes after the run has stopped. A second
    # Ctrl-C, or TERM or HUP not obeyed within 10 s, kills the whole run.
    proc = subprocess.Popen(sandbox_command(argv), start_new_session=True)
    deadline = None

    def kill_all():
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass

    def forward(signum, _frame):
        nonlocal deadline
        for pid in _sandboxed_processes(proc.pid):
            try:
                if os.getpgid(pid) == proc.pid:
                    os.kill(pid, signum)
            except OSError:
                pass
        if signum != signal.SIGINT and deadline is None:
            deadline = time.monotonic() + 10

    old = {s: signal.signal(s, forward) for s in (signal.SIGTERM, signal.SIGHUP)}
    interrupted = False
    try:
        while True:
            try:
                try:
                    code = proc.wait(timeout=0.5)
                    break
                except subprocess.TimeoutExpired:
                    if deadline is not None and time.monotonic() > deadline:
                        kill_all()
            except KeyboardInterrupt:
                try:
                    if interrupted:
                        kill_all()
                    else:
                        interrupted = True
                        forward(signal.SIGINT, None)
                except KeyboardInterrupt:
                    # Pressed again while the first was being passed on.
                    kill_all()
    finally:
        for s, h in old.items():
            signal.signal(s, h)
    if code < 0:
        # Killed by a signal: report it as a shell would, never as a pass.
        code = 128 - code
    changed = changes(before, fingerprint(runtime))
    if changed:
        bar = "!" * 78
        print(f"\n{bar}\nTHE DESKTOP'S BUS SOCKETS CHANGED DURING THIS RUN:", file=sys.stderr)
        for line in changed:
            print("  " + line, file=sys.stderr)
        print("Unless the desktop itself started or restarted a bus meanwhile, something in the run\n"
              "reached the real runtime folder. If bus_0 was replaced, a screen reader will fail to\n"
              "connect until the bus is restarted; see the README's Development section.\n" + bar, file=sys.stderr)
        return code or 3
    return code


def isolate():
    """Call first thing in a harness's main(). Returns inside the sandbox; outside, never returns."""
    if os.environ.get(MARK) == "1":
        bad = problems()
        if bad:
            sys.exit("refusing to run, the sandbox isn't isolating the desktop's buses:\n  " + "\n  ".join(bad))
        return
    if not shutil.which("bwrap"):
        sys.exit("refusing to run: needs bubblewrap (bwrap) to keep the run off the desktop's buses")
    # orig_argv keeps the interpreter's flags, like -B.
    sys.exit(run_guarded([sys.executable, *sys.orig_argv[1:]]))


def cover_self_test(scratch):
    """Which places are left out, and how, on a made-up machine, so it's the same on every one."""
    # A stick, a share under /mnt and others elsewhere, a disk image mounted on a file, the
    # system's own mounts, and a local disk that isn't one of the system's.
    fake = (b"1 0 0:1 / / rw - btrfs /dev/mapper/root rw\n"
            b"2 1 0:2 / /home rw - btrfs /dev/mapper/root rw\n"
            b"3 1 0:3 / /var/lib/docker/x rw - overlay overlay rw\n"
            b"4 1 0:4 / /mnt/files rw - autofs systemd-1 rw\n"
            b"5 1 8:1 / /run/media/me/My\\040Stick rw - vfat /dev/sdb1 rw\n"
            b"6 1 0:5 / /var/nas rw - nfs4 nas:/x rw\n"
            b"7 1 7:0 / /data/disk.img rw - ext4 /dev/loop0 rw\n"
            b"8 1 0:6 / /srv/work rw - ext4 /dev/sdc1 rw\n"
            b"9 1 0:7 / /home/u/nas rw - cifs //nas/u rw\n"
            b"10 1 0:8 / /mnt/disk rw - ext4 /dev/sdd1 rw\n"
            b"11 10 0:9 / /mnt/disk/repo/share rw - cifs //nas/s rw\n")
    mounts = visible_mounts(fake)

    def places(keep=(), drives=("/mnt", "/run/media"), links=None):
        links = links or {}
        p = host_places(keep=keep, mounts=mounts, lexists=lambda q: q in drives, realpath=lambda q: links.get(q, q))
        return [h for h, _ in p.hidden], p.restored, [i for i, _ in p.inner]

    everything = ["/data/disk.img", "/home/u/nas", "/mnt", "/run/media", "/srv/work", "/var/nas"]
    assert places() == (everything, [], []), places()
    # No keep path stops anything being hidden: not /, not a home with a share inside it,
    # nor a checkout on a disk of its own.
    assert places(keep=["/"]) == (everything, [], []), places(keep=["/"])
    assert places(keep=["/home/u"]) == (everything, [], []), places(keep=["/home/u"])
    assert places(keep=["/srv/work/repo"]) == (everything, ["/srv/work/repo"], []), places(keep=["/srv/work/repo"])
    # A checkout under /mnt: /mnt is still hidden, and only the checkout comes back, with the
    # share mounted inside it hidden again.
    assert places(keep=["/mnt/disk/repo"]) == (everything, ["/mnt/disk/repo"], ["/mnt/disk/repo/share"]), places(keep=["/mnt/disk/repo"])
    # A /mnt that's a symlink, as on Fedora Atomic, is hidden where it leads, with the share
    # mounted there.
    atomic = visible_mounts(b"1 0 0:1 / / rw - btrfs /dev/vda3 rw\n2 1 0:2 / /var rw - btrfs /dev/vda3 rw\n"
                            b"3 2 0:3 / /var/mnt/nas rw - cifs //nas/x rw\n")
    got = host_places(mounts=atomic, lexists=lambda q: q == "/mnt", realpath=lambda q: {"/mnt": "/var/mnt"}.get(q, q))
    assert (got.hidden, got.restored, got.inner) == ([("/var/mnt", "")], [], []), (got.hidden, got.restored, got.inner)
    # A file mount point gets /dev/null, a folder a tmpfs, and a share is a folder unlooked-at.
    f, d = scratch / "disk.img", scratch / "folder"
    f.write_bytes(b"")
    d.mkdir()
    assert cover(str(f), "ext4") == ["--ro-bind", "/dev/null", str(f)]
    assert cover(str(d), "ext4") == ["--tmpfs", str(d)]
    assert cover(str(scratch / "gone/share"), "cifs") == ["--tmpfs", str(scratch / "gone/share")]
    # And bwrap takes both.
    bwrap = shutil.which("bwrap") or "/usr/bin/bwrap"
    r = subprocess.run([bwrap, "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc",
                        *cover(str(f), "ext4"), *cover(str(d), "ext4"), "stat", "-c", "%F", str(f), str(d)], capture_output=True, text=True)
    assert r.returncode == 0 and r.stdout.split("\n")[:2] == ["character special file", "directory"], (r.returncode, r.stdout, r.stderr)


def unit_sandbox_self_test(scratch):
    """scripts/sandbox-run.sh starts, and refuses to run anything if it can't work out what to
    hide, rather than running it with nothing hidden."""
    root = Path(__file__).resolve().parents[2]
    (root / "target/test").mkdir(parents=True, exist_ok=True)
    script = str(root / "scripts/sandbox-run.sh")
    r = subprocess.run([script, "/usr/bin/echo", "ran"], capture_output=True, text=True)
    assert r.returncode == 0 and r.stdout == "ran\n", (r.returncode, r.stdout, r.stderr)
    stub = scratch / "stub"
    stub.mkdir()
    (stub / "python3").write_text("#!/bin/sh\nexit 1\n")
    (stub / "python3").chmod(0o755)
    r = subprocess.run([script, "/usr/bin/echo", "ran"], capture_output=True, text=True, env={**os.environ, "PATH": f"{stub}:{os.environ.get('PATH', '/usr/bin')}"})
    assert r.returncode != 0 and r.stdout == "" and "refusing" in r.stderr, (r.returncode, r.stdout, r.stderr)


def self_test():
    """Shows that the guard notices a replaced socket and that the sandbox hides the real ones.
    Writes nothing outside a scratch folder and the sandbox's own tmpfs."""
    # In /tmp, not TMPDIR: a socket path must fit in 108 bytes.
    scratch = Path(tempfile.mkdtemp(prefix="gnisolate-", dir="/tmp"))
    try:
        rt = scratch / "runtime"
        (rt / "at-spi").mkdir(parents=True)
        socks = []
        for p in (rt / "bus", rt / "at-spi/bus_0"):
            s = socket.socket(socket.AF_UNIX)
            s.bind(str(p))
            socks.append(s)
        before = fingerprint(rt)
        assert changes(before, fingerprint(rt)) == [], "an untouched folder shows no changes"
        # What at-spi-bus-launcher does when it starts: unlink the old socket and bind a new one.
        os.unlink(rt / "at-spi/bus_0")
        s = socket.socket(socket.AF_UNIX)
        s.bind(str(rt / "at-spi/bus_0"))
        socks.append(s)
        got = changes(before, fingerprint(rt))
        assert any("at-spi/bus_0 was replaced" in line for line in got), got
        # A guarded run that does the same in the scratch "runtime" fails, even though it exits 0.
        print("(the warning below is the self-test checking that a guarded run fails)", file=sys.stderr)
        code = run_guarded(["/bin/sh", "-c", f"rm -f {rt}/at-spi/bus_1 && : > {rt}/at-spi/bus_1"], runtime=rt)
        assert code == 3, f"a run that added a socket exited {code}, not 3"
        # Inside the sandbox the real sockets can't be seen, and the check agrees.
        r = subprocess.run(sandbox_command([sys.executable, "-I", "-B", "-c", f"import sys; sys.path.insert(0, {str(Path(__file__).parent)!r}); import isolate; print(isolate.problems())"]),
                           capture_output=True, text=True)
        assert r.returncode == 0 and r.stdout.strip() == "[]", (r.returncode, r.stdout, r.stderr)
        # And a file made in the runtime folder's at-spi lands in the sandbox's tmpfs, never the
        # real one. It's a new name, never bus_0, and it's only made once the sandbox checks out.
        real = real_runtime()
        probe = real / "at-spi/gannet-isolate-probe"
        inner = (f"import os, sys; sys.path.insert(0, {str(Path(__file__).parent)!r}); import isolate; "
                 "sys.exit(1) if isolate.problems() else None; "
                 "d = os.environ['XDG_RUNTIME_DIR'] + '/at-spi'; os.makedirs(d, exist_ok=True); open(d + '/gannet-isolate-probe', 'w').close()")
        try:
            r = subprocess.run(sandbox_command([sys.executable, "-I", "-B", "-c", inner]))
            assert r.returncode == 0, f"the probe run exited {r.returncode}"
            assert not probe.exists(), "the sandbox let a write reach the real runtime folder"
        finally:
            # Only if the sandbox failed; never left behind to trip the next guarded run.
            probe.unlink(missing_ok=True)
        # Nothing of the host's drives or shares is mounted in the sandbox, not even covered,
        # and the system bus's socket is /dev/null. Read from mountinfo, never by looking.
        inner = (f"import os, stat, sys; sys.path.insert(0, {str(Path(__file__).parent)!r}); import isolate; "
                 "print([m for m in isolate.mount_entries() if isolate.is_network(m[1]) and not isolate.within(m[0], '/proc') "
                 "or any(isolate.within(m[0], p) and (m[0] != p or m[1] != 'tmpfs') for p in isolate.DRIVE_PLACES)]); "
                 "b = isolate.SYSTEM_BUS; print(os.path.lexists(b) and stat.S_ISSOCK(os.lstat(b).st_mode))")
        r = subprocess.run(sandbox_command([sys.executable, "-I", "-B", "-c", inner]), capture_output=True, text=True)
        assert r.returncode == 0 and r.stdout.split("\n")[:2] == ["[]", "False"], (r.returncode, r.stdout, r.stderr)
        cover_self_test(scratch)
        unit_sandbox_self_test(scratch)
        for s in socks:
            s.close()
        print("isolate self-test passed")
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        self_test()
    else:
        sys.exit("usage: python3 -B bench/harness/isolate.py --self-test")
