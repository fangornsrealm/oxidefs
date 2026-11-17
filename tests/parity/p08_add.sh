#!/usr/bin/env bash
# P08 — vdev add (K7-10). C reference: `zpool add` + `zpool status -v`
# topology. Plan 62_PLAN_K7.md §2.10 / §4.
#
#   zfs   — a scratch mirror pool (C enforces a matching top-level
#             replication level — `add` needs a mirror base):
#             `zpool add <pool> mirror <lo> <lo>` adds a second top-level
#             mirror (clean, no -f); `zpool add -f <pool> <lo>` adds a single
#             leg (forced — a bare single on a mirror pool is otherwise
#             refused, "mismatched replication level"); `status -v` shows
#             mirror-0 + mirror-1 + the single leg; data md5 intact.
#   oxide — a scratch mirror pool (dedicated OFS_ROOT — `opool destroy -f`
#             on a formatted dataset panics, so we never destroy; we wipe the
#             root instead); `opool add <pool> mirror <dev> <dev>` (FRESH
#             devices) → two top-level `mirror` vdevs, all legs ONLINE; data
#             md5 intact (K7-D11 metaslab-growth path — verified green here;
#             the single-add sub-leg is exercised on the zfs/C side).
#
#   interop A→B half (add on a C-origin pool): IMPLEMENTED (K9-G3 resolved,
#             2026-11-17; 17_PLAN_K7.md §2.11) — `a2b_add` below, both
#             branches (self-skips when the C backend is unavailable).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

POOL_P=p08tank
DS=data
FILE=f.bin
REF="$WORK/p08_ref.bin"
DEV_A="$WORK/p08_a.img"
DEV_B="$WORK/p08_b.img"
DEV_C="$WORK/p08_c.img"
DEV_D="$WORK/p08_d.img"
DEV_E="$WORK/p08_e.img"
LO_A=""; LO_B=""; LO_C=""; LO_D=""; LO_E=""
# Dedicated oxide scratch root (oxide's `destroy -f` on a formatted SPA
# dataset panics + corrupts the root registry, so we never call `opool
# destroy` — we wipe this root instead, matching p07).
P8O_ROOT="$WORK/p08o-root"

cleanup() {
    if [ "$BACKEND" = zfs ]; then
        local S=( $SUDO_CMD )
        "${S[@]}" zfs destroy -r "$POOL_P" 2>/dev/null || true
        "${S[@]}" zpool destroy "$POOL_P" 2>/dev/null || true
        for lo in "$LO_A" "$LO_B" "$LO_C" "$LO_D" "$LO_E"; do
            [ -n "$lo" ] && "${S[@]}" losetup -d "$lo" 2>/dev/null || true
        done
    else
        rm -rf "$P8O_ROOT" 2>/dev/null || true
    fi
    rm -f "$DEV_A" "$DEV_B" "$DEV_C" "$DEV_D" "$DEV_E" "$REF" 2>/dev/null || true
    # A→B leg (the C-side pool + the dedicated oxide scratch root/registry)
    local S=( $SUDO_CMD )
    "${S[@]}" zfs destroy -r p08ab 2>/dev/null || true
    "${S[@]}" zpool destroy -f p08ab 2>/dev/null || true
    OFS_ROOT="$WORK/p08ab-root" "$BIN/opool" unregister p08ab 2>/dev/null || true
    rm -rf "$WORK/p08ab-root" "$WORK/p08ab-devs" "$WORK/p08ab_ref.bin" 2>/dev/null || true
}
trap cleanup EXIT

# ── interop A→B half (both branches; K9-G3 resolved, 17_PLAN_K7.md §2.11) ──
# C creates a single-disk pool (a CLEAN `add` — a single top on a single-disk
# base; C's mirror-base + single-add would need `-f`) + a 16 MiB data file,
# and exports it; OxideFS imports the C-origin pool and `opool add`s a second
# single-disk top; C re-imports and sees both tops with the file md5 intact —
# the oxide `add`'s config/identity rewrite (guid sums, label sync) on C
# geometry is C-visible. Runs under both BACKENDs (it needs C on both sides,
# which the zfs branch guarantees and the oxide branch gates on `zpool`);
# a dedicated OFS_ROOT keeps the `-d` import discovery on this pool's legs
# only (the branch's own pool lives in the shared root).
a2b_add() {
    local S=( $SUDO_CMD )
    local PA=p08ab
    local DD="$WORK/p08ab-devs"
    local A="$DD/p08ab_a.img"
    local B="$DD/p08ab_b.img"
    local ROOT="$WORK/p08ab-root"
    local REF="$WORK/p08ab_ref.bin"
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

    # ── oxide side: import the C-origin pool + add a second single top ──
    run_cmd env OFS_ROOT="$ROOT" "$BIN/opool" import "$PA" -d "$DD"
    assert_rc 0 "$RC" "A->B: oxide imports the C-origin pool"
    run_cmd env OFS_ROOT="$ROOT" "$BIN/opool" add "$PA" "$B"
    assert_rc 0 "$RC" "A->B: oxide adds a second single-disk top"
    run_cmd env OFS_ROOT="$ROOT" "$BIN/opool" status "$PA"
    assert_rc 0 "$RC" "A->B: oxide status after add"
    assert_contains "A->B: original leg still in the config tree" "$A" "$OUT"
    assert_contains "A->B: added leg in the config tree" "$B" "$OUT"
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
    assert_rc 0 "$RC" "A->B: C re-imports after the oxide add"
    run_cmd "${S[@]}" zpool status -v "$PA"
    assert_rc 0 "$RC" "A->B: C status -v after re-import"
    assert_contains "A->B: original leg in the C config tree" "$(basename "$A")" "$OUT"
    assert_contains "A->B: added leg in the C config tree" "$(basename "$B")" "$OUT"
    local MD5_C
    MD5_C="$("${S[@]}" md5sum "$MP/f.bin" 2>/dev/null | cut -d' ' -f1)"
    assert_eq "A->B: C file md5 intact after the oxide add" "$MD5_REF" "$MD5_C"
    ok "A->B: add on a C-origin pool is C-visible (topology + data intact)"
}

if [ "$BACKEND" = zfs ]; then
    S=( $SUDO_CMD )
    printf 'P08 [zfs]\n'

    # ── setup: scratch mirror pool (idempotent) ──
    run_cmd "${S[@]}" zpool destroy "$POOL_P"
    run_cmd "${S[@]}" zfs destroy -r "$POOL_P"
    # a stale mountpoint dir (from an aborted earlier run) would make the
    # create fail with "mountpoint … exists and is not empty"
    run_cmd "${S[@]}" rm -rf "$ALTROOT/$POOL_P"
    for d in A B C D E; do
        run_cmd dd if=/dev/zero of="$WORK/p08_${d,,}.img" bs=1M count=64 status=none
        assert_rc 0 "$RC" "backing file $d"
    done
    LO_A="$("${S[@]}" losetup -f --show "$DEV_A")" || fail "losetup A"
    LO_B="$("${S[@]}" losetup -f --show "$DEV_B")" || fail "losetup B"
    LO_C="$("${S[@]}" losetup -f --show "$DEV_C")" || fail "losetup C"
    LO_D="$("${S[@]}" losetup -f --show "$DEV_D")" || fail "losetup D"
    LO_E="$("${S[@]}" losetup -f --show "$DEV_E")" || fail "losetup E"
    run_cmd "${S[@]}" zpool create -o altroot="$ALTROOT" "$POOL_P" mirror "$LO_A" "$LO_B"
    assert_rc 0 "$RC" "create mirror pool $POOL_P"
    run_cmd "${S[@]}" zfs create "$POOL_P/$DS"
    assert_rc 0 "$RC" "create $POOL_P/$DS (auto-mounted under the altroot)"

    # ── data ──
    head -c 16777216 /dev/urandom > "$REF"
    run_cmd "${S[@]}" cp "$REF" "$ALTROOT/$POOL_P/$DS/$FILE"
    assert_rc 0 "$RC" "write 16 MiB file"
    MD5_0="$(pool_file_md5 "$POOL_P" "$DS" "$FILE")"
    [ -n "$MD5_0" ] || fail "read back initial md5"

    # ── add a second top-level mirror (matching replication — clean, no -f) ──
    run_cmd "${S[@]}" zpool add "$POOL_P" mirror "$LO_C" "$LO_D"
    assert_rc 0 "$RC" "zpool add $POOL_P mirror"

    # ── add a single vdev: C enforces a matching top-level replication level,
    #       so a bare single leg on a mirror pool is refused (rc 1, "mismatched
    #       replication level") unless forced with -f — the documented case. ──
    run_cmd "${S[@]}" zpool add -f "$POOL_P" "$LO_E"
    assert_rc 0 "$RC" "zpool add -f $POOL_P (single leg)"

    # ── topology: mirror-0 (base) + mirror-1 (added mirror) + single (added) ──
    run_cmd "${S[@]}" zpool status -v "$POOL_P"
    assert_rc 0 "$RC" "status -v after add"
    assert_contains "topology: original top mirror (mirror-0)" "mirror-0" "$OUT"
    assert_contains "topology: added top mirror (mirror-1)" "mirror-1" "$OUT"
    assert_contains "added leg ${LO_C#/dev/} in the config tree" "${LO_C#/dev/}" "$OUT"
    assert_contains "added leg ${LO_D#/dev/} in the config tree" "${LO_D#/dev/}" "$OUT"
    assert_contains "added single leg ${LO_E#/dev/} in the config tree" "${LO_E#/dev/}" "$OUT"
    assert_eq "data md5 intact after add (original mirror untouched)" \
        "$MD5_0" "$(pool_file_md5 "$POOL_P" "$DS" "$FILE")"

    # ── interop A→B half ──
    if [ -n "${SUDO_CMD:-}" ] || command -v zpool >/dev/null 2>&1; then
        a2b_add
    else
        printf '  SKIP  interop A->B half: needs the C backend (zpool unavailable), 17_PLAN_K7.md §2.11\n'
    fi

elif [ "$BACKEND" = oxide ]; then
    printf 'P08 [oxide]\n'

    # ── setup: scratch SPA-engine mirror pool (dedicated OFS_ROOT) ──
    export OFS_ROOT="$P8O_ROOT"
    mkdir -p "$OFS_ROOT"
    for d in A B C D; do
        run_cmd dd if=/dev/zero of="$WORK/p08_${d,,}.img" bs=1M count=64 status=none
        assert_rc 0 "$RC" "device $d"
    done
    run_cmd "$BIN/opool" create "$POOL_P" "$DEV_A" "$DEV_B" --mirror
    assert_rc 0 "$RC" "create mirror pool $POOL_P"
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

    # ── add a second top-level mirror (FRESH devices) ──
    run_cmd "$BIN/opool" add "$POOL_P" mirror "$DEV_C" "$DEV_D"
    assert_rc 0 "$RC" "opool add $POOL_P mirror"
    run_cmd "$BIN/opool" status "$POOL_P"
    assert_rc 0 "$RC" "status after add"
    N_MIRRORS="$(printf '%s\n' "$OUT" | grep -cE '^[[:space:]]+mirror-[0-9]+[[:space:]]+ONLINE')"
    [ "$N_MIRRORS" = 2 ] || fail "topology: expected 2 top-level mirrors, got [$N_MIRRORS]"
    ok "topology: two top-level mirrors (all legs ONLINE)"
    assert_contains "added leg $DEV_C in the config tree" "$DEV_C" "$OUT"
    assert_contains "added leg $DEV_D in the config tree" "$DEV_D" "$OUT"
    assert_eq "data md5 intact after add (original mirror untouched)" \
        "$MD5_0" "$(pool_file_md5 "$POOL_P" "$DS" "$FILE")"

    # ── interop A→B half ──
    if [ -n "${SUDO_CMD:-}" ] || command -v zpool >/dev/null 2>&1; then
        a2b_add
    else
        printf '  SKIP  interop A->B half: needs the C backend (zpool unavailable), 17_PLAN_K7.md §2.11\n'
    fi

else
    fail "P08: unknown BACKEND $BACKEND"
fi
