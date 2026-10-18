#!/usr/bin/env bash
# Differential leg A — C (OpenZFS) only.
#
# Builds a p07x-equivalent pool with the C tooling (64MiB x 2-leg mirror,
# `data` dataset, one 4MiB file, scrub -w), then PROVES C imports its OWN
# pool cleanly (export -> import). That import is the exact code path that
# panics when C imports the OxideFS pool, so a clean round-trip here isolates
# the fault to what OxideFS writes on disk, not to C's import path.
#
# Artifacts (kept for the binary compare):
#   scratch/c/c_a.img  scratch/c/c_b.img   (post-scrub, pre-destroy)
#   scratch/c/freeze/c_a.img  scratch/c/freeze/c_b.img  (frozen copies)
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
S="$ROOT/scratch/c"
ALT="$S/altroot"
WORK="$S"
mkdir -p "$S" "$ALT" "$WORK/freeze"

DEV_A="$S/c_a.img"
DEV_B="$S/c_b.img"
REF="$S/ref.bin"
POOL="pdiff"

SUDO=( sudo )
LO_A="" LO_B=""

cleanup() {
    [ -n "$LO_A" ] && sudo losetup -d "$LO_A" 2>/dev/null || true
    [ -n "$LO_B" ] && sudo losetup -d "$LO_B" 2>/dev/null || true
    sudo zpool destroy "$POOL" 2>/dev/null || true
}
trap cleanup EXIT

step() { printf '\n=== %s\n' "$*"; }
rc_note() { printf '    [rc=%s] %s\n' "$1" "$2"; }

step "fresh 64MiB legs"
sudo rm -f "$DEV_A" "$DEV_B"
truncate -s 64M "$DEV_A"; truncate -s 64M "$DEV_B"

step "loop attach"
LO_A="$(sudo losetup -f --show "$DEV_A")" || { rc_note 1 "losetup A"; exit 1; }
LO_B="$(sudo losetup -f --show "$DEV_B")" || { rc_note 1 "losetup B"; exit 1; }
printf '    LO_A=%s LO_B=%s\n' "$LO_A" "$LO_B"

step "zpool create mirror"
sudo zpool create -o altroot="$ALT" "$POOL" mirror "$LO_A" "$LO_B"
rc_note "$?" "create"

step "zfs create dataset + write 4MiB"
sudo zfs create "$POOL/data"
rc_note "$?" "zfs create"
head -c 4M /dev/urandom > "$REF"
REF_MD5="$(md5sum "$REF" | cut -d' ' -f1)"
sudo cp "$REF" "$ALT/$POOL/data/file.bin"
rc_note "$?" "write 4MiB"

step "zpool sync"
sudo zpool sync "$POOL"
rc_note "$?" "sync"

step "zpool scrub -w"
sudo zpool scrub -w "$POOL"
rc_note "$?" "scrub -w"
sudo zpool status "$POOL" | sed 's/^/    /'

step "C import round-trip (export -> import) — the path that panics on oxide"
sudo zpool export "$POOL"
rc_note "$?" "export"
sudo zpool import "$POOL"
rc_note "$?" "import"
sudo zpool status "$POOL" | sed 's/^/    /'

step "freeze images (copy post-scrub state before teardown)"
cp "$DEV_A" "$S/freeze/c_a.img"
cp "$DEV_B" "$S/freeze/c_b.img"
printf '    frozen: %s\n' "$S/freeze"

step "read-back verify (md5 of the 4MiB file)"
GOT_MD5="$(sudo md5sum "$ALT/$POOL/data/file.bin" 2>/dev/null | cut -d' ' -f1)"
printf '    ref=%s got=%s\n' "$REF_MD5" "$GOT_MD5"
[ "$REF_MD5" = "$GOT_MD5" ] && printf '    md5 OK\n' || printf '    md5 MISMATCH\n'

step "teardown (destroy pool; keep images)"
sudo zfs destroy -r "$POOL/data" 2>/dev/null
rc_note "$?" "zfs destroy data"
# freeze already copied; now safe to drop the pool + loops via EXIT trap.
printf '\nC-LEG COMPLETE\n'
exit 0
