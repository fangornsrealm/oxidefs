#!/usr/bin/env bash
# X02 — incremental send → receive (harness §2 / K6-12).
#
# Protocol (zfs branch):
#   1. src: write a.bin, snapshot @s1, then write b.bin (the s1→head delta).
#   2. base  = `zfs send --replicate src@s1`  (carries the from-snapshot so
#      the received target ends up with `dst@s1` whose GUID matches `src@s1`
#      — the anchor the receiver needs for the `-i` delta).
#   3. dst   = `zfs receive dst < base`  (fresh target + dst@s1).
#   4. delta = `zfs send -i src@s1 src`  (the s1→head incremental stream).
#   5. `zfs receive dst < delta`  — applies onto dst, whose from-snapshot
#      (dst@s1) is the anchor the receiver matched by GUID.
#   6. Assert the *received state* (a.bin AND b.bin md5s), never just the rc
#      (a non-matching GUID would silently no-op: rc 0, 0 bytes received).
#
# WHY a DEDICATED FRESH SCRATCH POOL + BOUNDED RETRY (not the shared $POOL):
#   An incremental receive is refused with ETXTBSY ("destination has been
#   modified since most recent snapshot") when `dsl_dataset_modified_since_snap
#   (dst, dst@s1)` is true (module/zfs/dsl_dataset.c:2940). That test is true
#   when the target head's root-block *birth* txg > the from-snapshot's
#   `ds_creation_txg` *and* the two objsets' meta-dnodes differ. A
#   `--replicate` receive lays the head and its from-snapshot out as DISTINCT
#   objsets (same content, different root objects), so the meta-dnode
#   comparison always differs and the gate reduces to the txg ordering,
#   `birth(head) > creation(dst@s1)`.
#   The replicate receive creates the head, then its from-snapshot, then
#   re-writes the head to the stream's to-state. Whether that final head write
#   lands in the *same* txg as the snapshot creation (gate passes: birth ==
#   creation) or a *later* txg (gate fails: birth > creation) depends on how
#   the kernel batches those transactions — a live system that has been busy
#   (background sync / ARC / the harness's prior D/S/X activity on the shared
#   pool) splits them across txgs → ETXTBSY; a quiesced system batches them →
#   the gate passes. Empirically: 28/28 clean-system passes, but 3/3 failures
#   in the harness context (`run.sh --backend=zfs`) and a 100 % failure once
#   the system is dirty.
#   A `zfs rollback dst dst@s1` does NOT fix it: after the replicate receive
#   the head is already *at* dst@s1's state, so the rollback is a no-op and
#   never unifies the two objsets (the meta-dnode comparison still differs).
#   The flake is C-vs-C (the zfs branch runs zero Rust) and is NOT a parity
#   regression — it is this C build's txg-batching sensitivity to system
#   activity.
#   The fix (three layers, strongest first):
#   (1) PIN THE SYNC-THREAD CADENCE — raise the zfs_txg_timeout module
#       parameter (global, root-writable) to 60s for the duration of this
#       test and restore the original value on exit. The pool sync thread
#       fires on that cadence (module/zfs/txg.c:533: `timeout =
#       zfs_txg_timeout * hz`) and is the agent that splits the replicate
#       receive's sub-transactions across txgs. With a 60s window — far
#       longer than this test runs — the receive's transactions
#       deterministically batch into one txg (birth(head) == creation of
#       dst@s1, the gate passes) instead of depending on how busy the
#       system is. This converts the flake from "depends on system
#       activity" to "cannot fire in-window".
#   (2) DEDICATED FRESH POOL (like P07–P09) — resets the pool's txg
#       accounting and isolates X02 from the harness $POOL's activity.
#   (3) BOUNDED RETRY of the whole setup on a fresh pool (≤N attempts,
#       sync + settle between) — the safety net for *forced* syncs the
#       tunable does not cover (a global sync(2) from another process,
#       memory-pressure syncs). The shared $POOL is left untouched.
#
# The oxide branch is a same-backend delta round-trip (K6-13 slice 2): the head
# itself is the receive target — its most-recent snapshot (@s1) is the delta's
# anchor. The engine has no `dsl_dataset_modified_since_snap` gate to defeat
# (it does not track the head's birth txg), so it needs no scratch pool.
# Cross-backend receive is K8a-gated (ZPL layout).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

INIT="$WORK/x2-init.stream"
DELTA="$WORK/x2-delta.stream"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    # ── dedicated fresh scratch pool (see the header note) ──────────────────
    XTANK="x02tank"
    XDEV="$WORK/x02.img"
    XLO=""
    DS="$XTANK/isrc"
    CP="$XTANK/idst"
    SNAP="$DS@s1"
    MP="$ALTROOT/$DS"
    MP_COPY="$ALTROOT/$CP"

    # ── pin the sync-thread cadence (the C txg-batching flake, header note) ─
    # The pool sync thread fires every zfs_txg_timeout seconds (txg.c:533);
    # a firing between the replicate receive's sub-transactions is what
    # splits them across txgs and arms the ETXTBSY gate. Raise the (global,
    # root-only) module parameter for the duration of this test so the
    # periodic sync cannot fire inside the critical window, restore the
    # original value on exit. The bounded retry (below) remains the safety
    # net for *forced* syncs this tunable does not cover (global sync(2),
    # memory pressure). Degrades gracefully (retry-only) when the parameter
    # is absent or not writable.
    X02_TXG_FILE="/sys/module/zfs/parameters/zfs_txg_timeout"
    X02_TXG_ORIG=""
    x02_restore_txg_timeout() {
        if [ -n "$X02_TXG_ORIG" ]; then
            "${SUDO[@]}" sh -c "echo $X02_TXG_ORIG > $X02_TXG_FILE" 2>/dev/null || true
        fi
        X02_TXG_ORIG=""
    }
    X02_TXG_WAS="$(cat "$X02_TXG_FILE" 2>/dev/null)"
    case "$X02_TXG_WAS" in ''|*[!0-9]*) X02_TXG_WAS="" ;; esac
    if [ -n "$X02_TXG_WAS" ] &&
        "${SUDO[@]}" sh -c "echo 60 > $X02_TXG_FILE" 2>/dev/null &&
        [ "$(cat "$X02_TXG_FILE" 2>/dev/null)" = 60 ]; then
        X02_TXG_ORIG="$X02_TXG_WAS"
        printf '  [x02 zfs_txg_timeout pinned to 60s (was %ss) for this test; restored on exit]\n' "$X02_TXG_WAS"
    fi

    x02_tear_down() {
        "${SUDO[@]}" zfs destroy -r "$XTANK" 2>/dev/null || true
        "${SUDO[@]}" zpool destroy "$XTANK" 2>/dev/null || true
        [ -n "$XLO" ] && "${SUDO[@]}" losetup -d "$XLO" 2>/dev/null || true
        XLO=""
        rm -f "$XDEV" 2>/dev/null || true
    }
    x02_on_exit() {
        x02_restore_txg_timeout
        x02_tear_down
    }
    trap x02_on_exit EXIT

    printf 'X02 [zfs]\n'

    # The C txg-batching flake (header note) is per-receive and
    # environment-sensitive. The sync-thread cadence is pinned above (the
    # deterministic control) and a fresh pool resets the txg accounting; the
    # settle (sync + wait) between attempts lets background ZFS activity
    # quiesce. Retry the whole setup on a fresh pool, up to N attempts —
    # the safety net for forced syncs outside our control. Only the delta
    # receive (the known flaky gate) is retried — a non-zero rc on any other
    # step is a real error and fails immediately.
    MAX_ATTEMPTS=5
    DELTA_OK=0
    for ATTEMPT in $(seq 1 "$MAX_ATTEMPTS"); do
        printf '  [x02 attempt %d/%d]\n' "$ATTEMPT" "$MAX_ATTEMPTS"

        # Fresh pool each attempt (resets the txg accounting to a clean state).
        x02_tear_down
        run_cmd dd if=/dev/zero of="$XDEV" bs=1M count=64 status=none
        assert_rc 0 "$RC" "x02 scratch backing file (64 MiB)"
        XLO="$("${SUDO[@]}" losetup -f --show "$XDEV")" || fail "losetup for the x02 scratch pool"
        run_cmd "${SUDO[@]}" zpool create -o altroot="$ALTROOT" "$XTANK" "$XLO"
        assert_rc 0 "$RC" "create the x02 scratch pool (fresh — controls the C txg-ordering gate)"

        run_cmd "${SUDO[@]}" zfs create "$DS"
        assert_rc 0 "$RC" "create $DS"
        run_cmd "${SUDO[@]}" cp "$WORK/ref4k.bin" "$MP/a.bin"
        assert_rc 0 "$RC" "write a.bin (4 KiB)"
        run_cmd "${SUDO[@]}" zfs snapshot "$SNAP"
        assert_rc 0 "$RC" "snapshot $SNAP"
        # The incremental data is written *before* the base send: the base
        # stream then carries the head at s1's state.
        run_cmd "${SUDO[@]}" cp "$WORK/ref2k.bin" "$MP/b.bin"
        assert_rc 0 "$RC" "write b.bin (2 KiB) — the s1→head delta"
        # Flush the buffered cp writes before unmounting: a race where the
        # write is still in the kernel write cache makes `zfs unmount` report
        # "pool or dataset is busy" (observed 1/8 under a tight loop).
        sync
        run_cmd "${SUDO[@]}" zfs unmount "$DS"
        assert_rc 0 "$RC" "unmount before send"

        # Step 1 — the replicate base stream (carries the from-snapshot, the
        # GUID anchor the receiver needs for the -i delta).
        "${SUDO[@]}" zfs send --replicate "$SNAP" > "$INIT" 2> "$WORK/err.txt"
        RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send --replicate $SNAP > init stream"
        [ -s "$INIT" ] || fail "replicate send produced an empty stream"

        OUT=$("${SUDO[@]}" zfs receive "$CP" < "$INIT" 2> "$WORK/err.txt")
        RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "receive the init stream into a fresh $CP"

        # Step 2 — the `-i` delta (from-snapshot anchored; applies onto dst@s1).
        "${SUDO[@]}" zfs send -i "$SNAP" "$DS" > "$DELTA" 2> "$WORK/err.txt"
        RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send -i $SNAP $DS > delta stream"
        [ -s "$DELTA" ] || fail "incremental send produced an empty stream"

        # The delta receive is the flaky gate (ETXTBSY). On refusal, tear down
        # and retry on a fresh pool (below).
        if "${SUDO[@]}" zfs receive "$CP" < "$DELTA" 2> "$WORK/err.txt"; then
            ok "receive the delta into $CP (attempt $ATTEMPT)"
            DELTA_OK=1
            break
        fi
        ERR="$(cat "$WORK/err.txt")"
        printf '  delta receive refused (attempt %d/%d): %s\n' "$ATTEMPT" "$MAX_ATTEMPTS" "$ERR"
        # Settle: flush and let background ZFS activity quiesce so the next
        # fresh pool lands on a clean txg-batching moment.
        x02_tear_down
        sync
        sleep 2
    done
    if [ "$DELTA_OK" != 1 ]; then
        x02_tear_down
        fail "receive the delta into $CP: $MAX_ATTEMPTS fresh-pool attempts all refused (stderr: $ERR)"
    fi

    # State (not just rc): the delta applied AND the base survived — this
    # catches the non-matching-GUID silent no-op (rc 0, 0 bytes received).
    assert_eq "b.bin parity after the delta" "$(md5of "$WORK/ref2k.bin")" "$(md5of "$MP_COPY/b.bin")"
    assert_eq "a.bin still present" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$MP_COPY/a.bin")"

    # The replicate established dst@s1 (the GUID anchor the delta matched).
    run_cmd "${SUDO[@]}" zfs list -o name,type -t snapshot "$CP"
    assert_rc 0 "$RC" "list the target's snapshots"
    LIST_OUT="$(printf '%s\n' "$OUT" | sed -e 's/[[:space:]]\{1,\}/ /g')"
    assert_contains "the replicate established $CP@s1" "$CP@s1 snapshot" "$LIST_OUT"

    # Negative pin — a delta into a target without the from-snapshot is
    # refused (the pinned C wording).
    OUT=$("${SUDO[@]}" zfs receive "$XTANK/ifresh" < "$DELTA" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 1 "$RC" "delta into a target without the from-snapshot refused"
    assert_eq "negative wording (C parity)" \
        "cannot receive incremental stream: destination '$XTANK/ifresh' does not exist" "$ERR"

    run_cmd "${SUDO[@]}" zfs destroy -r "$CP"
    assert_rc 0 "$RC" "destroy -r $CP (the @--head-- snapshots)"
    run_cmd "${SUDO[@]}" zfs destroy -r "$DS"
    assert_rc 0 "$RC" "destroy -r $DS (with its $SNAP)"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    DS="$POOL/isrc"
    CP="$POOL/idst"
    SNAP="$DS@s1"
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
