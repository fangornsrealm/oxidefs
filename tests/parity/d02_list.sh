#!/usr/bin/env bash
# D02 — dataset list (harness §2): `list -o name,type,used,available,
# mountpoint,origin` normalized diff. The nicenum values (engine- and
# pool-specific) and the zfs `altroot` prefix are masked; name / type /
# mountpoint shape / origin must match across backends.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    run_cmd "${SUDO[@]}" zfs list -o name,type,used,available,mountpoint,origin \
        "$POOL/data" "$POOL/data/deep"
elif [ "$BACKEND" = oxide ]; then
    run_cmd "$BIN/ofs" list -o name,type,used,available,mountpoint,origin \
        "$POOL/data" "$POOL/data/deep"
else
    fail "D02: unknown BACKEND $BACKEND"
fi
assert_rc 0 "$RC" "list $POOL/data $POOL/data/deep"

# Normalize: mask the `altroot` prefix (zfs only; the mountpoint is the
# 5th field, so the prefix must not be line-anchored), the nicenum sizes,
# and collapse runs of whitespace — the tables must then be byte-identical.
NORM_OUT="$(printf '%s\n' "$OUT" \
    | sed -e "s|${ALTROOT:-}/|/|" \
    -e 's/[0-9][0-9.]*[KMGTPE]*B\?/N/g' \
    -e 's/[[:space:]]\{1,\}/ /g')"

EXPECTED="NAME TYPE USED AVAIL MOUNTPOINT ORIGIN
$POOL/data filesystem N N /$POOL/data -
$POOL/data/deep filesystem N N /$POOL/data/deep -"

assert_eq "normalized list table (cross-backend shape parity)" "$EXPECTED" "$NORM_OUT"
