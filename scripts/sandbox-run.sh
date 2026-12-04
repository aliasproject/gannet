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
# runtime folder's gvfs and the system bus's socket, is an empty tmpfs already. A checkout
# inside one of them is bound back in. See isolate.host_places() and cover().
# Written to a file rather than read from a pipe, so that if it fails the tests don't run
# with nothing hidden.
if ! python3 -I -B -c '
import sys
sys.path.insert(0, sys.argv[1])
import isolate
places = isolate.host_places(keep=sys.argv[2:4], omit=["/run", "/tmp", "/proc", "/dev", sys.argv[4]])
args = [a for place, kind in places.hidden for a in isolate.cover(place, kind)] + isolate.restore_args(places)
print(*args, sep="\0", end="\0" if args else "")
' "$ROOT/bench/harness" "$ROOT" "$SCRATCH" "$HOME" > "$SCRATCH/hide"; then
  echo "refusing to run the tests: couldn't work out which of the host's drives and shares to hide" >&2
  exit 1
fi
hide=()
mapfile -d '' hide < "$SCRATCH/hide"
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
