#!/usr/bin/env bash
# D05 — dataset rename (K4 D05): the head rename (its snapshots + descendants
# follow; C `zfs rename` → `dsl_dir_rename`), the C gate order, and the byte-
# parity error wording (pinned from live OpenZFS 2.4.4 — every failure is
# rc 1, C `zfs_do_rename`'s boolean return; success is silent).
#
# Documented MVP gaps (C would succeed there — not asserted against C):
#   - a snapshot source (`zfs rename head@s1 head@s2`): C renames the tag;
#     the engine is `NotSupported`;
#   - the C flag family (`-p` / `-u` / `-r` / `-f`) is not exposed.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

SNAP="${POOL}/data@snap1"
CHILD="${POOL}/data/child"
NEW="${POOL}/data3"
NEW_CHILD="${POOL}/data3/child"
NEW_SNAP="${POOL}/data3@snap1"

# The shared gate order (C `zfs_rename` + `check_parents` + `zfs_open`):
#   no-op → missing source → cross-pool (no dst pool) → parent missing →
#   unqualified target → cross-pool (dst pool) → descendant target →
#   snapshot target → existing target → success (subtree follows).
# $R rename <src> <dst> — the branch's rename command (sudo-wrapped for zfs).
if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'D05 [zfs]\n'
    rename_cmd() { "${SUDO[@]}" zfs rename "$1" "$2"; }

    # D04 leaves the harness dataset destroyed — build the rename tree.
    run_cmd "${SUDO[@]}" zfs create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    run_cmd "${SUDO[@]}" zfs create "$CHILD"
    assert_rc 0 "$RC" "create $CHILD"
    run_cmd "${SUDO[@]}" zfs snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    assert_eq "snapshot is silent" "" "$OUT"
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'D05 [oxide]\n'
    rename_cmd() { "$OFS" rename "$1" "$2"; }

    run_cmd "$OFS" create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    run_cmd "$OFS" create "$CHILD"
    assert_rc 0 "$RC" "create $CHILD"
    run_cmd "$OFS" snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    assert_eq "snapshot is silent" "" "$OUT"
else
    fail "D05: unknown BACKEND $BACKEND"
fi

# No-op (identical names) — C `zfs_rename`'s strcmp gate: silent rc 0.
run_cmd rename_cmd "$POOL/data" "$POOL/data"
assert_rc 0 "$RC" "no-op rename"
assert_eq "no-op is silent" "" "$OUT"

# Missing source (C `zfs_open`).
run_cmd rename_cmd "$POOL/nope" "$NEW"
assert_rc 1 "$RC" "missing source refused"
assert_eq "missing source wording (C parity)" \
    "cannot open '${POOL}/nope': dataset does not exist" "$ERR"

# Cross-pool, target pool missing (C `check_parents` — before the
# same-pool gate).
run_cmd rename_cmd "$POOL/data" "ghostpool/data"
assert_rc 1 "$RC" "cross-pool (no dst pool) refused"
assert_eq "no such pool wording (C parity)" \
    "cannot create 'ghostpool/data': no such pool 'ghostpool'" "$ERR"

# Target parent missing (C `check_parents`).
run_cmd rename_cmd "$POOL/data" "${POOL}/nope/child"
assert_rc 1 "$RC" "target parent missing refused"
assert_eq "parent missing wording (C parity)" \
    "cannot create '${POOL}/nope/child': parent does not exist" "$ERR"

# Target without a '/' (C `check_parents`' `missing dataset name`).
run_cmd rename_cmd "$POOL/data" "data3"
assert_rc 1 "$RC" "unqualified target refused"
assert_eq "missing dataset name wording (C parity)" \
    "cannot create 'data3': missing dataset name" "$ERR"

# Cross-pool, target pool exists (C `zfs_rename`'s CROSSTARGET gate) — a
# second scratch pool is required on both backends.
if [ "$BACKEND" = zfs ]; then
    DEV2="$WORK/d05-pool2.img"
    dd if=/dev/zero of="$DEV2" bs=1M count=64 status=none
    LO2="$("${SUDO[@]}" losetup -f --show "$DEV2")" || fail "D05: losetup for ghostpool"
    run_cmd "${SUDO[@]}" zpool create ghostpool "$LO2"
    assert_rc 0 "$RC" "create ghostpool"
    run_cmd rename_cmd "$POOL/data" "ghostpool/data"
    assert_rc 1 "$RC" "cross-pool (dst pool) refused"
    assert_eq "cross-pool wording (C parity)" \
        "cannot rename to 'ghostpool/data': datasets must be within same pool" "$ERR"
    run_cmd "${SUDO[@]}" zpool destroy ghostpool
    assert_rc 0 "$RC" "destroy ghostpool"
    "${SUDO[@]}" losetup -d "$LO2" 2>/dev/null || true
    rm -f "$DEV2"
else
    run_cmd "$BIN/opool" create ghostpool --size 64M
    assert_rc 0 "$RC" "create ghostpool"
    run_cmd rename_cmd "$POOL/data" "ghostpool/data"
    assert_rc 1 "$RC" "cross-pool (dst pool) refused"
    assert_eq "cross-pool wording (C parity)" \
        "cannot rename to 'ghostpool/data': datasets must be within same pool" "$ERR"
    run_cmd "$BIN/opool" destroy ghostpool
    assert_rc 0 "$RC" "destroy ghostpool"
fi

# Descendant target (C `is_descendant`).
run_cmd rename_cmd "$POOL/data" "${POOL}/data/child2"
assert_rc 1 "$RC" "descendant target refused"
assert_eq "descendant wording (C parity)" \
    "cannot rename to '${POOL}/data/child2': New dataset name cannot be a descendant of current dataset name" "$ERR"

# Snapshot target (C `check_parents`' `'@'` gate).
run_cmd rename_cmd "$POOL/data" "$SNAP"
assert_rc 1 "$RC" "snapshot target refused"
assert_eq "snapshot target wording (C parity)" \
    "cannot rename to '${SNAP}': snapshot delimiter '@' is not expected here" "$ERR"

# Existing target (C `dsl_dir_rename_check`'s EEXIST).
if [ "$BACKEND" = zfs ]; then
    run_cmd "${SUDO[@]}" zfs create "${POOL}/data2"
else
    run_cmd "$OFS" create "${POOL}/data2"
fi
assert_rc 0 "$RC" "create ${POOL}/data2"
run_cmd rename_cmd "$POOL/data" "${POOL}/data2"
assert_rc 1 "$RC" "existing target refused"
assert_eq "existing target wording (C parity)" \
    "cannot rename '${POOL}/data': dataset already exists" "$ERR"
if [ "$BACKEND" = zfs ]; then
    run_cmd "${SUDO[@]}" zfs destroy "${POOL}/data2"
else
    run_cmd "$OFS" destroy "${POOL}/data2"
fi
assert_rc 0 "$RC" "destroy ${POOL}/data2"

# Success: the head + snapshot + child move together (C `dsl_dir_rename_sync`
# renames the head's `dd_myname` + `dd_parent`; the subtree's names are
# derived from the parent chain).
run_cmd rename_cmd "$POOL/data" "$NEW"
assert_rc 0 "$RC" "rename $POOL/data -> $NEW"
assert_eq "rename is silent" "" "$OUT"

# The whole pool tree afterwards: the pool root + the renamed subtree
# (head, child, snapshot) in name order — the full table is the assertion
# (the old names are gone; the `data` prefix cannot false-match `data3`
# inside a line-anchored table).
if [ "$BACKEND" = zfs ]; then
    # C `zfs list` has no `--snaps`: `-r -t filesystem,snapshot` lists the
    # pool tree + snapshots. C's row order is tree order (each dataset, its
    # snapshots, then its children) — not name order (probed on 2.4.4).
    run_cmd "${SUDO[@]}" zfs list -H -o name -r -t filesystem,snapshot "$POOL"
    EXPECTED="$POOL
$NEW
$NEW_SNAP
$NEW_CHILD"
else
    # oxide `list` lists named datasets exactly (no implicit recursion, a
    # documented deviation) — `--pool` selects the pool tree, `--snaps`
    # adds the snapshot rows.
    run_cmd "$OFS" list -o name --snaps --pool "$POOL"
    EXPECTED="NAME
$POOL
$NEW
$NEW_CHILD
$NEW_SNAP"
fi
assert_rc 0 "$RC" "list pool tree"
assert_eq "renamed subtree (head, child, snapshot) is the whole tree" "$EXPECTED" "$OUT"

# Teardown.
if [ "$BACKEND" = zfs ]; then
    run_cmd "${SUDO[@]}" zfs destroy -r "$NEW"
else
    run_cmd "$OFS" destroy -r "$NEW"
fi
assert_rc 0 "$RC" "destroy $NEW"
assert_eq "recursive destroy is silent" "" "$OUT"
