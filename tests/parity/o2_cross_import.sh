#!/usr/bin/env bash
# o2_cross_import.sh — O2 `zpool import` L3 (OX-uses-C) driver.
#
# OX imports a *C-created* pool (`ctest2`, the L0/L1 control) from a fresh copy
# of its label images, then renders `status` / `get all`. This is the O2 L3
# interop direction (the reverse of the O1 L2 "C imports OX" gate in
# matrix.sh).
#
# Flow (assertions inline):
#   0. Fresh OFS_ROOT (drop any `spa_pools.json`) + fresh cpool image copies.
#   1. `opool tryimport -d <cpool>` — the `show_import` detail block must
#      name the top vdev `mirror-0` (C `zpool_vdev_name` `VDEV_NAME_TYPE_ID`),
#      NOT the bare `mirror` (the old O2 status delta) and NOT `mirror-1`
#      (the old O2 import delta: `walk_import_rows` `+1`, refuted by C
#      `vdev_alloc` `VDEV_ALLOC_LOAD`, vdev.c:822).
#   2. `opool import ctest2` — the C control's labels are ACTIVE, so the
#      non-forced import must be refused: "pool is active, use -F" (C
#      `zpool import` cross-host gating).
#   3. `opool import -F ctest2` — forced import succeeds (rc=0).
#   4. `opool status ctest2` + `opool get -p all` — parity vs `zpool status`
#      on the C control (no `FEAT_DISABLED` block, `mirror-0`, states, error
#      line).
#
# Hard safety rules (mirrors matrix.sh):
#   * The C control pool is never exported/re-imported by this script — it
#     stays the L0/L1 reference (its labels stay ACTIVE).
#   * OX writes only under $OXROOT (a throwaway OFS_ROOT) and $CP (the copied
#     images). Never under scratch/parity/c/.
#   * The C-side `zpool status` (parity reference) runs under `timeout 30`.
#
# Usage:  o2_cross_import.sh
# Exit:   0 if every assertion passes, 1 otherwise, 2 on harness error.

set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"   # repo root (tests/parity/../..)
PAR=$ROOT/scratch/parity
OFSROOT=$PAR/o2_ofsroot          # throwaway OX OFS_ROOT for this run
CP=$PAR/o2_cpool                 # fresh copies of the C control's labels
CCTL=$PAR/c                      # the live C control (read-only reference)
LEG_BYTES=67108864               # 64 MiB, the control geometry
POOL=ctest2
CZ_TIMEOUT=30

OXBIN=$ROOT/target/release/opool
if [ ! -x "$OXBIN" ]; then
    echo "harness: release binary missing; run `cargo build --release -p opool` first" >&2
    exit 2
fi
if [ ! -f "$CCTL/c0.img" ] || [ ! -f "$CCTL/c1.img" ]; then
    echo "harness: C control images missing at $CCTL/{c0,c1}.img" >&2
    exit 2
fi

pass=0
fail=0
ok()   { echo "  PASS: $1"; pass=$((pass + 1)); }
bad()  { echo "  FAIL: $1"; fail=$((fail + 1)); }
# assert_contains <haystack-file> <needle> <label>
assert_contains() {
    if grep -qF -- "$2" "$1"; then ok "$3"; else bad "$3 (wanted: '$2')"; fi
}
# assert_not_contains <haystack-file> <needle> <label>
assert_not_contains() {
    if grep -qF -- "$2" "$1"; then bad "$3 (unexpected: '$2')"; else ok "$3"; fi
}
# assert_not_regex <haystack-file> <extended-regex> <label>
# (fixed-string grep can't express "a bare `mirror` but not `mirror-0`":
#  `grep -F 'mirror\n'` drops the newline and matches the `mirror` substring
#  of `mirror-0`. Use a regex: `mirror` followed by whitespace or EOL.)
assert_not_regex() {
    if grep -qE -- "$2" "$1"; then bad "$3 (unexpected match: '$2')"; else ok "$3"; fi
}

echo "=== O2 L3: OX imports the C control pool ($POOL) ==="

# ── 0. Fresh state ────────────────────────────────────────────────────────────
rm -rf "$OFSROOT" "$CP"
mkdir -p "$OFSROOT" "$CP"
dd if="$CCTL/c0.img" of="$CP/c0.img" bs=1M conv=notrunc 2>/dev/null
dd if="$CCTL/c1.img" of="$CP/c1.img" bs=1M conv=notrunc 2>/dev/null

run_ox() { ( cd "$ROOT" && OFS_ROOT="$OFSROOT" "$OXBIN" "$@" ); }

# ── 1. tryimport — the detail block must name the top vdev mirror-0 ──────────
echo "── tryimport -d (assert mirror-0, no bare 'mirror' / 'mirror-1') ──"
timp=$(run_ox tryimport -d "$CP" 2>&1); rc_timp=$?
echo "$timp" > "$OFSROOT/.timp"
[ $rc_timp -eq 0 ] && ok "tryimport rc=0" || bad "tryimport rc=$rc_timp"
assert_contains   "$OFSROOT/.timp" "mirror-0"  "top vdev named mirror-0"
assert_not_contains "$OFSROOT/.timp" "mirror-1" "no stale mirror-1 (old +1 bug)"
assert_not_regex  "$OFSROOT/.timp" 'mirror([[:space:]]|$)' "no bare 'mirror' (old status delta)"

# ── 2. non-forced import — C labels are ACTIVE, so refuse with 'use -F' ──────
echo "── import (non-forced) must refuse: pool is active ──"
imp=$(run_ox import "$POOL" -d "$CP" 2>&1); rc_imp=$?
echo "$imp" > "$OFSROOT/.imp"
[ $rc_imp -ne 0 ] && ok "non-forced import refused (rc=$rc_imp)" \
                  || bad "non-forced import unexpectedly succeeded"
assert_contains "$OFSROOT/.imp" "pool is active, use -F" "refusal cites 'pool is active, use -F'"

# ── 3. forced import — succeeds ───────────────────────────────────────────────
echo "── import -F (forced) must succeed ──"
impf=$(run_ox import -F "$POOL" -d "$CP" 2>&1); rc_impf=$?
[ $rc_impf -eq 0 ] && ok "forced import rc=0" || { bad "forced import rc=$rc_impf"; echo "$impf"; }
[ -f "$OFSROOT/spa_pools.json" ] && ok "spa_pools.json registered" || bad "spa_pools.json absent"

# ── 4. status / get-all parity vs the C control ──────────────────────────────
echo "── status + get -p all parity vs C ──"
st_ox=$(run_ox status "$POOL" 2>&1); rc_st=$?
echo "$st_ox" > "$OFSROOT/.status"
[ $rc_st -eq 0 ] && ok "opool status rc=0" || bad "opool status rc=$rc_st"
assert_contains     "$OFSROOT/.status" "mirror-0"  "status names mirror-0"
assert_not_contains "$OFSROOT/.status" "status: Some supported and requested features" \
                    "no FEAT_DISABLED block (Delta A)"
assert_not_regex  "$OFSROOT/.status" 'mirror([[:space:]]|$)' "status has no bare 'mirror'"

get_ox=$(run_ox get -p all "$POOL" 2>&1); rc_get=$?
[ $rc_get -eq 0 ] && ok "opool get -p all rc=0" || bad "opool get -p all rc=$rc_get"
echo "$get_ox" > "$OFSROOT/.getall"

# C reference (the control stays imported; this is read-only `status`).
st_c=$( ( cd "$ROOT" && sudo timeout "$CZ_TIMEOUT" zpool status "$POOL" ) 2>&1 ); rc_c=$?
echo "$st_c" > "$OFSROOT/.status_c"
if [ $rc_c -eq 0 ]; then
    ok "C control zpool status rc=0"
    # Normalise the pool-name indent (C prints `  pool:`) and diff the body.
    diff <(sed 's/^  pool:/pool:/' "$OFSROOT/.status_c") <(sed 's/^  pool:/pool:/' "$OFSROOT/.status") \
        > "$OFSROOT/.status_diff" && ok "status body matches C" \
        || bad "status body differs from C (see .status_diff)"
else
    echo "  (C control status rc=$rc_c — skipping body diff; check the control)"
fi

# ── roll-up ───────────────────────────────────────────────────────────────────
echo
echo "=== O2 L3 roll-up: $pass passed, $fail failed ==="
if [ "$fail" -gt 0 ]; then
    echo "artifacts left at $OFSROOT (.timp/.imp/.status/.getall/.status_c)"
    exit 1
fi
exit 0
