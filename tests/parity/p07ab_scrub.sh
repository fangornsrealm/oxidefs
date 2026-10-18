#!/usr/bin/env bash
# P07A — A→B scrub repair interop (62_PLAN_K7.md §2.11; 95 P1.47 scrub half):
# C (OpenZFS) creates a 2-leg mirror pool on file vdevs with a 4 MiB data
# file (compression=off — the data is stored verbatim, so the block can be
# located by its bytes), exports it; OxideFS imports the C-origin pool,
# corrupts ONE confirmed file-data block on leg A, and `opool scrub -w`
# repairs it from leg B (the block is byte-identical to leg B's good copy
# in the durable backing file); C re-imports the pool and the file md5 is
# intact — the scrub repair-writes on a C-origin pool are C-visible.
#
# This is the A→B half of the P07 gate; the B→A half (corruption→repair on
# an OxideFS-created pool) is `p07_scrub.sh`. The K9-G3 blocker that gated
# this half is landed (42_PLAN_K9.md §3.7; 62 §3 K7-D3 ✅) — the scrub
# repair-write is a raw vdev write (it never touches the A→B DMU write
# path), so the leg depends only on the A→B import + read + label surface.
#
# The block is located by its bytes (the first 4 KiB of the random ref,
# hex-encoded, one O(n) pass over the [4,64] MiB data region — a metadata
# block can never match random ref data; no alignment assumption, C places
# 4 KiB blocks at 512B-aligned offsets like the engine does).
#
# Self-skip (exit 99): the C mount is unavailable (the file cannot be
# written/verified on the C side) — the documented k4 condition.
set -u
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

[ -n "${SUDO_CMD:-}" ] || command -v zpool >/dev/null 2>&1 \
    || skip "P07A: A->B scrub interop needs the C backend (zpool not found)"
S=( $SUDO_CMD )

PA="p07ab"
DEVDIR="$WORK/p07ab-devs"
DEV_A="$DEVDIR/p07ab_a.img"
DEV_B="$DEVDIR/p07ab-devs_b.img"
OFS="$BIN/ofs"
OPOOL="$BIN/opool"
# Dedicated scratch engine root + vdev dir (the `-d` discovery must see only
# this pool's legs; the harness $OFS_ROOT is shared by the other rows).
export OFS_ROOT="$WORK/p07ab-root"
mkdir -p "$DEVDIR" "$OFS_ROOT"
ALT="$ALTROOT"
MP="$ALT/$PA/data"

cleanup_p07a() {
    "${S[@]}" zpool destroy -f "$PA" 2>/dev/null || true
    "$OPOOL" unregister "$PA" 2>/dev/null || true
    rm -rf "$OFS_ROOT" "$DEVDIR" "$WORK/p07ab_ref.bin" "$WORK/p07ab_leg.hex" 2>/dev/null || true
}
trap cleanup_p07a EXIT

printf 'P07A [A->B scrub repair interop]\n'

# ── C side: mirror pool + verbatim 4 MiB data file ──────────────────────
truncate -s 64M "$DEV_A"; truncate -s 64M "$DEV_B"
run_cmd "${S[@]}" zpool create -o "altroot=$ALT" "$PA" mirror "$DEV_A" "$DEV_B"
assert_rc 0 "$RC" "C: create mirror pool $PA"
run_cmd "${S[@]}" zfs create -o compression=off "$PA/data"
assert_rc 0 "$RC" "C: create $PA/data (compression=off — verbatim data)"
mkdir -p "$MP"

head -c 4M /dev/urandom > "$WORK/p07ab_ref.bin"
MD5_REF="$(md5of "$WORK/p07ab_ref.bin")"
run_cmd "${S[@]}" cp "$WORK/p07ab_ref.bin" "$MP/file.bin"
assert_rc 0 "$RC" "C: write 4 MiB file"
run_cmd "${S[@]}" zpool sync "$PA"
assert_rc 0 "$RC" "C: zpool sync (flush to disk)"

# The C mount must stay usable below (re-import verify); unmount so the
# import is not blocked by an open mountpoint.
run_cmd "${S[@]}" zfs unmount "$PA/data"
assert_rc 0 "$RC" "C: unmount $PA/data"
run_cmd "${S[@]}" zpool export "$PA"
assert_rc 0 "$RC" "C: export $PA"

# ── Oxide side: import the C-origin pool ────────────────────────────────
run_cmd "$OPOOL" import "$PA" -d "$DEVDIR"
assert_rc 0 "$RC" "oxide: import the C-origin pool $PA"
run_cmd "$OPOOL" status "$PA"
assert_rc 0 "$RC" "oxide: status $PA"
assert_contains "mirror topology" "mirror" "$OUT"
assert_contains "leg A" "$(basename "$DEV_A")" "$OUT"
assert_contains "leg B" "$(basename "$DEV_B")" "$OUT"
run_cmd "$OFS" list
assert_contains "C dataset visible" "$PA/data" "$OUT"

# ── locate + corrupt ONE file-data block on leg A ───────────────────────
# The verbatim first 4 KiB of the random ref sits at one leg offset in the
# [4,64] MiB data region (past the 4 MiB label). Hex-encode both sides and
# find it with one binary-safe fixed-string pass (a metadata block can never
# match random ref data).
REFHEX="$(od -An -tx1 -v -N 4096 "$WORK/p07ab_ref.bin" | tr -d ' \t\n')"
[ -n "$REFHEX" ] || fail "could not hex-encode the ref file start"
dd if="$DEV_A" bs=1M skip=4 count=60 2>/dev/null | od -An -tx1 -v | tr -d ' \t\n' > "$WORK/p07ab_leg.hex"
POS="$(grep -boF -- "$REFHEX" "$WORK/p07ab_leg.hex" 2>/dev/null | head -n1 | cut -d: -f1)"
[ -n "$POS" ] || fail "no file-data block (ref start) found on leg A in [4,64] MiB"
OFF=$(( 4 * 1048576 + POS / 2 ))
ok "located a file-data block at offset $OFF (0x$(printf '%x' "$OFF")) on leg $(basename "$DEV_A")"

GOOD_BLK="$(dd if="$DEV_B" bs=1 skip="$OFF" count=4096 2>/dev/null | md5sum | cut -d' ' -f1)"
[ -n "$GOOD_BLK" ] || fail "could not read the good copy at offset $OFF on leg B"

dd if=/dev/urandom of="$DEV_A" bs=1 seek="$OFF" count=4096 conv=notrunc status=none
sync 2>/dev/null || true
BAD_BLK="$(dd if="$DEV_A" bs=1 skip="$OFF" count=4096 2>/dev/null | md5sum | cut -d' ' -f1)"
[ "$BAD_BLK" != "$GOOD_BLK" ] || fail "corruption on leg A not observable at offset $OFF"
ok "corrupted the data block at offset $OFF on leg $(basename "$DEV_A")"

# ── scrub must repair the corrupt C-origin leg from the good copy ───────
run_cmd "$OPOOL" scrub "$PA" -w
assert_rc 0 "$RC" "oxide: scrub -w (repair on the C-origin pool)"

# The repair is durable in the backing file: leg A's block is
# byte-identical to leg B's good copy again (the C `vdev_mirror_io_start`
# repair — the physical bytes copied over the bad leg).
REPAIRED_BLK="$(dd if="$DEV_A" bs=1 skip="$OFF" count=4096 2>/dev/null | md5sum | cut -d' ' -f1)"
assert_eq "leg A data block repaired to match leg B" "$GOOD_BLK" "$REPAIRED_BLK"

# The pool is still online with both legs (an unrepaired corruption would
# fault the pool).
run_cmd "$OPOOL" status "$PA"
assert_rc 0 "$RC" "status after repair scrub"
assert_contains "mirror topology intact" "mirror" "$OUT"

# Informational (A→B read path — a separate K9 surface, not the scrub
# gate): the file reads back through the engine's C-translation.
if OUT2="$("$OFS" fs read "$PA/data" file.bin 2>"$WORK/err.txt")" && [ -n "$OUT2" ]; then
    MD5_OX="$(printf '%s' "$OUT2" | md5sum | cut -d' ' -f1)"
    if [ "$MD5_OX" = "$MD5_REF" ]; then
        ok "oxide reads the C file back (md5 intact)"
    else
        printf '  WARN  oxide readback md5 mismatch (A->B read path; the C-side verify below is the gate)\n'
    fi
else
    printf '  WARN  oxide readback unavailable (%s) — the C-side verify below is the gate\n' "$(head -1 "$WORK/err.txt")"
fi

# ── C side: re-import + the core A->B assertion ─────────────────────────
# The scrub's repair-writes (and the import/scrub syncs) must be
# C-visible: C re-imports the pool oxide just opened and the file md5 is
# intact. A pool oxide left ACTIVE (its import re-opened it) needs -F —
# the data assertion is what the gate is about.
run_cmd "${S[@]}" zpool import -d "$DEVDIR" -o "altroot=$ALT" "$PA"
if [ "$RC" -ne 0 ]; then
    printf '  (C import without -F: %s — retrying with -F)\n' "$(head -1 "${ERR:-}")"
    run_cmd "${S[@]}" zpool import -d "$DEVDIR" -o "altroot=$ALT" -F "$PA"
fi
assert_rc 0 "$RC" "C: re-import $PA after the oxide scrub"

MD5_C="$("${S[@]}" md5sum "$MP/file.bin" 2>/dev/null | cut -d' ' -f1)"
assert_eq "C: file md5 intact after the A->B scrub repair" "$MD5_REF" "$MD5_C"

run_cmd "${S[@]}" zfs unmount "$PA/data"
[ "$RC" -eq 0 ] || true
run_cmd "${S[@]}" zpool destroy "$PA"
assert_rc 0 "$RC" "C: destroy $PA"
