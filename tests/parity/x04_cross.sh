#!/usr/bin/env bash
# X04 cross — resume (send -t / receive -s), CROSS-backend (W5.4, 16.01
# §2.4). The C resume protocol in both directions (the same-backend x04
# legs pin the same wording):
#
#   full send → truncate half → `receive -s` is refused (rc 1) but saves
#   the partial state + the resume token (the 4-line pinned hint on stderr)
#   → `send -t TOKEN` (no dataset arg — the token identifies the source)
#   resumes → plain `receive` completes → md5 parity → the token property
#   clears (`-`).
#
# The cross twist is that the token is saved by one backend's receiver and
# consumed by the OTHER backend's sender (direction A: C saves it, oxide
# resumes the send; direction B: oxide saves it, C resumes the send) — the
# wire contract of the `1-<hex>` token (K6-7/K6-8) is what makes both work.
# HAZARD discipline per xcross_lib.sh (one pass, no retry loops).
. "$(dirname "${BASH_SOURCE[0]}")/xcross_lib.sh"

XA=x4a;    XAR=x4ar
DDA="$WORK/x4a-devs";   DDA_ROOT="$WORK/x4a-oxroot"
XAA="$DDA/x4a-src.img";  XAB="$WORK/x4a-recv.img"
XB=x4b;    XBT=x4b/x4res
DDB="$WORK/x4b-devs";   DDB_ROOT="$WORK/x4b-oxroot"
XBB="$DDB/x4b-src.img"

F1="$WORK/x4-ox-full.stream";  P1="$WORK/x4-ox-partial.stream";  RS1="$WORK/x4-ox-resume.stream"
F2="$WORK/x4-cz-full.stream";  P2="$WORK/x4-cz-partial.stream";  RS2="$WORK/x4-cz-resume.stream"

xc_pre_clean "$XA" "$XAR" "$XB"
rm -rf "$DDA" "$DDB" "$XAB" "$F1" "$P1" "$RS1" "$F2" "$P2" "$RS2" 2>/dev/null || true
rm -rf "$DDA_ROOT" "$DDB_ROOT" 2>/dev/null || true
mkdir -p "$DDA" "$DDB"

[ -f "$WORK/x4-8m.bin" ] || head -c 8M /dev/urandom > "$WORK/x4-8m.bin"
MD5_F="$(xc_md5 "$WORK/x4-8m.bin")"

# xc_hint <errfile> — the 4-line resume hint (pinned on both backends).
xc_hint() {
    case "$(cat "$1" 2>/dev/null)" in
        *"cannot receive new filesystem stream: checksum mismatch or incomplete stream"*) ;;
        *) fail "partial: missing the incomplete-stream text ($(head -1 "$1" 2>/dev/null))" ;;
    esac
    case "$(cat "$1" 2>/dev/null)" in *"Partially received snapshot is saved"*) ;;
        *) fail "partial: missing the saved-snapshot text" ;;
    esac
    case "$(cat "$1" 2>/dev/null)" in *"A resuming stream can be generated on the sending system by running"*) ;;
        *) fail "partial: missing the resume-hint text" ;;
    esac
    case "$(cat "$1" 2>/dev/null)" in *"zfs send -t 1-"*) ;;
        *) fail "partial: missing the resume-command text" ;;
    esac
    ok "partial: the 4-line resume hint (C-parity wording)"
}

# ═══ Direction A — oxide→zfs ════════════════════════════════════════════
printf 'X04 cross [oxide->zfs]\n'
truncate -s 64M "$XAA"
xc_c zpool create -o altroot="$ALTROOT" "$XA" "$XAA"; xc_cok "C: create $XA (single top)"
xc_c zfs create -o compression=off "$XA/src";  xc_cok "C: create $XA/src"
xc_c cp "$WORK/x4-8m.bin" "$ALTROOT/$XA/src/f.bin"; xc_cok "C: write f.bin (8 MiB)"
xc_c zpool sync "$XA";      xc_cok "C: sync $XA"
xc_c zfs unmount "$XA/src"; xc_cok "C: unmount $XA/src"
xc_c zpool export "$XA";    xc_cok "C: export $XA"
xc_dmesg_guard "C create/sync/export $XA"

xc_ox "$DDA_ROOT" opool import "$XA" -d "$DDA"; xc_oxok "oxide: import $XA (C-shape)"
xc_ox "$DDA_ROOT" ofs send "$XA/src" -o "$F1";  xc_oxok "oxide: send $XA/src -o full stream"
[ -s "$F1" ] || fail "oxide send produced an empty stream"
N=$(( $(wc -c < "$F1") / 2 ))
head -c "$N" "$F1" > "$P1"
ok "oxide: truncated the full stream to half"

# C: the resumable partial receive — refused (rc 1), the partial state +
# the token are saved.
truncate -s 64M "$XAB"
xc_c zpool create -o altroot="$ALTROOT" "$XAR" "$XAB"; xc_cok "C: create the receive pool $XAR"
xc_c zfs receive -s "$XAR/src" < "$P1"
[ "$RC" -eq 1 ] || fail "C: partial receive (-s) expected rc=1, got rc=$RC"
xc_hint "$WORK/xc-err.txt"
xc_dmesg_guard "C partial receive (-s)"
xc_c zfs get -H -o value receive_resume_token "$XAR/src"; xc_cok "C: read the receive_resume_token property"
TOKEN="$OUT"
[ -n "$TOKEN" ] && [ "$TOKEN" != "-" ] || fail "no resume token saved (got: '$TOKEN')"
ok "C: the resume token (saved by C's receiver) = $TOKEN"

# oxide: resume the send with C's token (the pool is derived from the
# token's source name — the token was minted on the same dataset).
xc_ox "$DDA_ROOT" ofs send -t "$TOKEN" -o "$RS1"; xc_oxok "oxide: resume send -t <C's token> -o resume stream"
[ -s "$RS1" ] || fail "oxide resume send produced an empty stream"

# C: the resume stream completes the partial target.
xc_c zfs receive "$XAR/src" < "$RS1"; xc_cok "C: receive the resume stream (plain, no -F)"
xc_dmesg_guard "C resume receive (complete)"
xc_cmount "$XAR/src"
assert_eq "oxide->zfs: f.bin parity after resume" "$MD5_F" "$(xc_md5 "$ALTROOT/$XAR/src/f.bin")"
xc_c zfs get -H -o value receive_resume_token "$XAR/src"; xc_cok "C: re-read the receive_resume_token property"
assert_eq "oxide->zfs: the token clears after a successful resume" "-" "$OUT"
ok "oxide->zfs: the resume protocol round-trips (C's token drives oxide's resume send)"

# Direction A teardown (success path only).
xc_c zfs destroy -r "$XAR/src"; xc_cok "C teardown: destroy -r $XAR/src"
xc_c zpool destroy "$XAR";      xc_cok "C teardown: destroy $XAR"
xc_dmesg_guard "C teardown (A)"
xc_ox "$DDA_ROOT" opool unregister "$XA" 2>/dev/null || true
rm -rf "$DDA_ROOT" "$DDA" "$XAB" "$F1" "$P1" "$RS1" 2>/dev/null || true

# ═══ Direction B — zfs→oxide ════════════════════════════════════════════
printf 'X04 cross [zfs->oxide]\n'
truncate -s 64M "$XBB"
xc_c zpool create -o altroot="$ALTROOT" "$XB" "$XBB"; xc_cok "C: create $XB (single top)"
xc_c zfs create -o compression=off "$XB/src";  xc_cok "C: create $XB/src"
xc_c cp "$WORK/x4-8m.bin" "$ALTROOT/$XB/src/f.bin"; xc_cok "C: write f.bin (8 MiB)"
xc_c zpool sync "$XB";      xc_cok "C: sync $XB"
xc_c zfs unmount "$XB/src"; xc_cok "C: unmount $XB/src"
xc_csend "$F2" zfs send "$XB/src"
RC=$?; ERR="$(cat "$WORK/xc-err.txt" 2>/dev/null)"
if [ "$RC" -ne 0 ]; then fail "C: send $XB/src: rc=$RC (stderr: ${ERR:-})"; fi
[ -s "$F2" ] || fail "C send produced an empty stream"
N=$(( $(wc -c < "$F2") / 2 ))
head -c "$N" "$F2" > "$P2"
ok "C: full stream truncated to half"
xc_c zpool export "$XB";    xc_cok "C: export $XB"
xc_dmesg_guard "C create/sync/send/export $XB"

# oxide: the resumable partial receive — refused (rc 1), the partial state
# + the token are saved.
xc_ox "$DDB_ROOT" opool import "$XB" -d "$DDB"; xc_oxok "oxide: import $XB (C-shape)"
xc_ox "$DDB_ROOT" ofs receive --target "$XBT" -s -i "$P2"
[ "$RC" -eq 1 ] || fail "oxide: partial receive (-s) expected rc=1, got rc=$RC"
xc_hint "$WORK/xc-err.txt"
xc_ox "$DDB_ROOT" ofs get -H -o value receive_resume_token "$XBT"; xc_oxok "oxide: read the receive_resume_token property"
TOKEN="$OUT"
[ -n "$TOKEN" ] && [ "$TOKEN" != "-" ] || fail "no resume token saved (got: '$TOKEN')"
ok "oxide: the resume token (saved by oxide's receiver) = $TOKEN"

# C: re-import the source pool and resume the send with oxide's token.
# (import auto-mounts $XB/src — C refuses `zfs send` on a mounted
# dataset ("dataset is busy"), so unmount first, as before the export.)
xc_c zpool import -d "$DDB" -o altroot="$ALTROOT" "$XB"; xc_cok "C: re-import $XB (for the resume send)"
xc_dmesg_guard "C re-import $XB"
xc_c zfs unmount "$XB/src"; xc_cok "C: unmount $XB/src (for the resume send)"
xc_csend "$RS2" zfs send -t "$TOKEN"
RC=$?; ERR="$(cat "$WORK/xc-err.txt" 2>/dev/null)"
if [ "$RC" -ne 0 ]; then fail "C: resume send -t <oxide's token>: rc=$RC (stderr: ${ERR:-})"; fi
[ -s "$RS2" ] || fail "C resume send produced an empty stream"
ok "C: resume stream on disk (minted from oxide's token)"
xc_c zpool export "$XB";    xc_cok "C: export $XB again"
xc_dmesg_guard "C resume send / export $XB"

# oxide: the resume stream completes the partial target.
xc_ox "$DDB_ROOT" ofs receive --target "$XBT" -i "$RS2"; xc_oxok "oxide: receive the resume stream (plain, no -f)"
if ! env OFS_ROOT="$DDB_ROOT" "$BIN/ofs" fs read "$XBT" f.bin > "$WORK/x4-ox-resume.bin" 2> "$WORK/xc-err.txt"; then
    fail "oxide: fs read $XBT/f.bin: $(head -1 "$WORK/xc-err.txt" 2>/dev/null)"
fi
assert_eq "zfs->oxide: f.bin parity after resume" "$MD5_F" "$(xc_md5 "$WORK/x4-ox-resume.bin")"
xc_ox "$DDB_ROOT" ofs get -H -o value receive_resume_token "$XBT"; xc_oxok "oxide: re-read the receive_resume_token property"
assert_eq "zfs->oxide: the token clears after a successful resume" "-" "$OUT"
ok "zfs->oxide: the resume protocol round-trips (oxide's token drives C's resume send)"

# Direction B teardown (success path only).
xc_ox "$DDB_ROOT" opool unregister "$XB" 2>/dev/null || true
rm -rf "$DDB_ROOT" "$DDB" "$F2" "$P2" "$RS2" 2>/dev/null || true

ok "X04 cross: both directions green"
