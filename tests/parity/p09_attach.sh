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
#             rejected: "device already exists in pool") returns with the
#             RESILVER window open (the top is the `replacing` node, K7-2/
#             K7-6); `opool wait <pool>` (C `zpool wait`) settles it —
#             `opool status` then shows the mirror with both legs ONLINE;
#             data md5 intact.
#
#   interop A→B half (attach on a C-origin pool): IMPLEMENTED (K9-G3
#             resolved, 2026-11-17; 17_PLAN_K7.md §2.11) — `a2b_attach`
#             below, both branches (self-skips when the C backend is
#             unavailable).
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
    # A→B leg (the C-side pool + the dedicated oxide scratch root/registry)
    local S=( $SUDO_CMD )
    "${S[@]}" zfs destroy -r p09ab 2>/dev/null || true
    "${S[@]}" zpool destroy -f p09ab 2>/dev/null || true
    OFS_ROOT="$WORK/p09ab-root" "$BIN/opool" unregister p09ab 2>/dev/null || true
    rm -rf "$WORK/p09ab-root" "$WORK/p09ab-devs" "$WORK/p09ab_ref.bin" 2>/dev/null || true
}
trap cleanup EXIT

# ── interop A→B half (both branches; K9-G3 resolved, 17_PLAN_K7.md §2.11) ──
# C creates a single-disk pool + a 16 MiB data file and exports it; OxideFS
# imports the C-origin pool and `opool attach`es a fresh leg (the RESILVER
# window opens — the `replacing` node on C geometry), `opool wait` settles
# it (the K7-2 per-txg scan + the settle bookkeeping on foreign geometry);
# C re-imports and sees the MIRROR with both legs and the file md5 intact —
# the oxide attach's topology rewrite + resilver writes are C-visible. Runs
# under both BACKENDs (it needs C on both sides — the zfs branch guarantees
# it, the oxide branch gates on `zpool`); a dedicated OFS_ROOT keeps the `-d`
# import discovery on this pool's legs only.
a2b_attach() {
    local S=( $SUDO_CMD )
    local PA=p09ab
    local DD="$WORK/p09ab-devs"
    local A="$DD/p09ab_a.img"
    local B="$DD/p09ab_b.img"
    local ROOT="$WORK/p09ab-root"
    local REF="$WORK/p09ab_ref.bin"
    local MP="$ALTROOT/$PA/data"
    mkdir -p "$DD" "$ROOT"

    # ── C side: single-disk pool + verbatim 16 MiB data file ──
    truncate -s 64M "$A"; truncate -s 64M "$B"
    "${S[@]}" zpool destroy -f "$PA" 2>/dev/null || true
    "${S[@]}" zfs destroy -r "$PA" 2>/dev/null || true
    rm -rf "$ALTROOT/$PA"
    run_cmd "${S[@]}" zpool create -o "altroot=$ALTROOT" "$PA" "$A"
    assert_rc 0 "$RC" "A->B: C creates the single-disk pool $PA"
    run_cmd "${S[@]}" zfs create -o compression=off "$PA/data"
    assert_rc 0 "$RC" "A->B: C creates $PA/data (compression=off — verbatim data)"
    head -c 16M /dev/urandom > "$REF"
    local MD5_REF
    MD5_REF="$(md5of "$REF")"
    run_cmd "${S[@]}" cp "$REF" "$MP/f.bin"
    assert_rc 0 "$RC" "A->B: C writes the 16 MiB file"
    run_cmd "${S[@]}" zpool sync "$PA"
    assert_rc 0 "$RC" "A->B: C zpool sync (flush to disk)"
    run_cmd "${S[@]}" zfs unmount "$PA/data"
    assert_rc 0 "$RC" "A->B: C unmount (free the mountpoint)"
    run_cmd "${S[@]}" zpool export "$PA"
    assert_rc 0 "$RC" "A->B: C export"

    # ── oxide side: import + attach (RESILVER window) + wait (settle) ──
    run_cmd env OFS_ROOT="$ROOT" "$BIN/opool" import "$PA" -d "$DD"
    assert_rc 0 "$RC" "A->B: oxide imports the C-origin pool"
    run_cmd env OFS_ROOT="$ROOT" "$BIN/opool" attach "$PA" "$A" "$B"
    assert_rc 0 "$RC" "A->B: oxide attach (single→mirror, RESILVER window opens)"
    run_cmd env OFS_ROOT="$ROOT" "$BIN/opool" wait "$PA"
    assert_rc 0 "$RC" "A->B: oxide wait (the RESILVER settles)"
    run_cmd env OFS_ROOT="$ROOT" "$BIN/opool" status "$PA"
    assert_rc 0 "$RC" "A->B: oxide status after settle"
    assert_contains "A->B: the pool is now a mirror" "mirror" "$OUT"
    assert_contains "A->B: original leg still in the config tree" "$A" "$OUT"
    assert_contains "A->B: attached leg in the config tree" "$B" "$OUT"
    # Informational (A→B read path — the C re-import verify below is the gate).
    if OUT2="$(env OFS_ROOT="$ROOT" "$BIN/ofs" fs read "$PA/data" f.bin 2>"$WORK/err.txt")" && [ -n "$OUT2" ]; then
        local MD5_OX
        MD5_OX="$(printf '%s' "$OUT2" | md5sum | cut -d' ' -f1)"
        if [ "$MD5_OX" = "$MD5_REF" ]; then
            ok "A->B: oxide reads the C file back (md5 intact)"
        else
            printf '  WARN  A->B oxide readback md5 mismatch (the C-side verify below is the gate)\n'
        fi
    else
        printf '  WARN  A->B oxide readback unavailable (%s) — the C-side verify below is the gate\n' "$(head -1 "$WORK/err.txt")"
    fi

    # ── C side: re-import + the A->B gate ──
    run_cmd "${S[@]}" zpool import -d "$DD" -o "altroot=$ALTROOT" "$PA"
    if [ "$RC" -ne 0 ]; then
        printf '  (C import without -F: %s — retrying with -F)\n' "$(head -1 "${ERR:-}")"
        run_cmd "${S[@]}" zpool import -d "$DD" -o "altroot=$ALTROOT" -F "$PA"
    fi
    assert_rc 0 "$RC" "A->B: C re-imports after the oxide attach"
    run_cmd "${S[@]}" zpool status -v "$PA"
    assert_rc 0 "$RC" "A->B: C status -v after re-import"
    assert_contains "A->B: the C pool is now a mirror" "mirror-0" "$OUT"
    assert_contains "A->B: original leg in the C config tree" "$(basename "$A")" "$OUT"
    assert_contains "A->B: attached leg in the C config tree" "$(basename "$B")" "$OUT"
    local MD5_C
    MD5_C="$("${S[@]}" md5sum "$MP/f.bin" 2>/dev/null | cut -d' ' -f1)"
    assert_eq "A->B: C file md5 intact after the oxide attach" "$MD5_REF" "$MD5_C"
    ok "A->B: attach on a C-origin pool is C-visible (mirror + data intact)"
}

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
    if [ -n "${SUDO_CMD:-}" ] || command -v zpool >/dev/null 2>&1; then
        a2b_attach
    else
        printf '  SKIP  interop A->B half: needs the C backend (zpool unavailable), 17_PLAN_K7.md §2.11\n'
    fi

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
    assert_rc 0 "$RC" "opool attach $POOL_P (single→mirror, RESILVER window opens)"
    # The attach returns with the RESILVER in progress (the `replacing` node,
    # K7-2/K7-6) — settle it the C way (`zpool wait` → `opool wait`): drive
    # `sync()` until the scan quiesces, then the settle bookkeeping runs.
    run_cmd "$BIN/opool" wait "$POOL_P"
    assert_rc 0 "$RC" "opool wait (the attach RESILVER settles)"
    run_cmd "$BIN/opool" status "$POOL_P"
    assert_rc 0 "$RC" "status after attach + settle"
    N_MIRRORS="$(printf '%s\n' "$OUT" | grep -cE '^[[:space:]]+mirror-[0-9]+[[:space:]]+ONLINE')"
    [ "$N_MIRRORS" = 1 ] || fail "topology: expected exactly 1 top-level mirror, got [$N_MIRRORS]"
    ok "topology: single became a mirror"
    assert_contains "original leg $DEV_A still present" "$DEV_A" "$OUT"
    assert_contains "attached leg $DEV_B in the config tree" "$DEV_B" "$OUT"
    assert_eq "data md5 intact after attach" \
        "$MD5_0" "$(pool_file_md5 "$POOL_P" "$DS" "$FILE")"

    # ── interop A→B half ──
    if [ -n "${SUDO_CMD:-}" ] || command -v zpool >/dev/null 2>&1; then
        a2b_attach
    else
        printf '  SKIP  interop A->B half: needs the C backend (zpool unavailable), 17_PLAN_K7.md §2.11\n'
    fi

else
    fail "P09: unknown BACKEND $BACKEND"
fi
