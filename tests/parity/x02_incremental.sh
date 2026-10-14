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
#   The flaky step is the incremental (delta) receive into the existing
#   target. C's incremental receive checks
#   `dsl_dataset_modified_since_snap(dst, dst@s1)`
#   (module/zfs/dsl_dataset.c:2940) and refuses with ETXTBSY ("destination
#   has been modified since most recent snapshot") when it is true. That gate
#   is true when the target head's root-block *birth* txg is greater than the
#   from-snapshot's `ds_creation_txg` AND the two objsets' meta-dnodes
#   (object 0) differ — or either objset fails to open. It is C-vs-C (the zfs
#   branch runs zero Rust) and NOT a parity regression: this C build's
#   incremental-receive is sensitive to system activity, so a quiesced system
#   passes while a busy/dirty one (the harness context) has historically
#   flaked (the exact refusal wording was never captured — see the note in
#   61_PLAN_K6.md §2.9).
#   Note: an earlier diagnosis held that the replicate receive lays the head
#   and its from-snapshot out as DISTINCT objsets so the meta-dnode compare
#   always differs. That is contradicted by live inspection: the received
#   target and its anchor share one objset (identical root block / object 0),
#   so the meta-dnode compare is a no-op here and the gate reduces to the
#   birth ordering plus a transient open failure under load.
#   The fix (in order of strength):
#   (1) `zfs receive -F` on the delta receive — the C `drc_force` path
#       (module/zfs/dmu_recv.c) skips the `dsl_dataset_modified_since_snap`
#       gate entirely, so the receive is no longer subject to the ETXTBSY
#       refusal. Deterministic and local (no global state). It is a no-op in
#       the passing case (the delta still applies onto the anchor), and it is
#       safe here because the target is never modified after the anchor
#       snapshot — the state asserts below (md5) would catch any
#       mis-application. This supersedes the previous global
#       zfs_txg_timeout sysctl pin, which was invasive and targeted a
#       mechanism now bypassed outright.
#   (2) DEDICATED FRESH POOL (like P07–P09) — resets the pool's txg
#       accounting and isolates X02 from the harness $POOL's activity.
#   (3) BOUNDED RETRY of the whole setup on a fresh pool (≤N attempts,
#       sync + settle between) — the safety net for environment-induced
#       failures the receive itself cannot avoid (a memory-pressure open
#       failure, a "pool or dataset is busy" race). The shared $POOL is left
#       untouched.
#
# ZFS-branch teardown busy race (the same class as S07's header note): the
# two final `zfs destroy -r` steps unmount the dataset before freeing it, and
# the kernel refuses that unmount with EBUSY — "cannot unmount '<mp>': pool or
# dataset is busy" — when the pool is mid-txg (finalizing a receive, reaping a
# deferred snapshot). That window is real here: the destroys run immediately
# after the delta receive, inside the txg the receive just scheduled. The two
# teardown destroys therefore use `x02_destroy_retry` (flush + blocking
# `zpool sync` to quiesce, then retry up to 3 times on the pinned "is busy"
# wording only — any other non-zero rc is a real error and fails immediately).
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

    x02_tear_down() {
        "${SUDO[@]}" zfs destroy -r "$XTANK" 2>/dev/null || true
        "${SUDO[@]}" zpool destroy "$XTANK" 2>/dev/null || true
        # zpool destroy can return before the last txg has quiesced, so the
        # detach can hit EBUSY (bounded retry below); and a detach that finds
        # the kernel already auto-cleared the loop (AUTOCLEAR, once the last
        # zfs fd closed) reports ENOTTY — success, not failure. $XLO is the
        # device path — the reliable detach form (by-file is not).
        if [ -n "$XLO" ]; then
            local i out
            for i in $(seq 1 30); do
                if out=$("${SUDO[@]}" losetup -d "$XLO" 2>&1); then
                    break
                fi
                case "$out" in
                    *"Inappropriate ioctl"*) break ;; # kernel already auto-cleared
                esac
                sync
                sleep 1
            done
        fi
        XLO=""
        rm -f "$XDEV" 2>/dev/null || true
    }
    # ── busy-race-safe teardown destroy (see the header note) ──────────────
    # `zfs destroy -r <fs>` unmounts the dataset before freeing it; the kernel
    # refuses that unmount with EBUSY ("pool or dataset is busy") when the pool
    # is mid-txg — finalizing a receive, reaping a deferred snapshot. Quiesce
    # (flush + blocking `zpool sync`, which waits for the in-flight txg to
    # complete) before each attempt, then destroy. Retry up to 3 times on the
    # pinned "is busy" wording only; any other non-zero rc is a real error and
    # fails immediately. (Same shape as S07's zfs_destroy_retry.)
    x02_destroy_retry() { # desc destroy-args...
        local desc="$1"; shift
        local attempt
        for attempt in 1 2 3; do
            sync
            run_cmd "${SUDO[@]}" zpool sync "$XTANK"
            run_cmd "${SUDO[@]}" zfs destroy "$@"
            if [ "$RC" -eq 0 ]; then
                assert_rc 0 "$RC" "$desc"
                return 0
            fi
            case "$ERR" in
                *"is busy"*) ;;
                *) fail "$desc: expected rc=0, got rc=$RC (stderr: $ERR)";;
            esac
            printf '  destroy refused (busy, attempt %d/3): %s\n' "$attempt" "$ERR"
            sleep 1
        done
        fail "$desc: 3 attempts all refused (busy); last stderr: $ERR"
    }
    x02_on_exit() {
        x02_tear_down
    }
    trap x02_on_exit EXIT

    printf 'X02 [zfs]\n'

    # The delta receive (header note) is the historical flaky step: an
    # environment-sensitive C gate. `zfs receive -F` (below) removes the
    # ETXTBSY-gate dependence outright; a fresh pool resets the txg accounting
    # and isolates X02 from the harness $POOL; the settle (sync + wait)
    # between attempts lets background ZFS activity quiesce. This is the
    # safety net for the environment-induced failures the receive itself
    # cannot avoid: the whole setup (unmount → base receive → delta receive)
    # is retried on a fresh pool, up to N attempts. A non-zero rc on a step
    # that is NOT one of those (the `zfs send` steps, the state asserts
    # below) is a real error and fails immediately.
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
        if [ "$RC" -ne 0 ]; then
            printf '  unmount busy (attempt %d/%d): %s\n' "$ATTEMPT" "$MAX_ATTEMPTS" "${ERR:-}"
            x02_tear_down; sync; sleep 2; continue
        fi
        ok "unmount before send (rc=0)"

        # Step 1 — the replicate base stream (carries the from-snapshot, the
        # GUID anchor the receiver needs for the -i delta).
        "${SUDO[@]}" zfs send --replicate "$SNAP" > "$INIT" 2> "$WORK/err.txt"
        RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send --replicate $SNAP > init stream"
        [ -s "$INIT" ] || fail "replicate send produced an empty stream"

        OUT=$("${SUDO[@]}" zfs receive "$CP" < "$INIT" 2> "$WORK/err.txt")
        RC=$?; ERR="$(cat "$WORK/err.txt")"
        if [ "$RC" -ne 0 ]; then
            printf '  base receive refused (attempt %d/%d): %s\n' "$ATTEMPT" "$MAX_ATTEMPTS" "$ERR"
            x02_tear_down; sync; sleep 2; continue
        fi
        ok "receive the init stream into a fresh $CP (rc=0)"

        # Step 2 — the `-i` delta (from-snapshot anchored; applies onto dst@s1).
        "${SUDO[@]}" zfs send -i "$SNAP" "$DS" > "$DELTA" 2> "$WORK/err.txt"
        RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send -i $SNAP $DS > delta stream"
        [ -s "$DELTA" ] || fail "incremental send produced an empty stream"

        # The delta receive is the historical flaky step. `-F` (drc_force)
        # deterministically skips C's `dsl_dataset_modified_since_snap`
        # ETXTBSY gate (module/zfs/dmu_recv.c); it is a no-op in the passing
        # case and the state asserts below would catch any mis-application.
        # On any other refusal, tear down and retry on a fresh pool (below).
        if "${SUDO[@]}" zfs receive -F "$CP" < "$DELTA" 2> "$WORK/err.txt"; then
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
        fail "x02 setup/receive: $MAX_ATTEMPTS fresh-pool attempts all failed (last error: ${ERR:-unknown})"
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

    x02_destroy_retry "destroy -r $CP (the @--head-- snapshots)" -r "$CP"
    x02_destroy_retry "destroy -r $DS (with its $SNAP)" -r "$DS"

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
