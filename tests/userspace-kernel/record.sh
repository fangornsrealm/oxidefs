#!/usr/bin/env bash
# G3 driver (70_PLAN §7 item 3 / §8): drive every IocCmd through the real
# dispatch_control, (re)emit the .req/.resp fixtures + manifest.tsv, and verify
# completeness (one .req + one .resp + one manifest row per IocCmd::ALL row)
# with no FAIL.
#
# No root required. Usage:
#   bash tests/userspace-kernel/record.sh      (or `make userspace-test`)
set -uo pipefail

USK_SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=tests/userspace-kernel/lib.sh
. "$USK_SRC_DIR/lib.sh"

# One .req/.resp pair per IocCmd::ALL row: 44 rows (43 unique ioctl codes —
# VdevGetProp and VdevGetProps both register 0x5a55).
EXPECTED_ROWS=44

cd "$USK_ROOT"

echo "=== G3: record L1 fixtures (USERSPACE_KERNEL_RECORD=1) ==="

# The harness (tests/userspace.rs) is the single producer of the fixture set,
# so clear any stale generated fixtures first: a removed row must not linger and
# inflate the completeness count. (manifest.tsv is rewritten wholesale by the
# harness, so it need not be removed here.)
rm -f "$USK_FIX"/*.req "$USK_FIX"/*.resp

run_cmd env USERSPACE_KERNEL_RECORD=1 cargo test -p oxidefs-fuse --test userspace
if [ "$RC" -ne 0 ]; then
    printf '%s\n' "$ERR" | sed 's/^/    /'
    fail "record mode: cargo test failed (see above)"
fi

REQS="$(ls "$USK_FIX"/*.req 2>/dev/null | wc -l | tr -d ' ')"
RESPS="$(ls "$USK_FIX"/*.resp 2>/dev/null | wc -l | tr -d ' ')"
if [ -f "$USK_MANIFEST" ]; then
    ROWS="$(tail -n +2 "$USK_MANIFEST" | grep -c .)"
else
    ROWS=0
fi

echo "  .req=$REQS  .resp=$RESPS  manifest_rows=$ROWS   (expected $EXPECTED_ROWS each)"
[ "$REQS"  -eq "$EXPECTED_ROWS" ] || fail "incomplete: $REQS .req != $EXPECTED_ROWS"
[ "$RESPS" -eq "$EXPECTED_ROWS" ] || fail "incomplete: $RESPS .resp != $EXPECTED_ROWS"
[ "$ROWS"  -eq "$EXPECTED_ROWS" ] || fail "incomplete: $ROWS manifest rows != $EXPECTED_ROWS"

ok "G3: complete fixture set ($REQS req / $RESPS resp / $ROWS manifest rows), no FAIL"
