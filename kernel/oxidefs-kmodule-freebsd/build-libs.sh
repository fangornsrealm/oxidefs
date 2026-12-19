#!/bin/sh
# ============================================================================
# build-libs.sh — build the OxideFS no_std engine closure for the FreeBSD
# kernel module (the companion to `kernel/oxidefs-kmodule/rust/build-libs.sh`).
#
# The Linux script builds the closure with per-crate `rustc --extern`
# (no cargo, so cargo's feature-unification and std-in-graph do not apply).
# This script does the same for the FreeBSD target, with three FreeBSD
# differences:
#
#   * `core`/`alloc` come from the host sysroot (`x86_64-unknown-freebsd`),
#     not a kernel prebuilt rmeta + rust-src (FreeBSD 15 is C-only — there is
#     no in-kernel rustc infra). The host `core`/`alloc` are `no_std` and
#     carry no `std` in their metadata, so they declare no `panic_impl`
#     lang item (no conflict with the module's `#[panic_handler]`).
#   * The Linux target's soft-float / SSE / CET flags (`-C target-feature=
#     -sse,-sse2`, `-Zindirect-branch-cs-prefix`, `-Ccode-model=kernel`,
#     `target-feature` workarounds, `aes_force_soft`/`polyval_force_soft`)
#     are all Linux-kernel-target-specific. On native FreeBSD amd64 the
#     AES/SHA/PCLMUL instruction paths lower fine, so the hardware backends
#     are used and those two `force_soft` cfgs are dropped.
#   * `oxidefs-kernel` is built with `feature="freebsd"` (not `"linux"`),
#     which is what gives it the `nanouptime`/`getnanotime`/`arc4rand` C
#     FFI (instead of the Linux `ktime_get_*`) and the `FreeBsd*Services`.
#
# The module link (the Makefile's `link` target) pulls these rlibs + the
# C shims + the Rust entry together and resolves the only remaining
# undefined symbols against the vmlinux exports at `kldload` time.
#
# Output: <out>/lib<crate>.rlib for every crate in the closure.
#
# Usage:  build-libs.sh <out-dir>
# Env:    RUSTC (default rustc), REG (the crates.io registry src dir,
#         auto-detected), RUSTUP_TOOLCHAIN (default: the pinned one).
# ============================================================================
set -eu

mkdir -p "${1:?out dir}"
OUT=$(cd "$1" && pwd)
RUSTC=${RUSTC:-rustc}
# This script lives in `kernel/oxidefs-kmodule-freebsd/` (two levels below
# the repo root — one shallower than the Linux script's `rust/` subdir).
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-1.98.1}
export RUSTUP_TOOLCHAIN
# `RUSTC_BOOTSTRAP=1` lets the stable toolchain accept `-Z` options (needed
# for the custom `--target <json>` spec + the rust-src `#![feature]` gates in
# `core`/`alloc`/`compiler_builtins`). Must be set before the first rustc.
RUSTC_BOOTSTRAP=1
export RUSTC_BOOTSTRAP
REG=${REG:-$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/index.crates.io-*/ 2>/dev/null | head -1)}
REG=${REG%/}
[ -n "$REG" ] || { echo "FATAL: crates.io registry src not found (set REG=)" >&2; exit 1; }
SHIMS="$ROOT/kernel/oxidefs-kmodule/rust/shims"
CORE_SRC="$ROOT/crates/oxidefs-core/src/lib.rs"
step(){ printf '\n\033[1m== %s ==\n\033[0m' "$1"; }
# The serde sources (1.0.228 — the `serde`/`serde_core`/`serde_derive`
# triple must be the *same* patch version, or the `__private<patch>` module
# name the `build.rs` emits doesn't match what the `derive` macros expect.
# 1.0.229 is yanked (cargo can't resolve it offline), so use 1.0.228 — the
# same version the Linux build vendors (`kernel/oxidefs-kmodule/rust/vendor`).
# Both `serde` and `serde_core` ship a `build.rs` that emits
# `$OUT_DIR/private.rs` (`include!`d by their `src/lib.rs`); without cargo
# we emit that file by hand (see `emit_private_core`/`emit_private_wrapper`).
SERDE_SRC="$REG/serde-1.0.228/src/lib.rs"
SERDE_CORE_SRC="$REG/serde_core-1.0.228/src/lib.rs"

# ── The `relro:none` no-PIE target + static `core`/`alloc`/`compiler_builtins` ──
# The FreeBSD *host* target spec is `relro-level: full` + `position-independent-
# executables: true` + `dynamic-linking: true`, which makes LLVM route every
# external call (memcpy/memset/bcmp/…) through the GOT → `R_X86_64_GOTPCREL`
# (type 9). FreeBSD's `kern_linker`/`link_elf_obj` (amd64 `elf_machdep.c`
# `elf_reloc`) only resolves `PC32`/`PLT32`/`64`/`32S`/`GLOB_DAT`/`JMP_SLOT`/
# `RELATIVE`/`IRELATIVE` — type 9 is the `default: return (-1)` arm → the
# "kldload: unexpected relocation type 9" load failure. The working Linux
# kernel build avoids this by compiling against a kernel target spec with
# `relro-level: none` + no-PIE (its `scripts/target.json`). We do the same:
# flip those three fields on the freebsd spec (keeps the `x86_64-unknown-
# freebsd` triple, so the hash-locked `___rust_alloc` shims still match) and
# build the no_std runtime crates from `rust-src` with `-Crelocation-model=
# static`. Everything below compiles against THIS `core`/`alloc`/`compiler_
# builtins`, so the closure objects emit only kernel-loadable relocations.
SYSROOT=$("$RUSTC" --print sysroot 2>/dev/null)
RUSTSRC="$SYSROOT/lib/rustlib/src/rust/library"
[ -d "$RUSTSRC/core" ] || { echo "FATAL: rust-src not found at $RUSTSRC (install the 'rust-src' component)" >&2; exit 1; }
SKDIR="$(dirname "$OUT")/sk"
SPEC="$SKDIR/target.json"
mkdir -p "$SKDIR"
# Generate the target spec (idempotent; regenerate if missing or if the
# host freebsd spec changed).
need_spec=1
[ -f "$SPEC" ] && grep -q '"relro-level": "none"' "$SPEC" 2>/dev/null && need_spec=0
if [ "$need_spec" = "1" ]; then
  "$RUSTC" -Zunstable-options --print target-spec-json --target x86_64-unknown-freebsd 2>/dev/null | \
    perl -0777 -pe 's/"relro-level": "full"/"relro-level": "none"/;
                    s/"position-independent-executables": true/"position-independent-executables": false/;
                    s/"dynamic-linking": true/"dynamic-linking": false/' > "$SPEC"
fi
[ -f "$SPEC" ] || { echo "FATAL: could not generate $SPEC" >&2; exit 1; }
SKFL="-Zunstable-options --sysroot=/dev/null --target $SPEC --crate-type rlib -Cpanic=abort -Crelocation-model=static -Ccode-model=kernel -Cno-redzone=y -Ccodegen-units=1 -O"

# Build the static `core`/`alloc`/`compiler_builtins` (skip if present + newer
# than the rust-src core/alloc sources).
sk_stale(){
  [ ! -f "$1" ] && return 0
  [ -n "$(find "$RUSTSRC/$2" -name '*.rs' -newer "$1" 2>/dev/null | head -1)" ] && return 0
  return 1
}
if sk_stale "$SKDIR/libcore.rlib" core; then
  step "static core (relro:none + static model, from rust-src)"
  "$RUSTC" $SKFL --edition 2024 --crate-name core -o "$SKDIR/libcore.rlib" "$RUSTSRC/core/src/lib.rs" || exit 1
fi
if sk_stale "$SKDIR/libcompiler_builtins.rlib" compiler-builtins/compiler-builtins; then
  step "static compiler_builtins (from rust-src)"
  "$RUSTC" $SKFL --edition 2024 --cfg 'feature="compiler-builtins"' --cfg 'feature="mem"' \
    --extern core="$SKDIR/libcore.rlib" \
    --crate-name compiler_builtins -o "$SKDIR/libcompiler_builtins.rlib" \
    "$RUSTSRC/compiler-builtins/compiler-builtins/src/lib.rs" || exit 1
fi
if sk_stale "$SKDIR/liballoc.rlib" alloc; then
  step "static alloc (from rust-src)"
  "$RUSTC" $SKFL --edition 2024 --cfg 'feature="compiler-builtins-mem"' \
    --extern core="$SKDIR/libcore.rlib" --extern compiler_builtins="$SKDIR/libcompiler_builtins.rlib" \
    --crate-name alloc -o "$SKDIR/liballoc.rlib" "$RUSTSRC/alloc/src/lib.rs" || exit 1
fi
[ -f "$SKDIR/libcore.rlib" ] && [ -f "$SKDIR/liballoc.rlib" ] && [ -f "$SKDIR/libcompiler_builtins.rlib" ] \
  || { echo "FATAL: static core/alloc/compiler_builtins build failed" >&2; exit 1; }

# Shared rustc flags for every closure step.
#   -Cpanic=abort       the kernel cannot provide the unwind runtime
#                       (`rust_eh_personality`/`_Unwind_Resume`); the module
#                       supplies its own `#[panic_handler]`.
#   -Crelocation-model=static + -Ccode-model=kernel — the kernel code
#                       model (RIP-relative `PC32`/`PLT32` relocs for calls
#                       and data refs). The dynamic (default) model emits
#                       `R_X86_64_GOTPCREL` (type 9) relocations, which
#                       FreeBSD's `link_elf_obj` does not resolve
#                       ("unexpected relocation type 9") — the exact
#                       flag set the working Linux kernel build uses
#                       (`kernel/oxidefs-kmodule/rust/build-libs.sh` KFL).
#   -Cno-redzone=y      the kernel does not keep a redzone; match Linux.
#   -L $OUT             rustc resolves a *loaded* rlib's metadata deps
#                       (e.g. `block_buffer`'s recorded `generic_array`)
#                       through `-L`, not through `--extern` — the closure
#                       steps build against each other's output, so this is
#                       required (see the Linux script's `-L $OUT` note).
#   -L $REG             the third-party registry sources' recorded deps.
# `core`/`alloc`/`compiler_builtins` are the *static* `relro:none` builds
# above (in `$SKDIR`), NOT the host sysroot's (which are `relro:full`+PIE
# and emit `R_X86_64_GOTPCREL` — the loader's "unexpected relocation type 9").
# Every closure crate is compiled against them via `--extern` + `-L $SKDIR`;
# the stable `___rust_alloc` shim hash is instance-independent (verified: the
# entry's `#[global_allocator]` shims resolve against either core), so the
# entry's hand-written allocator shims in `oxidefs_main.rs` need no change.
KFL="-Zunstable-options --sysroot=/dev/null --target $SPEC \
     --crate-type rlib -Cpanic=abort -Crelocation-model=static -Ccode-model=kernel -Cno-redzone=y \
     --extern core=$SKDIR/libcore.rlib --extern alloc=$SKDIR/liballoc.rlib --extern compiler_builtins=$SKDIR/libcompiler_builtins.rlib \
     -O -L $OUT -L $REG -L $SKDIR"
RUSTC_BOOTSTRAP=1

# The crates.io source dirs (versions pinned to the workspace Cargo.lock).
g(){ echo "$REG/$1-$(sed -n "s/name = \"$1\".*//;p" /dev/null 2>/dev/null)"; }
# (versions below are hard-pinned from Cargo.lock — see the header)

step(){ printf '\n\033[1m== %s ==\n\033[0m' "$1"; }

# Freshness: skip a step if its output is newer than its sources AND all
# upstream rlibs it depends on. Registry sources are immutable; the oxidefs
# crate sources and the upstream closure rlibs are not.
stale(){
  out=$1; srcdir=$2; shift 2
  [ ! -f "$out" ] && return 0
  [ -n "$(find "$srcdir" -name '*.rs' -newer "$out" 2>/dev/null | head -1)" ] && return 0
  for u in "$@"; do [ -f "$u" ] && [ "$u" -nt "$out" ] && return 0; done
  return 1
}

# ── serde_derive (host proc-macro via offline cargo; must match RUSTC) ──
SERDE_PATCH=$(sed -n 's/^version = "[0-9]*\.[0-9]*\.\([0-9]*\)".*/\1/p' "$REG/serde-1.0.228/Cargo.toml" 2>/dev/null | head -1)
[ -n "$SERDE_PATCH" ] || SERDE_PATCH=228
SERDE_DERIVE=$(ls "$OUT"/host/target/release/deps/libserde_derive-*.so 2>/dev/null | head -1)
if [ -z "$SERDE_DERIVE" ]; then
  step "serde_derive (host proc-macro, cargo offline)"
  mkdir -p "$OUT/host/sdbuild/src"
  printf '[package]\nname = "sd_build"\nversion = "0.0.0"\nedition = "2021"\n\n[dependencies]\nserde_derive = "=1.0.%s"\n\n[workspace]\n' "$SERDE_PATCH" > "$OUT/host/sdbuild/Cargo.toml"
  : > "$OUT/host/sdbuild/src/lib.rs"
  env RUSTC="$RUSTC" cargo build --release --offline \
    --manifest-path "$OUT/host/sdbuild/Cargo.toml" --target-dir "$OUT/host/target"
  SERDE_DERIVE=$(find "$OUT"/host/target/release \
      \( -path '*/deps/libserde_derive-*.so' -o -path '*/out/libserde_derive-*.so' \) 2>/dev/null | head -1)
fi
[ -n "$SERDE_DERIVE" ] || { echo "FATAL: serde_derive proc-macro not found" >&2; exit 1; }
KFL="$KFL -L $(dirname "$SERDE_DERIVE")"
printf -- '-L %s\n' "$(dirname "$SERDE_DERIVE")" > "$OUT/.serde_derive_dir"

# ── serde private.rs (the build.rs output, emitted by hand) ─────────────
emit_private_core(){
  mkdir -p "$1"
  printf '#[doc(hidden)]\npub mod __private%s {\n    #[doc(hidden)]\n    pub use crate::private::*;\n}\n' "$SERDE_PATCH" > "$1/private.rs"
}
emit_private_wrapper(){
  mkdir -p "$1"
  printf '#[doc(hidden)]\npub mod __private%s {\n    #[doc(hidden)]\n    pub use crate::private::*;\n}\nuse serde_core::__private%s as serde_core_private;\n' "$SERDE_PATCH" "$SERDE_PATCH" > "$1/private.rs"
}

# ── log (the logging facade; no_std by default; no features) ───────────
if [ ! -f "$OUT/liblog.rlib" ]; then
  step log
  $RUSTC --edition=2021 --crate-name log $KFL -o "$OUT/liblog.rlib" "$REG/log-0.4.34/src/lib.rs"
fi

# ── typenum (const-generic array lengths; no deps) ─────────────────────
if [ ! -f "$OUT/libtypenum.rlib" ]; then
  step typenum
  $RUSTC --edition=2018 --crate-name typenum $KFL -o "$OUT/libtypenum.rlib" "$REG/typenum-1.20.1/src/lib.rs"
fi

# ── generic_array (build.rs emits `relaxed_coherence`; `more_lengths`) ──
if stale "$OUT/libgeneric_array.rlib" "$REG/generic-array-0.14.7/src" "$OUT/libtypenum.rlib"; then
  step generic_array
  $RUSTC --edition=2015 --crate-name generic_array $KFL \
    --extern typenum="$OUT/libtypenum.rlib" \
    --cfg relaxed_coherence --cfg 'feature="more_lengths"' \
    -o "$OUT/libgeneric_array.rlib" "$REG/generic-array-0.14.7/src/lib.rs"
fi

# ── subtle (constant-time ops; default-features off → no std) ──────────
if [ ! -f "$OUT/libsubtle.rlib" ]; then
  step subtle
  $RUSTC --edition=2018 --crate-name subtle $KFL -o "$OUT/libsubtle.rlib" "$REG/subtle-2.6.1/src/lib.rs"
fi

# ── block_buffer (digest's fixed-size buffer) ──────────────────────────
if stale "$OUT/libblock_buffer.rlib" "$REG/block-buffer-0.10.4/src" "$OUT/libgeneric_array.rlib" "$OUT/libtypenum.rlib"; then
  step block_buffer
  $RUSTC --edition=2018 --crate-name block_buffer $KFL \
    --extern generic_array="$OUT/libgeneric_array.rlib" --extern typenum="$OUT/libtypenum.rlib" \
    -o "$OUT/libblock_buffer.rlib" "$REG/block-buffer-0.10.4/src/lib.rs"
fi

# ── crypto_common (Key/KeyInit traits) ─────────────────────────────────
if stale "$OUT/libcrypto_common.rlib" "$REG/crypto-common-0.1.7/src" "$OUT/libgeneric_array.rlib"; then
  step crypto_common
  $RUSTC --edition=2018 --crate-name crypto_common $KFL \
    --extern generic_array="$OUT/libgeneric_array.rlib" \
    -o "$OUT/libcrypto_common.rlib" "$REG/crypto-common-0.1.7/src/lib.rs"
fi

# ── digest (core-api + mac, which hmac requires → subtle) ──────────────
if stale "$OUT/libdigest.rlib" "$REG/digest-0.10.7/src" "$OUT/libblock_buffer.rlib" "$OUT/libcrypto_common.rlib" "$OUT/libsubtle.rlib"; then
  step digest
  $RUSTC --edition=2018 --crate-name digest $KFL \
    --extern block_buffer="$OUT/libblock_buffer.rlib" \
    --extern crypto_common="$OUT/libcrypto_common.rlib" \
    --extern subtle="$OUT/libsubtle.rlib" \
    --cfg 'feature="core-api"' --cfg 'feature="mac"' \
    -o "$OUT/libdigest.rlib" "$REG/digest-0.10.7/src/lib.rs"
fi

# ── cfg_if (macro crate for sha2/aes/polyval) ──────────────────────────
if [ ! -f "$OUT/libcfg_if.rlib" ]; then
  step cfg_if
  $RUSTC --edition=2018 --crate-name cfg_if $KFL -o "$OUT/libcfg_if.rlib" "$REG/cfg-if-1.0.4/src/lib.rs"
fi

# ── cpufeatures (runtime x86 CPU-feature detection; the no_std AtomicU8 path) ──
if [ ! -f "$OUT/libcpufeatures.rlib" ]; then
  step cpufeatures
  $RUSTC --edition=2018 --crate-name cpufeatures $KFL -o "$OUT/libcpufeatures.rlib" "$REG/cpufeatures-0.2.17/src/lib.rs"
fi

# ── sha2 (ZFS sha256/sha512 checksums; x86 SHANI/AVX2 via cpufeatures) ──
if stale "$OUT/libsha2.rlib" "$REG/sha2-0.10.9/src" "$OUT/libdigest.rlib" "$OUT/libcfg_if.rlib" "$OUT/libcpufeatures.rlib"; then
  step sha2
  $RUSTC --edition=2018 --crate-name sha2 $KFL \
    --extern digest="$OUT/libdigest.rlib" \
    --extern cfg_if="$OUT/libcfg_if.rlib" \
    --extern cpufeatures="$OUT/libcpufeatures.rlib" \
    -o "$OUT/libsha2.rlib" "$REG/sha2-0.10.9/src/lib.rs"
fi

# ── hmac (ZFS encrypted-pool MAC) ──────────────────────────────────────
if stale "$OUT/libhmac.rlib" "$REG/hmac-0.12.1/src" "$OUT/libdigest.rlib" "$OUT/libsubtle.rlib"; then
  step hmac
  $RUSTC --edition=2018 --crate-name hmac $KFL \
    --extern digest="$OUT/libdigest.rlib" --extern subtle="$OUT/libsubtle.rlib" \
    -o "$OUT/libhmac.rlib" "$REG/hmac-0.12.1/src/lib.rs"
fi

# ── hkdf (ZFS salt key derivation) ─────────────────────────────────────
if stale "$OUT/libhkdf.rlib" "$REG/hkdf-0.12.4/src" "$OUT/libdigest.rlib" "$OUT/libhmac.rlib"; then
  step hkdf
  $RUSTC --edition=2018 --crate-name hkdf $KFL \
    --extern digest="$OUT/libdigest.rlib" --extern hmac="$OUT/libhmac.rlib" \
    -o "$OUT/libhkdf.rlib" "$REG/hkdf-0.12.4/src/lib.rs"
fi

# ── lz4_flex (ZFS lz4 codec; `alloc` heap-allocates the hashtable) ─────
if [ ! -f "$OUT/liblz4_flex.rlib" ]; then
  step lz4_flex
  $RUSTC --edition=2021 --crate-name lz4_flex $KFL \
    --cfg 'feature="safe-encode"' --cfg 'feature="safe-decode"' --cfg 'feature="alloc"' \
    -o "$OUT/liblz4_flex.rlib" "$REG/lz4_flex-0.14.0/src/lib.rs"
fi

# ── opaque_debug (GHASH debug output) ──────────────────────────────────
if [ ! -f "$OUT/libopaque_debug.rlib" ]; then
  step opaque_debug
  $RUSTC --edition=2018 --crate-name opaque_debug $KFL -o "$OUT/libopaque_debug.rlib" "$REG/opaque-debug-0.3.1/src/lib.rs"
fi

# ── inout (cipher block buffer; generic_array) ─────────────────────────
if stale "$OUT/libinout.rlib" "$REG/inout-0.1.4/src" "$OUT/libgeneric_array.rlib"; then
  step inout
  $RUSTC --edition=2021 --crate-name inout $KFL \
    --extern generic_array="$OUT/libgeneric_array.rlib" \
    -o "$OUT/libinout.rlib" "$REG/inout-0.1.4/src/lib.rs"
fi

# ── cipher (BlockCipher trait family; crypto_common + inout) ───────────
if stale "$OUT/libcipher.rlib" "$REG/cipher-0.4.4/src" "$OUT/libcrypto_common.rlib" "$OUT/libinout.rlib"; then
  step cipher
  $RUSTC --edition=2021 --crate-name cipher $KFL \
    --extern crypto_common="$OUT/libcrypto_common.rlib" --extern inout="$OUT/libinout.rlib" \
    -o "$OUT/libcipher.rlib" "$REG/cipher-0.4.4/src/lib.rs"
fi

# ── aes (ZFS aes-128/192/256 cipher core) ──────────────────────────────
# `aes_force_soft` selects the pure-Rust fixsliced backend: same public API
# (`Aes128/192/256`, `BlockCipher`), byte-identical output, performance
# only. The Linux build uses the same cfg (its kernel LLVM cannot lower the
# AESIMC hw path); on native FreeBSD the hw path would work but pulls in
# the `aes_intrinsics` + `cpufeatures` crates — the soft path is the
# proven-zero-risk choice and keeps the closure small.
if stale "$OUT/libaes.rlib" "$REG/aes-0.8.4/src" "$OUT/libcfg_if.rlib" "$OUT/libcipher.rlib"; then
  step aes
  $RUSTC --edition=2021 --crate-name aes $KFL --cfg aes_force_soft \
    --extern cfg_if="$OUT/libcfg_if.rlib" --extern cipher="$OUT/libcipher.rlib" \
    -o "$OUT/libaes.rlib" "$REG/aes-0.8.4/src/lib.rs"
fi

# ── ctr (GCM counter mode; cipher) ─────────────────────────────────────
if [ ! -f "$OUT/libctr.rlib" ]; then
  step ctr
  $RUSTC --edition=2021 --crate-name ctr $KFL \
    --extern cipher="$OUT/libcipher.rlib" -o "$OUT/libctr.rlib" "$REG/ctr-0.9.2/src/lib.rs"
fi

# ── aead (Aead trait; `alloc` feature from aes-gcm/alloc) ──────────────
if stale "$OUT/libaead.rlib" "$REG/aead-0.5.2/src" "$OUT/libcrypto_common.rlib" "$OUT/libgeneric_array.rlib" "$OUT/libinout.rlib"; then
  step aead
  $RUSTC --edition=2021 --crate-name aead $KFL \
    --extern crypto_common="$OUT/libcrypto_common.rlib" \
    --extern generic_array="$OUT/libgeneric_array.rlib" --extern inout="$OUT/libinout.rlib" \
    --cfg 'feature="alloc"' \
    -o "$OUT/libaead.rlib" "$REG/aead-0.5.2/src/lib.rs"
fi

# ── universal_hash (polyval's trait base) ──────────────────────────────
if stale "$OUT/libuniversal_hash.rlib" "$REG/universal-hash-0.5.1/src" "$OUT/libcrypto_common.rlib" "$OUT/libsubtle.rlib"; then
  step universal_hash
  $RUSTC --edition=2021 --crate-name universal_hash $KFL \
    --extern crypto_common="$OUT/libcrypto_common.rlib" --extern subtle="$OUT/libsubtle.rlib" \
    -o "$OUT/libuniversal_hash.rlib" "$REG/universal-hash-0.5.1/src/lib.rs"
fi

# ── polyval (GCM GHASH poly evaluation) ────────────────────────────────
# `polyval_force_soft`: same public API, byte-identical output, performance
# only — the proven-zero-risk choice (the Linux build uses the same cfg;
# the hw path pulls in `polyval_intrinsics`).
if stale "$OUT/libpolyval.rlib" "$REG/polyval-0.6.2/src" "$OUT/libcfg_if.rlib" "$OUT/libopaque_debug.rlib" "$OUT/libuniversal_hash.rlib"; then
  step polyval
  $RUSTC --edition=2021 --crate-name polyval $KFL --cfg polyval_force_soft \
    --extern cfg_if="$OUT/libcfg_if.rlib" \
    --extern opaque_debug="$OUT/libopaque_debug.rlib" \
    --extern universal_hash="$OUT/libuniversal_hash.rlib" \
    -o "$OUT/libpolyval.rlib" "$REG/polyval-0.6.2/src/lib.rs"
fi

# ── ghash (GCM auth tag; polyval) ──────────────────────────────────────
if stale "$OUT/libghash.rlib" "$REG/ghash-0.5.1/src" "$OUT/libopaque_debug.rlib" "$OUT/libpolyval.rlib"; then
  step ghash
  $RUSTC --edition=2021 --crate-name ghash $KFL \
    --extern opaque_debug="$OUT/libopaque_debug.rlib" --extern polyval="$OUT/libpolyval.rlib" \
    -o "$OUT/libghash.rlib" "$REG/ghash-0.5.1/src/lib.rs"
fi

# ── aes_gcm (ZFS aes-gcm; aes + alloc, std off) ────────────────────────
if stale "$OUT/libaes_gcm.rlib" "$REG/aes-gcm-0.10.3/src" "$OUT/libaead.rlib" "$OUT/libaes.rlib" "$OUT/libcipher.rlib" "$OUT/libctr.rlib" "$OUT/libghash.rlib" "$OUT/libsubtle.rlib"; then
  step aes_gcm
  $RUSTC --edition=2021 --crate-name aes_gcm $KFL \
    --extern aead="$OUT/libaead.rlib" --extern aes="$OUT/libaes.rlib" \
    --extern cipher="$OUT/libcipher.rlib" --extern ctr="$OUT/libctr.rlib" \
    --extern ghash="$OUT/libghash.rlib" --extern subtle="$OUT/libsubtle.rlib" \
    --cfg 'feature="aes"' --cfg 'feature="alloc"' \
    -o "$OUT/libaes_gcm.rlib" "$REG/aes-gcm-0.10.3/src/lib.rs"
fi

# ── serde_core (no_std: alloc + result) ────────────────────────────────
if [ ! -f "$OUT/libserde_core.rlib" ]; then
  step serde_core
  emit_private_core "$OUT/serde_core_out"
  env OUT_DIR="$OUT/serde_core_out" $RUSTC --edition=2021 --crate-name serde_core $KFL \
    --cfg 'feature="alloc"' --cfg 'feature="result"' \
    -o "$OUT/libserde_core.rlib" "$SERDE_CORE_SRC"
fi

# ── serde (wrapper: alloc + derive re-export) ──────────────────────────
if [ ! -f "$OUT/libserde.rlib" ]; then
  step serde
  emit_private_wrapper "$OUT/serde_out"
  env OUT_DIR="$OUT/serde_out" $RUSTC --edition=2021 --crate-name serde $KFL \
    --extern serde_core="$OUT/libserde_core.rlib" \
    --extern serde_derive="$SERDE_DERIVE" \
    --cfg 'feature="alloc"' --cfg 'feature="serde_derive"' \
    -o "$OUT/libserde.rlib" "$SERDE_SRC"
fi

# ── libc shim (errno constants only; the 34 the engine references) ─────
if [ ! -f "$OUT/liblibc.rlib" ]; then
  step "libc shim"
  $RUSTC --edition=2021 --crate-name libc $KFL -o "$OUT/liblibc.rlib" "$SHIMS/libc/lib.rs"
fi

# ── oxidefs-core (feature no_std) ──────────────────────────────────────
if stale "$OUT/liboxidefs_core.rlib" "$ROOT/crates/oxidefs-core/src" "$OUT/libserde.rlib" "$OUT/libserde_core.rlib" "$OUT/liblibc.rlib" "$OUT/liblog.rlib"; then
  step oxidefs-core
  $RUSTC --edition=2021 --crate-name oxidefs_core $KFL \
    --extern serde="$OUT/libserde.rlib" --extern libc="$OUT/liblibc.rlib" --extern log="$OUT/liblog.rlib" \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_core.rlib" "$CORE_SRC"
fi

# ── oxidefs-nvpair (nvlist wire codec; no_std; serde/thiserror/anyhow
#    declared but the no_std path names none of them) ──────────────────
if stale "$OUT/liboxidefs_nvpair.rlib" "$ROOT/crates/oxidefs-nvpair/src"; then
  step oxidefs-nvpair
  $RUSTC --edition=2021 --crate-name oxidefs_nvpair $KFL \
    --extern log="$OUT/liblog.rlib" --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_nvpair.rlib" "$ROOT/crates/oxidefs-nvpair/src/lib.rs"
fi

# ── oxidefs-kernel (OS abstraction; no_std + freebsd backend. `random`
#    NOT enabled — no getrandom in-kernel; falls back to SplitMixEntropy.
#    `dep:spin` enabled by no_std but the source never names the `spin`
#    crate, so no libspin is needed.) ───────────────────────────────────
if stale "$OUT/liboxidefs_kernel.rlib" "$ROOT/crates/oxidefs-kernel/src" "$OUT/liboxidefs_core.rlib" "$OUT/liblog.rlib"; then
  step oxidefs-kernel
  $RUSTC --edition=2021 --crate-name oxidefs_kernel $KFL \
    --extern oxidefs_core="$OUT/liboxidefs_core.rlib" --extern log="$OUT/liblog.rlib" \
    --cfg 'feature="no_std"' --cfg 'feature="freebsd"' \
    -o "$OUT/liboxidefs_kernel.rlib" "$ROOT/crates/oxidefs-kernel/src/lib.rs"
fi

# ── oxidefs-safe (thread-safe structures; no_std) ──────────────────────
if stale "$OUT/liboxidefs_safe.rlib" "$ROOT/crates/oxidefs-safe/src" "$OUT/liboxidefs_core.rlib" "$OUT/liboxidefs_kernel.rlib"; then
  step oxidefs-safe
  $RUSTC --edition=2021 --crate-name oxidefs_safe $KFL \
    --extern oxidefs_core="$OUT/liboxidefs_core.rlib" --extern oxidefs_kernel="$OUT/liboxidefs_kernel.rlib" \
    --extern log="$OUT/liblog.rlib" --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_safe.rlib" "$ROOT/crates/oxidefs-safe/src/lib.rs"
fi

# ── oxidefs-zstd (pure-Rust zstd codec; no_std + alloc) ────────────────
if stale "$OUT/liboxidefs_zstd.rlib" "$ROOT/crates/oxidefs-zstd/src"; then
  step oxidefs-zstd
  $RUSTC --edition=2021 --crate-name oxidefs_zstd $KFL \
    --cfg 'feature="no_std"' -o "$OUT/liboxidefs_zstd.rlib" "$ROOT/crates/oxidefs-zstd/src/lib.rs"
fi

# ── oxidefs-arena (no-growth data structures; no_std leaf) ─────────────
if stale "$OUT/liboxidefs_arena.rlib" "$ROOT/crates/oxidefs-arena/src"; then
  step oxidefs-arena
  $RUSTC --edition=2021 --crate-name oxidefs_arena $KFL \
    --cfg 'feature="no_std"' -o "$OUT/liboxidefs_arena.rlib" "$ROOT/crates/oxidefs-arena/src/lib.rs"
fi

# ── oxidefs-zfs (the 9-layer engine; no_std, zstd codec off) ───────────
if stale "$OUT/liboxidefs_zfs.rlib" "$ROOT/crates/oxidefs-zfs/src" \
     "$OUT/liboxidefs_core.rlib" "$OUT/liboxidefs_kernel.rlib" "$OUT/liboxidefs_safe.rlib" \
     "$OUT/liboxidefs_nvpair.rlib" "$OUT/liboxidefs_arena.rlib" "$OUT/liboxidefs_zstd.rlib" \
     "$OUT/libsha2.rlib" "$OUT/liblz4_flex.rlib" "$OUT/libaes.rlib" "$OUT/libaes_gcm.rlib" \
     "$OUT/libhmac.rlib" "$OUT/libhkdf.rlib"; then
  step oxidefs-zfs
  $RUSTC --edition=2021 --crate-name oxidefs_zfs $KFL \
    --extern oxidefs_core="$OUT/liboxidefs_core.rlib" \
    --extern oxidefs_kernel="$OUT/liboxidefs_kernel.rlib" \
    --extern oxidefs_safe="$OUT/liboxidefs_safe.rlib" \
    --extern oxidefs_nvpair="$OUT/liboxidefs_nvpair.rlib" \
    --extern oxidefs_arena="$OUT/liboxidefs_arena.rlib" \
    --extern oxidefs_zstd="$OUT/liboxidefs_zstd.rlib" \
    --extern log="$OUT/liblog.rlib" --extern sha2="$OUT/libsha2.rlib" \
    --extern lz4_flex="$OUT/liblz4_flex.rlib" --extern aes="$OUT/libaes.rlib" \
    --extern aes_gcm="$OUT/libaes_gcm.rlib" --extern hmac="$OUT/libhmac.rlib" \
    --extern hkdf="$OUT/libhkdf.rlib" \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_zfs.rlib" "$ROOT/crates/oxidefs-zfs/src/lib.rs"
fi

# ── oxidefs-kmod-adapter (the dispatch entry point; no_std) ────────────
if stale "$OUT/liboxidefs_kmod_adapter.rlib" "$ROOT/crates/oxidefs-kmod-adapter/src" \
     "$OUT/liboxidefs_core.rlib" "$OUT/liboxidefs_kernel.rlib" "$OUT/liboxidefs_nvpair.rlib" "$OUT/liboxidefs_zfs.rlib"; then
  step oxidefs-kmod-adapter
  $RUSTC --edition=2021 --crate-name oxidefs_kmod_adapter $KFL \
    --extern oxidefs_core="$OUT/liboxidefs_core.rlib" \
    --extern oxidefs_kernel="$OUT/liboxidefs_kernel.rlib" \
    --extern oxidefs_nvpair="$OUT/liboxidefs_nvpair.rlib" \
    --extern oxidefs_zfs="$OUT/liboxidefs_zfs.rlib" --extern log="$OUT/liblog.rlib" \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_kmod_adapter.rlib" "$ROOT/crates/oxidefs-kmod-adapter/src/lib.rs"
fi

echo
echo "closure built into $OUT"
ls "$OUT"/*.rlib | sort
