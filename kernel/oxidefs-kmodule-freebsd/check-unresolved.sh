#!/bin/sh
# check-unresolved.sh — verify the FreeBSD module's undefined-symbol surface
# against the running kernel's exported symbols.
#
# The FreeBSD kernel resolves a loaded module's undefined symbols against
# vmlinux at `kldload` time. A symbol that is not exported there causes the
# load to fail (or, worse for a C wedge, to panic with an unresolved
# relocation). This script lists every undefined symbol in the `.ko` and
# checks each one against the live kernel's symbol table
# (`/boot/kernel/kernel`), so a build that looks green cannot ship a module
# whose link only "works" because the kernel happens to export the symbol.
#
# Usage:  check-unresolved.sh <oxidefs.ko> [kernel]
#   kernel defaults to /boot/kernel/kernel.
#
# Exit 0: every undefined symbol resolves. Exit 1: at least one is missing.

set -u

KO=${1:?usage: check-unresolved.sh <oxidefs.ko> [kernel]}
KERNEL=${2:-/boot/kernel/kernel}

[ -f "$KO" ]     || { echo "check-unresolved: no such file: $KO" >&2; exit 2; }
[ -f "$KERNEL" ] || { echo "check-unresolved: no such kernel: $KERNEL" >&2; exit 2; }

# `nm` prints `addr type name` for defined symbols and `U name` (no
# address) for undefined ones, so the name is always the last field and
# the type the second-to-last. Defined: type one of T/D/B/R/W/A/V/G/I.
nm "$KERNEL" 2>/dev/null \
    | awk 'NF>=3 && $1 ~ /^[0-9a-f]+$/ && $2 ~ /^[TDBRWAGVI]$/ {print $NF}' \
    | sort -u > /tmp/.oxidefs-kdef.$$ || { echo "check-unresolved: nm failed" >&2; exit 2; }

# The module's *undefined* symbols.
nm "$KO" 2>/dev/null \
    | awk 'NF==2 && $1 == "U" {print $2}' \
    | sort -u > /tmp/.oxidefs-kund.$$

missing=0
total=0
while IFS= read -r sym; do
    [ -n "$sym" ] || continue
    total=$((total + 1))
    if grep -qx "$sym" /tmp/.oxidefs-kdef.$$; then
        :
    else
        # Not a strong export — but the kernel's `copyin`/`memcpy`/… are
        # `ifunc` resolvers (type `i`), which `nm` reports with an `I`/`i`
        # entry. Accept those too: they resolve the same way.
        if nm "$KERNEL" 2>/dev/null | awk '$2 ~ /^[iI]$/ {print $3}' | grep -qx "$sym"; then
            :
        else
            echo "  MISSING  $sym" >&2
            missing=$((missing + 1))
        fi
    fi
done < /tmp/.oxidefs-kund.$$

rc=0
if [ "$missing" -ne 0 ]; then
    echo "check-unresolved: $missing/$total undefined symbols do not resolve against $KERNEL" >&2
    rc=1
else
    echo "check-unresolved: all $total undefined symbols resolve against $KERNEL"
fi
rm -f /tmp/.oxidefs-kdef.$$ /tmp/.oxidefs-kund.$$
exit $rc
