#!/bin/bash
# Runs one program with the real home hidden and a scratch /tmp. See scripts/test.sh.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=$(realpath "$1"); shift
SCRATCH=$(mktemp -d "$ROOT/target/test/sandbox.XXXXXX")
trap 'rm -rf "$SCRATCH"' EXIT
mkdir -p "$SCRATCH/home" "$SCRATCH/tmp"
# The host's drives and network shares (/mnt, /media and any other mount outside the system's
# folders, or of a network, FUSE or autofs filesystem) become empty tmpfs, so a path looked up
# under them never reaches a real drive or an automounted share. /run, with /run/media, the
# runtime folder's gvfs and the system bus's socket, is an empty tmpfs already.
# A share's mount point is taken to be a folder, never looked at.
hide=()
while IFS= read -r -d '' arg; do hide+=("$arg"); done < <(python3 -I -B -c '
import os, sys
sys.path.insert(0, sys.argv[1])
import isolate
kinds = {point: kind for point, kind, _ in isolate.visible_mounts()}
for p in isolate.host_places(keep=sys.argv[2:4], omit=["/run", "/tmp", "/proc", "/dev", sys.argv[4]]):
    folder = p in isolate.DRIVE_PLACES or isolate.is_network(kinds.get(p, "")) or os.path.isdir(p)
    print(*(["--tmpfs", p] if folder else ["--ro-bind", "/dev/null", p]), sep="\0", end="\0")
' "$ROOT/bench/harness" "$ROOT" "$SCRATCH" "$HOME")
bwrap --die-with-parent --unshare-pid --unshare-net --ro-bind / / --dev /dev --proc /proc --tmpfs /run --tmpfs /run/gannet-tree/mnt --tmpfs "$HOME" \
  "${hide[@]}" \
  --bind "$SCRATCH/home" "$SCRATCH/home" --bind "$SCRATCH/tmp" /tmp \
  --ro-bind "$BIN" "$BIN" --ro-bind "$ROOT" "$ROOT" --bind "$SCRATCH" "$SCRATCH" \
  --chdir "$ROOT" \
  --setenv GANNET_TEST_SANDBOX 1 --setenv HOME "$SCRATCH/home" --setenv TMPDIR /tmp \
  --setenv XDG_DATA_HOME "$SCRATCH/home/.local/share" --setenv XDG_CONFIG_HOME "$SCRATCH/home/.config" \
  --setenv XDG_STATE_HOME "$SCRATCH/home/.local/state" --setenv XDG_CACHE_HOME "$SCRATCH/home/.cache" \
  --unsetenv XDG_RUNTIME_DIR --unsetenv WAYLAND_DISPLAY --unsetenv DBUS_SESSION_BUS_ADDRESS \
  --unsetenv DISPLAY --unsetenv AT_SPI_BUS_ADDRESS \
  "$BIN" "$@"
