#!/usr/bin/env bash
# Encrypted multi-block C→OX verification, per cipher (the definitive
# C-compat check for the `dnode_bp_auth_buf` psize-sentinel fix): C
# OpenZFS 2.4.4 creates an encrypted pool (keyformat=raw), writes a
# single-block file AND a multi-block file (1 MiB = 8 blocks at the
# default 128K recordsize), exports; OX imports the on-disk image and
# both files must read back byte-exact.
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN="$HERE/../../target/debug"
WORK="$HERE/results/work/encmultiblock"
PASS=0; FAIL=0

lc_pattern() {
    local seed="$1" n="$2" i=0
    while [ "$i" -lt "$n" ]; do printf 'em %s %08d\n' "$seed" "$i"; i=$((i + 1)); done
}

for cipher in aes-128-ccm aes-128-gcm aes-192-ccm aes-192-gcm aes-256-ccm aes-256-gcm; do
    pool="em_${cipher}"
    D="$WORK/$cipher"
    # The C **root** key is always 32 bytes (ZIO_CRYPT_KEY_ROOT_KEY_LEN);
    # the cipher selects only the HKDF-derived *data* key length (16/24/32).
    keybytes=32
    rm -rf "$D"; mkdir -p "$D/altroot" "$D/oxroot"
    dd if=/dev/zero of="$D/disk.img" bs=1M count=128 status=none
    dd if=/dev/urandom of="$D/key.raw" bs="$keybytes" count=1 status=none
    hexkey="$(od -An -v -tx1 "$D/key.raw" | tr -d ' \n')"

    # Payloads: 4 KiB (one block) + 1 MiB (8 blocks, multi-block dnode map).
    lc_pattern "enc-$cipher" 4096 > "$D/small.bin"
    lc_pattern "enc-$cipher" 1048576 > "$D/big.bin"
    want_small="$(md5sum "$D/small.bin" | cut -d' ' -f1)"
    want_big="$(md5sum "$D/big.bin" | cut -d' ' -f1)"

    fail_c() { echo "FAIL[$cipher] $1"; FAIL=$((FAIL + 1)); return; }

    sudo zpool create -O encryption=on -O keyformat=raw \
        -O "keylocation=file://$D/key.raw" \
        -o altroot="$D/altroot" "$pool" "$D/disk.img" \
        || fail_c "zpool create"
    sudo zfs create "$pool/data" || fail_c "zfs create"
    sudo cp "$D/small.bin" "$D/big.bin" "$D/altroot/$pool/data/" \
        || fail_c "cp payloads"
    [ "$(sudo md5sum "$D/altroot/$pool/data/big.bin" | cut -d' ' -f1)" = "$want_big" ] \
        || fail_c "C-side readback differs before export (harness error)"
    sudo zpool export "$pool" || fail_c "zpool export"

    OFS_ROOT_DIR="$D/oxroot" OFS_ROOT="$D/oxroot" OFS_DATASET_KEY="$hexkey" \
        "$BIN/opool" import "$pool" -d "$D" 2> "$D/import.err" \
        || { fail_c "opool import: $(cat "$D/import.err")"; }
    OFS_ROOT_DIR="$D/oxroot" OFS_ROOT="$D/oxroot" OFS_DATASET_KEY="$hexkey" \
        "$BIN/ofs" fs read "$pool/data" small.bin > "$D/small.out" 2> "$D/read_small.err"
    OFS_ROOT_DIR="$D/oxroot" OFS_ROOT="$D/oxroot" OFS_DATASET_KEY="$hexkey" \
        "$BIN/ofs" fs read "$pool/data" big.bin > "$D/big.out" 2> "$D/read_big.err"
    # The original repro symptom was a failed/empty **readdir** — pin it.
    OFS_ROOT_DIR="$D/oxroot" OFS_ROOT="$D/oxroot" OFS_DATASET_KEY="$hexkey" \
        "$BIN/ofs" fs ls "$pool/data" > "$D/ls.out" 2> "$D/ls.err"

    got_small="$(md5sum "$D/small.out" 2>/dev/null | cut -d' ' -f1)"
    got_big="$(md5sum "$D/big.out" 2>/dev/null | cut -d' ' -f1)"
    if [ "$(grep -cx small.bin "$D/ls.out" 2>/dev/null)" != 1 ] || \
       [ "$(grep -cx big.bin "$D/ls.out" 2>/dev/null)" != 1 ]; then
        echo "FAIL[$cipher] readdir: $(tr '\n' ' ' < "$D/ls.out" 2>/dev/null) [$(cat "$D/ls.err" 2>/dev/null)]"
        FAIL=$((FAIL + 1)); continue
    fi
    if [ "$got_small" = "$want_small" ] && [ "$got_big" = "$want_big" ]; then
        echo "PASS[$cipher] small=$want_small big=$want_big (ls: $(tr '\n' ' ' < "$D/ls.out"))"
        PASS=$((PASS + 1))
    else
        echo "FAIL[$cipher] small want=$want_small got=$got_small big want=$want_big got=$got_big"
        sed 's/^/    /' "$D/read_small.err" "$D/read_big.err" 2>/dev/null
        FAIL=$((FAIL + 1))
    fi
done

echo "=== enc_multiblock_verify: $PASS pass / $FAIL fail (work: $WORK) ==="
[ "$FAIL" -eq 0 ]
