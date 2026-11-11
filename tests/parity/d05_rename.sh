#!/usr/bin/env bash
# D05 — dataset rename (K4 D05): both C `zfs rename` forms — the head rename
# (its snapshots + descendants follow; C `zfs rename` → `dsl_dir_rename`)
# and the snapshot rename (`head@s1` → `head@s2`, the two abbreviated target
# forms, and the recursive `-r` re-tag across the head + the descendants
# carrying the tag — C `dsl_dataset_rename_snapshot`) — the C gate order,
# and the byte-parity error wording (pinned from live OpenZFS 2.4.4 —
# every failure is rc 1, C `zfs_do_rename`'s boolean return; the
# `-r`-on-a-head gate is rc 2, message + usage block; success is silent).
#
# Documented MVP gap (not asserted): the C `-p` (create the parent chain)
# and `-u` (unshare) rename flags are not exposed.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

SNAP="${POOL}/data@snap1"
CHILD="${POOL}/data/child"
NEW="${POOL}/data3"
NEW_CHILD="${POOL}/data3/child"
NEW_SNAP="${POOL}/data3@snap1"

# assert_first_line <desc> <expected> — $ERR's first line equals <expected>
# (the C rc-2 `-r`-on-a-head gate prints the message line, then the usage
# block; the message line is the parity pin).
assert_first_line() {
    local first
    first="$(printf '%s\n' "$3" | sed -n 1p)"
    if [ "$first" = "$2" ]; then ok "$1"; else fail "$1: expected [$2], got [$first]"; fi
}

# list_pool — the pool tree + snapshots.  Both backends share the C row
# order — each dataset, its snapshots, then its children (oxide emits it
# since the O3 row-order parity fix, 74d9c1db; the zfs `-H` call suppresses
# the header row).
list_pool() {
    if [ "$BACKEND" = zfs ]; then
        zfs list -H -o name -r -t filesystem,snapshot "$POOL"
    else
        zfs list -o name --snaps --pool "$POOL"
    fi
}

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'D05 [zfs]\n'
    zfs() { run_cmd "${SUDO[@]}" zfs "$@"; }
    # rename_cmd invokes the backend directly (the outer `run_cmd` captures
    # its exit status — no double-wrapping through `zfs()`).
    rename_cmd() { "${SUDO[@]}" zfs rename "$@"; }

    # D04 leaves the harness dataset destroyed — build the rename tree.
    zfs create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    zfs create "$CHILD"
    assert_rc 0 "$RC" "create $CHILD"
    zfs snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    assert_eq "snapshot is silent" "" "$OUT"
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'D05 [oxide]\n'
    zfs() { run_cmd "$OFS" "$@"; }
    rename_cmd() { "$OFS" rename "$@"; }

    zfs create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    zfs create "$CHILD"
    assert_rc 0 "$RC" "create $CHILD"
    zfs snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    assert_eq "snapshot is silent" "" "$OUT"
else
    fail "D05: unknown BACKEND $BACKEND"
fi

# The shared gate order (C `zfs_do_rename` + `zfs_rename` + `check_parents`
# + `zfs_open`):
#   `-r`-on-head (rc 2) → no-op → missing source → cross-pool (no dst pool)
#   → parent missing → unqualified target → cross-pool (dst pool) →
#   descendant target → snapshot target → existing target → success
#   (subtree follows).
# `rename_cmd <src> <dst> [-r]` — the branch's rename command (sudo-wrapped
# for zfs).

# `-r` on a head source — C `zfs_do_rename`'s usage gate (message + usage
# block, rc 2, before the source open).
run_cmd rename_cmd -r "$POOL/data" "$NEW"
assert_rc 2 "$RC" "recursive rename on a head refused"
assert_first_line "recursive-on-head wording (C parity)" \
    "source dataset for recursive rename must be a snapshot" "$ERR"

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
zfs create "${POOL}/data2"
assert_rc 0 "$RC" "create ${POOL}/data2"
run_cmd rename_cmd "$POOL/data" "${POOL}/data2"
assert_rc 1 "$RC" "existing target refused"
assert_eq "existing target wording (C parity)" \
    "cannot rename '${POOL}/data': dataset already exists" "$ERR"
zfs destroy "${POOL}/data2"
assert_rc 0 "$RC" "destroy ${POOL}/data2"

# ── snapshot source (C `zfs_rename`'s snapshot branch) ──────────────────
# Gate order: no-op → `zfs_open(source)` → same-head (full target) →
# name validation (on the reconstructed target, reported with the
# *original*) → the kernel's EEXIST check.

# No-op (identical snapshot names) — C `zfs_rename`'s strcmp gate.
run_cmd rename_cmd "$SNAP" "$SNAP"
assert_rc 0 "$RC" "snapshot no-op rename"
assert_eq "snapshot no-op is silent" "" "$OUT"

# Missing source snapshot (the head exists, the tag doesn't) — C `zfs_open`
# fires before the no-op check.
run_cmd rename_cmd "${POOL}/data@ghost" "${POOL}/data@ghost"
assert_rc 1 "$RC" "missing source snapshot refused"
assert_eq "missing source snapshot wording (C parity)" \
    "cannot open '${POOL}/data@ghost': dataset does not exist" "$ERR"

# Full target on a different head — C `zfs_rename`'s same-dataset gate
# (name-based, before validation).
run_cmd rename_cmd "$SNAP" "${CHILD}@snap2"
assert_rc 1 "$RC" "cross-head snapshot target refused"
assert_eq "cross-head wording (C parity)" \
    "cannot rename to '${CHILD}@snap2': snapshots must be part of same dataset" "$ERR"

# `#` in the target — C `zfs_validate_name` (before `entity_namecheck`;
# the error carries the *original* target).
run_cmd rename_cmd "$SNAP" "${POOL}/data@s3#book"
assert_rc 1 "$RC" "bookmark-delimiter target refused"
assert_eq "bookmark-delimiter wording (C parity)" \
    "cannot rename to '${POOL}/data@s3#book': bookmark delimiter '#' is not expected here" "$ERR"

# Empty tag — both the trailing-`@` full form and the `@`-leading
# abbreviated form reconstruct to `head@`.
run_cmd rename_cmd "$SNAP" "${POOL}/data@"
assert_rc 1 "$RC" "empty-tag target refused"
assert_eq "empty-tag wording (C parity)" \
    "cannot rename to '${POOL}/data@': empty component or misplaced '@' or '#' delimiter in name" "$ERR"
run_cmd rename_cmd "$SNAP" "@"
assert_rc 1 "$RC" "abbreviated empty-tag target refused"
assert_eq "abbreviated empty-tag wording (C parity, original target)" \
    "cannot rename to '@': empty component or misplaced '@' or '#' delimiter in name" "$ERR"

# Multiple `@` — C `entity_namecheck`.
run_cmd rename_cmd "$SNAP" "${POOL}/data@a@b"
assert_rc 1 "$RC" "multi-@ target refused"
assert_eq "multi-@ wording (C parity)" \
    "cannot rename to '${POOL}/data@a@b': multiple '@' and/or '#' delimiters in name" "$ERR"

# Non-recursive EEXIST (the new tag already exists) — the kernel's check.
zfs snapshot "${POOL}/data@snap2"
assert_rc 0 "$RC" "snapshot $POOL/data@snap2"
run_cmd rename_cmd "$SNAP" "${POOL}/data@snap2"
assert_rc 1 "$RC" "non-recursive EEXIST refused"
assert_eq "non-recursive EEXIST wording (C parity)" \
    "cannot rename '$SNAP': dataset already exists" "$ERR"
zfs destroy "${POOL}/data@snap2"
assert_rc 0 "$RC" "destroy $POOL/data@snap2"

# Roundtrip: the full form, then the two abbreviated target forms, then
# back to the original tag — each silent rc 0.
run_cmd rename_cmd "$SNAP" "${POOL}/data@snap2"
assert_rc 0 "$RC" "snapshot rename $SNAP -> $POOL/data@snap2"
assert_eq "snapshot rename is silent" "" "$OUT"
# The tag followed the rename (the old tag is gone, the subtree intact).
list_pool
if [ "$BACKEND" = zfs ]; then
    EXPECTED="$POOL
$POOL/data
${POOL}/data@snap2
$CHILD"
else
    EXPECTED="NAME
$POOL
$POOL/data
${POOL}/data@snap2
$CHILD"
fi
assert_rc 0 "$RC" "list after snapshot rename"
assert_eq "the tag followed the rename (old tag gone)" "$EXPECTED" "$OUT"
run_cmd rename_cmd "${POOL}/data@snap2" "snap3"
assert_rc 0 "$RC" "abbreviated (bare tag) rename"
assert_eq "abbreviated rename is silent" "" "$OUT"
run_cmd rename_cmd "${POOL}/data@snap3" "@snap4"
assert_rc 0 "$RC" "abbreviated (@-leading) rename"
assert_eq "abbreviated rename is silent" "" "$OUT"
run_cmd rename_cmd "${POOL}/data@snap4" "$SNAP"
assert_rc 0 "$RC" "rename back to $SNAP"
assert_eq "rename-back is silent" "" "$OUT"

# Recursive: both head and child carry @snapr; the rename re-tags both,
# silent rc 0 (C `dsl_dataset_rename_snapshot`'s `-r`).
zfs snapshot -r "${POOL}/data@snapr"
assert_rc 0 "$RC" "snapshot -r $POOL/data@snapr"
run_cmd rename_cmd -r "${POOL}/data@snapr" "${POOL}/data@snapr2"
assert_rc 0 "$RC" "recursive snapshot rename"
assert_eq "recursive snapshot rename is silent" "" "$OUT"
list_pool
if [ "$BACKEND" = zfs ]; then
    # zfs snapshot rows are tag-sorted (the pre-existing @snap1 survives the
    # rename of the @snapr tag).
    EXPECTED="$POOL
$POOL/data
${POOL}/data@snap1
${POOL}/data@snapr2
$CHILD
${CHILD}@snapr2"
else
    # C order, with the header row: head, its snapshots (tag order),
    # then its children (recursed).
    EXPECTED="NAME
$POOL
$POOL/data
${POOL}/data@snap1
${POOL}/data@snapr2
$CHILD
${CHILD}@snapr2"
fi
assert_rc 0 "$RC" "list after recursive snapshot rename"
assert_eq "the tag re-tagged head AND child" "$EXPECTED" "$OUT"
zfs destroy "${POOL}/data@snapr2"
assert_rc 0 "$RC" "destroy $POOL/data@snapr2 (was re-tagged)"
zfs destroy "${CHILD}@snapr2"
assert_rc 0 "$RC" "destroy $CHILD@snapr2 (was re-tagged)"
assert_eq "recursive rename destroy is silent" "" "$OUT"

# Recursive EEXIST, child collision: the child already carries the new tag
# — C's recursive wording (`flags.recursive && errno == EEXIST`), naming
# the source.
zfs snapshot -r "${POOL}/data@snapx"
assert_rc 0 "$RC" "snapshot -r $POOL/data@snapx"
zfs snapshot "${CHILD}@snapp"
assert_rc 0 "$RC" "snapshot $CHILD@snapp"
run_cmd rename_cmd -r "${POOL}/data@snapx" "${POOL}/data@snapp"
assert_rc 1 "$RC" "recursive EEXIST (child) refused"
assert_eq "recursive EEXIST (child) wording (C parity)" \
    "cannot rename '${POOL}/data@snapx': a child dataset already has a snapshot with the new name" "$ERR"
zfs destroy "${CHILD}@snapp"
assert_rc 0 "$RC" "cleanup $CHILD@snapp"
zfs destroy "${POOL}/data@snapx"
zfs destroy "${CHILD}@snapx"
assert_rc 0 "$RC" "cleanup $POOL/data@snapx"

# Recursive EEXIST, head collision: the head itself carries the new tag —
# the SAME recursive wording (C does not distinguish the colliding node).
zfs snapshot -r "${POOL}/data@snapx"
assert_rc 0 "$RC" "snapshot -r $POOL/data@snapx"
zfs snapshot "${POOL}/data@snapq"
assert_rc 0 "$RC" "snapshot $POOL/data@snapq"
run_cmd rename_cmd -r "${POOL}/data@snapx" "${POOL}/data@snapq"
assert_rc 1 "$RC" "recursive EEXIST (head) refused"
assert_eq "recursive EEXIST (head) wording (C parity)" \
    "cannot rename '${POOL}/data@snapx': a child dataset already has a snapshot with the new name" "$ERR"
zfs destroy "${POOL}/data@snapq"
assert_rc 0 "$RC" "cleanup $POOL/data@snapq"
zfs destroy "${POOL}/data@snapx"
zfs destroy "${CHILD}@snapx"
assert_rc 0 "$RC" "cleanup $POOL/data@snapx"

# Recursive skip: a descendant that carries the new tag but NOT the old one
# is not a collision (C's check covers only the datasets carrying the old
# tag) — the rename succeeds silently and the child is left untouched.
zfs snapshot "${POOL}/data@snapx"
assert_rc 0 "$RC" "snapshot $POOL/data@snapx (head only)"
zfs snapshot "${CHILD}@snapp"
assert_rc 0 "$RC" "snapshot $CHILD@snapp (child only)"
run_cmd rename_cmd -r "${POOL}/data@snapx" "${POOL}/data@snapp"
assert_rc 0 "$RC" "recursive rename skips a child lacking the old tag"
assert_eq "skip is silent" "" "$OUT"
zfs destroy "${POOL}/data@snapp"
assert_rc 0 "$RC" "destroy $POOL/data@snapp (was re-tagged)"
zfs destroy "${CHILD}@snapp"
assert_rc 0 "$RC" "destroy $CHILD@snapp (untouched)"
assert_eq "cleanup destroy is silent" "" "$OUT"

# Success: the head + snapshot + child move together (C `dsl_dir_rename_sync`
# renames the head's `dd_myname` + `dd_parent`; the subtree's names are
# derived from the parent chain).
run_cmd rename_cmd "$POOL/data" "$NEW"
assert_rc 0 "$RC" "rename $POOL/data -> $NEW"
assert_eq "rename is silent" "" "$OUT"

# The whole pool tree afterwards: the pool root + the renamed subtree
# (head, its snapshot, its child) in C row order — the full table is the
# assertion (the old names are gone; the `data` prefix cannot false-match
# `data3` inside a line-anchored table).
list_pool
if [ "$BACKEND" = zfs ]; then
    # C `zfs list` row order is tree order (each dataset, its snapshots,
    # then its children) — not name order (probed on 2.4.4).
    EXPECTED="$POOL
$NEW
$NEW_SNAP
$NEW_CHILD"
else
    # C row order (head, its snapshots, then its children), with the
    # header row.
    EXPECTED="NAME
$POOL
$NEW
$NEW_SNAP
$NEW_CHILD"
fi
assert_rc 0 "$RC" "list pool tree"
assert_eq "renamed subtree (head, child, snapshot) is the whole tree" "$EXPECTED" "$OUT"

# Teardown.
zfs destroy -r "$NEW"
assert_rc 0 "$RC" "destroy $NEW"
assert_eq "recursive destroy is silent" "" "$OUT"
