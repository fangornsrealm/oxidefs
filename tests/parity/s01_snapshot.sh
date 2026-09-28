#!/usr/bin/env bash
# S01 — snapshot (K5): create (silent); the snapshot's `zfs list` row
# (AVAIL / USEDSNAP / USEDREFRESERV render `-`); duplicate / missing head /
# no tag / multi-`@` (pinned OpenZFS wordings); a hold blocks the snapshot's
# destroy (the held wording); release unblocks it.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# C `zfs snapshot` usage text (stderr with rc 2; probed from live OpenZFS —
# the `snapshot` line is tab-indented).
SNAP_USAGE=$'usage:\n\tsnapshot [-r] [-o property=value] ... <filesystem|volume>@<snap> ...\n\nFor the property list, run: zfs set|get\n\nFor the delegated permission list, run: zfs allow|unallow\n\nFor further help on a command or topic, run: zfs help [<topic>]'

DS="$POOL/dsnap"
SNAP="$DS@s1"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'S01 [zfs]\n'

    run_cmd "${SUDO[@]}" zfs create "$DS"
    assert_rc 0 "$RC" "create $DS"
    assert_eq "create is silent" "" "$OUT"

    # snapshot: silent on success
    run_cmd "${SUDO[@]}" zfs snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    assert_eq "snapshot is silent" "" "$OUT"

    # list: the snapshot row renders AVAIL / USEDSNAP / USEDREFRESERV as `-`
    run_cmd "${SUDO[@]}" zfs list -o name,type,used,avail,usedsnap,usedrefreserv "$DS" "$SNAP"
    assert_rc 0 "$RC" "list $DS $SNAP"
    # The size mask must keep at least one unit character (`KMGTPE`) or a
    # `B` — a bare digit run (the snapshot tag `s1`) must not be masked.
    NORM_OUT="$(printf '%s\n' "$OUT" \
        | sed -e 's/[0-9][0-9.]*[KMGTPE]/N/g' -e 's/[0-9][0-9.]*B/N/g' -e 's/[[:space:]]\{1,\}/ /g')"
    EXPECTED="NAME TYPE USED AVAIL USEDSNAP USEDREFRESERV
$DS filesystem N N N N
$SNAP snapshot N - - -"
    assert_eq "snapshot list row (C parity)" "$EXPECTED" "$NORM_OUT"

    # duplicate
    run_cmd "${SUDO[@]}" zfs snapshot "$SNAP"
    assert_rc 1 "$RC" "duplicate snapshot refused"
    assert_eq "duplicate snapshot wording (C parity)" \
        "cannot create snapshot '$SNAP': dataset already exists" "$ERR"

    # missing head: cannot-open + usage, rc 2
    run_cmd "${SUDO[@]}" zfs snapshot "$POOL/ghost@s1"
    assert_rc 2 "$RC" "missing head refused"
    assert_eq "missing-head wording (C parity)" \
        "cannot open '$POOL/ghost': dataset does not exist
$SNAP_USAGE" "$ERR"

    # no tag: usage only, rc 2
    run_cmd "${SUDO[@]}" zfs snapshot "$DS"
    assert_rc 2 "$RC" "no-tag usage"
    assert_eq "no-tag usage text (C parity)" "$SNAP_USAGE" "$ERR"

    # multi-`: pinned wording
    run_cmd "${SUDO[@]}" zfs snapshot "$DS@a@b"
    assert_rc 1 "$RC" "multi-@ refused"
    assert_eq "multi-@ wording (C parity)" \
        "cannot create snapshot '$DS@a@b': multiple '@' and/or '#' delimiters in name" "$ERR"

    # a hold blocks the snapshot's destroy (the held wording)
    run_cmd "${SUDO[@]}" zfs hold t "$SNAP"
    assert_rc 0 "$RC" "hold tag t"
    run_cmd "${SUDO[@]}" zfs destroy "$SNAP"
    assert_rc 1 "$RC" "held snapshot destroy refused"
    assert_eq "held snapshot wording (C parity)" \
        "cannot destroy snapshot $SNAP: it's being held. Run 'zfs holds -r $SNAP' to see holders." "$ERR"
    run_cmd "${SUDO[@]}" zfs release t "$SNAP"
    assert_rc 0 "$RC" "release tag t"
    run_cmd "${SUDO[@]}" zfs destroy "$SNAP"
    assert_rc 0 "$RC" "snapshot destroy after release"
    assert_eq "snapshot destroy is silent" "" "$OUT"

    # cleanup
    run_cmd "${SUDO[@]}" zfs destroy "$DS"
    assert_rc 0 "$RC" "destroy $DS"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'S01 [oxide]\n'

    run_cmd "$OFS" create "$DS"
    assert_rc 0 "$RC" "create $DS"
    assert_eq "create is silent" "" "$OUT"

    run_cmd "$OFS" snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    assert_eq "snapshot is silent" "" "$OUT"

    run_cmd "$OFS" list -o name,type,used,avail,usedsnap,usedrefreserv "$DS" "$SNAP"
    assert_rc 0 "$RC" "list $DS $SNAP"
    # The size mask must keep at least one unit character (`KMGTPE`) or a
    # `B` — a bare digit run (the snapshot tag `s1`) must not be masked.
    NORM_OUT="$(printf '%s\n' "$OUT" \
        | sed -e 's/[0-9][0-9.]*[KMGTPE]/N/g' -e 's/[0-9][0-9.]*B/N/g' -e 's/[[:space:]]\{1,\}/ /g')"
    EXPECTED="NAME TYPE USED AVAIL USEDSNAP USEDREFRESERV
$DS filesystem N N N N
$SNAP snapshot N - - -"
    assert_eq "snapshot list row (C parity)" "$EXPECTED" "$NORM_OUT"

    run_cmd "$OFS" snapshot "$SNAP"
    assert_rc 1 "$RC" "duplicate snapshot refused"
    assert_eq "duplicate snapshot wording (C parity)" \
        "cannot create snapshot '$SNAP': dataset already exists" "$ERR"

    run_cmd "$OFS" snapshot "$POOL/ghost@s1"
    assert_rc 2 "$RC" "missing head refused"
    assert_eq "missing-head wording (C parity)" \
        "cannot open '$POOL/ghost': dataset does not exist
$SNAP_USAGE" "$ERR"

    run_cmd "$OFS" snapshot "$DS"
    assert_rc 2 "$RC" "no-tag usage"
    assert_eq "no-tag usage text (C parity)" "$SNAP_USAGE" "$ERR"

    run_cmd "$OFS" snapshot "$DS@a@b"
    assert_rc 1 "$RC" "multi-@ refused"
    assert_eq "multi-@ wording (C parity)" \
        "cannot create snapshot '$DS@a@b': multiple '@' and/or '#' delimiters in name" "$ERR"

    run_cmd "$OFS" hold t "$SNAP"
    assert_rc 0 "$RC" "hold tag t"
    run_cmd "$OFS" destroy "$SNAP"
    assert_rc 1 "$RC" "held snapshot destroy refused"
    assert_eq "held snapshot wording (C parity)" \
        "cannot destroy snapshot $SNAP: it's being held. Run 'zfs holds -r $SNAP' to see holders." "$ERR"
    run_cmd "$OFS" release t "$SNAP"
    assert_rc 0 "$RC" "release tag t"
    run_cmd "$OFS" destroy "$SNAP"
    assert_rc 0 "$RC" "snapshot destroy after release"
    assert_eq "snapshot destroy is silent" "" "$OUT"

    run_cmd "$OFS" destroy "$DS"
    assert_rc 0 "$RC" "destroy $DS"

else
    fail "S01: unknown BACKEND $BACKEND"
fi
