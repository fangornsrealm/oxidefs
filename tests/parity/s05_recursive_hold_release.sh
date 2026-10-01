#!/usr/bin/env bash
# S05 — recursive hold / release (K5 §8 D12/D13): `hold -r <tag> <head>@<snap>`
# / `release -r <tag> <head>@<snap>` (C `zfs_hold` / `zfs_release`,
# `libzfs_dataset.c` `zfs_hold_one` / `zfs_release_one`), probed byte-exact
# on OpenZFS 2.4.4:
#
# - hold: the tag lands on the head snapshot AND every descendant
#   `child@snap` that exists (a descendant without the snapshot is skipped,
#   rc0 silent; a *child-only* snapshot is held fine — the head's missing
#   snapshot is an error only when no node carries it). The kernel check
#   phase is all-or-nothing: already-held is `tag already exists on this
#   dataset` (rc1), naming the *first* held snapshot (the child, when the
#   head is not held).
# - release: each node is classified and the iteration continues; a partial
#   release succeeds silently; an empty release set reports the LAST node's
#   error (head first): not-held (C ESRCH) → `no such tag on this dataset`,
#   snapshot missing (C ENOENT) → `dataset does not exist`.
# - a missing head reads `cannot open '<head>'` (no `@snap` suffix, rc1);
# - a non-snapshot argument is `'<name>' is not a snapshot` (rc1);
# - a `.`-prefixed tag is a HOLD-only command error (C
#   `zfs_do_hold_rele_impl`: message + usage, rc2) — the release side has
#   no such check (a dot-tag release is a plain unheld tag);
# - a held snapshot refuses destroy until released (both the head's and the
#   child's).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/data5"
CHILD="$POOL/data5/b"

held_err() {
    printf "cannot destroy snapshot %s: it's being held. Run 'zfs holds -r %s' to see holders." "$1" "$1"
}

dot_tag_hold_err() {
    # The full C stderr (zfs_main.c: message + `usage(B_FALSE)`, rc2) —
    # probed with cat -A.
    printf "tag may not start with '.'\nusage:\n\thold [-r] <tag> <snapshot> ...\n\nFor the property list, run: zfs set|get\n\nFor the delegated permission list, run: zfs allow|unallow\n\nFor further help on a command or topic, run: zfs help [<topic>]"
}

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'S05 [zfs]\n'

    # fixture: the 2-deep tree
    run_cmd "${SUDO[@]}" zfs create "$DS"
    assert_rc 0 "$RC" "create $DS"
    assert_eq "create is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs create "$CHILD"
    assert_rc 0 "$RC" "create $CHILD"

    run_cmd "${SUDO[@]}" zfs snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1"
    run_cmd "${SUDO[@]}" zfs snapshot "$CHILD@s1"
    assert_rc 0 "$RC" "snapshot $CHILD@s1"

    # 1. hold -r: silent rc0; the hold lands on head AND child (both refuse
    #    destroy while held)
    run_cmd "${SUDO[@]}" zfs hold -r t "$DS@s1"
    assert_rc 0 "$RC" "hold -r t $DS@s1"
    assert_eq "hold -r is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@s1"
    assert_rc 1 "$RC" "held head snapshot destroy refused"
    assert_eq "held head wording (C parity)" "$(held_err "$DS@s1")" "$ERR"
    run_cmd "${SUDO[@]}" zfs destroy "$CHILD@s1"
    assert_rc 1 "$RC" "held child snapshot destroy refused"
    assert_eq "held child wording (C parity)" "$(held_err "$CHILD@s1")" "$ERR"

    # 2. hold -r again: already-held wording (rc1, the first held snapshot
    #    — the head)
    run_cmd "${SUDO[@]}" zfs hold -r t "$DS@s1"
    assert_rc 1 "$RC" "hold -r already held refused"
    assert_eq "already-held wording (C parity)" \
        "cannot hold snapshot '$DS@s1': tag already exists on this dataset" "$ERR"

    # 3. release -r: silent rc0; both snapshots destroyable again
    run_cmd "${SUDO[@]}" zfs release -r t "$DS@s1"
    assert_rc 0 "$RC" "release -r t $DS@s1"
    assert_eq "release -r is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@s1"
    assert_rc 0 "$RC" "head snapshot destroyed after release -r"
    run_cmd "${SUDO[@]}" zfs destroy "$CHILD@s1"
    assert_rc 0 "$RC" "child snapshot destroyed after release -r"
    assert_eq "destroy after release -r is silent" "" "$OUT"

    # 4. release -r of a not-held tag, the child LACKING the snapshot: the
    #    child's ENOENT is the last node's error (rc1)
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1 (recreate)"
    run_cmd "${SUDO[@]}" zfs release -r t "$DS@s1"
    assert_rc 1 "$RC" "release -r not-held refused"
    assert_eq "not-held wording, child-missing (C parity)" \
        "cannot release hold from snapshot '$DS@s1': dataset does not exist" "$ERR"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@s1"
    assert_rc 0 "$RC" "cleanup $DS@s1"

    # 5. head present, snapshot missing (on both nodes)
    run_cmd "${SUDO[@]}" zfs hold -r t "$DS@ghost"
    assert_rc 1 "$RC" "hold -r head-snap-missing refused"
    assert_eq "head-snap-missing hold wording (C parity)" \
        "cannot hold snapshot '$DS@ghost': dataset does not exist" "$ERR"
    run_cmd "${SUDO[@]}" zfs release -r t "$DS@ghost"
    assert_rc 1 "$RC" "release -r head-snap-missing refused"
    assert_eq "head-snap-missing release wording (C parity)" \
        "cannot release hold from snapshot '$DS@ghost': dataset does not exist" "$ERR"

    # 6. head dataset missing: `cannot open '<head>'` (no @snap suffix)
    run_cmd "${SUDO[@]}" zfs hold -r t "$POOL/ghost@s"
    assert_rc 1 "$RC" "hold -r head-missing refused"
    assert_eq "head-missing hold wording (C parity)" \
        "cannot open '$POOL/ghost': dataset does not exist" "$ERR"
    run_cmd "${SUDO[@]}" zfs release -r t "$POOL/ghost@s"
    assert_rc 1 "$RC" "release -r head-missing refused"
    assert_eq "head-missing release wording (C parity)" \
        "cannot open '$POOL/ghost': dataset does not exist" "$ERR"

    # 7. a non-snapshot argument
    run_cmd "${SUDO[@]}" zfs hold -r t "$DS"
    assert_rc 1 "$RC" "hold -r non-snapshot refused"
    assert_eq "non-snapshot hold wording (C parity)" "'$DS' is not a snapshot" "$ERR"
    run_cmd "${SUDO[@]}" zfs release -r t "$DS"
    assert_rc 1 "$RC" "release -r non-snapshot refused"
    assert_eq "non-snapshot release wording (C parity)" "'$DS' is not a snapshot" "$ERR"

    # 8. a `.`-reserved tag: a HOLD-only command error (message + usage,
    #    rc2); the release side has no such check (C
    #    `zfs_do_hold_rele_impl` is `holding`-guarded) — the dot-tag is a
    #    plain unheld name
    run_cmd "${SUDO[@]}" zfs hold -r .x "$DS"
    assert_rc 2 "$RC" "hold -r dot-tag refused"
    assert_eq "dot-tag hold wording (C parity)" "$(dot_tag_hold_err)" "$ERR"
    run_cmd "${SUDO[@]}" zfs release -r .x "$DS"
    assert_rc 1 "$RC" "release -r dot-tag is a plain tag"
    assert_eq "dot-tag release wording (C parity)" "'$DS' is not a snapshot" "$ERR"

    # 9. a descendant without the snapshot is skipped (rc0 silent), both
    #    directions
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@s2"
    assert_rc 0 "$RC" "snapshot $DS@s2 (head only)"
    run_cmd "${SUDO[@]}" zfs hold -r t2 "$DS@s2"
    assert_rc 0 "$RC" "hold -r with a child lacking @s2"
    assert_eq "skip-missing-child hold -r is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs release -r t2 "$DS@s2"
    assert_rc 0 "$RC" "release -r with a child lacking @s2"
    assert_eq "skip-missing-child release -r is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@s2"
    assert_rc 0 "$RC" "cleanup $DS@s2"

    # 10. both snapshots present but not held → the last node's ESRCH
    #     (`no such tag`); a PARTIAL release (the head alone held) succeeds
    #     silently — the child's ESRCH is recorded but not fatal
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1 (recreate)"
    run_cmd "${SUDO[@]}" zfs snapshot "$CHILD@s1"
    assert_rc 0 "$RC" "snapshot $CHILD@s1 (recreate)"
    run_cmd "${SUDO[@]}" zfs release -r .x "$DS@s1"
    assert_rc 1 "$RC" "release -r dot-tag not-held refused"
    assert_eq "not-held wording, both present (C parity)" \
        "cannot release hold from snapshot '$DS@s1': no such tag on this dataset" "$ERR"
    run_cmd "${SUDO[@]}" zfs hold -r t "$DS@s1"
    assert_rc 0 "$RC" "hold -r t (both)"
    run_cmd "${SUDO[@]}" zfs release t "$DS@s1"
    assert_rc 0 "$RC" "release head only (non-recursive)"
    run_cmd "${SUDO[@]}" zfs release -r t "$DS@s1"
    assert_rc 0 "$RC" "release -r partial (child only held)"
    assert_eq "partial release -r is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs destroy "$DS@s1"
    assert_rc 0 "$RC" "cleanup $DS@s1"
    run_cmd "${SUDO[@]}" zfs destroy "$CHILD@s1"
    assert_rc 0 "$RC" "cleanup $CHILD@s1"

    # 11. a CHILD-ONLY snapshot: the head lacks the snapshot — the child is
    #     held, rc0; the re-hold's EEXIST names the CHILD
    run_cmd "${SUDO[@]}" zfs snapshot "$CHILD@s3"
    assert_rc 0 "$RC" "snapshot $CHILD@s3 (child only)"
    run_cmd "${SUDO[@]}" zfs hold -r t3 "$DS@s3"
    assert_rc 0 "$RC" "hold -r with a child-only snapshot"
    assert_eq "child-only hold -r is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs destroy "$CHILD@s3"
    assert_rc 1 "$RC" "held child-only snapshot destroy refused"
    assert_eq "held child-only wording (C parity)" "$(held_err "$CHILD@s3")" "$ERR"
    run_cmd "${SUDO[@]}" zfs hold -r t3 "$DS@s3"
    assert_rc 1 "$RC" "child-only re-hold refused"
    assert_eq "child-only already-held names the child (C parity)" \
        "cannot hold snapshot '$CHILD@s3': tag already exists on this dataset" "$ERR"
    run_cmd "${SUDO[@]}" zfs release -r t3 "$DS@s3"
    assert_rc 0 "$RC" "release -r child-only"
    assert_eq "child-only release -r is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs destroy "$CHILD@s3"
    assert_rc 0 "$RC" "cleanup $CHILD@s3"

    # teardown
    run_cmd "${SUDO[@]}" zfs destroy -r "$DS"
    assert_rc 0 "$RC" "destroy -r $DS"
    assert_eq "recursive destroy is silent" "" "$OUT"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'S05 [oxide]\n'

    run_cmd "$OFS" create "$DS"
    assert_rc 0 "$RC" "create $DS"
    assert_eq "create is silent" "" "$OUT"
    run_cmd "$OFS" create "$CHILD"
    assert_rc 0 "$RC" "create $CHILD"

    run_cmd "$OFS" snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1"
    run_cmd "$OFS" snapshot "$CHILD@s1"
    assert_rc 0 "$RC" "snapshot $CHILD@s1"

    run_cmd "$OFS" hold -r t "$DS@s1"
    assert_rc 0 "$RC" "hold -r t $DS@s1"
    assert_eq "hold -r is silent" "" "$OUT"
    run_cmd "$OFS" destroy "$DS@s1"
    assert_rc 1 "$RC" "held head snapshot destroy refused"
    assert_eq "held head wording (C parity)" "$(held_err "$DS@s1")" "$ERR"
    run_cmd "$OFS" destroy "$CHILD@s1"
    assert_rc 1 "$RC" "held child snapshot destroy refused"
    assert_eq "held child wording (C parity)" "$(held_err "$CHILD@s1")" "$ERR"

    run_cmd "$OFS" hold -r t "$DS@s1"
    assert_rc 1 "$RC" "hold -r already held refused"
    assert_eq "already-held wording (C parity)" \
        "cannot hold snapshot '$DS@s1': tag already exists on this dataset" "$ERR"

    run_cmd "$OFS" release -r t "$DS@s1"
    assert_rc 0 "$RC" "release -r t $DS@s1"
    assert_eq "release -r is silent" "" "$OUT"
    run_cmd "$OFS" destroy "$DS@s1"
    assert_rc 0 "$RC" "head snapshot destroyed after release -r"
    run_cmd "$OFS" destroy "$CHILD@s1"
    assert_rc 0 "$RC" "child snapshot destroyed after release -r"
    assert_eq "destroy after release -r is silent" "" "$OUT"

    run_cmd "$OFS" snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1 (recreate)"
    run_cmd "$OFS" release -r t "$DS@s1"
    assert_rc 1 "$RC" "release -r not-held refused"
    assert_eq "not-held wording, child-missing (C parity)" \
        "cannot release hold from snapshot '$DS@s1': dataset does not exist" "$ERR"
    run_cmd "$OFS" destroy "$DS@s1"
    assert_rc 0 "$RC" "cleanup $DS@s1"

    run_cmd "$OFS" hold -r t "$DS@ghost"
    assert_rc 1 "$RC" "hold -r head-snap-missing refused"
    assert_eq "head-snap-missing hold wording (C parity)" \
        "cannot hold snapshot '$DS@ghost': dataset does not exist" "$ERR"
    run_cmd "$OFS" release -r t "$DS@ghost"
    assert_rc 1 "$RC" "release -r head-snap-missing refused"
    assert_eq "head-snap-missing release wording (C parity)" \
        "cannot release hold from snapshot '$DS@ghost': dataset does not exist" "$ERR"

    run_cmd "$OFS" hold -r t "$POOL/ghost@s"
    assert_rc 1 "$RC" "hold -r head-missing refused"
    assert_eq "head-missing hold wording (C parity)" \
        "cannot open '$POOL/ghost': dataset does not exist" "$ERR"
    run_cmd "$OFS" release -r t "$POOL/ghost@s"
    assert_rc 1 "$RC" "release -r head-missing refused"
    assert_eq "head-missing release wording (C parity)" \
        "cannot open '$POOL/ghost': dataset does not exist" "$ERR"

    run_cmd "$OFS" hold -r t "$DS"
    assert_rc 1 "$RC" "hold -r non-snapshot refused"
    assert_eq "non-snapshot hold wording (C parity)" "'$DS' is not a snapshot" "$ERR"
    run_cmd "$OFS" release -r t "$DS"
    assert_rc 1 "$RC" "release -r non-snapshot refused"
    assert_eq "non-snapshot release wording (C parity)" "'$DS' is not a snapshot" "$ERR"

    run_cmd "$OFS" hold -r .x "$DS"
    assert_rc 2 "$RC" "hold -r dot-tag refused"
    assert_eq "dot-tag hold wording (C parity)" "$(dot_tag_hold_err)" "$ERR"
    run_cmd "$OFS" release -r .x "$DS"
    assert_rc 1 "$RC" "release -r dot-tag is a plain tag"
    assert_eq "dot-tag release wording (C parity)" "'$DS' is not a snapshot" "$ERR"

    run_cmd "$OFS" snapshot "$DS@s2"
    assert_rc 0 "$RC" "snapshot $DS@s2 (head only)"
    run_cmd "$OFS" hold -r t2 "$DS@s2"
    assert_rc 0 "$RC" "hold -r with a child lacking @s2"
    assert_eq "skip-missing-child hold -r is silent" "" "$OUT"
    run_cmd "$OFS" release -r t2 "$DS@s2"
    assert_rc 0 "$RC" "release -r with a child lacking @s2"
    assert_eq "skip-missing-child release -r is silent" "" "$OUT"
    run_cmd "$OFS" destroy "$DS@s2"
    assert_rc 0 "$RC" "cleanup $DS@s2"

    run_cmd "$OFS" snapshot "$DS@s1"
    assert_rc 0 "$RC" "snapshot $DS@s1 (recreate)"
    run_cmd "$OFS" snapshot "$CHILD@s1"
    assert_rc 0 "$RC" "snapshot $CHILD@s1 (recreate)"
    run_cmd "$OFS" release -r .x "$DS@s1"
    assert_rc 1 "$RC" "release -r dot-tag not-held refused"
    assert_eq "not-held wording, both present (C parity)" \
        "cannot release hold from snapshot '$DS@s1': no such tag on this dataset" "$ERR"
    run_cmd "$OFS" hold -r t "$DS@s1"
    assert_rc 0 "$RC" "hold -r t (both)"
    run_cmd "$OFS" release t "$DS@s1"
    assert_rc 0 "$RC" "release head only (non-recursive)"
    run_cmd "$OFS" release -r t "$DS@s1"
    assert_rc 0 "$RC" "release -r partial (child only held)"
    assert_eq "partial release -r is silent" "" "$OUT"
    run_cmd "$OFS" destroy "$DS@s1"
    assert_rc 0 "$RC" "cleanup $DS@s1"
    run_cmd "$OFS" destroy "$CHILD@s1"
    assert_rc 0 "$RC" "cleanup $CHILD@s1"

    run_cmd "$OFS" snapshot "$CHILD@s3"
    assert_rc 0 "$RC" "snapshot $CHILD@s3 (child only)"
    run_cmd "$OFS" hold -r t3 "$DS@s3"
    assert_rc 0 "$RC" "hold -r with a child-only snapshot"
    assert_eq "child-only hold -r is silent" "" "$OUT"
    run_cmd "$OFS" destroy "$CHILD@s3"
    assert_rc 1 "$RC" "held child-only snapshot destroy refused"
    assert_eq "held child-only wording (C parity)" "$(held_err "$CHILD@s3")" "$ERR"
    run_cmd "$OFS" hold -r t3 "$DS@s3"
    assert_rc 1 "$RC" "child-only re-hold refused"
    assert_eq "child-only already-held names the child (C parity)" \
        "cannot hold snapshot '$CHILD@s3': tag already exists on this dataset" "$ERR"
    run_cmd "$OFS" release -r t3 "$DS@s3"
    assert_rc 0 "$RC" "release -r child-only"
    assert_eq "child-only release -r is silent" "" "$OUT"
    run_cmd "$OFS" destroy "$CHILD@s3"
    assert_rc 0 "$RC" "cleanup $CHILD@s3"

    run_cmd "$OFS" destroy -r "$DS"
    assert_rc 0 "$RC" "destroy -r $DS"
    assert_eq "recursive destroy is silent" "" "$OUT"

else
    fail "S05: unknown BACKEND $BACKEND"
fi
