#!/bin/sh
# nnz.sh <file> [blocksize] — print offsets of blocks containing any nonzero byte
f="$1"; bs="${2:-262144}"; total=$(stat -c%s "$f"); i=0
dd if=/dev/zero of=/tmp/zero_$bs bs="$bs" count=1 2>/dev/null
while [ $i -lt $total ]; do
    if ! dd if="$f" bs="$bs" skip=$((i/bs)) count=1 2>/dev/null | cmp -s - "/tmp/zero_$bs"; then
        echo "nnz at $i"
    fi
    i=$((i + bs))
done
