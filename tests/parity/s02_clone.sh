#!/usr/bin/env bash
# S02 — clone + promote (K5): clone (silent) + ORIGIN; COW isolation (the
# clone's write must not touch the origin's bytes); the promote error
# battery (non-clone / snapshot name / missing — pinned OpenZFS wordings);
# promote (silent) + the post-promote role swap (new head ORIGIN `-`, old
# head ORIGIN `clone@tag`, snapshot renamed, old name gone); the clone
# error battery (no-`@` / snap-missing / target-exists / parent-missing /
# pool-missing).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

ORIGIN="$POOL/plainds"
SNAP="$ORIGIN@s1"
CLONE="$POOL/cl1"
SNAP2="$CLONE@s1"

# COW payloads: identical size, different bytes (shared workdir, so both
# backends store the same references).
head -c 4096 /dev/urandom > "$WORK/k5s02-a.bin"
head -c 4096 /dev/urandom > "$WORK/k5s02-b.bin"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    MP="$ALTROOT/$ORIGIN"
    printf 'S02 [zfs]\n'

    # clone: origin without `@` (the name check precedes the open)
    run_cmd "${SUDO[@]}" zfs clone "$ORIGIN" "$POOL/cerr"
    assert_rc 1 "$RC" "clone without @ refused"
    assert_eq "no-@ wording (C parity)" \
        "cannot open '$ORIGIN': missing '@' delimiter in snapshot name" "$ERR"

    # fixture: head + data + snapshot
    run_cmd "${SUDO[@]}" zfs create "$ORIGIN"
    assert_rc 0 "$RC" "create $ORIGIN"
    run_cmd "${SUDO[@]}" cp "$WORK/k5s02-a.bin" "$MP/f"
    assert_rc 0 "$RC" "write payload A"
    run_cmd "${SUDO[@]}" zfs snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    assert_eq "snapshot is silent" "" "$OUT"

    # clone error battery (the origin exists now)
    run_cmd "${SUDO[@]}" zfs clone "$ORIGIN@ghost" "$POOL/cerr"
    assert_rc 1 "$RC" "missing snapshot refused"
    assert_eq "missing-snap wording (C parity)" \
        "cannot open '$ORIGIN@ghost': dataset does not exist" "$ERR"
    run_cmd "${SUDO[@]}" zfs create "$POOL/cerr"
    assert_rc 0 "$RC" "create $POOL/cerr"
    run_cmd "${SUDO[@]}" zfs clone "$SNAP" "$POOL/cerr"
    assert_rc 1 "$RC" "target exists refused"
    assert_eq "target-exists wording (C parity)" \
        "cannot create '$POOL/cerr': dataset already exists" "$ERR"
    run_cmd "${SUDO[@]}" zfs destroy "$POOL/cerr"
    assert_rc 0 "$RC" "destroy $POOL/cerr"
    run_cmd "${SUDO[@]}" zfs clone "$SNAP" "$POOL/ghost/cerr"
    assert_rc 1 "$RC" "parent missing refused"
    assert_eq "parent-missing wording (C parity)" \
        "cannot create '$POOL/ghost/cerr': parent does not exist" "$ERR"
    run_cmd "${SUDO[@]}" zfs clone "$SNAP" "otherpool/cerr"
    assert_rc 1 "$RC" "target pool missing refused"
    assert_eq "pool-missing wording (C parity)" \
        "cannot create 'otherpool/cerr': no such pool 'otherpool'" "$ERR"

    # clone: silent + ORIGIN
    run_cmd "${SUDO[@]}" zfs clone "$SNAP" "$CLONE"
    assert_rc 0 "$RC" "clone $SNAP -> $CLONE"
    assert_eq "clone is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs list -o name,type,origin "$CLONE"
    assert_rc 0 "$RC" "list $CLONE"
    NORM_OUT="$(printf '%s\n' "$OUT" | sed -e 's/[[:space:]]\{1,\}/ /g')"
    EXPECTED="NAME TYPE ORIGIN
$CLONE filesystem $SNAP"
    assert_eq "clone ORIGIN (C parity)" "$EXPECTED" "$NORM_OUT"

    # COW isolation: the clone's write must not touch the origin's bytes
    run_cmd "${SUDO[@]}" cp "$WORK/k5s02-b.bin" "$ALTROOT/$CLONE/f"
    assert_rc 0 "$RC" "write payload B to the clone"
    run_cmd md5sum "$MP/f"
    assert_eq "origin file unchanged (COW)" "$(md5of "$WORK/k5s02-a.bin")" "${OUT%% *}"
    run_cmd md5sum "$ALTROOT/$CLONE/f"
    assert_eq "clone file is the new payload" "$(md5of "$WORK/k5s02-b.bin")" "${OUT%% *}"

    # promote error battery
    run_cmd "${SUDO[@]}" zfs promote "$ORIGIN"
    assert_rc 1 "$RC" "non-clone promote refused"
    assert_eq "non-clone wording (C parity)" \
        "cannot promote '$ORIGIN': not a cloned filesystem" "$ERR"
    run_cmd "${SUDO[@]}" zfs promote "$SNAP"
    assert_rc 1 "$RC" "snapshot promote refused"
    assert_eq "snapshot-promote wording (C parity)" \
        "cannot open '$SNAP': snapshot delimiter '@' is not expected here" "$ERR"
    run_cmd "${SUDO[@]}" zfs promote "$POOL/ghost"
    assert_rc 1 "$RC" "missing promote refused"
    assert_eq "missing-promote wording (C parity)" \
        "cannot open '$POOL/ghost': dataset does not exist" "$ERR"

    # promote: silent + the role swap
    run_cmd "${SUDO[@]}" zfs promote "$CLONE"
    assert_rc 0 "$RC" "promote $CLONE"
    assert_eq "promote is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs list -o name,type,origin "$CLONE" "$SNAP2" "$ORIGIN"
    assert_rc 0 "$RC" "post-promote list"
    NORM_OUT="$(printf '%s\n' "$OUT" | sed -e 's/[[:space:]]\{1,\}/ /g')"
    EXPECTED="NAME TYPE ORIGIN
$CLONE filesystem -
$SNAP2 snapshot -
$ORIGIN filesystem $SNAP2"
    assert_eq "post-promote role swap (C parity)" "$EXPECTED" "$NORM_OUT"
    run_cmd "${SUDO[@]}" zfs list -o name "$SNAP"
    assert_rc 1 "$RC" "old snapshot name gone"
    assert_eq "old-name wording (C parity)" \
        "cannot open '$SNAP': dataset does not exist" "$ERR"

    # cleanup (the old head still holds a clone ref on the renamed snapshot)
    run_cmd "${SUDO[@]}" zfs destroy "$ORIGIN"
    assert_rc 0 "$RC" "destroy old head"
    run_cmd "${SUDO[@]}" zfs destroy "$SNAP2"
    assert_rc 0 "$RC" "destroy renamed snapshot"
    run_cmd "${SUDO[@]}" zfs destroy "$CLONE"
    assert_rc 0 "$RC" "destroy new head"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'S02 [oxide]\n'

    run_cmd "$OFS" clone "$ORIGIN" "$POOL/cerr"
    assert_rc 1 "$RC" "clone without @ refused"
    assert_eq "no-@ wording (C parity)" \
        "cannot open '$ORIGIN': missing '@' delimiter in snapshot name" "$ERR"

    run_cmd "$OFS" create "$ORIGIN"
    assert_rc 0 "$RC" "create $ORIGIN"
    run_cmd "$OFS" fs format "$ORIGIN" --size 64M
    assert_rc 0 "$RC" "format $ORIGIN"
    run_cmd "$OFS" fs create "$ORIGIN" f
    assert_rc 0 "$RC" "create f"
    run_cmd "$OFS" fs write "$ORIGIN" f --file "$WORK/k5s02-a.bin"
    assert_rc 0 "$RC" "write payload A"
    run_cmd "$OFS" snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    assert_eq "snapshot is silent" "" "$OUT"

    run_cmd "$OFS" clone "$ORIGIN@ghost" "$POOL/cerr"
    assert_rc 1 "$RC" "missing snapshot refused"
    assert_eq "missing-snap wording (C parity)" \
        "cannot open '$ORIGIN@ghost': dataset does not exist" "$ERR"
    run_cmd "$OFS" create "$POOL/cerr"
    assert_rc 0 "$RC" "create $POOL/cerr"
    run_cmd "$OFS" clone "$SNAP" "$POOL/cerr"
    assert_rc 1 "$RC" "target exists refused"
    assert_eq "target-exists wording (C parity)" \
        "cannot create '$POOL/cerr': dataset already exists" "$ERR"
    run_cmd "$OFS" destroy "$POOL/cerr"
    assert_rc 0 "$RC" "destroy $POOL/cerr"
    run_cmd "$OFS" clone "$SNAP" "$POOL/ghost/cerr"
    assert_rc 1 "$RC" "parent missing refused"
    assert_eq "parent-missing wording (C parity)" \
        "cannot create '$POOL/ghost/cerr': parent does not exist" "$ERR"
    run_cmd "$OFS" clone "$SNAP" "otherpool/cerr"
    assert_rc 1 "$RC" "target pool missing refused"
    assert_eq "pool-missing wording (C parity)" \
        "cannot create 'otherpool/cerr': no such pool 'otherpool'" "$ERR"

    run_cmd "$OFS" clone "$SNAP" "$CLONE"
    assert_rc 0 "$RC" "clone $SNAP -> $CLONE"
    assert_eq "clone is silent" "" "$OUT"
    run_cmd "$OFS" list -o name,type,origin "$CLONE"
    assert_rc 0 "$RC" "list $CLONE"
    NORM_OUT="$(printf '%s\n' "$OUT" | sed -e 's/[[:space:]]\{1,\}/ /g')"
    EXPECTED="NAME TYPE ORIGIN
$CLONE filesystem $SNAP"
    assert_eq "clone ORIGIN (C parity)" "$EXPECTED" "$NORM_OUT"

    # COW isolation (each `ofs fs` call is a fresh mount)
    run_cmd "$OFS" fs write "$CLONE" f --file "$WORK/k5s02-b.bin"
    assert_rc 0 "$RC" "write payload B to the clone"
    "$OFS" fs read "$ORIGIN" f > "$WORK/k5s02-orig.bin" 2>"$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "read origin f"
    "$OFS" fs read "$CLONE" f > "$WORK/k5s02-cl.bin" 2>"$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "read clone f"
    assert_eq "origin file unchanged (COW)" "$(md5of "$WORK/k5s02-a.bin")" "$(md5of "$WORK/k5s02-orig.bin")"
    assert_eq "clone file is the new payload" "$(md5of "$WORK/k5s02-b.bin")" "$(md5of "$WORK/k5s02-cl.bin")"

    run_cmd "$OFS" promote "$ORIGIN"
    assert_rc 1 "$RC" "non-clone promote refused"
    assert_eq "non-clone wording (C parity)" \
        "cannot promote '$ORIGIN': not a cloned filesystem" "$ERR"
    run_cmd "$OFS" promote "$SNAP"
    assert_rc 1 "$RC" "snapshot promote refused"
    assert_eq "snapshot-promote wording (C parity)" \
        "cannot open '$SNAP': snapshot delimiter '@' is not expected here" "$ERR"
    run_cmd "$OFS" promote "$POOL/ghost"
    assert_rc 1 "$RC" "missing promote refused"
    assert_eq "missing-promote wording (C parity)" \
        "cannot open '$POOL/ghost': dataset does not exist" "$ERR"

    run_cmd "$OFS" promote "$CLONE"
    assert_rc 0 "$RC" "promote $CLONE"
    assert_eq "promote is silent" "" "$OUT"
    run_cmd "$OFS" list -o name,type,origin "$CLONE" "$SNAP2" "$ORIGIN"
    assert_rc 0 "$RC" "post-promote list"
    NORM_OUT="$(printf '%s\n' "$OUT" | sed -e 's/[[:space:]]\{1,\}/ /g')"
    EXPECTED="NAME TYPE ORIGIN
$CLONE filesystem -
$SNAP2 snapshot -
$ORIGIN filesystem $SNAP2"
    assert_eq "post-promote role swap (C parity)" "$EXPECTED" "$NORM_OUT"
    run_cmd "$OFS" list -o name "$SNAP"
    assert_rc 1 "$RC" "old snapshot name gone"
    assert_eq "old-name wording (C parity)" \
        "cannot open '$SNAP': dataset does not exist" "$ERR"

    run_cmd "$OFS" destroy "$ORIGIN"
    assert_rc 0 "$RC" "destroy old head"
    run_cmd "$OFS" destroy "$SNAP2"
    assert_rc 0 "$RC" "destroy renamed snapshot"
    run_cmd "$OFS" destroy "$CLONE"
    assert_rc 0 "$RC" "destroy new head"

else
    fail "S02: unknown BACKEND $BACKEND"
fi
