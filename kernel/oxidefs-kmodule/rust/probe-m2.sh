#!/bin/sh
# Compile probe-m2.rs (the M2 API probe) against one kernel tree's rmetas,
# using the same flag set `build-libs.sh` uses for the closure (proven on
# both trees) plus the module's closure `--extern` map. Success = every
# kernel / alloc / engine API named in the probe is available on that tree.
#
#   probe-m2.sh <cache-dir> <closure-out-dir> <kver-major> <kver-minor>

set -e

CACHE=$(readlink -f "$1")
OUT=$(readlink -f "$2")
MAJOR=$3
MINOR=$4
RUSTC=${RUSTC:-/usr/bin/rustc}
TARGET="$CACHE/scripts/target.json"

[ -f "$OUT/liballoc.rlib" ] || { echo "closure missing in $OUT (run build-libs.sh first)" >&2; exit 2; }

cd "$(dirname "$0")"

# The full closure extern map (the module may name any of these; the probe
# names a subset, but the map must be complete so the loaded rmetas resolve).
EXT="--extern alloc=$OUT/liballoc.rlib"
EXT="$EXT --extern oxidefs_core=$OUT/liboxidefs_core.rlib"
EXT="$EXT --extern serde=$OUT/libserde.rlib"
EXT="$EXT --extern serde_core=$OUT/libserde_core.rlib"
EXT="$EXT --extern libc=$OUT/liblibc.rlib"
EXT="$EXT --extern log=$OUT/liblog.rlib"
EXT="$EXT --extern typenum=$OUT/libtypenum.rlib"
EXT="$EXT --extern generic_array=$OUT/libgeneric_array.rlib"
EXT="$EXT --extern subtle=$OUT/libsubtle.rlib"
EXT="$EXT --extern block_buffer=$OUT/libblock_buffer.rlib"
EXT="$EXT --extern crypto_common=$OUT/libcrypto_common.rlib"
EXT="$EXT --extern digest=$OUT/libdigest.rlib"
EXT="$EXT --extern cfg_if=$OUT/libcfg_if.rlib"
EXT="$EXT --extern cpufeatures=$OUT/libcpufeatures.rlib"
EXT="$EXT --extern sha2=$OUT/libsha2.rlib"
EXT="$EXT --extern hmac=$OUT/libhmac.rlib"
EXT="$EXT --extern hkdf=$OUT/libhkdf.rlib"
EXT="$EXT --extern lz4_flex=$OUT/liblz4_flex.rlib"
EXT="$EXT --extern opaque_debug=$OUT/libopaque_debug.rlib"
EXT="$EXT --extern inout=$OUT/libinout.rlib"
EXT="$EXT --extern cipher=$OUT/libcipher.rlib"
EXT="$EXT --extern aes=$OUT/libaes.rlib"
EXT="$EXT --extern ctr=$OUT/libctr.rlib"
EXT="$EXT --extern aead=$OUT/libaead.rlib"
EXT="$EXT --extern universal_hash=$OUT/libuniversal_hash.rlib"
EXT="$EXT --extern polyval=$OUT/libpolyval.rlib"
EXT="$EXT --extern ghash=$OUT/libghash.rlib"
EXT="$EXT --extern aes_gcm=$OUT/libaes_gcm.rlib"
EXT="$EXT --extern oxidefs_nvpair=$OUT/liboxidefs_nvpair.rlib"
EXT="$EXT --extern oxidefs_kernel=$OUT/liboxidefs_kernel.rlib"
EXT="$EXT --extern oxidefs_safe=$OUT/liboxidefs_safe.rlib"
EXT="$EXT --extern oxidefs_zstd=$OUT/liboxidefs_zstd.rlib"
EXT="$EXT --extern oxidefs_zfs=$OUT/liboxidefs_zfs.rlib"
EXT="$EXT --extern oxidefs_kmod_adapter=$OUT/liboxidefs_kmod_adapter.rlib"

"$RUSTC" --edition=2021 \
    --target="$TARGET" --sysroot=/dev/null \
    -L "$CACHE/rust/" -L "$OUT" -L "$OUT/host/target/release/deps" \
    --crate-type rlib -Zunstable-options \
    -Cpanic=abort -Cembed-bitcode=n -Ccodegen-units=1 \
    -Crelocation-model=static -Ccode-model=kernel -Cno-redzone=y -O \
    --cfg MODULE --cfg "kmod_kver_major=\"$MAJOR\"" --cfg "kmod_kver_minor=\"$MINOR\"" \
    $EXT \
    --extern kernel --extern pin_init \
    --emit=obj -o "$OUT/.probe-m2.o" probe-m2.rs

echo "PROBE OK: all M2 APIs available on $CACHE (kver $MAJOR.$MINOR)"
