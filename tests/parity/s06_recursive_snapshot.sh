#!/usr/bin/env bash
# S06 — recursive snapshot (K5 §8 D15): `snapshot -r <head>@<snap>` creates
# `head@snap` **and** `child@snap` for every descendant filesystem (C
# `zfs_snapshot` recursive → one `zfs_snapshot_nvl` batch,
# `libzfs_dataset.c:4186`; `zfs_do_snapshot` `sd.recursive`,
# `zfs_main.c:4675`). Probed byte-exact on OpenZFS 2.4.4:
#
# - success is silent, rc 0; every node in the tree carries the snapshot;
# - **all-or-nothing, all errors reported**: if any node already carries the
#   snapshot, C prints `cannot create snapshot '<name>': dataset already
#   exists` for **each** existing node — in tree order (head first, then
#   descendants) — plus `no snapshots were created` (stderr; `-r` sets C
#   `multiple_snaps`, `zfs_main.c:4710`), rc 1, and **nothing is created**
#   (a head lacking the snapshot stays absent);
# - a missing head is `cannot open '<head>': dataset does not exist` (the
#   truncated head, no `@snap`) + usage, rc 2; the head-existence check
#   runs BEFORE name validation (probed: `pp/ghost@a@b` reports the open
#   error, rc 2, not the invalid-name one);
# - a missing tag is usage only, rc 2;
# - a multi-`@` name is the pinned `multiple '@' and/or '#' delimiters`
#   wording, rc 1 — and, because `-r` set `multiple_snaps`, the trailing
#   `no snapshots were created` (probed).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# C `zfs snapshot` usage text (stderr with rc 2 — probed from live OpenZFS;
# identical to S01's pin; the `snapshot` line is tab-indented).
SNAP_USAGE=$'usage:\n\tsnapshot [-r] [-o property=value] ... <filesystem|volume>@<snap> ...\n\nFor the property list, run: zfs set|get\n\nFor the delegated permission list, run: zfs allow|unallow\n\nFor further help on a command or topic, run: zfs help [<topic>]'

DS="$POOL/rs"
CHILD="$POOL/rs/b"
GC="$POOL/rs/b/c"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    zfs() { run_cmd "${SUDO[@]}" zfs "$@"; }
    printf 'S06 [zfs]\n'
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    zfs() { run_cmd "$OFS" "$@"; }
    printf 'S06 [oxide]\n'
else
    fail "S06: unknown BACKEND $BACKEND"
fi

# fixture: a 3-deep tree (head + child + grandchild)
zfs create "$DS"
assert_rc 0 "$RC" "create $DS"
assert_eq "create is silent" "" "$OUT"
zfs create "$CHILD"
assert_rc 0 "$RC" "create $CHILD"
zfs create "$GC"
assert_rc 0 "$RC" "create $GC"

# 1. success: the 3-deep tree is snapshotted at once, silent rc0; every node
#    carries the snapshot (each destroy succeeds).
zfs snapshot -r "$DS@s1"
assert_rc 0 "$RC" "snapshot -r $DS@s1"
assert_eq "snapshot -r is silent" "" "$OUT"
zfs destroy "$DS@s1"
assert_rc 0 "$RC" "head snapshot was created"
zfs destroy "$CHILD@s1"
assert_rc 0 "$RC" "child snapshot was created"
zfs destroy "$GC@s1"
assert_rc 0 "$RC" "grandchild snapshot was created"
assert_eq "snapshot destroy is silent" "" "$OUT"

# 2. all pre-existing: the whole tree already carries @s2 — ALL three EEXIST
#    errors, tree order (head first), plus `no snapshots were created`
#    (stderr), rc 1, empty stdout.
zfs snapshot "$DS@s2"
assert_rc 0 "$RC" "snapshot $DS@s2"
zfs snapshot "$CHILD@s2"
assert_rc 0 "$RC" "snapshot $CHILD@s2"
zfs snapshot "$GC@s2"
assert_rc 0 "$RC" "snapshot $GC@s2"
zfs snapshot -r "$DS@s2"
assert_rc 1 "$RC" "snapshot -r all pre-existing refused"
assert_eq "snapshot -r all-pre-existing stderr (C parity)" \
    "cannot create snapshot '$DS@s2': dataset already exists
cannot create snapshot '$CHILD@s2': dataset already exists
cannot create snapshot '$GC@s2': dataset already exists
no snapshots were created" "$ERR"
assert_eq "snapshot -r all-pre-existing stdout is empty" "" "$OUT"
zfs destroy "$DS@s2"
assert_rc 0 "$RC" "cleanup $DS@s2"
zfs destroy "$CHILD@s2"
assert_rc 0 "$RC" "cleanup $CHILD@s2"
zfs destroy "$GC@s2"
assert_rc 0 "$RC" "cleanup $GC@s2"

# 3. mixed: only the CHILD carries @s3 — the single child EEXIST is
#    reported, the head is NOT created (a non-recursive head snapshot now
#    succeeds), rc 1 + `no snapshots were created`, empty stdout.
zfs snapshot "$CHILD@s3"
assert_rc 0 "$RC" "snapshot $CHILD@s3 (child only)"
zfs snapshot -r "$DS@s3"
assert_rc 1 "$RC" "snapshot -r mixed (child pre-existing) refused"
assert_eq "snapshot -r mixed stderr (C parity)" \
    "cannot create snapshot '$CHILD@s3': dataset already exists
no snapshots were created" "$ERR"
assert_eq "snapshot -r mixed stdout is empty" "" "$OUT"
zfs snapshot "$DS@s3"
assert_rc 0 "$RC" "head @s3 was NOT created (re-creation succeeds)"
zfs destroy "$DS@s3"
assert_rc 0 "$RC" "cleanup $DS@s3"
zfs destroy "$CHILD@s3"
assert_rc 0 "$RC" "cleanup $CHILD@s3"

# 4. missing head: the truncated head (no `@snap`) + usage, rc 2.
zfs snapshot -r "$POOL/ghost@s"
assert_rc 2 "$RC" "snapshot -r missing head refused"
assert_eq "snapshot -r missing-head stderr (C parity)" \
    "cannot open '$POOL/ghost': dataset does not exist
$SNAP_USAGE" "$ERR"

# 5. no tag: usage only, rc 2.
zfs snapshot -r "$DS"
assert_rc 2 "$RC" "snapshot -r no-tag refused"
assert_eq "snapshot -r no-tag stderr (C parity)" "$SNAP_USAGE" "$ERR"

# 6. multi-`@` (head exists): the pinned wording + the `-r`-implied
#    `no snapshots were created`, rc 1.
zfs snapshot -r "$DS@a@b"
assert_rc 1 "$RC" "snapshot -r multi-@ refused"
assert_eq "snapshot -r multi-@ stderr (C parity)" \
    "cannot create snapshot '$DS@a@b': multiple '@' and/or '#' delimiters in name
no snapshots were created" "$ERR"

# 7. missing head + multi-`@`: the head-existence check wins (C `zfs_open`
#    runs before name validation), cannot-open + usage, rc 2.
zfs snapshot -r "$POOL/ghost@a@b"
assert_rc 2 "$RC" "snapshot -r ghost multi-@ reports the open error"
assert_eq "snapshot -r ghost multi-@ stderr (C parity)" \
    "cannot open '$POOL/ghost': dataset does not exist
$SNAP_USAGE" "$ERR"

# teardown
zfs destroy -r "$DS"
assert_rc 0 "$RC" "destroy -r $DS"
assert_eq "recursive destroy is silent" "" "$OUT"
