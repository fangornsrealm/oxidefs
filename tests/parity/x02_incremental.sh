#!/usr/bin/env bash
# X02 — incremental send → receive (harness §2 / K6-12).
#
# Protocol (zfs branch; live-verified reliable 30/30 across fresh pools):
#   1. src: write a.bin, snapshot @s1, then write b.bin (the incremental
#      delta, *before* the base send — see the note below on ordering).
#   2. base  = `zfs send --replicate src@s1`  (compound stream; it carries
#      the from-snapshot so the received target ends up with `dst@s1` whose
#      GUID matches `src@s1` — the anchor the receiver needs).
#   3. dst   = `zfs receive dst < base`  (fresh target + dst@s1).
#   4. `zfs rollback dst dst@s1`  — deterministically puts the target's head
#      *at* the base snapshot (head and snapshot share the root block).
#   5. delta = `zfs send -i src@s1 src`  (the s1→head incremental stream).
#   6. `zfs receive dst < delta`  — applies onto dst, whose from-snapshot
#      (dst@s1) is the most recent and unmodified state.
#   7. Assert the *received state* (a.bin AND b.bin md5s), never just the rc
#      (a non-matching GUID would silently no-op: rc 0, 0 bytes received).
#
# WHY the rollback (the C gate, dmu_recv.c recv_begin_check, ZFS 2.4.4):
#   An incremental receive is refused with ETXTBSY ("destination has been
#   modified since most recent snapshot") when, walking the target's
#   snapshot chain, it finds the from-snapshot (ds_guid == drr_fromguid, and
#   it must be in the target's *own* dir) but `dsl_dataset_modified_since_snap
#   (dst, snap)` is true. That test is true when the target head's root-block
#   birth txg > the snapshot's ds_creation_txg *and* the objset meta-dnodes
#   differ. A `--replicate` receive lays out the head and its snapshot as
#   distinct objsets and assigns those txgs relative to the pool's live txg,
#   so the head is (non-deterministically) "modified since" its own snapshot
#   — observed flapping between PASS and ETXTBSY across pools. The rollback
#   coalesces the head onto the snapshot (shared root block ⇒ head birth ≤
#   snap creation_txg, meta-dnodes shared), making the gate pass
#   deterministically. A locally-created from-snapshot (fresh GUID) would not
#   match drr_fromguid at all — the receiver there no-ops (rc 0, 0 bytes) or
#   refuses ENODEV, which is why this driver asserts the received state.
#
# `--replicate` requires a `@snap` target ("Unsupported flag with filesystem
# or bookmark" on a bare filesystem). The oxide branch is a documented SKIP:
# the engine has no incremental *receive* (K5/K6-5/6: replaying a delta into an
# existing dataset), so the full send→receive round-trip cannot run. The
# The `--from` *send* half is implemented (K6-13 send side), and the
# *receive* half landed in K6-13 slice 2 (replay a delta onto an existing
# head; the target's most-recent snapshot must be the delta's anchor). The
# oxide branch below runs the same-backend delta round-trip; cross-backend
# receive is K8a-gated (ZPL layout).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/isrc"
CP="$POOL/idst"
SNAP="$DS@s1"
INIT="$WORK/x2-init.stream"
DELTA="$WORK/x2-delta.stream"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    MP="$ALTROOT/$DS"
    printf 'X02 [zfs]\n'

    run_cmd "${SUDO[@]}" zfs create "$DS"
    assert_rc 0 "$RC" "create $DS"
    run_cmd "${SUDO[@]}" cp "$WORK/ref4k.bin" "$MP/a.bin"
    assert_rc 0 "$RC" "write a.bin (4 KiB)"
    run_cmd "${SUDO[@]}" zfs snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    # The incremental data is written *before* the base send: the base stream
    # then carries the head at s1's state, and (below) the rollback pins the
    # target there deterministically.
    run_cmd "${SUDO[@]}" cp "$WORK/ref2k.bin" "$MP/b.bin"
    assert_rc 0 "$RC" "write b.bin (2 KiB) — the s1→head delta"
    run_cmd "${SUDO[@]}" zfs unmount "$DS"
    assert_rc 0 "$RC" "unmount before send"

    # Step 1 — the replicate base stream (carries the from-snapshot, the GUID
    # anchor the receiver needs for the -i delta).
    "${SUDO[@]}" zfs send --replicate "$SNAP" > "$INIT" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "send --replicate $SNAP > init stream"
    [ -s "$INIT" ] || fail "replicate send produced an empty stream"

    OUT=$("${SUDO[@]}" zfs receive "$CP" < "$INIT" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the init stream into a fresh $CP"

    MP_COPY="$ALTROOT/$CP"
    assert_eq "a.bin parity after the init stream" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$MP_COPY/a.bin")"
    run_cmd "${SUDO[@]}" zfs list -o name,type -t snapshot "$CP"
    assert_rc 0 "$RC" "list the target's snapshots"
    LIST_OUT="$(printf '%s\n' "$OUT" | sed -e 's/[[:space:]]\{1,\}/ /g')"
    assert_contains "the replicate established $CP@s1" "$CP@s1 snapshot" "$LIST_OUT"

    # Step 2 — pin the target head onto its base snapshot so the C
    # "modified since" gate (dsl_dataset_modified_since_snap) passes
    # deterministically, independent of the replicate receive's txg layout.
    run_cmd "${SUDO[@]}" zfs rollback "$CP@s1"
    assert_rc 0 "$RC" "rollback $CP onto $CP@s1 (deterministic 'at base' state)"

    # Step 3 — the `-i` delta (from-snapshot anchored; applies onto dst@s1).
    "${SUDO[@]}" zfs send -i "$SNAP" "$DS" > "$DELTA" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "send -i $SNAP $DS > delta stream"
    [ -s "$DELTA" ] || fail "incremental send produced an empty stream"

    "${SUDO[@]}" zfs receive "$CP" < "$DELTA" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the delta into $CP"

    # State (not just rc): the delta applied AND the base survived — this
    # catches the non-matching-GUID silent no-op (rc 0, 0 bytes received).
    assert_eq "b.bin parity after the delta" "$(md5of "$WORK/ref2k.bin")" "$(md5of "$MP_COPY/b.bin")"
    assert_eq "a.bin still present" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$MP_COPY/a.bin")"

    # Negative pin — a delta into a target without the from-snapshot is
    # refused (the pinned C wording).
    OUT=$("${SUDO[@]}" zfs receive "$POOL/ifresh" < "$DELTA" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 1 "$RC" "delta into a target without the from-snapshot refused"
    assert_eq "negative wording (C parity)" \
        "cannot receive incremental stream: destination '$POOL/ifresh' does not exist" "$ERR"

    run_cmd "${SUDO[@]}" zfs destroy -r "$CP"
    assert_rc 0 "$RC" "destroy -r $CP (the @--head-- snapshots)"
    run_cmd "${SUDO[@]}" zfs destroy -r "$DS"
    assert_rc 0 "$RC" "destroy -r $DS (with its $SNAP)"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'X02 [oxide]\n'

    # Same-backend delta round-trip (K6-13 slice 2): the head itself is the
    # receive target — its most-recent snapshot (@s1) is the delta's anchor,
    # the only fixture that passes the engine's guid gate (a second head's
    # locally-created snapshot carries a fresh guid, which the engine refuses
    # exactly as C does — pinned below). No C rollback trick is needed: this
    # engine has no `dsl_dataset_modified_since_snap` gate to defeat (the
    # C `ETXTBSY` "modified since" check is a documented engine limitation —
    # the head's birth txg is not tracked).
    run_cmd "$OFS" create "$DS"
    assert_rc 0 "$RC" "create $DS"
    run_cmd "$OFS" fs format "$DS" --size 64M
    assert_rc 0 "$RC" "format $DS"
    run_cmd "$OFS" fs create "$DS" a.bin
    assert_rc 0 "$RC" "create a.bin"
    run_cmd "$OFS" fs write "$DS" a.bin --file "$WORK/ref4k.bin"
    assert_rc 0 "$RC" "write a.bin (4 KiB) — the base"
    run_cmd "$OFS" snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    run_cmd "$OFS" fs create "$DS" b.bin
    assert_rc 0 "$RC" "create b.bin"
    run_cmd "$OFS" fs write "$DS" b.bin --file "$WORK/ref2k.bin"
    assert_rc 0 "$RC" "write b.bin (2 KiB) — the s1→head delta"

    # The `-i` delta stream (from-snapshot anchored).
    run_cmd "$OFS" send "$DS" --from "$SNAP" -o "$DELTA"
    assert_rc 0 "$RC" "send --from $SNAP -o delta stream"
    [ -s "$DELTA" ] || fail "incremental send produced an empty stream"

    # The delta applies onto the head (silent on success).
    OUT=$("$OFS" receive --target "$DS" -i "$DELTA" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the delta into $DS"
    assert_eq "receive is silent (stdout)" "" "$OUT"
    assert_eq "receive is silent (stderr)" "" "$ERR"

    # State (not just rc): the base survived AND the delta is present.
    "$OFS" fs read "$DS" a.bin > "$WORK/x2-a.bin" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "fs read $DS/a.bin"
    "$OFS" fs read "$DS" b.bin > "$WORK/x2-b.bin" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "fs read $DS/b.bin"
    assert_eq "a.bin parity after the delta" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$WORK/x2-a.bin")"
    assert_eq "b.bin parity after the delta" "$(md5of "$WORK/ref2k.bin")" "$(md5of "$WORK/x2-b.bin")"

    # Negative pin — a delta into an absent target is refused (the pinned C
    # wording, live-verified in the zfs branch).
    OUT=$("$OFS" receive --target "$POOL/ifresh" -i "$DELTA" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 1 "$RC" "delta into an absent target refused"
    assert_eq "absent-target wording (C parity)" \
        "cannot receive incremental stream: destination '$POOL/ifresh' does not exist" "$ERR"

    # Negative pin — a second head whose most-recent snapshot is local (a
    # fresh guid) is refused (the pinned C wording).
    run_cmd "$OFS" create "$CP"
    assert_rc 0 "$RC" "create $CP"
    run_cmd "$OFS" fs format "$CP" --size 64M
    assert_rc 0 "$RC" "format $CP"
    run_cmd "$OFS" snapshot "$CP@s1"
    assert_rc 0 "$RC" "snapshot $CP@s1 (a local, fresh guid)"
    OUT=$("$OFS" receive --target "$CP" -i "$DELTA" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 1 "$RC" "delta into a mismatched-anchor target refused"
    assert_eq "mismatched-anchor wording (C parity)" \
        "cannot receive incremental stream: most recent snapshot of $CP does not match incremental source" "$ERR"

    run_cmd "$OFS" destroy -r "$CP"
    assert_rc 0 "$RC" "destroy -r $CP"
    run_cmd "$OFS" destroy -r "$DS"
    assert_rc 0 "$RC" "destroy -r $DS (with its $SNAP)"

else
    fail "X02: unknown BACKEND $BACKEND"
fi
