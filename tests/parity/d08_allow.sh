#!/usr/bin/env bash
# D08 — delegated permissions, the `zfs allow` / `zfs unallow` fsacl dialect
# (K4 D08): the grant (additive), the chain listing (target + non-empty
# ancestors, target first, 70-char headers), the partial-locality /
# whole-who / recursive unallow, and the C rc + stream + wording quirks —
# the rc-0 usage-on-stdout invalid-who path, the rc-255 open failures, and
# the rc-2 parse failures (full usage, or the generic usage after
# `invalid option '<c>'`). Byte-parity is asserted against the pinned
# OpenZFS 2.4.4 usage texts (commands/ofs/src/*_usage*.txt) and the live
# listings (pool name is $POOL on both backends → identical strings).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)/commands/ofs/src"
ALLOW_USAGE="$(cat "$SRC_DIR/allow_usage.txt")"
UNALLOW_USAGE="$(cat "$SRC_DIR/unallow_usage.txt")"
ALLOW_GENERIC="$(cat "$SRC_DIR/allow_usage_generic.txt")"
UNALLOW_GENERIC="$(cat "$SRC_DIR/unallow_usage_generic.txt")"

D="${POOL}/d08"
C="${POOL}/d08/child"
G="${POOL}/d08/child/grand"

# hdr <name> — the 70-char listing header (C `print_fs_perms`).
hdr() {
    local t="---- Permissions on $1 "
    local n=$(( 70 - ${#t} ))
    local d
    d=$(printf '%*s' "$n" '' | tr ' ' '-')
    printf '%s%s' "$t" "$d"
}

# The C failure shapes (the $()-captured outputs have no trailing newline;
# the usage files' own final \n is restored by the first \n, and C adds
# exactly one more before the error line).
full_err() { printf '%s\n\nzfs: error: %s' "$1" "$2"; }
gen_err()  { printf "invalid option '%s'\n%s" "$1" "$2"; }
open_err() { printf "cannot open '%s': %s\nFailed to open dataset: %s" "$1" "$2" "$1"; }
SET_ERR="cannot set permissions on '${D}': operation not applicable to datasets of this type"

# The pinned listing blocks (the A-sequence state; the child's block first).
L_DS="$( {
    hdr "$D"
    printf '\nPermission sets:\n\t@myset send\nCreate time permissions:\n\tcreate\nLocal permissions:\n\tgroup wheel mount\nDescendent permissions:\n\tgroup (unknown: 100) diff\nLocal+Descendent permissions:\n\tuser alexander @myset,snapshot\n\teveryone share'
} )"
L_CHILD="$( {
    hdr "$C"
    printf '\nLocal+Descendent permissions:\n\tuser alexander snapshot\n\tgroup wheel snapshot\n\teveryone snapshot'
    printf '\n'
    hdr "$D"
    printf '\nPermission sets:\n\t@myset send\nCreate time permissions:\n\tcreate\nLocal permissions:\n\tgroup wheel mount\nDescendent permissions:\n\tgroup (unknown: 100) diff\nLocal+Descendent permissions:\n\tuser alexander @myset,snapshot\n\teveryone share'
} )"
L_U1="$( {
    hdr "$D"
    printf '\nPermission sets:\n\t@myset send\nCreate time permissions:\n\tcreate\nLocal permissions:\n\tgroup wheel mount\nDescendent permissions:\n\tuser alexander snapshot\n\tgroup (unknown: 100) diff\nLocal+Descendent permissions:\n\tuser alexander @myset\n\teveryone share'
} )"
L_R="$( {
    hdr "$C"
    printf '\nDescendent permissions:\n\tuser alexander snapshot\nLocal+Descendent permissions:\n\tgroup wheel snapshot\n\teveryone snapshot'
    printf '\n'
    hdr "$D"
    printf '\nLocal permissions:\n\tgroup wheel mount'
} )"
L_R2="$( {
    hdr "$C"
    printf '\nLocal+Descendent permissions:\n\tgroup wheel snapshot\n\teveryone snapshot'
    printf '\n'
    hdr "$D"
    printf '\nLocal permissions:\n\tgroup wheel mount'
} )"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'D08 [zfs]\n'
    zc() { "${SUDO[@]}" zfs "$@"; }
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'D08 [oxide]\n'
    zc() { "$OFS" "$@"; }
else
    fail "D08: unknown BACKEND $BACKEND"
fi

# ── the tree ─────────────────────────────────────────────────────────────
run_cmd zc create "$D"
assert_rc 0 "$RC" "create $D"
assert_eq "create is silent" "" "$OUT"
run_cmd zc create "$C"
assert_rc 0 "$RC" "create $C"

# ── the A-sequence (grants; all silent rc 0) ────────────────────────────
run_cmd zc allow alexander snapshot "$D"
assert_rc 0 "$RC" "allow alexander snapshot"
run_cmd zc allow -l wheel mount "$D"
assert_rc 0 "$RC" "allow -l wheel mount"
run_cmd zc allow -g -d 100 diff "$D"
assert_rc 0 "$RC" "allow -g -d 100 diff"
run_cmd zc allow -e share "$D"
assert_rc 0 "$RC" "allow -e share"
run_cmd zc allow -c create "$D"
assert_rc 0 "$RC" "allow -c create"
run_cmd zc allow -s @myset send "$D"
assert_rc 0 "$RC" "allow -s @myset send"
run_cmd zc allow alexander @myset "$D"
assert_rc 0 "$RC" "allow alexander @myset"
run_cmd zc allow alexander,wheel snapshot "$C"
assert_rc 0 "$RC" "allow alexander,wheel snapshot (child)"
run_cmd zc allow -e snapshot "$C"
assert_rc 0 "$RC" "allow -e snapshot (child)"

# ── the listings ─────────────────────────────────────────────────────────
run_cmd zc allow "$D"
assert_rc 0 "$RC" "list $D"
assert_eq "target listing (all sections)" "$L_DS" "$OUT"

run_cmd zc allow "$C"
assert_rc 0 "$RC" "list $C"
assert_eq "chain listing (child + d08; pool root empty → no block)" "$L_CHILD" "$OUT"

run_cmd zc allow "$POOL"
assert_rc 0 "$RC" "list pool root (empty)"
assert_eq "empty dataset prints nothing" "" "$OUT"

# ── unallow ──────────────────────────────────────────────────────────────
run_cmd zc unallow -l alexander snapshot "$D"
assert_rc 0 "$RC" "unallow -l alexander snapshot"
run_cmd zc allow "$D"
assert_eq "partial-locality unallow (local drops, descendent keeps)" "$L_U1" "$OUT"

run_cmd zc unallow alexander "$D"
assert_rc 0 "$RC" "unallow whole who (alexander)"
run_cmd zc unallow -g 100 "$D"
assert_rc 0 "$RC" "unallow -g 100"
run_cmd zc unallow wheel "$D"
assert_rc 0 "$RC" "unallow whole who (wheel)"
run_cmd zc unallow -e share "$D"
assert_rc 0 "$RC" "unallow -e share"
run_cmd zc unallow -c "$D"
assert_rc 0 "$RC" "unallow -c (create-time)"
run_cmd zc unallow -s @myset "$D"
assert_rc 0 "$RC" "unallow -s @myset (the set)"
run_cmd zc allow "$D"
assert_rc 0 "$RC" "list $D after the unallows"
assert_eq "$D is delegs-empty → no output" "" "$OUT"

# Idempotent — removing what is not there is a silent no-op.
run_cmd zc unallow alexander "$D"
assert_rc 0 "$RC" "idempotent unallow"

# ── the recursive unallow (head + descendants, snapshots skipped) ────────
run_cmd zc create "$G"
assert_rc 0 "$RC" "create grand"
run_cmd zc allow -l wheel mount "$D"
assert_rc 0 "$RC" "allow -l wheel mount (R)"
run_cmd zc allow -l alexander snapshot "$C"
assert_rc 0 "$RC" "allow -l alexander snapshot (child, R)"
run_cmd zc allow -l alexander snapshot "$G"
assert_rc 0 "$RC" "allow -l alexander snapshot (grand, R)"

run_cmd zc unallow -r -l alexander snapshot "$C"
assert_rc 0 "$RC" "unallow -r (head + grand)"
run_cmd zc allow "$G"
assert_rc 0 "$RC" "list grand (empty → skipped; the chain shows up)"
assert_eq "grand gone, child keeps wheel/everyone, d08 keeps its local" "$L_R" "$OUT"

run_cmd zc unallow -r alexander "$D"
assert_rc 0 "$RC" "unallow -r whole who (alexander, tree)"
run_cmd zc allow "$C"
assert_rc 0 "$RC" "list child after the whole-who recursive"
assert_eq "the child's other whos survive" "$L_R2" "$OUT"

# ── the error wordings (all C-pinned) ───────────────────────────────────
# Open gate (rc 255, two-line stderr — before the who/perm validation).
run_cmd zc allow alexander snapshot "${POOL}/nope"
assert_rc 255 "$RC" "missing dataset refused"
assert_eq "missing-dataset wording (C parity)" "$(open_err "${POOL}/nope" "dataset does not exist")" "$ERR"
run_cmd zc allow alexander snapshot "ghostpool/d08"
assert_rc 255 "$RC" "missing pool refused"
assert_eq "missing-pool wording (C parity)" "$(open_err "ghostpool/d08" "dataset does not exist")" "$ERR"
run_cmd zc allow alexander snapshot "${D}@snap"
assert_rc 255 "$RC" "snapshot target refused"
assert_eq "snapshot wording (C parity)" "$(open_err "${D}@snap" "snapshot delimiter '@' is not expected here")" "$ERR"
run_cmd zc allow alexander snapshot "/${D}"
assert_rc 255 "$RC" "leading-slash name refused"
assert_eq "leading-slash wording (C parity)" "$(open_err "/${D}" "leading slash in name")" "$ERR"

# Kernel perm gate (rc 1) — on both verbs.
run_cmd zc allow alexander bogus "$D"
assert_rc 1 "$RC" "invalid perm (allow) refused"
assert_eq "perm-gate wording (C parity)" "$SET_ERR" "$ERR"
run_cmd zc unallow alexander bogus "$D"
assert_rc 1 "$RC" "invalid perm (unallow) refused"
assert_eq "perm-gate wording (unallow, C parity)" "$SET_ERR" "$ERR"

# The invalid-who quirk: full usage on **stdout**, rc **0**.
run_cmd zc allow boguswho snapshot "$D"
assert_rc 0 "$RC" "invalid who (bare) → rc 0"
assert_eq "invalid user/group (C parity, stdout)" "$(full_err "$ALLOW_USAGE" "invalid user/group boguswho")" "$OUT"
run_cmd zc allow -u boguswho snapshot "$D"
assert_eq "invalid user (C parity, stdout)" "$(full_err "$ALLOW_USAGE" "invalid user boguswho")" "$OUT"
run_cmd zc allow -g boguswho snapshot "$D"
assert_eq "invalid group (C parity, stdout)" "$(full_err "$ALLOW_USAGE" "invalid group boguswho")" "$OUT"

# Precedence: the open gate (rc 255) beats the invalid who (rc 0); the
# invalid who (rc 0) beats the perm gate (rc 1).
run_cmd zc allow boguswho snapshot "${POOL}/nope"
assert_rc 255 "$RC" "bad-who + missing-ds → 255"
assert_eq "open gate wins over bad who" "$(open_err "${POOL}/nope" "dataset does not exist")" "$ERR"
run_cmd zc allow boguswho bogus "$D"
assert_rc 0 "$RC" "bad-who + bad-perm → 0"
assert_eq "bad who wins over bad perm" "$(full_err "$ALLOW_USAGE" "invalid user/group boguswho")" "$OUT"

# Parse-level failures (rc 2, full usage + message on stderr).
run_cmd zc allow alexander "$D"
assert_rc 2 "$RC" "wrong arg count (allow who)"
assert_eq "wrong number (C parity)" "$(full_err "$ALLOW_USAGE" "wrong number of parameters")" "$ERR"
run_cmd zc allow
assert_rc 2 "$RC" "zero args (allow)"
run_cmd zc unallow everyone
assert_rc 2 "$RC" "wrong arg count (unallow everyone)"
assert_eq "wrong number (unallow, C parity)" "$(full_err "$UNALLOW_USAGE" "wrong number of parameters")" "$ERR"
run_cmd zc unallow "$D"
assert_rc 2 "$RC" "wrong arg count (unallow who)"
run_cmd zc allow -u -e alexander snapshot "$D"
assert_rc 2 "$RC" "-u -e conflict"
assert_eq "-u/-g/-e wording (C parity)" "$(full_err "$ALLOW_USAGE" "-u, -g, and -e are mutually exclusive")" "$ERR"
run_cmd zc allow -l -c alexander snapshot "$D"
assert_rc 2 "$RC" "-l -c conflict"
assert_eq "-c wording (C parity)" "$(full_err "$ALLOW_USAGE" "invalid options combined with -c")" "$ERR"
run_cmd zc allow -c -e create "$D"
assert_rc 2 "$RC" "-c -e conflict"
assert_eq "-c before -e (C parity)" "$(full_err "$ALLOW_USAGE" "invalid options combined with -c")" "$ERR"
run_cmd zc allow -s -c @x send "$D"
assert_rc 2 "$RC" "-s -c conflict"
assert_eq "-s wording (C parity)" "$(full_err "$ALLOW_USAGE" "invalid options combined with -s")" "$ERR"
run_cmd zc allow -s myset send "$D"
assert_rc 2 "$RC" "-s without '@'"
assert_eq "set name wording (C parity)" "$(full_err "$ALLOW_USAGE" "invalid set name: missing '@' prefix")" "$ERR"

# The invalid-option path (rc 2): the getopt line + the **generic** usage,
# no `zfs: error` line.  `--help` reports its first char '-'; `allow` has
# no `-r`.
run_cmd zc allow -x snapshot "$D"
assert_rc 2 "$RC" "invalid option -x"
assert_eq "generic usage (C parity)" "$(gen_err x "$ALLOW_GENERIC")" "$ERR"
run_cmd zc allow --help snapshot "$D"
assert_rc 2 "$RC" "invalid option --help"
assert_eq "--help reports '-' (C parity)" "$(gen_err - "$ALLOW_GENERIC")" "$ERR"
run_cmd zc allow -r snapshot "$D"
assert_rc 2 "$RC" "allow has no -r"
assert_eq "'r' invalid for allow (C parity)" "$(gen_err r "$ALLOW_GENERIC")" "$ERR"
run_cmd zc unallow -x "$D"
assert_rc 2 "$RC" "invalid option (unallow)"
assert_eq "unallow generic usage (C parity)" "$(gen_err x "$UNALLOW_GENERIC")" "$ERR"

# `-h` alone: the full usage on **stdout**, rc 0 (each verb's own text).
run_cmd zc allow -h
assert_rc 0 "$RC" "allow -h"
assert_eq "allow usage on stdout (C parity)" "$ALLOW_USAGE" "$OUT"
run_cmd zc unallow -h
assert_rc 0 "$RC" "unallow -h"
assert_eq "unallow usage on stdout (C parity)" "$UNALLOW_USAGE" "$OUT"

# `-h` with any arg: the generic usage on stderr, rc 2.
run_cmd zc allow -h alexander
assert_rc 2 "$RC" "allow -h + arg"
assert_eq "generic usage (C parity)" "$ALLOW_GENERIC" "$ERR"
run_cmd zc unallow -h "$D"
assert_rc 2 "$RC" "unallow -h + arg"
assert_eq "unallow generic usage (C parity)" "$UNALLOW_GENERIC" "$ERR"

# Teardown.
run_cmd zc destroy -r "$D"
assert_rc 0 "$RC" "destroy $D"
assert_eq "recursive destroy is silent" "" "$OUT"
