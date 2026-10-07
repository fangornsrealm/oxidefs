#!/usr/bin/env bash
# D06 — dataset properties (K4 D06): `set` / `get` a stored property (one of
# each kind), read a derived one, and the `zfs set` read-only gate. The
# value-only output (`get -H -o value`) and the C `zfs set` readonly wording
# are the byte-parity surface; the engine renders integers literally, which is
# C `zfs get` with `-p` (so the zfs branch pins `-p`, the oxide branch is
# always-literal and needs no flag).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'D06 [zfs]\n'
    # D04 leaves the harness dataset destroyed — recreate it for the property
    # surface (the property state is per-dataset, so a fresh head is fine).
    run_cmd "${SUDO[@]}" zfs create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    # Set two stored properties (one string, one integer) — silent on success.
    run_cmd "${SUDO[@]}" zfs set compression=lz4 "$POOL/data"
    assert_rc 0 "$RC" "set compression=lz4 $POOL/data"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs set recordsize=8192 "$POOL/data"
    assert_rc 0 "$RC" "set recordsize=8192 $POOL/data"

    # Read them back, value-only (C `zfs get -H -o value`); `-p` for the
    # integer to pin the literal form the engine always renders.
    run_cmd "${SUDO[@]}" zfs get -H -o value compression "$POOL/data"
    assert_rc 0 "$RC" "get compression"
    assert_eq "compression value (C parity)" "lz4" "$OUT"
    run_cmd "${SUDO[@]}" zfs get -p -H -o value recordsize "$POOL/data"
    assert_rc 0 "$RC" "get recordsize"
    assert_eq "recordsize value (literal, C parity)" "8192" "$OUT"

    # A derived property resolves (C `zfs get -H -o value type`).
    run_cmd "${SUDO[@]}" zfs get -H -o value type "$POOL/data"
    assert_rc 0 "$RC" "get type (derived)"
    assert_eq "type value (C parity)" "filesystem" "$OUT"

    # The read-only gate (C `zfs set` `'<prop>' is readonly`, rc 255).
    run_cmd "${SUDO[@]}" zfs set used=1 "$POOL/data"
    assert_rc 255 "$RC" "set used (readonly) refused"
    assert_eq "readonly error text (C parity)" \
        "cannot set property for '$POOL/data': 'used' is readonly" "$ERR"
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'D06 [oxide]\n'
    run_cmd "$OFS" create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    run_cmd "$OFS" set compression=lz4 "$POOL/data"
    assert_rc 0 "$RC" "set compression=lz4 $POOL/data"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$OFS" set recordsize=8192 "$POOL/data"
    assert_rc 0 "$RC" "set recordsize=8192 $POOL/data"

    # Value-only reads (the engine always renders integers literally).
    run_cmd "$OFS" get -H -o value compression "$POOL/data"
    assert_rc 0 "$RC" "get compression"
    assert_eq "compression value (C parity)" "lz4" "$OUT"
    run_cmd "$OFS" get -H -o value recordsize "$POOL/data"
    assert_rc 0 "$RC" "get recordsize"
    assert_eq "recordsize value (literal, C parity)" "8192" "$OUT"

    run_cmd "$OFS" get -H -o value type "$POOL/data"
    assert_rc 0 "$RC" "get type (derived)"
    assert_eq "type value (C parity)" "filesystem" "$OUT"

    run_cmd "$OFS" set used=1 "$POOL/data"
    assert_rc 255 "$RC" "set used (readonly) refused"
    assert_eq "readonly error text (C parity)" \
        "cannot set property for '$POOL/data': 'used' is readonly" "$ERR"
else
    fail "D06: unknown BACKEND $BACKEND"
fi
