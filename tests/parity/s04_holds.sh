#!/usr/bin/env bash
# S04 — `zfs holds [-rHp] <snap>` listing (K5 §8 D14): the holds on a
# snapshot, recursively, scripted (`-H`, tab-separated, no header), parsable
# (`-p`, raw epoch seconds). C `zfs_do_holds` (zfs_main.c:6910) →
# `zfs_get_holds`; the row printer is `print_holds` (zfs_main.c:6863):
# columns NAME, TAG, TIMESTAMP, left-justified to the max name / tag width,
# two spaces between columns; the non-parsable timestamp is
# `strftime("%a %b %e %H:%M %Y", localtime_r(&t))` (locale-aware).
#
# Probed byte-exact on OpenZFS 2.4.4:
#   - recursive rows are head-first, then descendants in name order (matches
#     the engine's `descendants_of`);
#   - `-H` elides the header and separates columns by tabs; `-p` shows the
#     epoch seconds;
#   - a default (non-scripted) empty/error collection prints the zero-width
#     header `NAME  TAG  TIMESTAMP` on stdout and `no datasets available` on
#     stderr (a `-H`/scripted one prints an EMPTY stdout);
#   - error cases are rc 1, EXCEPT the recursive "head exists but no node
#     carries the snapshot" case (C `zfs_for_each` over a present head
#     succeeds) → rc 0;
#   - a multi-tag snapshot's holds come out in hash-table (nvlist) order,
#     which cannot be byte-reproduced — so this test uses single-tag
#     snapshots (one hold per snapshot), which are deterministic.
#
# The hold TIMESTAMP is the wall-clock moment of the `hold`, so it differs
# between the two backends: parsable cases normalize the epoch column, and the
# formatted (non-parsable) timestamp is checked by locale-tolerant SHAPE
# (the abbreviated weekday/month length varies by locale — de_DE `Do Okt` vs
# C `Thu Oct`), never by exact value.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/hh"
CHILD="$POOL/hh/b"
HEAD_TAG="a"   # head snapshot's single hold (width 1)
CHILD_TAG="bb" # child snapshot's single hold (width 2)
HSNAP="$DS@s1"
CSNAP="$CHILD@s1"

# Column widths (C `print_holds`): the max name length and max tag length over
# the rows. Non-recursive lists only the head; recursive lists head + child
# (the child name `…/b` is the longest).
NR_NW=${#HSNAP}
R_NW=${#HSNAP}; [ "${#CSNAP}" -gt "$R_NW" ] && R_NW=${#CSNAP}
NR_TW=${#HEAD_TAG}
R_TW=${#HEAD_TAG}; [ "${#CHILD_TAG}" -gt "$R_TW" ] && R_TW=${#CHILD_TAG}

# Locale-tolerant shape of `strftime("%a %b %e %H:%M %Y")`:
#   <day-abbrev> <month-abbrev> <sp> <dd> <HH>:<MM> <yyyy>
# `%e` is space-padded (a single-digit day → a leading space); the weekday and
# month abbreviations are locale-length (de_DE: 2 letters, C: 3).
TS_SHAPE_RE='^[A-Za-z]+ [A-Za-z]+ ( [0-9]|[0-9]{2}) [0-9]{2}:[0-9]{2} [0-9]{4}$'

assert_ts_shape() { # desc value
    if printf '%s' "$2" | grep -Eq "$TS_SHAPE_RE"; then
        ok "$1 (timestamp shape)"
    else
        fail "$1: [$2] does not match the holds timestamp shape"
    fi
}

assert_prefix() { # desc prefix haystack
    case "$3" in
        "$2"*) ok "$1" ;;
        *) fail "$1: [$3] does not start with [$2]" ;;
    esac
}

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    zfs() { run_cmd "${SUDO[@]}" zfs "$@"; }
    printf 'S04 [zfs]\n'
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    zfs() { run_cmd "$OFS" "$@"; }
    printf 'S04 [oxide]\n'
else
    fail "S04: unknown BACKEND $BACKEND"
fi

# fixture: a 2-deep tree (head + child), each snapshot carrying ONE hold tag
# (single-tag per snapshot → deterministic within-snapshot order)
zfs create "$DS"
assert_rc 0 "$RC" "create $DS"
assert_eq "create is silent" "" "$OUT"
zfs create "$CHILD"
assert_rc 0 "$RC" "create $CHILD"
zfs snapshot "$HSNAP"
assert_rc 0 "$RC" "snapshot $HSNAP"
zfs snapshot "$CSNAP"
assert_rc 0 "$RC" "snapshot $CSNAP"
zfs hold "$HEAD_TAG" "$HSNAP"
assert_rc 0 "$RC" "hold $HEAD_TAG on head"
assert_eq "hold is silent" "" "$OUT"
zfs hold "$CHILD_TAG" "$CSNAP"
assert_rc 0 "$RC" "hold $CHILD_TAG on child"
assert_eq "hold is silent" "" "$OUT"

# 1. recursive parsable (-rHp): name + tag + epoch, head-first then child,
#    tab-separated, no header. The epoch column is normalized (it is the
#    per-backend wall-clock hold moment, so it legitimately differs).
zfs holds -rHp "$HSNAP"
assert_rc 0 "$RC" "holds -rHp"
assert_eq "holds -rHp stderr is empty" "" "$ERR"
NORM_OUT="$(printf '%s\n' "$OUT" | awk -F'\t' '{print $1"\t"$2"\t<EP>"}')"
EXPECTED_1="$HSNAP"$'\t'"$HEAD_TAG"$'\t'"<EP>"$'\n'"$CSNAP"$'\t'"$CHILD_TAG"$'\t'"<EP>"
assert_eq "recursive parsable name/tag/node-order (C parity)" "$EXPECTED_1" "$NORM_OUT"

# 2. non-recursive parsable (-Hp): the single named snapshot only.
zfs holds -Hp "$HSNAP"
assert_rc 0 "$RC" "holds -Hp"
assert_eq "holds -Hp stderr is empty" "" "$ERR"
NORM_OUT="$(printf '%s\n' "$OUT" | awk -F'\t' '{print $1"\t"$2"\t<EP>"}')"
EXPECTED_2="$HSNAP"$'\t'"$HEAD_TAG"$'\t'"<EP>"
assert_eq "non-recursive parsable name/tag (C parity)" "$EXPECTED_2" "$NORM_OUT"

# 3. non-scripted, non-parsable, non-recursive: the header is left-justified
#    to (name width = the head snap name, tag width = the head tag); the row's
#    name/tag prefix is byte-exact, the timestamp checked by shape.
zfs holds "$HSNAP"
assert_rc 0 "$RC" "holds (default, non-recursive)"
assert_eq "holds stderr is empty" "" "$ERR"
mapfile -t LINES < <(printf '%s\n' "$OUT")
[ "${#LINES[@]}" -eq 2 ] && ok "non-recursive line count" || fail "non-recursive line count: got ${#LINES[@]}, want 2"
HDR_3="$(printf '%-*s  %-*s  TIMESTAMP' "$NR_NW" NAME "$NR_TW" TAG)"
assert_eq "non-recursive header width (C print_holds)" "$HDR_3" "${LINES[0]}"
PRE_3="$(printf '%-*s  %-*s  ' "$NR_NW" "$HSNAP" "$NR_TW" "$HEAD_TAG")"
assert_prefix "non-recursive row name+tag prefix" "$PRE_3" "${LINES[1]}"
assert_ts_shape "non-recursive row timestamp" "${LINES[1]#"$PRE_3"}"

# 4. recursive non-scripted: header width from the longest name (the child)
#    and longest tag (the child's `bb`); both rows, head-first.
zfs holds -r "$HSNAP"
assert_rc 0 "$RC" "holds -r (default, recursive)"
assert_eq "holds -r stderr is empty" "" "$ERR"
mapfile -t LINES < <(printf '%s\n' "$OUT")
[ "${#LINES[@]}" -eq 3 ] && ok "recursive line count" || fail "recursive line count: got ${#LINES[@]}, want 3"
HDR_4="$(printf '%-*s  %-*s  TIMESTAMP' "$R_NW" NAME "$R_TW" TAG)"
assert_eq "recursive header width (C print_holds)" "$HDR_4" "${LINES[0]}"
PRE_4A="$(printf '%-*s  %-*s  ' "$R_NW" "$HSNAP" "$R_TW" "$HEAD_TAG")"
PRE_4B="$(printf '%-*s  %-*s  ' "$R_NW" "$CSNAP" "$R_TW" "$CHILD_TAG")"
assert_prefix "recursive head-row name+tag prefix" "$PRE_4A" "${LINES[1]}"
assert_ts_shape "recursive head-row timestamp" "${LINES[1]#"$PRE_4A"}"
assert_prefix "recursive child-row name+tag prefix" "$PRE_4B" "${LINES[2]}"
assert_ts_shape "recursive child-row timestamp" "${LINES[2]#"$PRE_4B"}"

# 5. scripted (-H): no header, tab-separated; the timestamp column is the
#    locale-formatted string (checked by shape — its abbreviation length is
#    locale-dependent).
zfs holds -rH "$HSNAP"
assert_rc 0 "$RC" "holds -rH"
assert_eq "holds -rH stderr is empty" "" "$ERR"
mapfile -t LINES < <(printf '%s\n' "$OUT")
[ "${#LINES[@]}" -eq 2 ] && ok "scripted line count" || fail "scripted line count: got ${#LINES[@]}, want 2"
IFS=$'\t' read -r n1 t1 ts1 <<< "${LINES[0]}"
IFS=$'\t' read -r n2 t2 ts2 <<< "${LINES[1]}"
assert_eq "scripted head name" "$HSNAP" "$n1"
assert_eq "scripted head tag" "$HEAD_TAG" "$t1"
assert_eq "scripted child name" "$CSNAP" "$n2"
assert_eq "scripted child tag" "$CHILD_TAG" "$t2"
assert_ts_shape "scripted head timestamp" "$ts1"
assert_ts_shape "scripted child timestamp" "$ts2"

# 6. non-snapshot argument: `'<x>' is not a snapshot` (stderr), the zero-width
#    header on stdout, `no datasets available`, rc 1.
zfs holds "$DS"
assert_rc 1 "$RC" "non-snapshot refused"
assert_eq "non-snapshot stdout (zero-width header)" "NAME  TAG  TIMESTAMP" "$OUT"
assert_eq "non-snapshot stderr (C parity)" \
    "'$DS' is not a snapshot"$'\n'"no datasets available" "$ERR"

# 7. non-recursive, head missing: `cannot open '<head>@<snap>'`, rc 1.
zfs holds "$POOL/ghost@s1"
assert_rc 1 "$RC" "non-recursive head-missing refused"
assert_eq "non-recursive head-missing stdout" "NAME  TAG  TIMESTAMP" "$OUT"
assert_eq "non-recursive head-missing stderr (C parity)" \
    "cannot open '$POOL/ghost@s1': dataset does not exist"$'\n'"no datasets available" "$ERR"

# 8. recursive, head missing: the truncated head (no `@snap`), rc 1.
zfs holds -r "$POOL/ghost@s1"
assert_rc 1 "$RC" "recursive head-missing refused"
assert_eq "recursive head-missing stdout" "NAME  TAG  TIMESTAMP" "$OUT"
assert_eq "recursive head-missing stderr (truncated head, C parity)" \
    "cannot open '$POOL/ghost': dataset does not exist"$'\n'"no datasets available" "$ERR"

# 9. non-recursive, head exists but the snapshot does not, rc 1.
zfs holds "$DS@nope"
assert_rc 1 "$RC" "non-recursive snap-missing refused"
assert_eq "non-recursive snap-missing stdout" "NAME  TAG  TIMESTAMP" "$OUT"
assert_eq "non-recursive snap-missing stderr (C parity)" \
    "cannot open '$DS@nope': dataset does not exist"$'\n'"no datasets available" "$ERR"

# 10. recursive, head exists but NO node carries the snapshot: C
#     `zfs_for_each` over a present head SUCCEEDS → rc 0 (the discriminator vs.
#     cases 7–9), the zero-width header + `no datasets available`.
zfs holds -r "$DS@nope"
assert_rc 0 "$RC" "recursive snap-missing (rc 0)"
assert_eq "recursive snap-missing stdout (zero-width header)" "NAME  TAG  TIMESTAMP" "$OUT"
assert_eq "recursive snap-missing stderr" "no datasets available" "$ERR"

# teardown (release the holds so destroy is not blocked, then the tree)
zfs release "$HEAD_TAG" "$HSNAP"
assert_rc 0 "$RC" "release $HEAD_TAG"
zfs release "$CHILD_TAG" "$CSNAP"
assert_rc 0 "$RC" "release $CHILD_TAG"
zfs destroy -r "$DS"
assert_rc 0 "$RC" "destroy -r $DS"
assert_eq "destroy -r is silent" "" "$OUT"
