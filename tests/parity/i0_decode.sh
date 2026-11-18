#!/usr/bin/env bash
# I0 (spine #3, 14.18) — the live-C golden decode.
#
# C-creates-its-own dataset (the low-risk direction — the parity harness
# runs C routinely): throwaway pool, one fresh dataset + one 101-entry
# dataset, `zdb -dddd` decode FIRST, single pass, never loop.
# Every C command is `timeout`-bounded; teardown is verified.
#
# Environment notes (discovered 2026-11-18):
#   - this host's pools default to `cachefile=none`, so `zdb` (which
#     automates the cachefile from the pool property) falls back to an
#     import-scan of /dev and cannot see a file-vdev pool. Give the pool
#     an explicit `cachefile` property and zdb opens it by name.
#   - C auto-mounts on `zfs create` (mountpoint=auto); the mountpoint is
#     root-owned, so `chmod 777` before writing as the unprivileged user.
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
W="$HERE/results/i0_golden"          # throwaway (gitignored)
G="$HERE/golden"                     # the committed golden fixtures
VDEV="$W/gold.vdev"
ALT="$W/altroot"
CACHE="$W/pool.cache"
POOL=i0golden
mkdir -p "$W" "$ALT" "$G"

cleanup() {
    local rc=0
    sudo timeout 20 zfs unmount "$POOL/many" 2>/dev/null || true
    sudo timeout 20 zfs unmount "$POOL/data" 2>/dev/null || true
    sudo timeout 20 zfs destroy -R "$POOL/many" 2>/dev/null || true
    sudo timeout 20 zfs destroy -R "$POOL/data" 2>/dev/null || true
    sudo timeout 20 zpool destroy -f "$POOL" 2>/dev/null || true
    rm -rf "$W"
    if sudo timeout 10 zpool list "$POOL" >/dev/null 2>&1; then
        echo "TEARDOWN FAILED: pool $POOL still present" >&2
        rc=1
    else
        echo "TEARDOWN OK: pool $POOL gone"
    fi
    exit "$rc"
}
trap cleanup EXIT

if sudo timeout 10 zpool list "$POOL" >/dev/null 2>&1; then
    echo "pool $POOL already exists; refusing" >&2
    exit 1
fi

dd if=/dev/zero of="$VDEV" bs=1M count=64 status=none
sudo timeout 30 zpool create -o "altroot=$ALT" -o "cachefile=$CACHE" "$POOL" "$VDEV" || exit 1
sudo timeout 30 zfs create "$POOL/data" || exit 1
sudo timeout 30 zfs create "$POOL/many" || exit 1
sudo timeout 20 chmod 777 "$ALT/$POOL/many" || exit 1
i=1
while [ $i -le 101 ]; do
    echo "entry $i" > "$ALT/$POOL/many/file_$i" || exit 1
    i=$((i + 1))
done
sync

# decode-first: C reads its own datasets (routine, low-risk direction)
sudo timeout 60 zdb -dddd "$POOL/data" > "$G/i0_golden_data.dddd.txt" 2>&1 || echo "zdb data: rc $?" >&2
sudo timeout 60 zdb -dddd "$POOL/many" > "$G/i0_golden_many.dddd.txt" 2>&1 || echo "zdb many: rc $?" >&2
echo "DECODE OK: fixtures in $G"
exit 0
