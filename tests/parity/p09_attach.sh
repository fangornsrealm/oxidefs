#!/usr/bin/env bash
# P09 — vdev attach (K7-10). C reference: `zpool attach` (single→mirror)
# + `zpool status -v` + resilver completion. Plan 62_PLAN_K7.md §2.10 / §4.
#
#   zfs   — a scratch single-disk pool; `zpool attach <pool> <existing> <new>`
#             turns the single into a mirror; the background resilver is
#             waited on (poll `zpool status -v` until the scan quiesces —
#             `wait_scan_zfs`, the C-correct "wait for the scan" wait); the
#             `status -v` shows the mirror with both legs and the finished
#             scan line ("resilvered …"); data md5 intact.
#   oxide — a scratch single-device pool; `opool attach <pool> <existing>
#             <new>` (FRESH new device — a device already in another pool is
#             rejected: "device already exists in pool"); `opool status`
#             shows the mirror with both legs ONLINE (the attach completes
#             synchronously); data md5 intact.
#
#   interop A→B half (attach on a C-origin pool): SKIPPED (K9-G3) per §2.11.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

POOL_P=p09tank
DS=data
FILE=f.bin
REF="$WORK/p09_ref.bin"
DEV_A="$WORK/p09_a.img"
DEV_B="$WORK/p09_b.img"
LO_A=""; LO_B=""
# Dedicated oxide scratch root (oxide's `destroy -f` on a formatted SPA
# dataset panics + corrupts the root registry, so we never call `opool
# destroy` — we wipe this root instead, matching p07).
P9O_ROOT="$WORK/p09o-root"

cleanup() {
    if [ "$BACKEND" = zfs ]; then
        local S=( $SUDO_CMD )
        "${S[@]}" zfs destroy -r "$POOL_P" 2>/dev/null || true
        "${S[@]}" zpool destroy "$POOL_P" 2>/dev/null || true
        [ -n "$LO_A" ] && "${S[@]}" losetup -d "$LO_A" 2>/dev/null || true
        [ -n "$LO_B" ] && "${S[@]}" losetup -d "$LO_B" 2>/dev/null || true
    else
        rm -rf "$P9O_ROOT" 2>/dev/null || true
    fi
    rm -f "$DEV_A" "$DEV_B" "$REF" 2>/dev/null || true
}
trap cleanup EXIT

if [ "$BACKEND" = zfs ]; then
    S=( $SUDO_CMD )
    printf 'P09 [zfs]\n'

    # ── setup: scratch single-disk pool (idempotent) ──
    run_cmd "${S[@]}" zpool destroy "$POOL_P"
    run_cmd "${S[@]}" zfs destroy -r "$POOL_P"
    # a stale mountpoint dir (from an aborted earlier run) would make the
    # create fail with "mountpoint … exists and is not empty"
    run_cmd "${S[@]}" rm -rf "$ALTROOT/$POOL_P"
    run_cmd dd if=/dev/zero of="$DEV_A" bs=1M count=64 status=none; assert_rc 0 "$RC" "backing file A"
    run_cmd dd if=/dev/zero of="$DEV_B" bs=1M count=64 status=none; assert_rc 0 "$RC" "backing file B"
    LO_A="$("${S[@]}" losetup -f --show "$DEV_A")" || fail "losetup A"
    LO_B="$("${S[@]}" losetup -f --show "$DEV_B")" || fail "losetup B"
    run_cmd "${S[@]}" zpool create -o altroot="$ALTROOT" "$POOL_P" "$LO_A"
    assert_rc 0 "$RC" "create single-disk pool $POOL_P"
    run_cmd "${S[@]}" zfs create "$POOL_P/$DS"
    assert_rc 0 "$RC" "create $POOL_P/$DS (auto-mounted under the altroot)"

    # ── data ──
    head -c 16777216 /dev/urandom > "$REF"
    run_cmd "${S[@]}" cp "$REF" "$ALTROOT/$POOL_P/$DS/$FILE"
    assert_rc 0 "$RC" "write 16 MiB file"
    MD5_0="$(pool_file_md5 "$POOL_P" "$DS" "$FILE")"
    [ -n "$MD5_0" ] || fail "read back initial md5"

    # ── attach: single → mirror (resilver runs in the background) ──
    run_cmd "${S[@]}" zpool attach "$POOL_P" "$LO_A" "$LO_B"
    assert_rc 0 "$RC" "zpool attach $POOL_P (single→mirror)"
    # Wait for the background resilver to quiesce (no `in progress` scan and
    # no `(resilvering)` leg). `zpool wait` has no `-s` in this build — the
    # canonical wait is `zpool wait -t scan`, but polling `status -v` for the
    # quiesced state is backend-stable and what the harness uses.
    if wait_scan_zfs "$POOL_P"; then
        ok "attach resilver completed (scan quiesced)"
    else
        fail "attach resilver did not complete within the timeout"
    fi
    run_cmd "${S[@]}" zpool status -v "$POOL_P"
    assert_rc 0 "$RC" "status -v after attach"
    assert_contains "topology: the pool is now a mirror" "mirror-0" "$OUT"
    assert_contains "original leg ${LO_A#/dev/} still present" "${LO_A#/dev/}" "$OUT"
    assert_contains "attached leg ${LO_B#/dev/} in the config tree" "${LO_B#/dev/}" "$OUT"
    assert_contains "attach scan finished (resilvered line)" "resilvered" "$OUT"
    assert_eq "data md5 intact after attach + resilver" \
        "$MD5_0" "$(pool_file_md5 "$POOL_P" "$DS" "$FILE")"

    # ── interop A→B half ──
    printf '  SKIP  interop A->B half: attach on a C-origin pool — A->B write path incomplete (K9-G3), 62_PLAN_K7.md §2.11\n'

elif [ "$BACKEND" = oxide ]; then
    printf 'P09 [oxide]\n'

    # ── setup: scratch SPA-engine single-device pool (dedicated OFS_ROOT) ──
    export OFS_ROOT="$P9O_ROOT"
    mkdir -p "$OFS_ROOT"
    run_cmd dd if=/dev/zero of="$DEV_A" bs=1M count=64 status=none; assert_rc 0 "$RC" "device A"
    run_cmd dd if=/dev/zero of="$DEV_B" bs=1M count=64 status=none; assert_rc 0 "$RC" "device B"
    run_cmd "$BIN/opool" create "$POOL_P" "$DEV_A"
    assert_rc 0 "$RC" "create single-device pool $POOL_P"
    run_cmd "$BIN/ofs" create "$POOL_P/$DS"
    assert_rc 0 "$RC" "create $POOL_P/$DS"
    run_cmd "$BIN/ofs" fs format "$POOL_P/$DS" --size 64M
    assert_rc 0 "$RC" "format dataset"
    head -c 16777216 /dev/urandom > "$REF"
    run_cmd "$BIN/ofs" fs create "$POOL_P/$DS" "$FILE"
    assert_rc 0 "$RC" "create file"
    run_cmd "$BIN/ofs" fs write "$POOL_P/$DS" "$FILE" --file "$REF"
    assert_rc 0 "$RC" "write 16 MiB file"
    MD5_0="$(pool_file_md5 "$POOL_P" "$DS" "$FILE")"
    [ -n "$MD5_0" ] || fail "read back initial md5"

    # ── attach: single → mirror (FRESH new device) ──
    run_cmd "$BIN/opool" attach "$POOL_P" "$DEV_A" "$DEV_B"
    assert_rc 0 "$RC" "opool attach $POOL_P (single→mirror)"
    run_cmd "$BIN/opool" status "$POOL_P"
    assert_rc 0 "$RC" "status after attach"
    N_MIRRORS="$(printf '%s\n' "$OUT" | grep -cE '^[[:space:]]+mirror-[0-9]+[[:space:]]+ONLINE')"
    [ "$N_MIRRORS" = 1 ] || fail "topology: expected exactly 1 top-level mirror, got [$N_MIRRORS]"
    ok "topology: single became a mirror"
    assert_contains "original leg $DEV_A still present" "$DEV_A" "$OUT"
    assert_contains "attached leg $DEV_B in the config tree" "$DEV_B" "$OUT"
    assert_eq "data md5 intact after attach" \
        "$MD5_0" "$(pool_file_md5 "$POOL_P" "$DS" "$FILE")"

    # ── interop A→B half ──
    printf '  SKIP  interop A->B half: attach on a C-origin pool — A->B write path incomplete (K9-G3), 62_PLAN_K7.md §2.11\n'

else
    fail "P09: unknown BACKEND $BACKEND"
fi
