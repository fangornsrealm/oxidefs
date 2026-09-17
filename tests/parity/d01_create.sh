#!/usr/bin/env bash
# D01 — dataset create (harness §2): create `pool/data`; nested create;
# duplicate → same error as `zfs` (the pinned OpenZFS wording).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'D01 [zfs]\n'
    run_cmd "${SUDO[@]}" zfs create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    assert_eq "create is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs create "$POOL/data/deep"
    assert_rc 0 "$RC" "nested create $POOL/data/deep"
    run_cmd "${SUDO[@]}" zfs create "$POOL/data"
    assert_rc 1 "$RC" "duplicate create refused"
    assert_eq "duplicate error text (C parity)" \
        "cannot create '$POOL/data': dataset already exists" "$ERR"
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'D01 [oxide]\n'
    run_cmd "$OFS" create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    assert_eq "create is silent" "" "$OUT"
    run_cmd "$OFS" create "$POOL/data/deep"
    assert_rc 0 "$RC" "nested create $POOL/data/deep"
    run_cmd "$OFS" create "$POOL/data"
    assert_rc 1 "$RC" "duplicate create refused"
    assert_eq "duplicate error text (C parity)" \
        "cannot create '$POOL/data': dataset already exists" "$ERR"
else
    fail "D01: unknown BACKEND $BACKEND"
fi
