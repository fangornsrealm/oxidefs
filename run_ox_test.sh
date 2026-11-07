#!/bin/sh
# Temporary: run the oxidefs-zfs test suite, summarize results.
cd /home/alexander/zfs/oxidefs
cargo test -p oxidefs-zfs > /tmp/ox_test.log 2>&1
echo "cargo exit=$?"
echo "---- failures ----"
grep -E "FAILED|panicked|error\[" /tmp/ox_test.log | head -20
echo "---- results ----"
grep -E "test result:" /tmp/ox_test.log
