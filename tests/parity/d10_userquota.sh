#!/usr/bin/env bash
# D10 — userspace/groupspace/projectspace (K4 D10): per-UID/GID quota +
# usage reports (C: zfs userspace / groupspace / projectspace →
# zfs_do_userspace, cmd/zfs/zfs_main.c:3362) and per-file projid.
#
# INVAL (documented) — the K4 gate's own escape hatch (50_PLAN_K4.md §2):
# "Gated on K4 ZPL + SA layer; if SA is not yet complete, D10 is marked
# INVAL and documented."
#
# Engine state (verified 2026-10-07):
#   - the SA layer (Layer 4 §4.6, sa.c) is unported — oxidefs-zfs::dmu has
#     no sa module; dnode bonus carries no SA record;
#   - no userquota/groupquota ZAP objects (C: zfs_quota.c
#     zfs_userquota_prop_to_obj); `userquota`/`groupquota` appear only in
#     the dsl delegation allow-list, not as functional props;
#   - no per-inode uid/gid/projid quota counters (C: zfs_quota.c quota
#     hooks) and no projid in the znode record;
#   - `ofs` exposes no userspace/groupspace/project verbs (main.rs).
#
# The C oracle implements the verbs (live OpenZFS `zfs userspace` works),
# but parity is impossible until the SA layer + quota ZAP land → self-skip
# via the exit-99 SKIP convention (run.sh run_x records the row as SKIP —
# not a failure, nothing lands in FAILURES). Re-run this script (it will
# then need the real assertions ported in) once the SA layer +
# zfs_quota.c-equivalent quota ZAP + projid are implemented.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

if [ "$BACKEND" = zfs ]; then
    printf 'D10 [zfs]\n'
elif [ "$BACKEND" = oxide ]; then
    printf 'D10 [oxide]\n'
else
    fail "D10: unknown BACKEND $BACKEND"
fi

skip "D10: INVAL (documented) — SA layer (sa.c, Layer 4 §4.6) + zfs_quota.c userquota/groupquota ZAP + per-inode projid unimplemented; the C oracle implements the verbs but parity requires them (K4 gate escape hatch, 50_PLAN_K4.md §2)"
