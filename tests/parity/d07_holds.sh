#!/usr/bin/env bash
# D07 — holds list (K4 D07): the gate's literal invocations that S04 (the
# full `zfs holds` matrix, K5 §8 D14) leaves open:
#   1. the gate's `hold <tag> <snap>` — rc 0, silent — and the listing
#      shows the tag (parsable, epoch-normalized);
#   2. the gate's recursive form on a *dataset* (`holds -r <ds>` — no `@`):
#      C `zfs_do_holds`'s `strchr` check precedes any open, so the
#      non-snapshot argument is refused → rc 1, `'<ds>' is not a snapshot`
#      + `no datasets available` (stderr), the zero-width header on stdout
#      (scripted: empty stdout);
#   3. the gate's `release <tag> <snap>` — rc 0, silent — and the release
#      CLEARS: the snapshot then exists with zero holds, so `holds <snap>`
#      is rc 0 with the name-width header (C `print_holds`'s nwidth = the
#      snap name, tagwidth 0) and EMPTY stderr (C's top nvlist holds the
#      zero-entry snap — `nvlist_empty` is FALSE → no `no datasets
#      available`); `-H`/`-Hp` → empty stdout, empty stderr.
#
# Probed byte-exact on OpenZFS 2.4.4 (scratch pool, torn down):
#   - `zfs holds -r <ds>` (no @), ds present or absent: rc 1, stdout
#     `NAME  TAG  TIMESTAMP\n` (21 B), stderr `'..' is not a snapshot\nno
#     datasets available\n`; scripted (`-rHp`): stdout EMPTY, same stderr;
#   - `zfs holds <snap>` (snap exists, no holds): rc 0, stdout the header
#     with nwidth = the snap-name length, stderr EMPTY;
#   - `-H` / `-Hp` of the same: rc 0, stdout EMPTY, stderr empty.
#
# The recursive listing order, the scripted/parsable forms WITH holds, and
# the missing-head / missing-snap error wordings are asserted in S04 —
# D07 adds only the gate's literal shapes above.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/dd"
SNAP="$DS@s1"
TAG="t1"
NW=${#SNAP}   # the no-holds header's NAME width (C `print_holds` nwidth)

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    zfs() { run_cmd "${SUDO[@]}" zfs "$@"; }
    printf 'D07 [zfs]\n'
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    zfs() { run_cmd "$OFS" "$@"; }
    printf 'D07 [oxide]\n'
else
    fail "D07: unknown BACKEND $BACKEND"
fi

# fixture: the dataset + the snapshot
zfs create "$DS"
assert_rc 0 "$RC" "create $DS"
assert_eq "create is silent" "" "$OUT"
zfs snapshot "$SNAP"
assert_rc 0 "$RC" "snapshot $SNAP"
assert_eq "snapshot is silent" "" "$OUT"

# 1. the gate's `hold` (rc 0, silent) — the listing shows the tag.
zfs hold "$TAG" "$SNAP"
assert_rc 0 "$RC" "hold the tag"
assert_eq "hold is silent" "" "$OUT"
zfs holds -Hp "$SNAP"
assert_rc 0 "$RC" "holds -Hp (one hold)"
NORM_OUT="$(printf '%s\n' "$OUT" | awk -F'\t' '{print $1"\t"$2"\t<EP>"}')"
assert_eq "shows the tag (epoch-normalized)" "$SNAP"$'\t'"$TAG"$'\t'"<EP>" "$NORM_OUT"

# 2. the gate's recursive form on a DATASET (no @) — the non-snapshot
#    argument is refused before any open, rc 1 (the non-scripted shape).
zfs holds -r "$DS"
assert_rc 1 "$RC" "holds -r <ds> (no @) refused"
assert_eq "zero-width header (C parity)" "NAME  TAG  TIMESTAMP" "$OUT"
assert_eq "non-snapshot + empty (C parity)" \
    "'$DS' is not a snapshot"$'\n'"no datasets available" "$ERR"

# 3. the same, scripted — empty stdout, the same stderr.
zfs holds -rHp "$DS"
assert_rc 1 "$RC" "holds -rHp <ds> (no @) refused"
assert_eq "scripted stdout is empty" "" "$OUT"
assert_eq "non-snapshot + empty (C parity)" \
    "'$DS' is not a snapshot"$'\n'"no datasets available" "$ERR"

# 4. the gate's `release` (rc 0, silent) — and the release CLEARS.
zfs release "$TAG" "$SNAP"
assert_rc 0 "$RC" "release the tag"
assert_eq "release is silent" "" "$OUT"

# 4a. scripted parsable: empty stdout, EMPTY stderr (C: no `no datasets
#     available` — the zero-entry snap keeps the top nvlist non-empty).
zfs holds -Hp "$SNAP"
assert_rc 0 "$RC" "holds -Hp after release (snap exists, no holds)"
assert_eq "empty stdout" "" "$OUT"
assert_eq "empty stderr (C parity)" "" "$ERR"

# 4b. non-scripted: the name-width header (nwidth = the snap name,
#     tagwidth 0), no rows, empty stderr.
zfs holds "$SNAP"
assert_rc 0 "$RC" "holds after release (snap exists, no holds)"
assert_eq "name-width header, zero tag width (C parity)" \
    "$(printf '%-*s  %-*s  TIMESTAMP' "$NW" NAME 0 TAG)" "$OUT"
assert_eq "empty stderr (C parity)" "" "$ERR"

# 4c. scripted non-parsable: empty stdout, empty stderr.
zfs holds -H "$SNAP"
assert_rc 0 "$RC" "holds -H after release"
assert_eq "empty stdout" "" "$OUT"
assert_eq "empty stderr (C parity)" "" "$ERR"

# teardown (a child snapshot exists → C needs `-r`)
zfs destroy -r "$DS"
assert_rc 0 "$RC" "destroy -r $DS"
assert_eq "destroy -r is silent" "" "$OUT"
