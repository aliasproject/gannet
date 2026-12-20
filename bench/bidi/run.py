#!/usr/bin/env python3
"""Compares ways of ordering right-to-left names, as JSON lines and a table.

  python3 -B bench/bidi/run.py conformance FOLDER   Unicode's tests; FOLDER holds BidiTest.txt,
                                                    BidiCharacterTest.txt and DerivedBidiClass.txt
  python3 -B bench/bidi/run.py speed [ROUNDS]       nanoseconds for a name
  python3 -B bench/bidi/run.py size                 bytes each adds to a program

Fetch the files for one Unicode version from https://www.unicode.org/Public/17.0.0/ucd/ (the last
in its extracted/ folder). Needs the network once, to build the crate compared with. Nothing is
run but the comparison itself: no window, no bus and no files but the folder given.
"""
import collections, json, os, statistics, subprocess, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
TARGET = Path(os.environ.get("CARGO_TARGET_DIR") or HERE.parent.parent / "target/bidi")
JOBS = os.environ.get("CARGO_BUILD_JOBS", "8")


def build(bin, features):
    cmd = ["cargo", "build", "-q", "-j", JOBS, "--release", "--features", features, "--bin", bin]
    subprocess.run(cmd, cwd=HERE, env={**os.environ, "CARGO_TARGET_DIR": str(TARGET)}, check=True)
    return TARGET / "release" / bin


def fast_core():
    """One fast core, kept to for the whole run, on a processor with two kinds."""
    try:
        first = Path("/sys/devices/cpu_core/cpus").read_text().split("-")[0]
        return ["taskset", "-c", str(int(first) + 4)]
    except OSError:
        return []


def main(args):
    what = args[0] if args else ""
    if what == "conformance":
        sys.exit(subprocess.run([build("compare", "crate,ours"), "conformance", args[1]]).returncode)
    elif what == "speed":
        bin, rounds = build("compare", "crate,ours"), args[1] if len(args) > 1 else "15"
        load = os.getloadavg()[0]
        out = subprocess.run([*fast_core(), bin, "speed", rounds], check=True, capture_output=True, text=True).stdout
        got = collections.defaultdict(list)
        for line in out.splitlines():
            j = json.loads(line)
            got[j["set"], j["option"]].append(j["ns"])
        print(f"load average {load:.2f} before, {os.getloadavg()[0]:.2f} after; {rounds} rounds, options in turn")
        for (names, option), v in sorted(got.items()):
            print(f"{names:18} {option:30} median {statistics.median(v):7.0f} ns, {min(v):.0f} to {max(v):.0f}")
    elif what == "size":
        base = None
        for option, features in [("none", ""), ("unicode-bidi", "crate"), ("unicode-bidi on swash's data", "crate-swash"), ("ours", "ours")]:
            n = build("size", features).stat().st_size
            base = base or n
            print(f"{option:30} {n} bytes, {n - base:+}")
    else:
        sys.exit(__doc__)


main(sys.argv[1:])
