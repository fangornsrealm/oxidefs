#!/usr/bin/env bash
# D11 — NFS/SMB share/unshare, the `zfs share` / `zfs unshare` commands
# (K4 §5.20 CLI parity): the explicit `<ds>` form, the `-a [nfs|smb]` pass,
# and the C rc + stream + wording quirks — the rc-2 usage failures (the
# usage text on stderr, optionally after an `invalid option '<c>'` /
# `share type must be one of: nfs, smb` / `too many arguments` /
# `missing filesystem argument...` lead line), and the rc-1 `cannot open`
# / legacy-share failures.
#
# In the MVP `sharenfs` and `sharesmb` are both `off` on every dataset (the
# properties the engine does not lower — absent from
# `oxidefs-zfs::dsl::prop`), so every dataset is a C *legacy share*: the
# explicit `<ds>` form reports the op-specific two-line legacy error, and
# the `-a` pass silently skips them all (C `share_mount_one`
# `explicit = B_FALSE`).
#
# Byte-parity is asserted against the pinned OpenZFS 2.4.4 texts
# (commands/ofs/src/{share,unshare}_usage.txt); the pool name is $POOL on
# both backends → identical strings.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)/commands/ofs/src"
SHARE_USAGE="$(cat "$SRC_DIR/share_usage.txt")"
UNSHARE_USAGE="$(cat "$SRC_DIR/unshare_usage.txt")"

D="${POOL}/d11"
MISSING="${D}/nope"

# The C failure shapes (the $()-captured outputs have no trailing newline;
# the usage file's own final \n is restored by the lead line's separator).
share_lead_err() { printf '%s\n%s' "$1" "$SHARE_USAGE"; }
unshare_lead_err() { printf '%s\n%s' "$1" "$UNSHARE_USAGE"; }

# The op-specific legacy-share errors (rc 1, stderr; trailing \n stripped
# by run_cmd).
SHARE_LEGACY="cannot share '${D}': legacy share
use exports(5) or smb.conf(5) to share this filesystem, or set the sharenfs or sharesmb property"
UNSHARE_LEGACY="cannot unshare '${D}': legacy share
use exports(5) or smb.conf(5) to unshare this filesystem"
CANNOT_OPEN="cannot open '${MISSING}': dataset does not exist"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'D11 [zfs]\n'
    zc() { "${SUDO[@]}" zfs "$@"; }
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'D11 [oxide]\n'
    zc() { "$OFS" "$@"; }
else
    fail "D11: unknown BACKEND $BACKEND"
fi

# ── the tree (a dataset to share / unshare) ─────────────────────────────
run_cmd zc create "$D"
assert_rc 0 "$RC" "create $D"
assert_eq "create is silent" "" "$OUT"

# ── the -a pass (every dataset is a legacy share → silently skipped) ────
run_cmd zc share -a
assert_rc 0 "$RC" "share -a"
assert_eq "share -a is silent (stdout)" "" "$OUT"
assert_eq "share -a is silent (stderr)" "" "$ERR"
run_cmd zc share -a nfs
assert_rc 0 "$RC" "share -a nfs"
assert_eq "share -a nfs is silent" "" "$OUT"
run_cmd zc share -a smb
assert_rc 0 "$RC" "share -a smb"
assert_eq "share -a smb is silent" "" "$OUT"
run_cmd zc unshare -a
assert_rc 0 "$RC" "unshare -a"
assert_eq "unshare -a is silent" "" "$OUT"
run_cmd zc unshare -a nfs
assert_rc 0 "$RC" "unshare -a nfs"
assert_eq "unshare -a nfs is silent" "" "$OUT"
run_cmd zc unshare -a smb
assert_rc 0 "$RC" "unshare -a smb"
assert_eq "unshare -a smb is silent" "" "$OUT"

# ── the explicit <ds> form (every dataset is a legacy share) ─────────────
run_cmd zc share "$D"
assert_rc 1 "$RC" "share <ds>"
assert_eq "share legacy wording (C parity)" "$SHARE_LEGACY" "$ERR"
run_cmd zc share -l "$D"
assert_rc 1 "$RC" "share -l <ds>"
assert_eq "share -l legacy wording (C parity)" "$SHARE_LEGACY" "$ERR"
run_cmd zc unshare "$D"
assert_rc 1 "$RC" "unshare <ds>"
assert_eq "unshare legacy wording (C parity)" "$UNSHARE_LEGACY" "$ERR"

# The missing dataset (rc 1, the C `zfs_open` failure on stderr).
run_cmd zc share "$MISSING"
assert_rc 1 "$RC" "share <missing>"
assert_eq "cannot open wording (C parity)" "$CANNOT_OPEN" "$ERR"
run_cmd zc unshare "$MISSING"
assert_rc 1 "$RC" "unshare <missing>"
assert_eq "cannot open wording (C parity)" "$CANNOT_OPEN" "$ERR"

# ── the error wordings (all C-pinned) ────────────────────────────────────
# No-arg reports (rc 2, usage on stderr): `share` carries the `-a` suffix.
run_cmd zc share
assert_rc 2 "$RC" "share (no args)"
assert_eq "share no-arg wording (C parity)" "$(share_lead_err 'missing filesystem argument (specify -a for all)')" "$ERR"
run_cmd zc unshare
assert_rc 2 "$RC" "unshare (no args)"
assert_eq "unshare no-arg wording (C parity)" "$(unshare_lead_err 'missing filesystem argument')" "$ERR"

# Too many arguments (rc 2): >1 arg, and `-a` + a leftover after a valid
# protocol.
run_cmd zc share a b
assert_rc 2 "$RC" "share a b"
assert_eq "share too-many wording (C parity)" "$(share_lead_err 'too many arguments')" "$ERR"
run_cmd zc unshare a b
assert_rc 2 "$RC" "unshare a b"
assert_eq "unshare too-many wording (C parity)" "$(unshare_lead_err 'too many arguments')" "$ERR"
run_cmd zc share -a nfs extra
assert_rc 2 "$RC" "share -a nfs extra"
assert_eq "share -a leftover wording (C parity)" "$(share_lead_err 'too many arguments')" "$ERR"

# Invalid protocol (rc 2; case-sensitive `nfs` / `smb`).
run_cmd zc share -a bogus
assert_rc 2 "$RC" "share -a bogus"
assert_eq "share bad-protocol wording (C parity)" "$(share_lead_err 'share type must be one of: nfs, smb')" "$ERR"
run_cmd zc unshare -a bogus
assert_rc 2 "$RC" "unshare -a bogus"
assert_eq "unshare bad-protocol wording (C parity)" "$(unshare_lead_err 'share type must be one of: nfs, smb')" "$ERR"

# Invalid options (rc 2, lead line + usage). `-l` is share-only; `--…`
# long options report `invalid option '-'`.
run_cmd zc share -x "$D"
assert_rc 2 "$RC" "share -x"
assert_eq "invalid option -x (C parity)" "$(share_lead_err "invalid option 'x'")" "$ERR"
run_cmd zc share --json "$D"
assert_rc 2 "$RC" "share --json reports '-'"
assert_eq "--json wording (C parity)" "$(share_lead_err "invalid option '-'")" "$ERR"
run_cmd zc unshare -x "$D"
assert_rc 2 "$RC" "unshare -x"
assert_eq "unshare invalid option -x (C parity)" "$(unshare_lead_err "invalid option 'x'")" "$ERR"
run_cmd zc unshare -l "$D"
assert_rc 2 "$RC" "unshare -l (share-only)"
assert_eq "unshare -l wording (C parity)" "$(unshare_lead_err "invalid option 'l'")" "$ERR"

# Teardown.
run_cmd zc destroy "$D"
assert_rc 0 "$RC" "destroy $D"
assert_eq "destroy is silent" "" "$OUT"
