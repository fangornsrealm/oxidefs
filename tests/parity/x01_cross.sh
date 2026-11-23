#!/usr/bin/env bash
# X01 cross — full send → receive, CROSS-backend (W5.4, 16.01 §2.4).
#
#   oxide→zfs: `ofs send` on a C-shape (imported) pool → C `zfs receive`
#               into a fresh C pool → C mounts + reads the files back
#               (the W5.1 send surface, the "C-shape source" half).
#   zfs→oxide: C `zfs send` → `ofs receive --target` into the imported
#               C-shape pool → oxide reads the files back (the W5.2 receive
#               surface).
#
# Both halves are C-shape on the oxide side (the spine #3 surface — a
# standalone-source cross leg stays layout-gated by design). The payload
# set is X01's (4 KiB + 4 MiB + the sparse 6 KiB file); received-state
# asserts (file md5s), never stream-byte equality. HAZARD discipline per
# xcross_lib.sh: single-top throwaway pools, timeout-bounded C ops,
# dmesg-guarded, one pass, teardown on success only.
. "$(dirname "${BASH_SOURCE[0]}")/xcross_lib.sh"

# Direction A (oxide→zfs): source pool $XA (C-created, oxide-imported),
# C receive target pool $XAR (fresh C pool).
XA=x1a;    XAR=x1ar
DDA="$WORK/x1a-devs";   DDA_ROOT="$WORK/x1a-oxroot"
XAA="$DDA/x1a-src.img";  XAB="$WORK/x1a-recv.img"
# Direction B (zfs→oxide): source pool $XB (C-created), oxide target $XB/x1recv.
XB=x1b;    XBT=x1b/x1recv
DDB="$WORK/x1b-devs";   DDB_ROOT="$WORK/x1b-oxroot"
XBB="$DDB/x1b-src.img"

S1="$WORK/x1-ox-cz.stream"   # oxide send  → C receive
S2="$WORK/x1-cz-ox.stream"   # C send      → oxide receive

xc_pre_clean "$XA" "$XAR" "$XB"
rm -rf "$DDA" "$DDB" "$XAB" "$S1" "$S2" 2>/dev/null || true
rm -rf "$DDA_ROOT" "$DDB_ROOT" 2>/dev/null || true
mkdir -p "$DDA" "$DDB"

# The payload set (shared references; generated once in the workdir).
[ -f "$WORK/ref4k.bin" ]   || head -c 4096 /dev/urandom > "$WORK/ref4k.bin"
[ -f "$WORK/x1-4m.bin" ]   || head -c 4M /dev/urandom > "$WORK/x1-4m.bin"
[ -f "$WORK/sparse-ref-6k.bin" ] || { head -c 4096 /dev/zero; cat "$WORK/ref2k.bin" 2>/dev/null || head -c 2048 /dev/urandom; } > "$WORK/sparse-ref-6k.bin"
MD5_A="$(xc_md5 "$WORK/ref4k.bin")"
MD5_D="$(xc_md5 "$WORK/x1-4m.bin")"
MD5_S="$(xc_md5 "$WORK/sparse-ref-6k.bin")"

# ═══ Direction A — oxide→zfs (W5.1 send surface) ════════════════════════
printf 'X01 cross [oxide->zfs]\n'
# C builds the C-shape source pool (single top) + the payload set.
truncate -s 64M "$XAA"
xc_c zpool create -o altroot="$ALTROOT" "$XA" "$XAA"; xc_cok "C: create $XA (single top)"
xc_c zfs create -o compression=off "$XA/src";  xc_cok "C: create $XA/src"
xc_c cp "$WORK/ref4k.bin" "$ALTROOT/$XA/src/a.bin";      xc_cok "C: write a.bin (4 KiB)"
xc_c cp "$WORK/x1-4m.bin" "$ALTROOT/$XA/src/d.bin";      xc_cok "C: write d.bin (4 MiB)"
xc_c dd if="$WORK/sparse-ref-6k.bin" of="$ALTROOT/$XA/src/sparse.bin" bs=512 status=none; xc_cok "C: write sparse.bin (4 KiB hole + 2 KiB)"
xc_c zpool sync "$XA";      xc_cok "C: sync $XA"
xc_c zfs unmount "$XA/src"; xc_cok "C: unmount $XA/src"
xc_c zpool export "$XA";    xc_cok "C: export $XA"
xc_dmesg_guard "C create/sync/export $XA"

# oxide imports the C-shape pool and sends the full stream.
xc_ox "$DDA_ROOT" opool import "$XA" -d "$DDA"; xc_oxok "oxide: import $XA (C-shape)"
xc_ox "$DDA_ROOT" ofs send "$XA/src" -o "$S1";  xc_oxok "oxide: send $XA/src -o stream"
[ -s "$S1" ] || fail "oxide send produced an empty stream"
ok "oxide: full stream on disk ($S1)"

# C receives into a fresh pool, mounts, and reads the state back.
truncate -s 64M "$XAB"
xc_c zpool create -o altroot="$ALTROOT" "$XAR" "$XAB"; xc_cok "C: create the receive pool $XAR"
xc_c zfs receive "$XAR/src" < "$S1"; xc_cok "C: receive the oxide stream into $XAR/src"
xc_dmesg_guard "C receive (the oxide→zfs stream)"
xc_c zfs list -o name,type,mountpoint "$XAR/src"; xc_cok "C: list $XAR/src"
xc_cmount "$XAR/src"
assert_eq "oxide->zfs: a.bin parity"   "$MD5_A" "$(xc_md5 "$ALTROOT/$XAR/src/a.bin")"
assert_eq "oxide->zfs: d.bin parity"   "$MD5_D" "$(xc_md5 "$ALTROOT/$XAR/src/d.bin")"
assert_eq "oxide->zfs: sparse parity"  "$MD5_S" "$(xc_md5 "$ALTROOT/$XAR/src/sparse.bin")"
ok "oxide->zfs: the full stream round-trips byte-exact"

# Direction A teardown (success path only — a fail above leaves $S1 + cells).
xc_c zfs destroy -r "$XAR/src"; xc_cok "C teardown: destroy -r $XAR/src"
xc_c zpool destroy "$XAR";      xc_cok "C teardown: destroy $XAR"
xc_dmesg_guard "C teardown (A)"
xc_ox "$DDA_ROOT" opool unregister "$XA" 2>/dev/null || true
rm -rf "$DDA_ROOT" "$DDA" "$XAB" "$S1" 2>/dev/null || true

# ═══ Direction B — zfs→oxide (W5.2 receive surface) ═════════════════════
printf 'X01 cross [zfs->oxide]\n'
# C builds the source pool + payload set, sends, and exports.
truncate -s 64M "$XBB"
xc_c zpool create -o altroot="$ALTROOT" "$XB" "$XBB"; xc_cok "C: create $XB (single top)"
xc_c zfs create -o compression=off "$XB/src";  xc_cok "C: create $XB/src"
xc_c cp "$WORK/ref4k.bin" "$ALTROOT/$XB/src/a.bin";      xc_cok "C: write a.bin (4 KiB)"
xc_c cp "$WORK/x1-4m.bin" "$ALTROOT/$XB/src/d.bin";      xc_cok "C: write d.bin (4 MiB)"
xc_c dd if="$WORK/sparse-ref-6k.bin" of="$ALTROOT/$XB/src/sparse.bin" bs=512 status=none; xc_cok "C: write sparse.bin (4 KiB hole + 2 KiB)"
xc_c zpool sync "$XB";      xc_cok "C: sync $XB"
xc_c zfs unmount "$XB/src"; xc_cok "C: unmount $XB/src"
xc_csend "$S2" zfs send "$XB/src"
RC=$?; ERR="$(cat "$WORK/xc-err.txt" 2>/dev/null)"
if [ "$RC" -ne 0 ]; then fail "C: send $XB/src: expected rc=0, got rc=$RC (stderr: ${ERR:-})"; fi
[ -s "$S2" ] || fail "C send produced an empty stream"
ok "C: full stream on disk ($S2)"
xc_c zpool export "$XB";    xc_cok "C: export $XB"
xc_dmesg_guard "C create/sync/send/export $XB"

# oxide imports the pool and receives the C stream into a fresh in-pool
# target, then reads the state back. (Binary read-backs go STRAIGHT to a
# file — `$(...)` command substitution drops NUL bytes and would corrupt a
# 4 MiB random payload's md5.)
xc_ox "$DDB_ROOT" opool import "$XB" -d "$DDB"; xc_oxok "oxide: import $XB (C-shape)"
xc_ox "$DDB_ROOT" ofs receive --target "$XBT" -i "$S2"; xc_oxok "oxide: receive the C stream into $XBT"
for name in a.bin d.bin sparse.bin; do
    if ! env OFS_ROOT="$DDB_ROOT" "$BIN/ofs" fs read "$XBT" "$name" > "$WORK/x1-ox-$name" 2> "$WORK/xc-err.txt"; then
        fail "oxide: fs read $XBT/$name: $(head -1 "$WORK/xc-err.txt" 2>/dev/null)"
    fi
done
assert_eq "zfs->oxide: a.bin parity"   "$MD5_A" "$(xc_md5 "$WORK/x1-ox-a.bin")"
assert_eq "zfs->oxide: d.bin parity"   "$MD5_D" "$(xc_md5 "$WORK/x1-ox-d.bin")"
assert_eq "zfs->oxide: sparse parity"  "$MD5_S" "$(xc_md5 "$WORK/x1-ox-sparse.bin")"
ok "zfs->oxide: the full stream round-trips byte-exact"

# Direction B teardown (success path only).
xc_ox "$DDB_ROOT" opool unregister "$XB" 2>/dev/null || true
rm -rf "$DDB_ROOT" "$DDB" "$S2" 2>/dev/null || true

ok "X01 cross: both directions green"
