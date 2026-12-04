#!/bin/bash
# Runs one program with the real home hidden and a scratch /tmp. See scripts/test.sh.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=$(realpath "$1"); shift
SCRATCH=$(mktemp -d "$ROOT/target/test/sandbox.XXXXXX")
trap 'rm -rf "$SCRATCH"' EXIT
mkdir -p "$SCRATCH/home" "$SCRATCH/tmp"
# Tiny disks of their own, for tests of a destination that fills up. One for each such test,
# as tests run side by side.
small=()
for name in space refuse fill merge move; do small+=(--size 4194304 --tmpfs "/run/gannet-small/$name"); done
bwrap --die-with-parent --unshare-pid --unshare-net --ro-bind / / --dev /dev --proc /proc --tmpfs /run --tmpfs /run/gannet-tree/mnt --tmpfs "$HOME" \
  "${small[@]}" \
  --bind "$SCRATCH/home" "$SCRATCH/home" --bind "$SCRATCH/tmp" /tmp \
  --ro-bind "$BIN" "$BIN" --ro-bind "$ROOT" "$ROOT" --bind "$SCRATCH" "$SCRATCH" \
  --chdir "$ROOT" \
  --setenv GANNET_TEST_SANDBOX 1 --setenv HOME "$SCRATCH/home" --setenv TMPDIR /tmp \
  --setenv XDG_DATA_HOME "$SCRATCH/home/.local/share" --setenv XDG_CONFIG_HOME "$SCRATCH/home/.config" \
  --setenv XDG_STATE_HOME "$SCRATCH/home/.local/state" --setenv XDG_CACHE_HOME "$SCRATCH/home/.cache" \
  --unsetenv XDG_RUNTIME_DIR --unsetenv WAYLAND_DISPLAY --unsetenv DBUS_SESSION_BUS_ADDRESS \
  --unsetenv DISPLAY --unsetenv AT_SPI_BUS_ADDRESS \
  "$BIN" "$@"
