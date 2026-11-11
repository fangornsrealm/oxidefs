#!/usr/bin/env bash
# S07 — defer destroy (K5 §8 D16): `destroy -d <snap>` (C `zfs_do_destroy`
# `cb_defer_destroy` → `zfs_destroy_snaps_nvl(defer)` →
# `lzc_destroy_snaps(nv, defer, &err)`). Probed byte-exact on OpenZFS 2.4.4:
#
# - the flag is SNAPSHOT-ONLY (`type = ZFS_TYPE_SNAPSHOT`): a name without
#   `@` is refused before any open with `cannot open '<name>': missing '@'
#   delimiter in snapshot name`, rc 1 (fires even for an existing
#   filesystem);
# - a missing snapshot is `could not find any snapshots to destroy; check
#   snapshot names.`, rc 1; a missing head is `cannot open '<head>':
#   dataset does not exist`, rc 1;
# - the gates are BYPASSED (the discriminator): a held snapshot and a
#   snapshot with a live clone both defer silently, rc 0 — whereas a plain
#   `destroy` refuses each with the pinned S03 wording;
# - a clean snapshot is destroyed immediately (probed: gone from `zfs
#   list`) — defer defers only what the gates would block;
# - the clone survives a deferred destroy and stays destroyable.
#
# Documented D5 nuance (NOT asserted here): a GATED snapshot (held, or with
# a live clone) is PARKED on BOTH backends — C `dsl_destroy.c:322-331` sets
# `DS_FLAG_DEFER_DESTROY` (the record + the hold survive, so it lingers in
# `zfs list` with `defer_destroy: on`); the OX engine parks identically (it
# is NOT freed inline). The only divergence is the eventual reclaim: C
# reclaims a parked snap in a LATER pool txg once the gate clears (C
# `dd_deferred`); the OX MVP has no background reclamation, so the parked
# snap is reclaimed by an explicit destroy after the gate clears — the
# teardown below releases the hold, then the recursive head destroy frees
# the now-unheld snap. Both backends agree on every rc/stdout/stderr
# asserted below.
#
# ZFS-branch busy race (observed once in the full-harness context; C-vs-C,
# the zfs branch runs zero Rust): `zfs destroy <auto-mounted fs>` unmounts
# the dataset first, and the kernel refuses the unmount with EBUSY —
# "cannot unmount '<mp>': pool or dataset is busy" — when the pool is
# mid-txg, e.g. reaping one of the `destroy -d` deferred snapshots THIS very
# test schedules (D5 nuance above: the reclaim lands in a LATER pool txg).
# The clone-destroy (step 2) runs a few ms after its deferred snapshot is
# marked, i.e. inside exactly that window. Fix: quiesce before each
# expected-successful destroy (flush + blocking `zpool sync`, which waits
# for the in-flight txg to complete) and retry up to 3 times on the pinned
# "busy" wording only — any other non-zero rc is a real error.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/dt7"
CLONE="$POOL/cl7"

HELD_ERR="cannot destroy snapshot $DS@h: it's being held. Run 'zfs holds -r $DS@h' to see holders."
CLONES_ERR="cannot destroy '$DS@c1': snapshot has dependent clones
use '-R' to destroy the following datasets:
$CLONE"
NOMATCH_ERR="could not find any snapshots to destroy; check snapshot names."

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    zfs() { run_cmd "${SUDO[@]}" zfs "$@"; }

    # ── busy-race-safe destroy (see the header note) ────────────────────────
    # Quiesce (flush + blocking `zpool sync`) before each attempt so the
    # deferred-snapshot reclaim txg has completed, then destroy. Retry up to
    # 3 times on the pinned "busy" wording only; any other non-zero rc is a
    # real error and fails immediately. On success OUT/ERR are the destroy's
    # own (the silence asserts below rely on that).
    zfs_destroy_retry() { # desc destroy-args...
        local desc="$1"; shift
        local attempt
        for attempt in 1 2 3; do
            sync
            run_cmd "${SUDO[@]}" zpool sync "$POOL"
            zfs destroy "$@"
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
    printf 'S07 [zfs]\n'
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    zfs() { run_cmd "$OFS" "$@"; }
    # Same signature as the zfs-branch variant, minus the busy-retry: the
    # oxide engine has no VFS unmount, so the "pool or dataset is busy" race
    # (header note) cannot occur here.
    zfs_destroy_retry() { # desc destroy-args...
        local desc="$1"; shift
        zfs destroy "$@"
        assert_rc 0 "$RC" "$desc"
    }
    printf 'S07 [oxide]\n'
else
    fail "S07: unknown BACKEND $BACKEND"
fi

# fixture: the head
zfs create "$DS"
assert_rc 0 "$RC" "create $DS"
assert_eq "create is silent" "" "$OUT"

# 1. clean snapshot: `-d` destroys it immediately (probed on C), silent rc0.
zfs snapshot "$DS@s1"
assert_rc 0 "$RC" "snapshot $DS@s1"
zfs destroy -d "$DS@s1"
assert_rc 0 "$RC" "destroy -d clean snapshot"
assert_eq "destroy -d is silent" "" "$OUT"
zfs list -o name "$DS@s1"
assert_rc 1 "$RC" "clean snapshot is gone after -d"
assert_eq "snap-gone wording (C parity)" \
    "cannot open '$DS@s1': dataset does not exist" "$ERR"
zfs list -o name "$DS"
assert_rc 0 "$RC" "head survives"
assert_contains "head still listed" "$DS" "$OUT"

# 2. snapshot with a live clone: plain destroy is refused (the pinned S03
#    wording); `-d` bypasses the gate silently; the clone survives and is
#    still destroyable.
zfs snapshot "$DS@c1"
assert_rc 0 "$RC" "snapshot $DS@c1"
zfs clone "$DS@c1" "$CLONE"
assert_rc 0 "$RC" "clone $DS@c1 -> $CLONE"
assert_eq "clone is silent" "" "$OUT"
zfs destroy "$DS@c1"
assert_rc 1 "$RC" "clone-dependent snapshot refused (no -d)"
assert_eq "clone-dependent wording (C parity)" "$CLONES_ERR" "$ERR"
zfs destroy -d "$DS@c1"
assert_rc 0 "$RC" "destroy -d bypasses the clone gate"
assert_eq "destroy -d is silent" "" "$OUT"
zfs list -o name "$CLONE"
assert_rc 0 "$RC" "clone survives the deferred destroy"
assert_contains "clone still listed" "$CLONE" "$OUT"
zfs list -o name "$DS"
assert_rc 0 "$RC" "head survives the deferred destroy"
zfs_destroy_retry "clone is still destroyable" "$CLONE"
assert_eq "clone destroy is silent" "" "$OUT"

# Phase A teardown (C may still list the deferred snapshot — `-r` reaps it).
zfs_destroy_retry "teardown destroy -r $DS" -r "$DS"

# 3. held snapshot: plain destroy is refused (the pinned S03 wording);
#    `-d` bypasses the hold gate silently (the C discriminator — the kernel
#    defers past the hold).
zfs create "$DS"
assert_rc 0 "$RC" "re-create $DS"
zfs snapshot "$DS@h"
assert_rc 0 "$RC" "snapshot $DS@h"
zfs hold t "$DS@h"
assert_rc 0 "$RC" "hold tag t on $DS@h"
zfs destroy "$DS@h"
assert_rc 1 "$RC" "held snapshot refused (no -d)"
assert_eq "held snapshot wording (C parity)" "$HELD_ERR" "$ERR"
zfs destroy -d "$DS@h"
assert_rc 0 "$RC" "destroy -d bypasses the hold gate"
assert_eq "destroy -d is silent" "" "$OUT"

# Teardown: the deferred snapshot is PARKED on BOTH backends (C
# `dsl_destroy.c:322-331` sets `DS_FLAG_DEFER_DESTROY`; the record and the
# hold survive — OX parks identically, so it is NOT freed inline). C
# `zfs destroy -r` destroys the head's snapshots with `defer = B_FALSE`
# (`destroy_batched`) and `dsl_destroy_snapshot_check_impl` → `EBUSY` on a
# still-held snap, so release the hold first on both backends, then reap the
# head recursively (freeing the now-unheld parked snap).
zfs release t "$DS@h"
assert_rc 0 "$RC" "release tag t (deferred snapshot still holds it)"
zfs_destroy_retry "teardown destroy -r $DS (held/deferred)" -r "$DS"

# 4. name-level refusals (before any open, probed on C).
zfs create "$DS"
assert_rc 0 "$RC" "re-create $DS"
zfs destroy -d "$DS"
assert_rc 1 "$RC" "destroy -d on a filesystem refused"
assert_eq "missing-@ wording (C parity)" \
    "cannot open '$DS': missing '@' delimiter in snapshot name" "$ERR"
zfs snapshot "$DS@s"
assert_rc 0 "$RC" "snapshot $DS@s"
zfs destroy -d "$DS@ghost"
assert_rc 1 "$RC" "destroy -d missing snapshot refused"
assert_eq "no-snapshot wording (C parity)" "$NOMATCH_ERR" "$ERR"
zfs destroy -d "$POOL/ghost7@s"
assert_rc 1 "$RC" "destroy -d missing head refused"
assert_eq "missing-head wording (C parity)" \
    "cannot open '$POOL/ghost7': dataset does not exist" "$ERR"

# teardown
zfs_destroy_retry "teardown destroy -r $DS" -r "$DS"
assert_eq "teardown is silent" "" "$OUT"
