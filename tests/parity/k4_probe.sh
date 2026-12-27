#!/usr/bin/env bash
# K4 probe — current state of cross-backend dataset interop (read-only probe,
# tears everything down on EXIT). Direction B→A: OxideFS creates pool +
# dataset, live C zfs imports + lists + mounts + I/O. Direction A→B: C
# creates pool + dataset + I/O, OxideFS imports + lists + mounts + I/O.
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
WORK="$HERE/results/work/k4probe"
ROOTD="$WORK/ofs-root"
BIN="$ROOT/target/debug"
BTPOOL=b2aprobe   # B→A direction pool
ATPOOL=a2bprobe   # A→B direction pool
CTIMEOUT=25
rm -rf "$WORK"; mkdir -p "$WORK" "$ROOTD"
export OFS_ROOT="$ROOTD"

if [ "$(id -u)" -eq 0 ]; then
    SUDO=()
else
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required (no sudo or doas on this host)\n' >&2; exit 1; }
    SUDO=("$SUDO_BIN")
fi

teardown() {
    for n in "$BTPOOL" "$ATPOOL"; do
        "${SUDO[@]}" timeout 15 zpool destroy "$n" 2>/dev/null || true
        "$BIN/opool" destroy "$n" 2>/dev/null || true
    done
    "${SUDO[@]}" timeout 15 zfs unmount -a 2>/dev/null || true
    rm -rf "$WORK"
}
trap teardown EXIT

step() { printf '\n── %s\n' "$*"; }

# ══════════════════ B→A: OxideFS creates → C reads ══════════════════
ALT="$WORK/altroot"
mkdir -p "$ALT"

step "B→A setup: opool create + ofs create"
dd if=/dev/zero of="$WORK/vdev.img" bs=1M count=64 status=none
"$BIN/opool" create "$BTPOOL" "$WORK/vdev.img" || { echo "PROBE: opool create FAILED"; }
"$BIN/ofs" create "$BTPOOL/data" || { echo "PROBE: ofs create FAILED"; }
"$BIN/ofs" list 2>&1 | sed 's/^/    ofs list: /'

step "B→A: C zpool import (timeout-bounded)"
"${SUDO[@]}" timeout "$CTIMEOUT" zpool import -d "$WORK" "$BTPOOL" 2>&1 | sed 's/^/    /'
echo "    import rc=$?"
"${SUDO[@]}" timeout "$CTIMEOUT" zpool status "$BTPOOL" 2>&1 | sed 's/^/    /'

step "B→A: C zfs list"
"${SUDO[@]}" timeout "$CTIMEOUT" zfs list 2>&1 | sed 's/^/    /'

step "B→A: C zfs mount + I/O"
"${SUDO[@]}" timeout "$CTIMEOUT" zpool set altroot="$ALT" "$BTPOOL" 2>&1 | sed 's/^/    /'
"${SUDO[@]}" timeout "$CTIMEOUT" zfs mount "$BTPOOL/data" 2>&1 | sed 's/^/    /'
echo "    mount rc=$?"
if [ -d "$ALT/$BTPOOL/data" ]; then
    echo "    mountpoint exists: $ALT/$BTPOOL/data"
    "${SUDO[@]}" timeout 10 sh -c "echo hello-from-c > $ALT/$BTPOOL/data/probe.txt" 2>&1 | sed 's/^/    /'
    "${SUDO[@]}" timeout 10 cat "$ALT/$BTPOOL/data/probe.txt" 2>&1 | sed 's/^/    /'
    "${SUDO[@]}" timeout "$CTIMEOUT" zfs unmount "$BTPOOL/data" 2>&1 | sed 's/^/    /'
fi

# ══════════════════ A→B: C creates → OxideFS reads ══════════════════
step "A→B setup: C zpool create + zfs create + I/O"
dd if=/dev/zero of="$WORK/vdev-c.img" bs=1M count=64 status=none
"${SUDO[@]}" timeout 60 zpool create -o altroot="$ALT" "$ATPOOL" "$WORK/vdev-c.img" 2>&1 | sed 's/^/    /'
"${SUDO[@]}" timeout 30 zfs create "$ATPOOL/data" 2>&1 | sed 's/^/    /'
"${SUDO[@]}" timeout 30 zfs list 2>&1 | sed 's/^/    /'
if [ -d "$ALT/$ATPOOL/data" ]; then
    echo "    C mountpoint: $ALT/$ATPOOL/data"
    "${SUDO[@]}" timeout 10 sh -c "echo hello-from-c-side > $ALT/$ATPOOL/data/cfile.txt" 2>&1 | sed 's/^/    /'
    "${SUDO[@]}" timeout 30 zfs unmount "$ALT/$ATPOOL/data" 2>&1 | sed 's/^/    /'
fi
"${SUDO[@]}" timeout 30 zpool export "$ATPOOL" 2>&1 | sed 's/^/    /'
echo "    export rc=$?"

step "A→B: OxideFS import + list + I/O"
"$BIN/opool" import "$ATPOOL" -d "$WORK" 2>&1 | sed 's/^/    opool import: /'
"$BIN/ofs" list 2>&1 | sed 's/^/    ofs list: /'
echo "    --- engine fs surface on the C-created dataset ---"
"$BIN/ofs" fs ls "$ATPOOL/data" / 2>&1 | sed 's/^/    ofs fs ls: /'
echo "PROBE DONE"
