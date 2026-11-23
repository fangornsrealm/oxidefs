#!/usr/bin/env bash
# X03 cross — raw send → receive, CROSS-backend (W5.4, 16.01 §2.4).
# `--raw` (data-only, the raw feature set) in both directions:
#
#   oxide→zfs: `ofs send --raw` on the imported C-shape pool → C `zfs
#               receive` into a fresh C pool → C mounts + reads the files
#               back.
#   zfs→oxide: C `zfs send --raw` → `ofs receive --target` into the
#               imported C-shape pool → oxide reads the files back.
#
# The replicate half (the C compound stream) is the X05 row — it stays
# SKIP (K6-13). HAZARD discipline per xcross_lib.sh.
. "$(dirname "${BASH_SOURCE[0]}")/xcross_lib.sh"

XA=x3a;    XAR=x3ar
DDA="$WORK/x3a-devs";   DDA_ROOT="$WORK/x3a-oxroot"
XAA="$DDA/x3a-src.img";  XAB="$WORK/x3a-recv.img"
XB=x3b;    XBT=x3b/x3dst
DDB="$WORK/x3b-devs";   DDB_ROOT="$WORK/x3b-oxroot"
XBB="$DDB/x3b-src.img"

R1="$WORK/x3-ox-cz-raw.stream"
R2="$WORK/x3-cz-ox-raw.stream"

xc_pre_clean "$XA" "$XAR" "$XB"
rm -rf "$DDA" "$DDB" "$XAB" "$R1" "$R2" 2>/dev/null || true
rm -rf "$DDA_ROOT" "$DDB_ROOT" 2>/dev/null || true
mkdir -p "$DDA" "$DDB"

[ -f "$WORK/ref4k.bin" ] || head -c 4096 /dev/urandom > "$WORK/ref4k.bin"
[ -f "$WORK/ref2k.bin" ] || head -c 2048 /dev/urandom > "$WORK/ref2k.bin"
[ -f "$WORK/sparse-ref-6k.bin" ] || { head -c 4096 /dev/zero; cat "$WORK/ref2k.bin"; } > "$WORK/sparse-ref-6k.bin"
MD5_A="$(xc_md5 "$WORK/ref4k.bin")"
MD5_S="$(xc_md5 "$WORK/sparse-ref-6k.bin")"

# ═══ Direction A — oxide→zfs ════════════════════════════════════════════
printf 'X03 cross [oxide->zfs]\n'
truncate -s 64M "$XAA"
xc_c zpool create -o altroot="$ALTROOT" "$XA" "$XAA"; xc_cok "C: create $XA (single top)"
xc_c zfs create -o compression=off "$XA/src";  xc_cok "C: create $XA/src"
xc_c cp "$WORK/ref4k.bin" "$ALTROOT/$XA/src/a.bin"; xc_cok "C: write a.bin (4 KiB)"
xc_c dd if="$WORK/sparse-ref-6k.bin" of="$ALTROOT/$XA/src/sparse.bin" bs=512 status=none; xc_cok "C: write sparse.bin (4 KiB hole + 2 KiB)"
xc_c zpool sync "$XA";      xc_cok "C: sync $XA"
xc_c zfs unmount "$XA/src"; xc_cok "C: unmount $XA/src"
xc_c zpool export "$XA";    xc_cok "C: export $XA"
xc_dmesg_guard "C create/sync/export $XA"

xc_ox "$DDA_ROOT" opool import "$XA" -d "$DDA"; xc_oxok "oxide: import $XA (C-shape)"
xc_ox "$DDA_ROOT" ofs send "$XA/src" --raw -o "$R1"; xc_oxok "oxide: send --raw $XA/src -o raw stream"
[ -s "$R1" ] || fail "oxide raw send produced an empty stream"

truncate -s 64M "$XAB"
xc_c zpool create -o altroot="$ALTROOT" "$XAR" "$XAB"; xc_cok "C: create the receive pool $XAR"
xc_c zfs receive "$XAR/src" < "$R1"; xc_cok "C: receive the raw stream into $XAR/src"
xc_dmesg_guard "C raw receive (the oxide→zfs stream)"
xc_cmount "$XAR/src"
assert_eq "oxide->zfs: raw a.bin parity"   "$MD5_A" "$(xc_md5 "$ALTROOT/$XAR/src/a.bin")"
assert_eq "oxide->zfs: raw sparse parity"  "$MD5_S" "$(xc_md5 "$ALTROOT/$XAR/src/sparse.bin")"
ok "oxide->zfs: the raw stream round-trips byte-exact"

# Direction A teardown (success path only).
xc_c zfs destroy -r "$XAR/src"; xc_cok "C teardown: destroy -r $XAR/src"
xc_c zpool destroy "$XAR";      xc_cok "C teardown: destroy $XAR"
xc_dmesg_guard "C teardown (A)"
xc_ox "$DDA_ROOT" opool unregister "$XA" 2>/dev/null || true
rm -rf "$DDA_ROOT" "$DDA" "$XAB" "$R1" 2>/dev/null || true

# ═══ Direction B — zfs→oxide ════════════════════════════════════════════
printf 'X03 cross [zfs->oxide]\n'
truncate -s 64M "$XBB"
xc_c zpool create -o altroot="$ALTROOT" "$XB" "$XBB"; xc_cok "C: create $XB (single top)"
xc_c zfs create -o compression=off "$XB/src";  xc_cok "C: create $XB/src"
xc_c cp "$WORK/ref4k.bin" "$ALTROOT/$XB/src/a.bin"; xc_cok "C: write a.bin (4 KiB)"
xc_c dd if="$WORK/sparse-ref-6k.bin" of="$ALTROOT/$XB/src/sparse.bin" bs=512 status=none; xc_cok "C: write sparse.bin (4 KiB hole + 2 KiB)"
xc_c zpool sync "$XB";      xc_cok "C: sync $XB"
xc_c zfs unmount "$XB/src"; xc_cok "C: unmount $XB/src"
xc_csend "$R2" zfs send --raw "$XB/src"
RC=$?; ERR="$(cat "$WORK/xc-err.txt" 2>/dev/null)"
if [ "$RC" -ne 0 ]; then fail "C: send --raw $XB/src: rc=$RC (stderr: ${ERR:-})"; fi
[ -s "$R2" ] || fail "C raw send produced an empty stream"
ok "C: raw stream on disk ($R2)"
xc_c zpool export "$XB";    xc_cok "C: export $XB"
xc_dmesg_guard "C create/sync/send/export $XB"

xc_ox "$DDB_ROOT" opool import "$XB" -d "$DDB"; xc_oxok "oxide: import $XB (C-shape)"
xc_ox "$DDB_ROOT" ofs receive --target "$XBT" -i "$R2"; xc_oxok "oxide: receive the raw stream into $XBT"
for name in a.bin sparse.bin; do
    if ! env OFS_ROOT="$DDB_ROOT" "$BIN/ofs" fs read "$XBT" "$name" > "$WORK/x3-ox-$name" 2> "$WORK/xc-err.txt"; then
        fail "oxide: fs read $XBT/$name: $(head -1 "$WORK/xc-err.txt" 2>/dev/null)"
    fi
done
assert_eq "zfs->oxide: raw a.bin parity"   "$MD5_A" "$(xc_md5 "$WORK/x3-ox-a.bin")"
assert_eq "zfs->oxide: raw sparse parity"  "$MD5_S" "$(xc_md5 "$WORK/x3-ox-sparse.bin")"
ok "zfs->oxide: the raw stream round-trips byte-exact"

# Direction B teardown (success path only).
xc_ox "$DDB_ROOT" opool unregister "$XB" 2>/dev/null || true
rm -rf "$DDB_ROOT" "$DDB" "$R2" 2>/dev/null || true

ok "X03 cross: both directions green"
