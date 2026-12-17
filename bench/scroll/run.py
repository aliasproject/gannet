"""What scrolling a list costs the app and the compositor, for each way of handing it over.

Build the probe first: cd bench/scroll/probe && CARGO_TARGET_DIR=../../../target/scroll cargo build --release
Then: python3 -B bench/scroll/run.py [--on sway|hyprland] [--runs 5] [--size 3840x2160] [--steps 200]

Both compositors are headless and sandboxed, drawing with the graphics card. Hyprland runs as a
window inside sway, and only its own CPU is counted. Nothing opens on the desktop. On a processor with fast and slow cores, run it under `taskset` on the fast ones.
"""
import argparse, glob, hashlib, os, shutil, subprocess, sys, time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "bench/harness"))
from isolate import isolate
isolate()
from hl import Headless

p = argparse.ArgumentParser()
p.add_argument("--on", default="sway", choices=("sway", "hyprland"))
p.add_argument("--runs", type=int, default=5)
p.add_argument("--steps", type=int, default=200)
p.add_argument("--size", default="3840x2160")
p.add_argument("--options", default="still,all,marked,columns,surface,surface-marked,udmabuf")
p.add_argument("--apps", help="NAME=COMMAND,... to time whole programs on the same folder instead, with real keys")
p.add_argument("--folder", help="the folder for --apps")
p.add_argument("--shots", help="a folder for a picture of where each option ended")
a = p.parse_args()
if a.shots:
    Path(a.shots).mkdir(parents=True, exist_ok=True)

nodes = [n for n in glob.glob("/dev/nvidia*") if not n.endswith("caps")] + sorted(glob.glob("/dev/dri/renderD*")) + ["/dev/udmabuf"]
devices = [x for n in nodes if os.path.exists(n) for x in ("--dev-bind", n, n)]
os.environ["GN_DEV"] = " ".join(devices)
os.environ["GN_RENDERER"] = "gles2"
os.environ["GN_RENDER_NODE"] = sorted(glob.glob("/dev/dri/renderD*"))[0]
H, C = "/tmp/gnscroll-h", "/tmp/gnscroll-client"
shutil.rmtree(C, ignore_errors=True)
PROBE = ROOT / "target/scroll/release/scrollprobe"


def ran(pid):
    """CPU of a process and all it started, in ms. From the scheduler, so to the nanosecond."""
    total = 0
    todo = [pid]
    while todo:
        q = todo.pop()
        for t in glob.glob(f"/proc/{q}/task/*"):
            try:
                total += int(open(t + "/schedstat").read().split()[0])
                todo += [int(c) for c in open(t + "/children").read().split()]
            except OSError:
                pass
    return total / 1e6


h = Headless(H, a.size)
env = h.env(C)
watched = h.proc.pid
nested = None
if a.on == "hyprland":
    run = Path(C) / "hypr"
    run.mkdir(mode=0o700)
    (run / "h.lua").write_text("""
hl.monitor({ output = "", mode = "preferred", position = "0x0", scale = 1 })
hl.config({
    general = { gaps_in = 0, gaps_out = 0, border_size = 0 },
    decoration = { rounding = 0, shadow = { enabled = false }, blur = { enabled = false } },
    animations = { enabled = false },
})
""")
    shim = Path(C) / "older_shell.so"
    subprocess.run(["cc", "-shared", "-fPIC", "-O2", "-o", str(shim), str(ROOT / "bench/scroll/older_shell.c")], check=True)
    inner = dict(env, XDG_RUNTIME_DIR=str(run), WAYLAND_DISPLAY=f"{H}/runtime/wayland-1", LD_PRELOAD=str(shim), HYPRLAND_NO_SD_VARS="1", HYPRLAND_NO_CRASHREPORTER="1")
    log = open(str(Path(C) / "hypr.log"), "w")
    nested = subprocess.Popen(["bwrap", "--die-with-parent", "--unshare-pid", "--ro-bind", "/", "/", "--dev", "/dev", *devices, "--proc", "/proc", "--tmpfs", str(Path.home()), "--bind", C, C, "--bind", H, H, "Hyprland", "--config", str(run / "h.lua")], env=inner, stdout=log, stderr=log)
    end = time.monotonic() + 20
    while not (found := [s for s in run.glob("wayland-*") if s.is_socket()]):
        assert nested.poll() is None and time.monotonic() < end, f"Hyprland didn't start, see {log.name}"
        time.sleep(0.05)
    # It warns for a while that it wasn't started the usual way, and moves a bar as it does.
    time.sleep(20)
    env = dict(env, XDG_RUNTIME_DIR=str(run), WAYLAND_DISPLAY=found[0].name)
    watched = nested.pid
print(f"load {os.getloadavg()[0]:.1f}, {a.on}, {a.size}, {a.steps} steps, {a.runs} runs", flush=True)

got = {}
pictures = {}


def time_apps():
    """Down and Page Down, 100 each, in whole programs. They run as they are, in the scratch home."""
    for i in range(a.runs):
        for app in a.apps.split(","):
            name, command = app.split("=", 1)
            for key in ("Down", "Next"):
                own = h.env(f"{C}/{name}")
                own.update({k: env[k] for k in ("XDG_RUNTIME_DIR", "WAYLAND_DISPLAY")}, PATH=f"{Path(command).parent}:{os.environ.get('EXTRA_PATH', '')}:/usr/bin")
                q = subprocess.Popen(["bwrap", "--die-with-parent", "--unshare-pid", "--ro-bind", "/", "/", "--dev", "/dev", *devices, "--proc", "/proc", "--bind", C, C, "--bind", H, H, *command.split(), a.folder], env=own, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
                time.sleep(4)

                def press(key, n):
                    subprocess.run(["wtype"] + [x for _ in range(n) for x in ("-k", key, "-s", "20")], env=env, check=True)

                press("Down", 120)
                time.sleep(0.7)
                before, theirs = ran(q.pid), ran(watched)
                press(key, 100)
                time.sleep(0.7)
                got.setdefault((key, name), []).append(((ran(q.pid) - before) / 100, (ran(watched) - theirs) / 100))
                if a.shots and i == 0:
                    subprocess.run(["grim", str(Path(a.shots, f"{a.on}-{name}-{key}.png"))], env=env)
                os.killpg(q.pid, 15)
                q.wait()
                shutil.rmtree(Path(env["XDG_RUNTIME_DIR"]) / "flea-ipc", ignore_errors=True)
                time.sleep(0.5)


try:
    if a.apps:
        time_apps()
    for step, name in () if a.apps else ((1, "row"), (0, "page")):
        rows = (int(a.size.split("x")[1]) - 90) // 32
        for i in range(a.runs):
            for o in a.options.split(","):
                q = subprocess.Popen([str(PROBE), o, str(step or rows), str(a.steps)], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                said = q.stdout.readline().strip()
                if said != "ready":
                    got.setdefault((name, o), []).append(None)
                    if i == 0:
                        print(name, o, "can't:", said or q.stderr.read()[-300:].strip())
                    q.kill(); q.wait()
                    continue
                time.sleep(0.5)
                before = ran(watched)
                q.stdin.write("\n"); q.stdin.flush()
                said = q.stdout.readline().strip()
                if not said or said == "failed":
                    got.setdefault((name, o), []).append(None)
                    print(name, o, "stopped:", said or q.stderr.read()[-300:].strip())
                    q.kill(); q.wait()
                    continue
                time.sleep(0.1)
                got.setdefault((name, o), []).append((float(said), (ran(watched) - before) / a.steps))
                if i == 0:
                    g = subprocess.run(["grim", "-g", f"0,90 {a.size.split('x')[0]}x{int(a.size.split('x')[1]) - 90}", "-t", "ppm", "-"], env=env, capture_output=True).stdout
                    pictures[(name, o)] = hashlib.sha1(g).hexdigest()[:8] if g else "none"
                    if a.shots and g:
                        Path(a.shots, f"{a.on}-{name}-{o}.ppm").write_bytes(g)
                q.stdin.write("\n"); q.stdin.flush()
                q.wait(5)
                time.sleep(0.2)
finally:
    if nested:
        nested.terminate()
        nested.wait()
    h.stop()


def mid(v):
    v = sorted(v)
    return f"{v[len(v) // 2]:6.2f} [{v[0]:.2f}-{v[-1]:.2f}]"


print(f"{'step':5} {'option':15} {'app ms':22} {'compositor ms':22} {'total ms':22} picture")
for (name, o), v in got.items():
    v = [x for x in v if x]
    if o not in ("still", "all") and (name, "all") in pictures and pictures.get((name, o)) != pictures[(name, "all")]:
        print(f"{name:5} {o:15} WRONG PICTURE, so its cost means nothing")
    elif v:
        print(f"{name:5} {o:15} {mid([x[0] for x in v]):22} {mid([x[1] for x in v]):22} {mid([sum(x) for x in v]):22} {pictures.get((name, o))}")
