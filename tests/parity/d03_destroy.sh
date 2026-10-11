#!/usr/bin/env bash
# D03 — dataset destroy (harness §2): destroy; recursive `-R`; EBUSY on
# hold; space reclaimed. Plus the two pinned OpenZFS refusal wordings:
# children without `-r`, and destroy of the pool root.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

CHILDREN_ERR="cannot destroy '$POOL/data': filesystem has children
use '-r' to destroy the following datasets:
$POOL/data/deep"
POOLROOT_ERR="cannot destroy '$POOL': operation does not apply to pools
use 'zfs destroy -r $POOL' to destroy all datasets in the pool
use 'zpool destroy $POOL' to destroy the pool itself"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'D03 [zfs]\n'

    free_now() { # → $FREE_NOW (raw bytes: `zpool list -p`; nicenum
                 #   rounds too coarsely)
        run_cmd "${SUDO[@]}" zpool list -p -o free "$POOL"
        assert_rc 0 "$RC" "zpool list free"
        FREE_NOW="$(printf '%s\n' "$OUT" | tail -n 1)"
    }

    # ZFS reclaims freed space asynchronously (freeing queue, per-transaction
    # group) — wait for a long plateau (8 consecutive samples, 90 s cap)
    # before trusting a reading.
    stable_free() { # → $STABLE_FREE
        local v prev="" count=0
        STABLE_FREE=""
        for _ in $(seq 1 180); do
            free_now
            v="$FREE_NOW"
            if [ "$v" = "$prev" ]; then
                count=$(( count + 1 ))
            else
                count=1
                prev="$v"
            fi
            if [ "$count" -ge 8 ]; then
                STABLE_FREE="$v"
                return 0
            fi
            sleep 0.5
        done
        STABLE_FREE="$v"
    }

    # children (the D01 fixture is still there: data + data/deep)
    run_cmd "${SUDO[@]}" zfs destroy "$POOL/data"
    assert_rc 1 "$RC" "destroy with children refused"
    assert_eq "children error text (C parity)" "$CHILDREN_ERR" "$ERR"
    run_cmd "${SUDO[@]}" zfs destroy -r "$POOL/data"
    assert_rc 0 "$RC" "recursive destroy"
    assert_eq "recursive destroy is silent" "" "$OUT"

    # EBUSY on hold (C attaches the hold to a snapshot; destroying the
    # held snapshot is refused)
    run_cmd "${SUDO[@]}" zfs create "$POOL/data"
    assert_rc 0 "$RC" "recreate $POOL/data"
    run_cmd "${SUDO[@]}" zfs snapshot "$POOL/data@snap"
    assert_rc 0 "$RC" "snapshot"
    run_cmd "${SUDO[@]}" zfs hold t "$POOL/data@snap"
    assert_rc 0 "$RC" "hold tag t"
    run_cmd "${SUDO[@]}" zfs destroy "$POOL/data@snap"
    assert_rc 1 "$RC" "held snapshot destroy refused"
    assert_contains "held refusal wording" "being held" "$ERR"
    run_cmd "${SUDO[@]}" zfs release t "$POOL/data@snap"
    assert_rc 0 "$RC" "release tag t"
    run_cmd "${SUDO[@]}" zfs destroy "$POOL/data@snap"
    assert_rc 0 "$RC" "held snapshot destroy after release"
    run_cmd "${SUDO[@]}" zfs destroy "$POOL/data"
    assert_rc 0 "$RC" "destroy after release"

    # space reclaimed: create → free drops; destroy → free returns.
    # Pool-level free is not strictly byte-stable on live ZFS (reclaim
    # transaction groups themselves allocate a little metadata), so allow
    # a small shortfall vs the stabilized baseline. A real "not
    # reclaimed" failure (destroy as a no-op) leaves the whole created
    # dataset (~100 KiB+) allocated and fails cleanly.
    TOL=65536
    stable_free
    EMPTY="$STABLE_FREE"
    run_cmd "${SUDO[@]}" zfs create "$POOL/data"
    assert_rc 0 "$RC" "create for space check"
    free_now
    FREE_USED="$FREE_NOW"
    [ "$FREE_USED" -lt "$EMPTY" ] && ok "create consumed pool space" \
        || fail "create consumed no pool space (free: $EMPTY -> $FREE_USED)"
    run_cmd "${SUDO[@]}" zfs destroy "$POOL/data"
    assert_rc 0 "$RC" "destroy for space check"
    stable_free
    if [ "$STABLE_FREE" -ge $(( EMPTY - TOL )) ]; then
        ok "space reclaimed after destroy (free: $FREE_USED -> $STABLE_FREE, baseline $EMPTY, tol $TOL)"
    else
        fail "space not reclaimed after destroy (free: $FREE_USED -> $STABLE_FREE, baseline $EMPTY, tol $TOL)"
    fi

    # pool root
    run_cmd "${SUDO[@]}" zfs destroy "$POOL"
    assert_rc 1 "$RC" "pool root destroy refused"
    assert_eq "pool-root error text (C parity)" "$POOLROOT_ERR" "$ERR"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'D03 [oxide]\n'

    # children (the D01 fixture is still there: data + data/deep)
    run_cmd "$OFS" destroy "$POOL/data"
    assert_rc 1 "$RC" "destroy with children refused"
    assert_eq "children error text (C parity)" "$CHILDREN_ERR" "$ERR"
    run_cmd "$OFS" destroy -r "$POOL/data"
    assert_rc 0 "$RC" "recursive destroy"
    assert_eq "recursive destroy is silent" "" "$OUT"

    # space reclaimed: the pool is empty now — capture the baseline
    # (raw bytes via --json: nicenum rounds too coarsely)
    run_cmd "$OFS" list --json -o available "$POOL"
    assert_rc 0 "$RC" "list available (baseline)"
    AVAIL_EMPTY="$(printf '%s\n' "$OUT" | grep -o '"available": [0-9]*' | head -1 | awk '{print $2}')"
    [ -n "$AVAIL_EMPTY" ] || fail "no available cell in baseline list"

    # EBUSY on hold (C model — the K8b hold/release parity slice: the hold
    # attaches to a SNAPSHOT; destroying the held snapshot is refused).
    run_cmd "$OFS" create "$POOL/data"
    assert_rc 0 "$RC" "recreate $POOL/data"
    run_cmd "$OFS" snapshot "$POOL/data@snap"
    assert_rc 0 "$RC" "snapshot"
    run_cmd "$OFS" hold t "$POOL/data@snap"
    assert_rc 0 "$RC" "hold tag t"
    run_cmd "$OFS" destroy "$POOL/data@snap"
    assert_rc 1 "$RC" "held snapshot destroy refused"
    assert_contains "held refusal wording" "being held" "$ERR"
    run_cmd "$OFS" release t "$POOL/data@snap"
    assert_rc 0 "$RC" "release tag t"
    run_cmd "$OFS" destroy "$POOL/data@snap"
    assert_rc 0 "$RC" "held snapshot destroy after release"
    run_cmd "$OFS" destroy "$POOL/data"
    assert_rc 0 "$RC" "destroy after release"

    # space reclaimed: create → avail drops; destroy → avail returns
    run_cmd "$OFS" create "$POOL/data"
    assert_rc 0 "$RC" "create for space check"
    run_cmd "$OFS" list --json -o available "$POOL"
    AVAIL_USED="$(printf '%s\n' "$OUT" | grep -o '"available": [0-9]*' | head -1 | awk '{print $2}')"
    [ "$AVAIL_USED" -lt "$AVAIL_EMPTY" ] && ok "create consumed pool space" \
        || fail "create consumed no pool space (avail: $AVAIL_EMPTY -> $AVAIL_USED)"
    run_cmd "$OFS" destroy "$POOL/data"
    assert_rc 0 "$RC" "destroy for space check"
    run_cmd "$OFS" list --json -o available "$POOL"
    AVAIL_AFTER="$(printf '%s\n' "$OUT" | grep -o '"available": [0-9]*' | head -1 | awk '{print $2}')"
    assert_eq "space reclaimed after destroy" "$AVAIL_EMPTY" "$AVAIL_AFTER"

    # pool root
    run_cmd "$OFS" destroy "$POOL"
    assert_rc 1 "$RC" "pool root destroy refused"
    assert_eq "pool-root error text (C parity)" "$POOLROOT_ERR" "$ERR"

else
    fail "D03: unknown BACKEND $BACKEND"
fi
