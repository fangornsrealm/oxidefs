#!/usr/bin/env bash
# P13 — parity refusals (plan 63_PLAN_vdev_types.md §2.8 VDEV-8 / §2.6
# VDEV-6): the refusal *surface* — where C has no flag / cannot build the
# type, OxideFS refuses with a clear error instead of silently misparsing.
#
#   --log on raidz/draid  → refused (the log aux top is not yet composable
#                            with a parity top; "a log vdev cannot be
#                            combined with raidz / draid").
#   --cache on create     → refused (C `zpool create` has no cache option —
#                            L2ARC is added after create, via `zpool add
#                            NAME cache <dev>` / `opool add NAME cache <dev>`).
#   import of a `log` / `l2cache` / `top`-typed vdev_tree entry → EINVAL;
#                            a `indirect` vdev → EOPNOTSUPP (a documented
#                            deviation — C imports it fine).
#
#   The import-refusal half is engine-level (the `opool` surface has no
#   "import a hand-built malformed config" verb) — the engine tests in
#   `crates/oxidefs-zfs/src/spa/tests/import.rs` are the acceptance:
#     - `import_refused_kinds_construct_and_refuse_with_einvalid`
#         (log/l2cache/top → EINVAL)
#     - `import_indirect_refuses_with_enotsup`
#     - `import_top_is_invalid_argument`
#   P13 exercises the CLI create-refusal half (the two `opool create`
#   rejections that are *visible* at the command surface) and cross-references
#   the engine tests for the import half.
#
#   zfs   — C's `zpool create` has no `--log`/`--cache` flag either (the
#             C usage-error is the reference the oxide text pins against);
#             the zfs gate asserts the C refusal is present (a C surface
#             self-check), not an oxide-vs-C byte diff.
#   oxide — the two `opool create` refusals, byte-pinned.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    DD="$WORK/p13z-devs"; mkdir -p "$DD"
    cleanup() { rm -f "$DD"/*.img 2>/dev/null || true; }
    trap cleanup EXIT
    printf 'P13 [zfs]\n'

    # C `zpool create` flag set is `:fndR:m:o:O:t:` (zpool_main.c:1989) —
    # no `--log` / `--cache`. The C refusal for an unknown option is the
    # surface oxide's text pins against; here we just confirm C has the
    # flag absent (usage error).
    truncate -s 64M "$DD/p13z_a.img"
    LOA="$("${SUDO[@]}" losetup -f --show "$DD/p13z_a.img")"
    cleanup() { "${SUDO[@]}" losetup -d "$LOA" 2>/dev/null || true; rm -f "$DD"/*.img 2>/dev/null || true; }
    trap cleanup EXIT
    run_cmd "${SUDO[@]}" zpool create p13z "$LOA" --log "$DD/p13z_a.img"
    if [ "$RC" -ne 0 ]; then
        ok "C `zpool create` has no --log (rc=$RC): $ERR"
    else
        fail "expected C `zpool create --log` to be refused"
    fi
    run_cmd "${SUDO[@]}" zpool create p13z "$LOA" --cache "$DD/p13z_a.img"
    if [ "$RC" -ne 0 ]; then
        ok "C `zpool create` has no --cache (rc=$RC): $ERR"
    else
        fail "expected C `zpool create --cache` to be refused"
    fi
    "${SUDO[@]}" losetup -d "$LOA" 2>/dev/null || true

    # The import-refusal half is engine-level (the `zpool` CLI has no
    # "import a malformed config" verb). The C surface self-check is the
    # gate; the oxide half is the byte-pinned text.
    printf '  NOTE  the import-refusal half (log/l2cache/top → EINVAL, indirect → EOPNOTSUPP) is engine-level (oxidefs-zfs spa/tests/import.rs), not a CLI surface.\n'

elif [ "$BACKEND" = oxide ]; then
    OPOOL="$BIN/opool"
    DD="$WORK/p13o-devs"; mkdir -p "$DD"
    export OFS_ROOT="$WORK/p13o-root"; mkdir -p "$OFS_ROOT"
    cleanup() { rm -rf "$OFS_ROOT" "$DD" 2>/dev/null || true; }
    trap cleanup EXIT
    printf 'P13 [oxide]\n'

    truncate -s 24M "$DD/p13o_rz1.img"; truncate -s 24M "$DD/p13o_rz2.img"
    truncate -s 24M "$DD/p13o_rz3.img"; truncate -s 24M "$DD/p13o_lg.img"
    truncate -s 24M "$DD/p13o_a.img";  truncate -s 24M "$DD/p13o_c.img"

    # (1) --log on raidz: the log aux top cannot be combined with a parity
    #     top → refused (C has no such combination either; the oxide text is
    #     the byte-pinned surface). The refusal text is on stderr.
    run_cmd "$OPOOL" create p13o "$DD/p13o_rz1.img" "$DD/p13o_rz2.img" "$DD/p13o_rz3.img" \
        --raidz --parity 1 --log "$DD/p13o_lg.img"
    assert_rc 1 "$RC" "create --log on raidz is refused"
    assert_contains "refusal names the combination" "a log vdev cannot be combined with raidz" "$ERR"

    # (2) --cache on create: C `zpool create` has no cache option; L2ARC is
    #     added after create → refused (the pointer to `opool add NAME cache`).
    run_cmd "$OPOOL" create p13o "$DD/p13o_a.img" --cache "$DD/p13o_c.img"
    assert_rc 1 "$RC" "create --cache is refused"
    assert_contains "refusal names --cache" "--cache is not a valid create option" "$ERR"
    assert_contains "refusal points at the add-cache path" "opool add NAME cache" "$ERR"

    # (3) the import-refusal half (log/l2cache/top → EINVAL; indirect →
    #     EOPNOTSUPP) is engine-level; cross-reference the acceptance tests.
    printf '  NOTE  import refusals (log/l2cache/top → EINVAL, indirect → EOPNOTSUPP) are engine-level:\n'
    printf '        oxidefs-zfs spa/tests/import.rs: import_refused_kinds_construct_and_refuse_with_einvalid,\n'
    printf '        import_indirect_refuses_with_enotsup, import_top_is_invalid_argument.\n'

else
    fail "P13: unknown BACKEND $BACKEND"
fi
