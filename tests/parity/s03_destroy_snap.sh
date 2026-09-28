#!/usr/bin/env bash
# S03 — snapshot destroy (K5): `destroy head@spec` (C
# `zfs_iter_snapspec_v2` + `gather_snapshots`): a single name (silent rc0);
# `@*` is a LITERAL tag (the no-match wording, rc1); `@%` destroys every
# snapshot (silent rc0); comma lists are per-part (a missing part
# contributes nothing — the existing parts still destroy, silent rc0); a
# held snapshot is refused (the held wording); a snapshot with dependent
# clones is refused (the clone wording + the `-R` list; `-R` destroys both);
# a head whose only children are its snapshots reads "filesystem has
# children" + the snapshot list (rc1) — `destroy -r` destroys them.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/ds3"
CLONE="$POOL/cl3"

NOMATCH_ERR="could not find any snapshots to destroy; check snapshot names."

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'S03 [zfs]\n'

    # fixture: the head
    run_cmd "${SUDO[@]}" zfs create "$DS"
    assert_rc 0 "$RC" "create $DS"
    assert_eq "create is silent" "" "$OUT"

    # 1. single name: silent rc0
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@s1"
    assert_rc 0 "$RC" "destroy $DS@s1"
    assert_eq "single-snapshot destroy is silent" "" "$OUT"

    # 2. `@*` is a LITERAL tag: no-match wording, `@x1` survives
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@x1"
    assert_rc 0 "$RC" "snapshot $DS@x1"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@*"
    assert_rc 1 "$RC" "@* no-match refused"
    assert_eq "@* no-match wording (C parity)" "$NOMATCH_ERR" "$ERR"
    run_cmd "${SUDO[@]}" zfs list -o name "$DS@x1"
    assert_rc 0 "$RC" "@x1 survived the @* destroy"
    assert_contains "@x1 still listed" "$DS@x1" "$OUT"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@x1"
    assert_rc 0 "$RC" "destroy $DS@x1"
    assert_eq "destroy @x1 is silent" "" "$OUT"

    # 3. `@%` destroys every snapshot, silent
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@a1"
    assert_rc 0 "$RC" "snapshot $DS@a1"
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@a2"
    assert_rc 0 "$RC" "snapshot $DS@a2"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@%"
    assert_rc 0 "$RC" "destroy $DS@%"
    assert_eq "@% destroy is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs list -o name "$DS@a1"
    assert_rc 1 "$RC" "@a1 gone"
    assert_eq "@a1 gone wording (C parity)" \
        "cannot open '$DS@a1': dataset does not exist" "$ERR"
    run_cmd "${SUDO[@]}" zfs list -o name "$DS@a2"
    assert_rc 1 "$RC" "@a2 gone"
    assert_eq "@a2 gone wording (C parity)" \
        "cannot open '$DS@a2': dataset does not exist" "$ERR"

    # 4. comma list: order-independent, all destroyed, silent
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@b1"
    assert_rc 0 "$RC" "snapshot $DS@b1"
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@b2"
    assert_rc 0 "$RC" "snapshot $DS@b2"
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@b3"
    assert_rc 0 "$RC" "snapshot $DS@b3"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@b3,b1,b2"
    assert_rc 0 "$RC" "destroy $DS@b3,b1,b2"
    assert_eq "list destroy is silent" "" "$OUT"
    for t in b1 b2 b3; do
        run_cmd "${SUDO[@]}" zfs list -o name "$DS@$t"
        assert_rc 1 "$RC" "@$t gone"
    done

    # 5. per-part semantics: a missing part contributes nothing; the
    #    existing part still destroys (C swallows the per-part ENOENT)
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@p1"
    assert_rc 0 "$RC" "snapshot $DS@p1"
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@p2"
    assert_rc 0 "$RC" "snapshot $DS@p2"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@p1,ghost"
    assert_rc 0 "$RC" "partial list: existing part destroys"
    assert_eq "partial-list destroy is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs list -o name "$DS@p1"
    assert_rc 1 "$RC" "@p1 destroyed"
    assert_eq "@p1 gone wording (C parity)" \
        "cannot open '$DS@p1': dataset does not exist" "$ERR"
    run_cmd "${SUDO[@]}" zfs list -o name "$DS@p2"
    assert_rc 0 "$RC" "@p2 survived the partial list"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@p2"
    assert_rc 0 "$RC" "destroy $DS@p2"

    # 6. a hold blocks the destroy (the held wording), release unblocks
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@h1"
    assert_rc 0 "$RC" "snapshot $DS@h1"
    run_cmd "${SUDO[@]}" zfs hold t "$DS@h1"
    assert_rc 0 "$RC" "hold tag t on $DS@h1"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@h1"
    assert_rc 1 "$RC" "held snapshot destroy refused"
    assert_eq "held snapshot wording (C parity)" \
        "cannot destroy snapshot $DS@h1: it's being held. Run 'zfs holds -r $DS@h1' to see holders." "$ERR"
    run_cmd "${SUDO[@]}" zfs release t "$DS@h1"
    assert_rc 0 "$RC" "release tag t"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@h1"
    assert_rc 0 "$RC" "destroy $DS@h1 after release"
    assert_eq "destroy after release is silent" "" "$OUT"

    # 7. dependent clones: refused with the clone wording + the `-R`
    #    list; `-R` destroys the clone and the snapshot
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@c1"
    assert_rc 0 "$RC" "snapshot $DS@c1"
    run_cmd "${SUDO[@]}" zfs clone "$DS@c1" "$CLONE"
    assert_rc 0 "$RC" "clone $DS@c1 -> $CLONE"
    assert_eq "clone is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@c1"
    assert_rc 1 "$RC" "clone-dependent snapshot refused"
    assert_eq "clone-dependent wording (C parity)" \
        "cannot destroy '$DS@c1': snapshot has dependent clones
use '-R' to destroy the following datasets:
$CLONE" "$ERR"
    run_cmd "${SUDO[@]}" zfs destroy -R "$DS@c1"
    assert_rc 0 "$RC" "destroy -R $DS@c1"
    assert_eq "-R destroy is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs list -o name "$CLONE"
    assert_rc 1 "$RC" "clone gone"
    assert_eq "clone-gone wording (C parity)" \
        "cannot open '$CLONE': dataset does not exist" "$ERR"

    # 8. the head with only snapshots: "filesystem has children" + the
    #    snapshot list.  The snapshots are created in tag order so both
    #    backends' list orders converge (C lists snapshots in creation
    #    order).
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1"
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@s2"
    assert_rc 0 "$RC" "snapshot $DS@s2"
    run_cmd "${SUDO[@]}" zfs destroy "$DS"
    assert_rc 1 "$RC" "destroy head with snapshots refused"
    assert_eq "children wording (C parity)" \
        "cannot destroy '$DS': filesystem has children
use '-r' to destroy the following datasets:
$DS@s1
$DS@s2" "$ERR"
    run_cmd "${SUDO[@]}" zfs destroy -r "$DS"
    assert_rc 0 "$RC" "destroy -r $DS"
    assert_eq "recursive destroy is silent" "" "$OUT"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'S03 [oxide]\n'

    run_cmd "$OFS" create "$DS"
    assert_rc 0 "$RC" "create $DS"
    assert_eq "create is silent" "" "$OUT"

    run_cmd "$OFS" snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1"
    run_cmd "$OFS" destroy "$DS@s1"
    assert_rc 0 "$RC" "destroy $DS@s1"
    assert_eq "single-snapshot destroy is silent" "" "$OUT"

    run_cmd "$OFS" snapshot "$DS@x1"
    assert_rc 0 "$RC" "snapshot $DS@x1"
    run_cmd "$OFS" destroy "$DS@*"
    assert_rc 1 "$RC" "@* no-match refused"
    assert_eq "@* no-match wording (C parity)" "$NOMATCH_ERR" "$ERR"
    run_cmd "$OFS" list -o name "$DS@x1"
    assert_rc 0 "$RC" "@x1 survived the @* destroy"
    assert_contains "@x1 still listed" "$DS@x1" "$OUT"
    run_cmd "$OFS" destroy "$DS@x1"
    assert_rc 0 "$RC" "destroy $DS@x1"
    assert_eq "destroy @x1 is silent" "" "$OUT"

    run_cmd "$OFS" snapshot "$DS@a1"
    assert_rc 0 "$RC" "snapshot $DS@a1"
    run_cmd "$OFS" snapshot "$DS@a2"
    assert_rc 0 "$RC" "snapshot $DS@a2"
    run_cmd "$OFS" destroy "$DS@%"
    assert_rc 0 "$RC" "destroy $DS@%"
    assert_eq "@% destroy is silent" "" "$OUT"
    run_cmd "$OFS" list -o name "$DS@a1"
    assert_rc 1 "$RC" "@a1 gone"
    assert_eq "@a1 gone wording (C parity)" \
        "cannot open '$DS@a1': dataset does not exist" "$ERR"
    run_cmd "$OFS" list -o name "$DS@a2"
    assert_rc 1 "$RC" "@a2 gone"
    assert_eq "@a2 gone wording (C parity)" \
        "cannot open '$DS@a2': dataset does not exist" "$ERR"

    run_cmd "$OFS" snapshot "$DS@b1"
    assert_rc 0 "$RC" "snapshot $DS@b1"
    run_cmd "$OFS" snapshot "$DS@b2"
    assert_rc 0 "$RC" "snapshot $DS@b2"
    run_cmd "$OFS" snapshot "$DS@b3"
    assert_rc 0 "$RC" "snapshot $DS@b3"
    run_cmd "$OFS" destroy "$DS@b3,b1,b2"
    assert_rc 0 "$RC" "destroy $DS@b3,b1,b2"
    assert_eq "list destroy is silent" "" "$OUT"
    for t in b1 b2 b3; do
        run_cmd "$OFS" list -o name "$DS@$t"
        assert_rc 1 "$RC" "@$t gone"
    done

    run_cmd "$OFS" snapshot "$DS@p1"
    assert_rc 0 "$RC" "snapshot $DS@p1"
    run_cmd "$OFS" snapshot "$DS@p2"
    assert_rc 0 "$RC" "snapshot $DS@p2"
    run_cmd "$OFS" destroy "$DS@p1,ghost"
    assert_rc 0 "$RC" "partial list: existing part destroys"
    assert_eq "partial-list destroy is silent" "" "$OUT"
    run_cmd "$OFS" list -o name "$DS@p1"
    assert_rc 1 "$RC" "@p1 destroyed"
    assert_eq "@p1 gone wording (C parity)" \
        "cannot open '$DS@p1': dataset does not exist" "$ERR"
    run_cmd "$OFS" list -o name "$DS@p2"
    assert_rc 0 "$RC" "@p2 survived the partial list"
    run_cmd "$OFS" destroy "$DS@p2"
    assert_rc 0 "$RC" "destroy $DS@p2"

    run_cmd "$OFS" snapshot "$DS@h1"
    assert_rc 0 "$RC" "snapshot $DS@h1"
    run_cmd "$OFS" hold t "$DS@h1"
    assert_rc 0 "$RC" "hold tag t on $DS@h1"
    run_cmd "$OFS" destroy "$DS@h1"
    assert_rc 1 "$RC" "held snapshot destroy refused"
    assert_eq "held snapshot wording (C parity)" \
        "cannot destroy snapshot $DS@h1: it's being held. Run 'zfs holds -r $DS@h1' to see holders." "$ERR"
    run_cmd "$OFS" release t "$DS@h1"
    assert_rc 0 "$RC" "release tag t"
    run_cmd "$OFS" destroy "$DS@h1"
    assert_rc 0 "$RC" "destroy $DS@h1 after release"
    assert_eq "destroy after release is silent" "" "$OUT"

    run_cmd "$OFS" snapshot "$DS@c1"
    assert_rc 0 "$RC" "snapshot $DS@c1"
    run_cmd "$OFS" clone "$DS@c1" "$CLONE"
    assert_rc 0 "$RC" "clone $DS@c1 -> $CLONE"
    assert_eq "clone is silent" "" "$OUT"
    run_cmd "$OFS" destroy "$DS@c1"
    assert_rc 1 "$RC" "clone-dependent snapshot refused"
    assert_eq "clone-dependent wording (C parity)" \
        "cannot destroy '$DS@c1': snapshot has dependent clones
use '-R' to destroy the following datasets:
$CLONE" "$ERR"
    run_cmd "$OFS" destroy -R "$DS@c1"
    assert_rc 0 "$RC" "destroy -R $DS@c1"
    assert_eq "-R destroy is silent" "" "$OUT"
    run_cmd "$OFS" list -o name "$CLONE"
    assert_rc 1 "$RC" "clone gone"
    assert_eq "clone-gone wording (C parity)" \
        "cannot open '$CLONE': dataset does not exist" "$ERR"

    run_cmd "$OFS" snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1"
    run_cmd "$OFS" snapshot "$DS@s2"
    assert_rc 0 "$RC" "snapshot $DS@s2"
    run_cmd "$OFS" destroy "$DS"
    assert_rc 1 "$RC" "destroy head with snapshots refused"
    assert_eq "children wording (C parity)" \
        "cannot destroy '$DS': filesystem has children
use '-r' to destroy the following datasets:
$DS@s1
$DS@s2" "$ERR"
    run_cmd "$OFS" destroy -r "$DS"
    assert_rc 0 "$RC" "destroy -r $DS"
    assert_eq "recursive destroy is silent" "" "$OUT"

else
    fail "S03: unknown BACKEND $BACKEND"
fi
