#!/usr/bin/env bash
# D06 — dataset properties (K4 D06): `set` / `get` a stored property (one of
# each kind), read a derived one, and the `zfs set` read-only gate. The
# value-only output (`get -H -o value`) and the C `zfs set` readonly wording
# are the byte-parity surface; the engine renders integers literally, which is
# C `zfs get` with `-p` (so the zfs branch pins `-p`, the oxide branch is
# always-literal and needs no flag).
#
# P2.46: the `reservation=` pool-space hold is pinned on the shared surface
# too — it renders C-style nicenum (`none`/`1M`) on BOTH backends (unlike
# `recordsize`), so no `-p` flag is needed anywhere in that block.
#
# P2.47: the `refquota` / `refreservation` siblings (C
# `dsl_dataset_set_refquota` / `dsl_dataset_set_refreservation`) join the
# shared surface — the same nicenum render and C set-gate wordings, pinned
# byte-identically on both backends.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# The `reservation` pins (P2.46, both backends byte-identical): the set is
# silent, the value renders nicenum (`1M`) with source `local`, a hold past
# the pool's available space is the C ENOSPC wording (rc 255), and `none`
# releases it back to `none` (source stays `local` — C-probed). The hold is
# released before the section ends (the pool is shared across D01–D11/S/X).
shared_reservation_pins() {
    run_cmd "$@" set reservation=1m "$POOL/data"
    assert_rc 0 "$RC" "set reservation=1m"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$@" get -H -o value reservation "$POOL/data"
    assert_rc 0 "$RC" "get reservation"
    assert_eq "reservation value (parity)" "1M" "$OUT"
    run_cmd "$@" get -H -o source reservation "$POOL/data"
    assert_eq "reservation source (parity)" "local" "$OUT"

    run_cmd "$@" set reservation=999999m "$POOL/data"
    assert_rc 255 "$RC" "set reservation over-available refused"
    assert_eq "ENOSPC error text (parity)" \
        "cannot set property for '$POOL/data': size is greater than available space" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"

    run_cmd "$@" set reservation=none "$POOL/data"
    assert_rc 0 "$RC" "set reservation=none (release)"
    run_cmd "$@" get -H -o value reservation "$POOL/data"
    assert_eq "reservation value (none roundtrip)" "none" "$OUT"
    run_cmd "$@" get -H -o source reservation "$POOL/data"
    assert_eq "reservation source (none roundtrip)" "local" "$OUT"
}

# The `refreservation` pins (P2.47, both backends byte-identical): the
# sibling of `reservation` (C `dsl_dataset_set_refreservation`) — the same
# nicenum render, the same space-available ENOSPC set-gate, and `none`
# releases the hold (C-probed on both the zfs oracle and the oxide engine).
shared_refreservation_pins() {
    run_cmd "$@" set refreservation=1m "$POOL/data"
    assert_rc 0 "$RC" "set refreservation=1m"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$@" get -H -o value refreservation "$POOL/data"
    assert_rc 0 "$RC" "get refreservation"
    assert_eq "refreservation value (parity)" "1M" "$OUT"
    run_cmd "$@" get -H -o source refreservation "$POOL/data"
    assert_eq "refreservation source (parity)" "local" "$OUT"

    run_cmd "$@" set refreservation=999999m "$POOL/data"
    assert_rc 255 "$RC" "set refreservation over-available refused"
    assert_eq "ENOSPC error text (parity)" \
        "cannot set property for '$POOL/data': size is greater than available space" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"

    run_cmd "$@" set refreservation=none "$POOL/data"
    assert_rc 0 "$RC" "set refreservation=none (release)"
    run_cmd "$@" get -H -o value refreservation "$POOL/data"
    assert_eq "refreservation value (none roundtrip)" "none" "$OUT"
    run_cmd "$@" get -H -o source refreservation "$POOL/data"
    assert_eq "refreservation source (none roundtrip)" "local" "$OUT"
}

# The `refquota` pins (P2.47, both backends byte-identical): the sibling of
# `quota` (C `dsl_dataset_set_refquota`) — nicenum render, the `none`-only
# value gate (`refquota=0` refused), and `none` clears it (C-probed). The
# below-used ENOSPC wording shares C's `quota` set-gate and is byte-pinned by
# the Rust unit test `set_refquota_below_used_gate` + the D10 `quota` pin
# (writing used space here would pollute the shared $POOL/data across D01–D11).
shared_refquota_pins() {
    run_cmd "$@" set refquota=1G "$POOL/data"
    assert_rc 0 "$RC" "set refquota=1G"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$@" get -H -o value refquota "$POOL/data"
    assert_rc 0 "$RC" "get refquota"
    assert_eq "refquota value (parity)" "1G" "$OUT"
    run_cmd "$@" get -H -o source refquota "$POOL/data"
    assert_eq "refquota source (parity)" "local" "$OUT"

    run_cmd "$@" set refquota=0 "$POOL/data"
    assert_rc 255 "$RC" "set refquota=0 (none-only gate) refused"
    assert_eq "use-none error text (parity)" \
        "cannot set property for '$POOL/data': use 'none' to disable quota/refquota" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"

    run_cmd "$@" set refquota=none "$POOL/data"
    assert_rc 0 "$RC" "set refquota=none (clear)"
    run_cmd "$@" get -H -o value refquota "$POOL/data"
    assert_eq "refquota value (none roundtrip)" "none" "$OUT"
    run_cmd "$@" get -H -o source refquota "$POOL/data"
    assert_eq "refquota source (none roundtrip)" "local" "$OUT"
}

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

    shared_reservation_pins "${SUDO[@]}" zfs
    shared_refreservation_pins "${SUDO[@]}" zfs
    shared_refquota_pins "${SUDO[@]}" zfs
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

    shared_reservation_pins "$OFS"
    shared_refreservation_pins "$OFS"
    shared_refquota_pins "$OFS"
else
    fail "D06: unknown BACKEND $BACKEND"
fi
