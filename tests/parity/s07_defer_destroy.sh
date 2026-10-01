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
# Documented D5 nuance (NOT asserted here): on C the gated snapshot lingers
# in `zfs list` with `defer_destroy: on` until a later pool txg reclaims it
# (C `dd_deferred`); the MVP has no background reclamation and frees it
# inline. Both backends agree on every rc/stdout/stderr asserted below.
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
    printf 'S07 [zfs]\n'
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    zfs() { run_cmd "$OFS" "$@"; }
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
zfs destroy "$CLONE"
assert_rc 0 "$RC" "clone is still destroyable"
assert_eq "clone destroy is silent" "" "$OUT"

# Phase A teardown (C may still list the deferred snapshot — `-r` reaps it).
zfs destroy -r "$DS"
assert_rc 0 "$RC" "teardown destroy -r $DS"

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

# Teardown: on C the deferred snapshot still carries the hold (release it);
# on the oxide backend it is already freed. Then reap the head recursively.
if [ "$BACKEND" = zfs ]; then
    zfs release t "$DS@h"
    assert_rc 0 "$RC" "release tag t (deferred snapshot still holds it)"
fi
zfs destroy -r "$DS"
assert_rc 0 "$RC" "teardown destroy -r $DS (held/deferred)"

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
zfs destroy -r "$DS"
assert_rc 0 "$RC" "teardown destroy -r $DS"
assert_eq "teardown is silent" "" "$OUT"
