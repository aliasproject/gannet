#!/bin/bash
# Runs one program with the real home hidden and a scratch /tmp. See scripts/test.sh.
set -euo pipefail
# Physical, as isolate.py resolves it, so it's compared with the mounts' real paths.
ROOT=$(cd -P "$(dirname "$0")/.." && pwd)
BIN=$(realpath "$1"); shift
# GANNET_SANDBOX_SCRATCH is for isolate.py's self-test, which keeps out of the checkout.
SCRATCH=$(mktemp -d "${GANNET_SANDBOX_SCRATCH:-$ROOT/target/test}/sandbox.XXXXXX")
trap 'rm -rf "$SCRATCH"' EXIT
mkdir -p "$SCRATCH/home" "$SCRATCH/tmp"
# The host's drives and network shares (/mnt, /media and any other mount outside the system's
# folders, or of a network, FUSE or autofs filesystem) become empty tmpfs, so a path looked up
# under them never reaches a real drive or an automounted share. /run, with /run/media, the
# runtime folder's gvfs and the system bus's socket, is an empty tmpfs already. See
# isolate.host_places() and cover(). The mounts holding the checkout, the scratch folder
# and the program stay, though not what's mounted inside them, and none of those can be in
# a drive place or on a share: then this refuses to run. The real home is a tmpfs here, so
# it isn't kept: a home on a share is hidden, unless the checkout is in it. The checkout,
# which may be inside the home, is bound in again, so what's mounted there is covered too.
# Written to a file rather than read from a pipe, so that if it fails the tests don't run
# with nothing hidden.
if ! python3 -I -B -c '
import sys
sys.path.insert(0, sys.argv[1])
import isolate
try:
    hidden = isolate.host_places(keep=sys.argv[2:5], omit=["/run", "/tmp", "/proc", "/dev"])
except isolate.HiddenKeepPath as e:
    sys.exit(str(e))
args = [a for place, kind in hidden for a in isolate.cover(place, kind)]
print(*args, sep="\0", end="\0" if args else "")
' "$ROOT/bench/harness" "$ROOT" "$SCRATCH" "$BIN" > "$SCRATCH/hide"; then
  echo "refusing to run the tests: couldn't work out which of the host's drives and shares to hide" >&2
  exit 1
fi
hide=()
mapfile -d '' hide < "$SCRATCH/hide"
# The covers come after every bind, as a bind brings what's mounted inside it along, and a
# share mounted inside the checkout would otherwise come back with it.
# Tiny disks of their own, for tests of a destination that fills up. One for each such test,
# as tests run side by side. They're under /run, which the covers leave alone.
small=()
for name in space refuse fill merge move mixed named sparse one nest nestdest unzip unziplie; do small+=(--size 4194304 --tmpfs "/run/gannet-small/$name"); done
# And a bigger disk mounted inside one of them, for a move that must leave it alone.
small+=(--size 8388608 --tmpfs /run/gannet-small/nest/tree/mnt)
bwrap --die-with-parent --unshare-pid --unshare-net --ro-bind / / --dev /dev --proc /proc --tmpfs /run --tmpfs /run/gannet-tree/mnt --tmpfs "$HOME" \
  "${small[@]}" \
  --bind "$SCRATCH/home" "$SCRATCH/home" --bind "$SCRATCH/tmp" /tmp \
  --ro-bind "$BIN" "$BIN" --ro-bind "$ROOT" "$ROOT" --bind "$SCRATCH" "$SCRATCH" \
  "${hide[@]}" \
  --chdir "$ROOT" \
  --setenv GANNET_TEST_SANDBOX 1 --setenv HOME "$SCRATCH/home" --setenv TMPDIR /tmp \
  --setenv XDG_DATA_HOME "$SCRATCH/home/.local/share" --setenv XDG_CONFIG_HOME "$SCRATCH/home/.config" \
  --setenv XDG_STATE_HOME "$SCRATCH/home/.local/state" --setenv XDG_CACHE_HOME "$SCRATCH/home/.cache" \
  --unsetenv XDG_RUNTIME_DIR --unsetenv WAYLAND_DISPLAY --unsetenv DBUS_SESSION_BUS_ADDRESS \
  --unsetenv DISPLAY --unsetenv AT_SPI_BUS_ADDRESS \
  "$BIN" "$@"
