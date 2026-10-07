#!/usr/bin/env bash
# D09 — filesystem (ZPL) version upgrade, the `zfs upgrade` command (K4 D09):
# the `-v` version table, the `<ds>` / `-a` / `-r` upgrade forms, the
# no-arg all-at-current report, and the C rc + stream + wording quirks —
# the rc-2 usage failures (the usage text on stderr, optionally after an
# `invalid option '<c>'` / `invalid version <v>` line), the rc-1
# `cannot open '<ds>'` / downgrade failures. In the MVP the on-disk format
# is fixed and `version` is a ZPL/objset property the engine does not
# lower, so every dataset is at the current version (5): an existing target
# reports `already at this version`, a `-V <1..4>` target reports the C
# downgrade error, and a missing dataset reports the open failure.
#
# Byte-parity is asserted against the pinned OpenZFS 2.4.4 texts
# (commands/ofs/src/upgrade_{usage,versions}.txt); the pool name is $POOL on
# both backends → identical strings.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)/commands/ofs/src"
UPG_VERSIONS="$(cat "$SRC_DIR/upgrade_versions.txt")"
UPG_USAGE="$(cat "$SRC_DIR/upgrade_usage.txt")"

D="${POOL}/d09"

# The C failure shapes (the $()-captured outputs have no trailing newline;
# the usage file's own final \n is restored by the lead line's separator).
upg_lead_err() { printf '%s\n%s' "$1" "$UPG_USAGE"; }

# The upgrade summary shapes (trailing newline stripped by run_cmd).
UPG1="0 filesystems upgraded
1 filesystems already at this version"
UPG2="0 filesystems upgraded
2 filesystems already at this version"
NOARG="This system is currently running ZFS filesystem version 5.

All filesystems are formatted with the current version."
CANNOT_OPEN="cannot open '${D}/nope': dataset does not exist"
DOWNGRADE="${D}: can not be downgraded; it is already at version 5
0 filesystems upgraded"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'D09 [zfs]\n'
    zc() { "${SUDO[@]}" zfs "$@"; }
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'D09 [oxide]\n'
    zc() { "$OFS" "$@"; }
else
    fail "D09: unknown BACKEND $BACKEND"
fi

# ── the tree (a leaf child → the `-r` count is deterministic) ─────────────
run_cmd zc create "$D"
assert_rc 0 "$RC" "create $D"
assert_eq "create is silent" "" "$OUT"

# ── the upgrade success paths (all datasets are at the current version) ─
run_cmd zc upgrade "$POOL"
assert_rc 0 "$RC" "upgrade the pool root"
assert_eq "one filesystem already at this version" "$UPG1" "$OUT"

run_cmd zc upgrade "$POOL" "$D"
assert_rc 0 "$RC" "upgrade root + child"
assert_eq "two filesystems already at this version" "$UPG2" "$OUT"

run_cmd zc upgrade -r "$D"
assert_rc 0 "$RC" "recursive upgrade of a leaf"
assert_eq "leaf has no children → one filesystem" "$UPG1" "$OUT"

run_cmd zc upgrade -V 5 "$D"
assert_rc 0 "$RC" "upgrade -V 5 (the current version)"
assert_eq "already at version 5" "$UPG1" "$OUT"

run_cmd zc upgrade -V current "$D"
assert_rc 0 "$RC" "upgrade -V current"
assert_eq "current → already at this version" "$UPG1" "$OUT"

# ── the -v version table (static, stdout, rc 0) ───────────────────────────
run_cmd zc upgrade -v
assert_rc 0 "$RC" "upgrade -v"
assert_eq "the five supported versions (C parity)" "$UPG_VERSIONS" "$OUT"

# ── the no-arg report (all at the current version) ────────────────────────
run_cmd zc upgrade
assert_rc 0 "$RC" "upgrade (no args)"
assert_eq "all filesystems at the current version (C parity)" "$NOARG" "$OUT"

# ── the error wordings (all C-pinned) ────────────────────────────────────
# The downgrade refusal (rc 1, stdout).
run_cmd zc upgrade -V 3 "$D"
assert_rc 1 "$RC" "downgrade refused"
assert_eq "downgrade wording (C parity)" "$DOWNGRADE" "$OUT"

# The missing dataset (rc 1, the open failure on stderr).
run_cmd zc upgrade "${D}/nope"
assert_rc 1 "$RC" "missing dataset refused"
assert_eq "cannot open wording (C parity)" "$CANNOT_OPEN" "$ERR"

# Usage failures (rc 2, the usage text on stderr).
run_cmd zc upgrade -v "$D"
assert_rc 2 "$RC" "-v + dataset conflict"
assert_eq "usage (C parity)" "$UPG_USAGE" "$ERR"
run_cmd zc upgrade -a "$D"
assert_rc 2 "$RC" "-a + dataset conflict"
assert_eq "usage (C parity)" "$UPG_USAGE" "$ERR"
run_cmd zc upgrade -r
assert_rc 2 "$RC" "-r without a dataset"
assert_eq "usage (C parity)" "$UPG_USAGE" "$ERR"
run_cmd zc upgrade -V 5
assert_rc 2 "$RC" "-V without a dataset"
assert_eq "usage (C parity)" "$UPG_USAGE" "$ERR"

# The invalid-option / invalid-version paths (rc 2, lead line + usage).
run_cmd zc upgrade -x "$D"
assert_rc 2 "$RC" "invalid option -x"
assert_eq "invalid option (C parity)" "$(upg_lead_err "invalid option 'x'")" "$ERR"
run_cmd zc upgrade --help
assert_rc 2 "$RC" "--help reports '-'"
assert_eq "--help wording (C parity)" "$(upg_lead_err "invalid option '-'")" "$ERR"
run_cmd zc upgrade -V
assert_rc 2 "$RC" "-V with no value"
assert_eq "missing -V value (C parity)" "$(upg_lead_err "invalid option 'V'")" "$ERR"
run_cmd zc upgrade -V 99 "$D"
assert_rc 2 "$RC" "invalid version 99"
assert_eq "invalid version (C parity)" "$(upg_lead_err "invalid version 99")" "$ERR"

# Teardown.
run_cmd zc destroy "$D"
assert_rc 0 "$RC" "destroy $D"
assert_eq "destroy is silent" "" "$OUT"
