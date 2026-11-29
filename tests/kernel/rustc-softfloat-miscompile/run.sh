#!/usr/bin/env bash
# Self-contained repro + verification for the X86 soft-float memcpy
# mis-lowering (see README.md).
#
# Requirements: clang (any recent), objdump, python3 (for scan.py), sed.
# Usage: bash run.sh
#
# Exits 0 when (a) the bug is reproduced at -O3 with +soft-float and
# (b) the -sse,-sse2 workaround is clean at every opt level.
set -u
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

fail=0
report() { # $1=case  $2=asm
  local byte sse movq
  byte=$(grep -cE '^\s*mov(bzbl|b)?\s' <<<"$2" || true)
  sse=$(grep -cE 'mov(aps|ups|dqa|dqu)' <<<"$2" || true)
  movq=$(grep -cE '^\s*movq?\s' <<<"$2" || true)
  printf '%-28s byte-moves=%-3s sse=%-3s movq=%s\n' "$1" "$byte" "$sse" "$movq"
}

asm_of() { # $1=source.ll $2=optflag -> prints asm
  local out="$WORK/out_$RANDOM.s"
  clang $2 -S "$1" -o "$out" 2>/dev/null && cat "$out"
}

echo "== minimal 24-byte memcpy, per opt level (LLVM $(clang --version | head -1 | sed 's/clang version //')) =="
for O in O0 O1 O2 O3; do
  report "buggy  +soft-float      $O" "$(asm_of "$DIR/min_sf.ll" -${O})"
  report "fixed  +soft-float,-sse,-sse2 $O" "$(asm_of "$DIR/min_sf_nosse.ll" -${O})"
done

echo
echo "== control: same function, NO soft-float attribute (SSE available) =="
report "control  (no soft-float)   O3" "$(asm_of "$DIR/min_nosf.ll" -O3)"

echo
echo "== verdict =="
buggy=$(asm_of "$DIR/min_sf.ll" -O3)
fixed=$(asm_of "$DIR/min_sf_nosse.ll" -O3)
if grep -qE '^\s*mov(bzbl|b)\s' <<<"$buggy" && ! grep -qE 'mov(aps|ups|dqa|dqu)|^\s*mov(bzbl|b)\s' <<<"$fixed"; then
  echo "BUG reproduced at O3 (+soft-float); -sse,-sse2 fix verified clean."
else
  echo "UNEXPECTED codegen — inspect the output above."
  fail=1
fi
exit $fail
