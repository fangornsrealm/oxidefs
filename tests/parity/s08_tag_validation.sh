#!/usr/bin/env bash
# S08 — hold tag validation (K5 §8 D17): the `.`-reserved prefix and the
# on-disk width cap (C `MAXNAMELEN` = 255).
#
#   - `.`-prefix (hold-only): C `zfs_do_hold_rele_impl` (zfs_main.c) prints
#     `tag may not start with '.'` + the `hold` usage block and exits **2**
#     (`usage(B_FALSE)`), *before any kernel I/O*. Probed byte-exact on live
#     OpenZFS 2.4.4 and reproduced by the engine's `HOLD_USAGE`. This case is
#     safe on both backends (it never reaches the kernel), so it is shared.
#
#   - tag-too-long (E2BIG): a tag wider than 255 bytes is E2BIG →
#     `EZFS_TAGTOOLONG` → `cannot hold snapshot '<name>': tag too long`
#     (`zfs_hold_nvl`, libzfs_dataset.c:5065; the text in libzfs_util.c:238).
#     The 255-byte tag is the cap and is accepted (C `strlen(htag) >
#     MAXNAMELEN` is a strict `>`).
#
# ZFS-BRANCH CAUTION: the live `zfs hold <256-char>` probe **wedged the
# kernel** (the `txg_sync`/`jbd2` D-state stall that required a reboot), so
# the tag-too-long case is asserted **only on the oxide branch**. The `zfs`
# branch runs the `.`-tag case (safe: rejected before the kernel) and skips
# the width-cap cases, pinning them out of zfs parity as a live C defect.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/tv"
SNAP="$DS@s1"

# The C `.`-tag refusal, byte-exact (both backends): the `tag may not start
# with '.'` line + the `hold` usage block (the `hold` line is tab-indented,
# blank lines between paragraphs), no trailing newline (lib.sh `run_cmd`
# strips it). Built with printf -v to keep the quoting unambiguous.
TAB=$'\t'
printf -v DOT_ERR \
  "tag may not start with '.'\nusage:\n%s\n\nFor the property list, run: zfs set|get\n\nFor the delegated permission list, run: zfs allow|unallow\n\nFor further help on a command or topic, run: zfs help [<topic>]" \
  "${TAB}hold [-r] <tag> <snapshot> ..."

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    zfs() { run_cmd "${SUDO[@]}" zfs "$@"; }
    printf 'S08 [zfs]\n'
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    zfs() { run_cmd "$OFS" "$@"; }
    printf 'S08 [oxide]\n'
else
    fail "S08: unknown BACKEND $BACKEND"
fi

# fixture: a dataset + a snapshot to hold
zfs create "$DS"
assert_rc 0 "$RC" "create $DS"
assert_eq "create is silent" "" "$OUT"
zfs snapshot "$SNAP"
assert_rc 0 "$RC" "snapshot $SNAP"

# 1. `.`-prefix hold: a command-level error -- rc 2, the tag line + usage,
#    byte-exact (both backends). The hold is rejected before it is applied.
zfs hold .t "$SNAP"
assert_rc 2 "$RC" "hold dot-tag refused (C usage B_FALSE)"
assert_eq "dot-tag stderr (C parity)" "$DOT_ERR" "$ERR"

# 2. tag-too-long (E2BIG) -- oxide branch only (the live C probe wedged the
#    kernel; the zfs branch pins these out of parity as a live C defect).
if [ "$BACKEND" = oxide ]; then
    LONG256="$(printf 'a%.0s' {1..256})"
    LONG255="$(printf 'a%.0s' {1..255})"
    [ "${#LONG256}" -eq 256 ] || fail "tag length guard: 256 (got ${#LONG256})"
    [ "${#LONG255}" -eq 255 ] || fail "tag length guard: 255 (got ${#LONG255})"

    # 256 bytes (one past MAXNAMELEN) -> E2BIG, the exact C wording.
    zfs hold "$LONG256" "$SNAP"
    assert_rc 1 "$RC" "256-char hold refused (E2BIG)"
    assert_eq "256-char stderr (EZFS_TAGTOOLONG, C parity)" \
        "cannot hold snapshot '$SNAP': tag too long" "$ERR"

    # 255 bytes (the MAXNAMELEN cap) -> accepted, silent.
    zfs hold "$LONG255" "$SNAP"
    assert_rc 0 "$RC" "255-char hold (within MAXNAMELEN)"
    assert_eq "255-char hold is silent" "" "$OUT"
    # release it so the teardown destroy is not hold-blocked
    zfs release "$LONG255" "$SNAP"
    assert_rc 0 "$RC" "release 255-char tag"
    assert_eq "release is silent" "" "$OUT"
fi

# teardown (the dot-tag hold was refused, so nothing blocks the destroy)
zfs destroy -r "$DS"
assert_rc 0 "$RC" "destroy -r $DS"
assert_eq "destroy -r is silent" "" "$OUT"
