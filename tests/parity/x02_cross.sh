#!/usr/bin/env bash
# X02 cross — incremental send → receive, CROSS-backend (W5.4, 16.01 §2.4).
#
# STATUS (16.01 §7): direction A (oxide→zfs) is GREEN — the send-side
# gate fix (block-outer/slot-inner, C `traverse_visitbp` rule) landed and
# C receives base + delta byte-exact. Direction B (zfs→oxide) is a KNOWN
# RED: the delta-receive replay onto the head corrupts the already-present
# parent znode (receive-side, separate from the send gate — see 16.01 §7
# "X02-B"). The leg still runs and fails honestly at `fs read x2b/src
# a.bin`; that honest FAIL is the recorded result until the replay fix
# lands. The script exits non-zero at that point (teardown on success
# only, per the HAZARD discipline).
#
# The base is a SNAPSHOT full stream (not `--replicate` — oxide's replicate
# SEND is unimplemented, K6-13, and the X05 row stays SKIP): the receiver
# creates the target at the snapshot's state, then the `-i` delta applies
# the s1→head change on top. The state asserts (a.bin AND b.bin) catch the
# non-matching-GUID silent no-op (rc 0, 0 bytes received) — the same rule
# as the same-backend X02.
#
#   oxide→zfs: `ofs send x2a/src@s1` (base) + `ofs send --from x2a/src@s1`
#               (delta) → C `zfs receive` (base, then delta) → C mounts +
#               reads a.bin/b.bin back.
#   zfs→oxide: C `zfs send x2b/src@s1` (base) + `zfs send -i` (delta) →
#               `ofs receive --target x2b/x2dst` (base) + `ofs receive
#               --target x2b/src` (delta onto the head — its imported @s1
#               is the anchor the engine's guid gate accepts, the same
#               fixture as the same-backend oxide branch).
#
# HAZARD discipline per xcross_lib.sh (one pass, no retry loops — the
# same-backend X02's fresh-pool retry is a C-vs-C environment guard and does
# not apply to these cross legs).
. "$(dirname "${BASH_SOURCE[0]}")/xcross_lib.sh"

XA=x2a;    XAR=x2ar
DDA="$WORK/x2a-devs";   DDA_ROOT="$WORK/x2a-oxroot"
XAA="$DDA/x2a-src.img";  XAB="$WORK/x2a-recv.img"
XB=x2b;    XBT2=x2b/x2dst
DDB="$WORK/x2b-devs";   DDB_ROOT="$WORK/x2b-oxroot"
XBB="$DDB/x2b-src.img"

B1="$WORK/x2-ox-base.stream"; D1="$WORK/x2-ox-delta.stream"
B2="$WORK/x2-cz-base.stream"; D2="$WORK/x2-cz-delta.stream"

xc_pre_clean "$XA" "$XAR" "$XB"
rm -rf "$DDA" "$DDB" "$XAB" "$B1" "$D1" "$B2" "$D2" 2>/dev/null || true
rm -rf "$DDA_ROOT" "$DDB_ROOT" 2>/dev/null || true
mkdir -p "$DDA" "$DDB"

[ -f "$WORK/ref4k.bin" ] || head -c 4096 /dev/urandom > "$WORK/ref4k.bin"
[ -f "$WORK/ref2k.bin" ] || head -c 2048 /dev/urandom > "$WORK/ref2k.bin"
MD5_A="$(xc_md5 "$WORK/ref4k.bin")"
MD5_B="$(xc_md5 "$WORK/ref2k.bin")"

# ═══ Direction A — oxide→zfs ════════════════════════════════════════════
printf 'X02 cross [oxide->zfs]\n'
truncate -s 64M "$XAA"
xc_c zpool create -o altroot="$ALTROOT" "$XA" "$XAA"; xc_cok "C: create $XA (single top)"
xc_c zfs create -o compression=off "$XA/src";  xc_cok "C: create $XA/src"
xc_c cp "$WORK/ref4k.bin" "$ALTROOT/$XA/src/a.bin";  xc_cok "C: write a.bin (4 KiB) — the base"
xc_c zfs snapshot "$XA/src@s1";                xc_cok "C: snapshot $XA/src@s1"
xc_c cp "$WORK/ref2k.bin" "$ALTROOT/$XA/src/b.bin"; xc_cok "C: write b.bin (2 KiB) — the s1→head delta"
xc_c zpool sync "$XA";      xc_cok "C: sync $XA"
xc_c zfs unmount "$XA/src"; xc_cok "C: unmount $XA/src"
xc_c zpool export "$XA";    xc_cok "C: export $XA"
xc_dmesg_guard "C create/snapshot/export $XA"

# oxide: the snapshot base stream + the `-i` delta stream.
xc_ox "$DDA_ROOT" opool import "$XA" -d "$DDA"; xc_oxok "oxide: import $XA (C-shape)"
xc_ox "$DDA_ROOT" ofs send "$XA/src@s1" -o "$B1"; xc_oxok "oxide: send $XA/src@s1 -o base stream"
[ -s "$B1" ] || fail "oxide base send produced an empty stream"
xc_ox "$DDA_ROOT" ofs send "$XA/src" --from "$XA/src@s1" -o "$D1"; xc_oxok "oxide: send --from $XA/src@s1 -o delta stream"
[ -s "$D1" ] || fail "oxide delta send produced an empty stream"

# C: base receive (creates the target at s1's state) + delta receive.
truncate -s 64M "$XAB"
xc_c zpool create -o altroot="$ALTROOT" "$XAR" "$XAB"; xc_cok "C: create the receive pool $XAR"
xc_c zfs receive "$XAR/src" < "$B1"; xc_cok "C: receive the base stream into $XAR/src"
xc_dmesg_guard "C base receive"
xc_c zfs receive "$XAR/src" < "$D1"; xc_cok "C: receive the delta stream onto $XAR/src"
xc_dmesg_guard "C delta receive"
xc_cmount "$XAR/src"
assert_eq "oxide->zfs: a.bin parity (the base survived)" "$MD5_A" "$(xc_md5 "$ALTROOT/$XAR/src/a.bin")"
assert_eq "oxide->zfs: b.bin parity (the delta applied)" "$MD5_B" "$(xc_md5 "$ALTROOT/$XAR/src/b.bin")"
ok "oxide->zfs: base + delta round-trip byte-exact"

# Direction A teardown (success path only).
xc_c zfs destroy -r "$XAR/src"; xc_cok "C teardown: destroy -r $XAR/src"
xc_c zpool destroy "$XAR";      xc_cok "C teardown: destroy $XAR"
xc_dmesg_guard "C teardown (A)"
xc_ox "$DDA_ROOT" opool unregister "$XA" 2>/dev/null || true
rm -rf "$DDA_ROOT" "$DDA" "$XAB" "$B1" "$D1" 2>/dev/null || true

# ═══ Direction B — zfs→oxide ════════════════════════════════════════════
printf 'X02 cross [zfs->oxide]\n'
truncate -s 64M "$XBB"
xc_c zpool create -o altroot="$ALTROOT" "$XB" "$XBB"; xc_cok "C: create $XB (single top)"
xc_c zfs create -o compression=off "$XB/src";  xc_cok "C: create $XB/src"
xc_c cp "$WORK/ref4k.bin" "$ALTROOT/$XB/src/a.bin";  xc_cok "C: write a.bin (4 KiB) — the base"
xc_c zfs snapshot "$XB/src@s1";                xc_cok "C: snapshot $XB/src@s1"
xc_c cp "$WORK/ref2k.bin" "$ALTROOT/$XB/src/b.bin"; xc_cok "C: write b.bin (2 KiB) — the s1→head delta"
xc_c zpool sync "$XB";      xc_cok "C: sync $XB"
xc_c zfs unmount "$XB/src"; xc_cok "C: unmount $XB/src"
xc_csend "$B2" zfs send "$XB/src@s1"
RC=$?; ERR="$(cat "$WORK/xc-err.txt" 2>/dev/null)"
if [ "$RC" -ne 0 ]; then fail "C: send $XB/src@s1 (base): rc=$RC (stderr: ${ERR:-})"; fi
[ -s "$B2" ] || fail "C base send produced an empty stream"
xc_csend "$D2" zfs send -i "$XB/src@s1" "$XB/src"
RC=$?; ERR="$(cat "$WORK/xc-err.txt" 2>/dev/null)"
if [ "$RC" -ne 0 ]; then fail "C: send -i $XB/src@s1 $XB/src (delta): rc=$RC (stderr: ${ERR:-})"; fi
[ -s "$D2" ] || fail "C delta send produced an empty stream"
ok "C: base + delta streams on disk"
xc_c zpool export "$XB";    xc_cok "C: export $XB"
xc_dmesg_guard "C create/snapshot/send/export $XB"

# oxide: base receive into a fresh in-pool target; the delta onto the head
# (its imported @s1 is the anchor the engine's guid gate accepts).
xc_ox "$DDB_ROOT" opool import "$XB" -d "$DDB"; xc_oxok "oxide: import $XB (C-shape)"
xc_ox "$DDB_ROOT" ofs receive --target "$XBT2" -i "$B2"; xc_oxok "oxide: receive the base into $XBT2"
xc_ox "$DDB_ROOT" ofs receive --target "$XB/src" -i "$D2"; xc_oxok "oxide: receive the delta onto $XB/src (the @s1 anchor)"
if ! env OFS_ROOT="$DDB_ROOT" "$BIN/ofs" fs read "$XBT2" a.bin > "$WORK/x2-ox-a.bin" 2> "$WORK/xc-err.txt"; then
    fail "oxide: fs read $XBT2/a.bin: $(head -1 "$WORK/xc-err.txt" 2>/dev/null)"
fi
if ! env OFS_ROOT="$DDB_ROOT" "$BIN/ofs" fs read "$XB/src" a.bin > "$WORK/x2-ox-src-a.bin" 2> "$WORK/xc-err.txt"; then
    fail "oxide: fs read $XB/src/a.bin: $(head -1 "$WORK/xc-err.txt" 2>/dev/null)"
fi
if ! env OFS_ROOT="$DDB_ROOT" "$BIN/ofs" fs read "$XB/src" b.bin > "$WORK/x2-ox-src-b.bin" 2> "$WORK/xc-err.txt"; then
    fail "oxide: fs read $XB/src/b.bin: $(head -1 "$WORK/xc-err.txt" 2>/dev/null)"
fi
assert_eq "zfs->oxide: base target a.bin parity"   "$MD5_A" "$(xc_md5 "$WORK/x2-ox-a.bin")"
assert_eq "zfs->oxide: head a.bin parity (base survived)" "$MD5_A" "$(xc_md5 "$WORK/x2-ox-src-a.bin")"
assert_eq "zfs->oxide: head b.bin parity (delta applied)" "$MD5_B" "$(xc_md5 "$WORK/x2-ox-src-b.bin")"
ok "zfs->oxide: base + delta round-trip byte-exact"

# Direction B teardown (success path only).
xc_ox "$DDB_ROOT" opool unregister "$XB" 2>/dev/null || true
rm -rf "$DDB_ROOT" "$DDB" "$B2" "$D2" 2>/dev/null || true

ok "X02 cross: both directions green"
