#!/bin/sh
# ─────────────────────────────────────────────────────────────────────────────
# Build the OxideFS no_std engine closure as kernel rlibs against one kernel
# tree cache, in dependency order, using the distro rustc (E0514-matched).
#
#   build-libs.sh <cache-dir> <out-dir>
#
# Strategy (44_PLAN_KMOD_ENGINE.md §2.1, primary path):
#   * `core`  -> the tree's prebuilt  <cache>/rust/libcore.rmeta
#   * `alloc` -> the *standard* liballoc compiled from `rust-src` against the
#                tree's core (no prebuilt alloc ships in the kernel tree); a
#                `#[global_allocator]` in the module backs it with kmalloc.
#   * serde   -> the vendored `serde_core` + `serde` wrapper, compiled from
#                source against the same core+alloc. `serde_derive` builds
#                for the HOST via a tiny offline cargo workspace (the
#                prebuilt 1.96.1 dylib is E0514-incompatible with 1.98.1).
#   * libc    -> `shims/libc` — the 32 errno constants `oxidefs-core::error`
#                references, as plain constants (the real `libc` crate needs
#                platform cfgs rustc refuses to set manually for this target).
#   * third-party no_std closure -> the extracted crates.io sources (the
#                registry cache under `CARGO_HOME`), versions pinned to the
#                workspace Cargo.lock: `log`, `typenum`, `generic-array`,
#                `subtle`, `block-buffer`, `crypto-common`, `digest`,
#                `sha2`, `hmac`, `hkdf`, `lz4_flex`, `cfg-if`,
#                `opaque-debug`, `inout`, `cipher`, `aes`, `ctr`, `aead`,
#                `cpufeatures`, `universal-hash`, `polyval`, `ghash`,
#                `aes-gcm` — each with the feature cfgs the workspace
#                declarations select (std off everywhere).
#   * oxidefs crates -> `oxidefs-core`, `oxidefs-nvpair`, `oxidefs-kernel`
#                (`no_std` + `linux`), `oxidefs-safe`, `oxidefs-zstd`,
#                `oxidefs-zfs`, and `oxidefs-kmod-adapter` — all with
#                `feature = "no_std"` (the adapter's `zstd` compression
#                feature stays off; block decompression goes through the
#                always-linked `oxidefs-zstd` crate).
#
# Every crate is emitted to <out-dir> as `lib<name>.rlib`. The module's Kbuild
# then injects these via `subdir-rustflags-y += --extern <name>=...`.
#
# Re-runs are idempotent: each step is skipped if its output already exists.
#
# Environment overrides: RUSTC (default /usr/bin/rustc), CARGO
# (default /usr/bin/cargo), RUSTSRC (default: the 1.98.1 rust-src tree).
# ─────────────────────────────────────────────────────────────────────────────
set -eu

# The module build passes its `--cfg kmod_kver_*` surface (and, once wired,
# the engine `--extern` flags) through the `RUSTFLAGS` environment variable
# (rustc reads it directly). That surface is for the *module* crate only:
# cargo's rustc probe rejects part of it, and the engine crates must compile
# with exactly the flags this script controls. Clear it for everything we run.
unset RUSTFLAGS CARGO_BUILD_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS

CACHE=$(cd "$1" && pwd)
# `OUT` must be absolute: a relative one breaks serde's
# `include!(concat!(env!("OUT_DIR"), ...))` (see the serde steps below).
mkdir -p "$2"
OUT=$(cd "$2" && pwd)
RUSTC=${RUSTC:-/usr/bin/rustc}
CARGO=${CARGO:-/usr/bin/cargo}
ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
# rust-src for `liballoc` (the kernel tree ships only `core`; `alloc` is
# compiled here against it). Must be from the *same* toolchain as the
# tree's `libcore.rmeta` (CONFIG_RUSTC_VERSION) — the 1.98.1 rust-src
# against the 1.100.1 tree core fails (`rustc_unsafe_specialization_marker`
# is a reserved attribute + `core::pin::PinCoerceUnsized` missing).
# `stable` is the active 1.100.1 toolchain on this host (matches
# CONFIG_RUSTC_VERSION=110001); the toolchain directory name is
# `stable-x86_64-unknown-linux-gnu` (not a version-pinned name). Override
# with RUSTSRC=... to point at a different rust-src tree.
RUSTSRC=${RUSTSRC:-/home/alexander/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib/src/rust/library}
VENDOR="$ROOT/kernel/oxidefs-kmodule/rust/vendor"
SHIMS="$ROOT/kernel/oxidefs-kmodule/rust/shims"
CORE_SRC="$ROOT/crates/oxidefs-core/src/lib.rs"
TARGET="$CACHE/scripts/target.json"
CORE="$CACHE/rust/libcore.rmeta"

# The extracted crates.io source trees the third-party `no_std` deps compile
# from (versions pinned to the workspace Cargo.lock). Auto-detected from the
# default CARGO_HOME; override with REG=... if the index cache moved.
REG=${REG:-$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/index.crates.io-*/ 2>/dev/null | head -1)}
REG=${REG%/}

# Kernel-target codegen flags (mirrors the module's rustc invocation).
#
# `-L $OUT` lives in the shared flags on purpose: rustc resolves the *metadata
# dependencies* of a **loaded** rlib (e.g. `block_buffer`'s recorded
# `generic_array` -> `typenum`) through the `-L` search path, NOT through the
# `--extern` map. `--extern` only pins the *current* crate's direct extern
# prelude — so a step without `-L $OUT` compiles a dep crate fine but dies
# with E0463 the moment it *loads* that dep's rmeta (the same trap the
# serde -> serde_core chain hit; see the `-L` on the oxidefs steps below).
#
# `-C target-feature=-sse,-sse2` — workaround for a rustc 1.98.1 /
# LLVM 22.1.8 codegen miscompile (repro + full analysis: `tests/kernel/
# rustc-softfloat-miscompile/`). This mirrors what the kernel itself does
# for x86 Rust (arch/x86/Makefile:80: `KBUILD_RUSTFLAGS +=
# -Ctarget-feature=-sse,-sse2,-sse3,...` on top of target.json's
# `+soft-float`); this script invokes rustc directly, so it must apply that
# rule itself. With the kernel target's `+soft-float` feature AND SSE
# enabled (the old configuration), a clean `llvm.memcpy` of 16+ bytes (e.g.
# the 24-byte `Result<Nvlist, Error>` sret payload copy in
# `dispatch::handle_pool_tryimport`) mis-lowers to a **byte-skip copy**:
# X86 `getOptimalMemOpType()` (X86ISelLoweringCall.cpp:298) picks the
# vector type `v16i8` for every memcpy of >= 16 bytes when SSE2 is present,
# *without checking soft-float*; but under `+soft-float` the `v16i8`
# register class is never added (X86ISelLowering.cpp:1099, gated on
# `!useSoftFloat() && hasSSE2()`), so the `v16i8` extload/truncstore pair
# emitted by `SelectionDAG::getMemcpyLoadsAndStores()` (SelectionDAG.cpp
# ~8832) is mis-legalized to **even-offset-only byte moves** (8 x MOV8 at
# offsets 0,2,...,14 + a trailing qword for 24-byte copies), silently
# dropping the 8 odd bytes of the `{cap, ptr}` head. The corrupted pointer
# then reaches `Vec<Nvpair>::drop` -> `oxidefs_kfree` (kernel oops on
# ZFS_IOC_POOL_TRYIMPORT). 16-byte copies are *fully* corrupted (8 of 16
# bytes); sizes 17+ keep the tail qword(s) intact.
#
# Disabling SSE codegen (`-sse,-sse2`) makes `getOptimalMemOpType()` fall
# through to scalar `i64` for every size — the kernel-correct path (the
# kernel forbids FPU/SSE) — and kills every other SSE source (SLP, vector
# stores) at once. The kernel's `+soft-float` feature is KEPT: it is the
# kernel's own setting (drives the softfloat ABI via target.json's
# `rustc-abi` and soft-floats FP math to libcalls) and must not be dropped.
# The previous workaround `-C target-feature=-soft-float` was wrong in
# two ways: it left the `v16i8` path reachable from other vector uses
# (`movaps` in `handle_pool_create` at -O), and it converted any f64 math
# to illegal SSE2 (verified: `fdiv` lowers to `divsd` without soft-float,
# to a `__divdf3` libcall with it). Verified clean with this flag: 0
# stride-2 byte runs AND 0 SSE instructions in the adapter .o at both
# -O0 and -O (`tests/kernel/rustc-softfloat-miscompile/scan.py`), no new undefined symbols,
# `tests/kernel/gate_k1.sh` green (58/58 dispatches, POOL_TRYIMPORT OK).
# `-Zindirect-branch-cs-prefix`: the kernel is built with CONFIG_X86_CET=y +
# CONFIG_X86_KERNEL_IBT=y, so its *prebuilt* `core`/`compiler_builtins` rmetas
# carry the CET indirect-branch prefix. `liballoc` (compiled here from rust-src)
# must be built with the SAME flag or rustc rejects the ABI mismatch
# ("mixing -Zindirect-branch-cs-prefix will cause an ABI mismatch in crate alloc").
# Matches the kernel's own rustc invocation (its RUSTFLAGS carry this on CET kmods).
# `-Ax86_softfloat_sse`: rustc >=1.99 (the kernel's 1.100.1) DENIES the
# x86_softfloat_sse future-incompatibility. `sha2` (via `cpufeatures`) re-enables
# SSE intrinsics under a `#[target_feature(enable="sse2,...")]` while our target
# is `-sse,-sse2` (the kernel softfloat config). The kernel's own rustc build
# tolerates this; we mirror it by *allowing* the lint (not denying).
KFL="--target=$TARGET --sysroot=/dev/null -L $CACHE/rust/ -L $OUT --crate-type rlib -Zunstable-options -Zindirect-branch-cs-prefix -Ax86_softfloat_sse -Astable_features -Aunused_features -Cpanic=abort -Cembed-bitcode=n -Ccodegen-units=1 -Crelocation-model=static -Ccode-model=kernel -Cno-redzone=y -C target-feature=-sse,-sse2 -O"
export RUSTC_BOOTSTRAP=1

# The kernel pins CONFIG_RUSTC_VERSION; a mismatched rustc is E0514 at the
# module link. Warn (don't fail) so a newer tree can be tried deliberately.
RV=$("$RUSTC" --version | sed -n 's/.*rustc 1\.\([0-9]*\)\..*/\1/p')
if [ "$RV" != "98" ]; then
  echo "WARN: expected rustc 1.98 (kernel CONFIG_RUSTC_VERSION), got 1.$RV ($RUSTC)" >&2
fi

step() { printf '\n\033[1m== %s ==\033[0m\n' "$1"; }

# Freshness check used for every closure step. A rlib is stale when missing,
# when any of its own sources is newer, or when one of its upstream closure
# rlibs is newer (it was built against the older one — rustc rejects a loaded
# rlib whose recorded dep metadata no longer matches, surfacing as E0463 on
# the *consumer*). Registry crate sources are immutable, but their build
# cfgs / feature set can still change here, so upstream cascades matter for
# them too.
stale() {
  out=$1; srcdir=$2; shift 2
  [ ! -f "$out" ] && return 0
  [ -n "$(find "$srcdir" -name '*.rs' -newer "$out" 2>/dev/null | head -1)" ] && return 0
  for u in "$@"; do
    [ -f "$u" ] && [ "$u" -nt "$out" ] && return 0
  done
  return 1
}

# serde's patch version (the generated module name is `__private<patch>`).
SERDE_PATCH=$(sed -n 's/^version = "[0-9]*\.[0-9]*\.\([0-9]*\)".*/\1/p' "$VENDOR/serde/Cargo.toml" | head -1)

# serde's build.rs emits `$OUT_DIR/private.rs`; without cargo we emit the two
# variants by hand. `serde_core`'s is module-only; the `serde` wrapper's also
# aliases `serde_core::__private<patch>` as `serde_core_private` (referenced
# by `serde/src/private/{mod,de}.rs`).
emit_private_core() {
  mkdir -p "$1"
  printf '#[doc(hidden)]\npub mod __private%s {\n    #[doc(hidden)]\n    pub use crate::private::*;\n}\n' "$SERDE_PATCH" > "$1/private.rs"
}
emit_private_wrapper() {
  mkdir -p "$1"
  printf '#[doc(hidden)]\npub mod __private%s {\n    #[doc(hidden)]\n    pub use crate::private::*;\n}\nuse serde_core::__private%s as serde_core_private;\n' "$SERDE_PATCH" "$SERDE_PATCH" > "$1/private.rs"
}

# ── serde_derive (HOST proc-macro, via offline cargo; must match RUSTC) ───
SERDE_DERIVE=$(ls "$OUT"/host/target/release/deps/libserde_derive-*.so 2>/dev/null | head -1)
if [ -z "$SERDE_DERIVE" ]; then
  step "serde_derive (host, cargo offline)"
  mkdir -p "$OUT/host/sdbuild/src"
  printf '[package]\nname = "sd_build"\nversion = "0.0.0"\nedition = "2021"\n\n[dependencies]\nserde_derive = "=1.0.%s"\n\n[workspace]\n' "$SERDE_PATCH" > "$OUT/host/sdbuild/Cargo.toml"
  : > "$OUT/host/sdbuild/src/lib.rs"
  # `RUSTC=` pins the compiler: cargo would otherwise pick `rustc` from PATH,
  # which may be an older rustup toolchain (E0514 at the serde step).
  env RUSTC="$RUSTC" "$CARGO" build --release --offline \
    --manifest-path "$OUT/host/sdbuild/Cargo.toml" \
    --target-dir "$OUT/host/target"
  SERDE_DERIVE=$(ls "$OUT"/host/target/release/deps/libserde_derive-*.so 2>/dev/null | head -1)
fi
# Newer cargo + serde_derive's build script emit the proc-macro .so under
# build/serde_derive/<hash>/out/ rather than deps/, so search both locations.
if [ -z "$SERDE_DERIVE" ]; then
  SERDE_DERIVE=$(find "$OUT"/host/target/release \
      \( -path '*/deps/libserde_derive-*.so' -o -path '*/out/libserde_derive-*.so' \) \
      2>/dev/null | head -1)
fi
echo "serde_derive = $SERDE_DERIVE"

# Append the serde_derive proc-macro's directory to the shared `-L` search path
# so *every* downstream crate step (oxidefs-core/kernel/safe/zstd/zfs/adapter)
# can resolve the `serde`/`serde_core`/`serde_derive` metadata chain without
# each step carrying it by hand. (serde_derive lives under build/.../out/, not
# deps/, on this cargo; the -L makes it visible to rustc's metadata loader.)
if [ -n "$SERDE_DERIVE" ]; then
  KFL="$KFL -L $(dirname "$SERDE_DERIVE")"
  # Persist the serde_derive proc-macro dir so the module-crate link (driven by
  # the Makefile, which cannot compute it at parse time) can add the same -L.
  printf -- '-L %s\n' "$(dirname "$SERDE_DERIVE")" > "$OUT/.serde_derive_dir"
fi

# ── liballoc (standard, from rust-src) ──────────────────────────────
if [ ! -f "$OUT/liballoc.rlib" ]; then
  step "liballoc"
  $RUSTC --edition=2024 --crate-name alloc \
    -Astable_features -Aunused_features -Dnon_ascii_idents \
    $KFL --extern core="$CORE" \
    -o "$OUT/liballoc.rlib" "$RUSTSRC/alloc/src/lib.rs"
fi

# ── serde_core (no_std: alloc + result) ───────────────────────────
if [ ! -f "$OUT/libserde_core.rlib" ]; then
  step "serde_core"
  emit_private_core "$OUT/serde_core_out"
  env OUT_DIR="$OUT/serde_core_out" $RUSTC --edition=2021 --crate-name serde_core $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --cfg 'feature="alloc"' --cfg 'feature="result"' \
    -o "$OUT/libserde_core.rlib" "$VENDOR/serde_core/src/lib.rs"
fi

# ── serde (wrapper: alloc + derive re-export) ─────────────────────
if [ ! -f "$OUT/libserde.rlib" ]; then
  step "serde"
  emit_private_wrapper "$OUT/serde_out"
  env OUT_DIR="$OUT/serde_out" $RUSTC --edition=2021 --crate-name serde $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --extern serde_core="$OUT/libserde_core.rlib" \
    --extern serde_derive="$SERDE_DERIVE" \
    --cfg 'feature="alloc"' --cfg 'feature="serde_derive"' \
    -o "$OUT/libserde.rlib" "$VENDOR/serde/src/lib.rs"
fi

# ── libc shim (errno constants only; see shims/libc/lib.rs) ──────
if [ ! -f "$OUT/liblibc.rlib" ]; then
  step "libc shim"
  $RUSTC --edition=2021 --crate-name libc $KFL \
    --extern core="$CORE" \
    -o "$OUT/liblibc.rlib" "$SHIMS/libc/lib.rs"
fi

# ── third-party no_std closure (registry sources, dependency order) ──
# These are the crates the oxidefs-zfs engine links under `no_std`
# (checksums / compression / AEAD) plus the `log` facade. Feature cfgs
# mirror the workspace Cargo.toml declarations (e.g. aes-gcm built with
# `default-features=false, features=["aes","alloc"]` → `feature="aes"` +
# `feature="alloc"`, which in turn enables `aead/alloc`).

# ── log (the logging facade; no_std by default; no features) ────
if [ ! -f "$OUT/liblog.rlib" ]; then
  step "log"
  $RUSTC --edition=2021 --crate-name log $KFL \
    --extern core="$CORE" \
    -o "$OUT/liblog.rlib" "$REG/log-0.4.34/src/lib.rs"
fi

# ── typenum (const-generic array lengths; no deps) ─────────────
if [ ! -f "$OUT/libtypenum.rlib" ]; then
  step "typenum"
  $RUSTC --edition=2018 --crate-name typenum $KFL \
    --extern core="$CORE" \
    -o "$OUT/libtypenum.rlib" "$REG/typenum-1.20.1/src/lib.rs"
fi

# ── generic_array (build.rs emits `relaxed_coherence`; rustc >= 1.41)
#    `more_lengths` (enabled transitively by crypto-common on the host):
#    the array<->GenericArray `From` impls for N > 32, which the engine's
#    HMAC-SHA512 (`[u8; 64]`) needs. ────────────────────────────────
if stale "$OUT/libgeneric_array.rlib" "$REG/generic-array-0.14.7/src" \
     "$OUT/libtypenum.rlib"; then
  step "generic_array"
  $RUSTC --edition=2015 --crate-name generic_array $KFL \
    --extern core="$CORE" \
    --extern typenum="$OUT/libtypenum.rlib" \
    --cfg relaxed_coherence \
    --cfg 'feature="more_lengths"' \
    -o "$OUT/libgeneric_array.rlib" "$REG/generic-array-0.14.7/src/lib.rs"
fi

# ── subtle (constant-time ops; default-features off → no std, no i128) ──
if [ ! -f "$OUT/libsubtle.rlib" ]; then
  step "subtle"
  $RUSTC --edition=2018 --crate-name subtle $KFL \
    --extern core="$CORE" \
    -o "$OUT/libsubtle.rlib" "$REG/subtle-2.6.1/src/lib.rs"
fi

# ── block_buffer (digest's fixed-size buffer; typenum + generic_array) ──
if stale "$OUT/libblock_buffer.rlib" "$REG/block-buffer-0.10.4/src" \
     "$OUT/libgeneric_array.rlib" "$OUT/libtypenum.rlib"; then
  step "block_buffer"
  $RUSTC --edition=2018 --crate-name block_buffer $KFL \
    --extern core="$CORE" \
    --extern generic_array="$OUT/libgeneric_array.rlib" \
    --extern typenum="$OUT/libtypenum.rlib" \
    -o "$OUT/libblock_buffer.rlib" "$REG/block-buffer-0.10.4/src/lib.rs"
fi

# ── crypto_common (Key/KeyInit traits; generic_array) ─────────────
if stale "$OUT/libcrypto_common.rlib" "$REG/crypto-common-0.1.7/src" \
     "$OUT/libgeneric_array.rlib"; then
  step "crypto_common"
  $RUSTC --edition=2018 --crate-name crypto_common $KFL \
    --extern core="$CORE" \
    --extern generic_array="$OUT/libgeneric_array.rlib" \
    -o "$OUT/libcrypto_common.rlib" "$REG/crypto-common-0.1.7/src/lib.rs"
fi

# ── digest (core-api default + mac, which hmac requires → subtle) ──
if stale "$OUT/libdigest.rlib" "$REG/digest-0.10.7/src" \
     "$OUT/libblock_buffer.rlib" "$OUT/libcrypto_common.rlib" "$OUT/libsubtle.rlib"; then
  step "digest"
  $RUSTC --edition=2018 --crate-name digest $KFL \
    --extern core="$CORE" \
    --extern block_buffer="$OUT/libblock_buffer.rlib" \
    --extern crypto_common="$OUT/libcrypto_common.rlib" \
    --extern subtle="$OUT/libsubtle.rlib" \
    --cfg 'feature="core-api"' --cfg 'feature="mac"' \
    -o "$OUT/libdigest.rlib" "$REG/digest-0.10.7/src/lib.rs"
fi

# ── cfg_if (macro crate for sha2/aes/polyval; no deps) ─────────
if [ ! -f "$OUT/libcfg_if.rlib" ]; then
  step "cfg_if"
  $RUSTC --edition=2018 --crate-name cfg_if $KFL \
    --extern core="$CORE" \
    -o "$OUT/libcfg_if.rlib" "$REG/cfg-if-1.0.4/src/lib.rs"
fi

# ── cpufeatures (runtime x86 CPU-feature detection; the no_std
#    `AtomicU8` path; no deps). Required by sha2/aes/polyval on x86_64,
#    so it builds before sha2, its first consumer. ─────────────
if [ ! -f "$OUT/libcpufeatures.rlib" ]; then
  step "cpufeatures"
  $RUSTC --edition=2018 --crate-name cpufeatures $KFL \
    --extern core="$CORE" \
    -o "$OUT/libcpufeatures.rlib" "$REG/cpufeatures-0.2.17/src/lib.rs"
fi

# ── sha2 (ZFS `sha256`/`sha512` checksums) ────────────────────
# On x86_64 the `x86` branch (SHANI/AVX2, runtime-detected via
# cpufeatures) is selected over the soft path — `cpufeatures` is a
# required dep here (and in `aes`).
if stale "$OUT/libsha2.rlib" "$REG/sha2-0.10.9/src" \
     "$OUT/libdigest.rlib" "$OUT/libcfg_if.rlib" "$OUT/libcpufeatures.rlib"; then
  step "sha2"
  $RUSTC --edition=2018 --crate-name sha2 $KFL \
    --extern core="$CORE" \
    --extern digest="$OUT/libdigest.rlib" \
    --extern cfg_if="$OUT/libcfg_if.rlib" \
    --extern cpufeatures="$OUT/libcpufeatures.rlib" \
    -o "$OUT/libsha2.rlib" "$REG/sha2-0.10.9/src/lib.rs"
fi

# ── hmac (ZFS encrypted-pool MAC) ─────────────────────────────
if stale "$OUT/libhmac.rlib" "$REG/hmac-0.12.1/src" \
     "$OUT/libdigest.rlib" "$OUT/libsubtle.rlib"; then
  step "hmac"
  $RUSTC --edition=2018 --crate-name hmac $KFL \
    --extern core="$CORE" \
    --extern digest="$OUT/libdigest.rlib" \
    --extern subtle="$OUT/libsubtle.rlib" \
    -o "$OUT/libhmac.rlib" "$REG/hmac-0.12.1/src/lib.rs"
fi

# ── hkdf (ZFS salt key derivation) ────────────────────────────
if stale "$OUT/libhkdf.rlib" "$REG/hkdf-0.12.4/src" \
     "$OUT/libdigest.rlib" "$OUT/libhmac.rlib"; then
  step "hkdf"
  $RUSTC --edition=2018 --crate-name hkdf $KFL \
    --extern core="$CORE" \
    --extern digest="$OUT/libdigest.rlib" \
    --extern hmac="$OUT/libhmac.rlib" \
    -o "$OUT/libhkdf.rlib" "$REG/hkdf-0.12.4/src/lib.rs"
fi

# ── lz4_flex (ZFS `lz4` compression codec; safe-encode/safe-decode) ──
# `alloc` heap-allocates the duplicate-detection hash table (`HashTable4K`:
# a 16 KiB stack value-local otherwise — the M3 stack-frame fix; the
# workspace Cargo.toml carries the matching `alloc` feature for the host
# build, and the compression output is byte-identical either way).
if [ ! -f "$OUT/liblz4_flex.rlib" ]; then
  step "lz4_flex"
  $RUSTC --edition=2021 --crate-name lz4_flex $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --cfg 'feature="safe-encode"' --cfg 'feature="safe-decode"' \
    --cfg 'feature="alloc"' \
    -o "$OUT/liblz4_flex.rlib" "$REG/lz4_flex-0.14.0/src/lib.rs"
fi

# ── opaque_debug (GHASH debug output) ──────────────────────────
if [ ! -f "$OUT/libopaque_debug.rlib" ]; then
  step "opaque_debug"
  $RUSTC --edition=2018 --crate-name opaque_debug $KFL \
    --extern core="$CORE" \
    -o "$OUT/libopaque_debug.rlib" "$REG/opaque-debug-0.3.1/src/lib.rs"
fi

# ── inout (cipher block in/out buffer; generic_array) ──────────
if stale "$OUT/libinout.rlib" "$REG/inout-0.1.4/src" \
     "$OUT/libgeneric_array.rlib"; then
  step "inout"
  $RUSTC --edition=2021 --crate-name inout $KFL \
    --extern core="$CORE" \
    --extern generic_array="$OUT/libgeneric_array.rlib" \
    -o "$OUT/libinout.rlib" "$REG/inout-0.1.4/src/lib.rs"
fi

# ── cipher (BlockCipher trait family; crypto_common + inout) ───
if stale "$OUT/libcipher.rlib" "$REG/cipher-0.4.4/src" \
     "$OUT/libcrypto_common.rlib" "$OUT/libinout.rlib"; then
  step "cipher"
  $RUSTC --edition=2021 --crate-name cipher $KFL \
    --extern core="$CORE" \
    --extern crypto_common="$OUT/libcrypto_common.rlib" \
    --extern inout="$OUT/libinout.rlib" \
    -o "$OUT/libcipher.rlib" "$REG/cipher-0.4.4/src/lib.rs"
fi

# ── aes (ZFS `aes-128/192/256` cipher core) ────────────────────
# `--cfg aes_force_soft`: this kernel target's LLVM cannot lower the AESIMC
# instruction used by the AES-NI path's `inv_expanded_keys` — a minimal
# `_mm_aesimc_si128` fn reproduces "rustc-LLVM ERROR: Do not know how to
# split the result of this operator" (AESENC/AESDEC/AESKEYGENASSIST and the
# SHANI/AVX2 paths lower fine). `aes_force_soft` selects the pure-Rust
# fixsliced backend: same public API (`Aes128/192/256`, `BlockCipher`),
# performance difference only. `cpufeatures` stays off entirely on the soft
# path (no runtime detection), so it is not externed here.
if stale "$OUT/libaes.rlib" "$REG/aes-0.8.4/src" \
     "$OUT/libcfg_if.rlib" "$OUT/libcipher.rlib"; then
  step "aes"
  $RUSTC --edition=2021 --crate-name aes $KFL --cfg aes_force_soft \
    --extern core="$CORE" \
    --extern cfg_if="$OUT/libcfg_if.rlib" \
    --extern cipher="$OUT/libcipher.rlib" \
    -o "$OUT/libaes.rlib" "$REG/aes-0.8.4/src/lib.rs"
fi

# ── ctr (GCM counter mode; cipher) ─────────────────────────────
if stale "$OUT/libctr.rlib" "$REG/ctr-0.9.2/src" \
     "$OUT/libcipher.rlib"; then
  step "ctr"
  $RUSTC --edition=2021 --crate-name ctr $KFL \
    --extern core="$CORE" \
    --extern cipher="$OUT/libcipher.rlib" \
    -o "$OUT/libctr.rlib" "$REG/ctr-0.9.2/src/lib.rs"
fi

# ── aead (Aead trait; `alloc` feature from aes-gcm/alloc) ──────
if stale "$OUT/libaead.rlib" "$REG/aead-0.5.2/src" \
     "$OUT/libcrypto_common.rlib" "$OUT/libgeneric_array.rlib" "$OUT/libinout.rlib"; then
  step "aead"
  $RUSTC --edition=2021 --crate-name aead $KFL \
    --extern core="$CORE" \
    --extern crypto_common="$OUT/libcrypto_common.rlib" \
    --extern generic_array="$OUT/libgeneric_array.rlib" \
    --extern inout="$OUT/libinout.rlib" \
    --cfg 'feature="alloc"' \
    -o "$OUT/libaead.rlib" "$REG/aead-0.5.2/src/lib.rs"
fi

# ── universal_hash (polyval's trait base) ──────────────────────
if stale "$OUT/libuniversal_hash.rlib" "$REG/universal-hash-0.5.1/src" \
     "$OUT/libcrypto_common.rlib" "$OUT/libsubtle.rlib"; then
  step "universal_hash"
  $RUSTC --edition=2021 --crate-name universal_hash $KFL \
    --extern core="$CORE" \
    --extern crypto_common="$OUT/libcrypto_common.rlib" \
    --extern subtle="$OUT/libsubtle.rlib" \
    -o "$OUT/libuniversal_hash.rlib" "$REG/universal-hash-0.5.1/src/lib.rs"
fi

# ── polyval (GCM GHASH poly evaluation) ─────────────────────────
# `--cfg polyval_force_soft`: same LLVM limitation as aes — the clmul
# backend's PCLMULQDQ (`_mm_clmulepi64_si128`) does not lower on this kernel
# target; the pure-Rust soft backend keeps the same public API.
if stale "$OUT/libpolyval.rlib" "$REG/polyval-0.6.2/src" \
     "$OUT/libcfg_if.rlib" "$OUT/libopaque_debug.rlib" "$OUT/libuniversal_hash.rlib"; then
  step "polyval"
  $RUSTC --edition=2021 --crate-name polyval $KFL --cfg polyval_force_soft \
    --extern core="$CORE" \
    --extern cfg_if="$OUT/libcfg_if.rlib" \
    --extern opaque_debug="$OUT/libopaque_debug.rlib" \
    --extern universal_hash="$OUT/libuniversal_hash.rlib" \
    -o "$OUT/libpolyval.rlib" "$REG/polyval-0.6.2/src/lib.rs"
fi

# ── ghash (GCM auth tag; polyval) ──────────────────────────────
if stale "$OUT/libghash.rlib" "$REG/ghash-0.5.1/src" \
     "$OUT/libopaque_debug.rlib" "$OUT/libpolyval.rlib"; then
  step "ghash"
  $RUSTC --edition=2021 --crate-name ghash $KFL \
    --extern core="$CORE" \
    --extern opaque_debug="$OUT/libopaque_debug.rlib" \
    --extern polyval="$OUT/libpolyval.rlib" \
    -o "$OUT/libghash.rlib" "$REG/ghash-0.5.1/src/lib.rs"
fi

# ── aes_gcm (ZFS `aes-gcm`; aes + alloc, std off) ──────────────
if stale "$OUT/libaes_gcm.rlib" "$REG/aes-gcm-0.10.3/src" \
     "$OUT/libaead.rlib" "$OUT/libaes.rlib" "$OUT/libcipher.rlib" \
     "$OUT/libctr.rlib" "$OUT/libghash.rlib" "$OUT/libsubtle.rlib"; then
  step "aes_gcm"
  $RUSTC --edition=2021 --crate-name aes_gcm $KFL \
    --extern core="$CORE" \
    --extern aead="$OUT/libaead.rlib" \
    --extern aes="$OUT/libaes.rlib" \
    --extern cipher="$OUT/libcipher.rlib" \
    --extern ctr="$OUT/libctr.rlib" \
    --extern ghash="$OUT/libghash.rlib" \
    --extern subtle="$OUT/libsubtle.rlib" \
    --cfg 'feature="aes"' --cfg 'feature="alloc"' \
    -o "$OUT/libaes_gcm.rlib" "$REG/aes-gcm-0.10.3/src/lib.rs"
fi

# ── oxidefs-core (feature no_std) ─────────────────────────────
# `-L "$OUT"` + the cargo deps dir are required so loading `libserde.rlib`
# metadata resolves `serde_core` and the `serde_derive` proc-macro (E0463).
if stale "$OUT/liboxidefs_core.rlib" "$ROOT/crates/oxidefs-core/src" \
     "$OUT/libserde.rlib" "$OUT/libserde_core.rlib" "$OUT/liblibc.rlib"; then
  step "oxidefs-core"
  $RUSTC --edition=2021 --crate-name oxidefs_core $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --extern serde="$OUT/libserde.rlib" \
    --extern libc="$OUT/liblibc.rlib" \
    -L "$OUT" -L "$OUT/host/target/release/deps" \
    $( [ -n "$SERDE_DERIVE" ] && echo "-L $(dirname "$SERDE_DERIVE")" ) \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_core.rlib" "$CORE_SRC"
fi

# ── oxidefs-nvpair (nvlist wire codec; `no_std`; serde/thiserror /
#    anyhow are declared deps but the `no_std` path names none of them —
#    the `NvpairError` impls fall back to `core::error::Error`) ────
if stale "$OUT/liboxidefs_nvpair.rlib" "$ROOT/crates/oxidefs-nvpair/src"; then
  step "oxidefs-nvpair"
  $RUSTC --edition=2021 --crate-name oxidefs_nvpair $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    -L "$OUT" -L "$OUT/host/target/release/deps" \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_nvpair.rlib" "$ROOT/crates/oxidefs-nvpair/src/lib.rs"
fi

# ── oxidefs-kernel (OS abstraction; `no_std` + `linux` backend.
#    `random` is NOT enabled (no getrandom in-kernel; the crate falls
#    back to SplitMixEntropy). `dep:spin` is enabled by the feature but
#    the crate's source never names the `spin` crate, so no spin rlib
#    is needed.) ────────────────────────────────────────────────
if stale "$OUT/liboxidefs_kernel.rlib" "$ROOT/crates/oxidefs-kernel/src" \
     "$OUT/liboxidefs_core.rlib" "$OUT/liblog.rlib"; then
  step "oxidefs-kernel"
  $RUSTC --edition=2021 --crate-name oxidefs_kernel $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --extern log="$OUT/liblog.rlib" \
    --extern oxidefs_core="$OUT/liboxidefs_core.rlib" \
    -L "$OUT" -L "$OUT/host/target/release/deps" \
    $( [ -n "$SERDE_DERIVE" ] && echo "-L $(dirname "$SERDE_DERIVE")" ) \
    --cfg 'feature="no_std"' --cfg 'feature="linux"' \
    -o "$OUT/liboxidefs_kernel.rlib" "$ROOT/crates/oxidefs-kernel/src/lib.rs"
fi

# ── oxidefs-safe (thread-safe structures; `no_std`) ─────────────
if stale "$OUT/liboxidefs_safe.rlib" "$ROOT/crates/oxidefs-safe/src" \
     "$OUT/liboxidefs_core.rlib" "$OUT/liboxidefs_kernel.rlib"; then
  step "oxidefs-safe"
  $RUSTC --edition=2021 --crate-name oxidefs_safe $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --extern log="$OUT/liblog.rlib" \
    --extern oxidefs_core="$OUT/liboxidefs_core.rlib" \
    --extern oxidefs_kernel="$OUT/liboxidefs_kernel.rlib" \
    -L "$OUT" -L "$OUT/host/target/release/deps" \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_safe.rlib" "$ROOT/crates/oxidefs-safe/src/lib.rs"
fi

# ── oxidefs-zstd (pure-Rust zstd codec; `no_std` + alloc) ───────
if stale "$OUT/liboxidefs_zstd.rlib" "$ROOT/crates/oxidefs-zstd/src"; then
  step "oxidefs-zstd"
  $RUSTC --edition=2021 --crate-name oxidefs_zstd $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    -L "$OUT" \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_zstd.rlib" "$ROOT/crates/oxidefs-zstd/src/lib.rs"
fi

# ── oxidefs-arena (the no-growth data structures: SlabPool/AvlTree/List/
#    FixedVec + the BufArena; `no_std`, NO deps beyond core+alloc — a leaf) ──
if stale "$OUT/liboxidefs_arena.rlib" "$ROOT/crates/oxidefs-arena/src"; then
  step "oxidefs-arena"
  $RUSTC --edition=2021 --crate-name oxidefs_arena $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_arena.rlib" "$ROOT/crates/oxidefs-arena/src/lib.rs"
fi

# ── oxidefs-zfs (the 9-layer engine; `no_std`, `zstd` codec off —
#    the zstd *feature* (compression of new blocks) is opt-in and not
#    needed to read existing blocks; decompression is via the always-
#    linked oxidefs-zstd crate) ─────────────────────────────────
if stale "$OUT/liboxidefs_zfs.rlib" "$ROOT/crates/oxidefs-zfs/src" \
     "$OUT/liboxidefs_core.rlib" "$OUT/liboxidefs_kernel.rlib" \
     "$OUT/liboxidefs_safe.rlib" "$OUT/liboxidefs_nvpair.rlib" \
     "$OUT/liboxidefs_arena.rlib" \
     "$OUT/liboxidefs_zstd.rlib" \
     "$OUT/liblog.rlib" "$OUT/libsha2.rlib" "$OUT/liblz4_flex.rlib" \
     "$OUT/libaes.rlib" "$OUT/libaes_gcm.rlib" "$OUT/libhmac.rlib" "$OUT/libhkdf.rlib"; then
  step "oxidefs-zfs"
  $RUSTC --edition=2021 --crate-name oxidefs_zfs $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --extern log="$OUT/liblog.rlib" \
    --extern sha2="$OUT/libsha2.rlib" \
    --extern lz4_flex="$OUT/liblz4_flex.rlib" \
    --extern aes="$OUT/libaes.rlib" \
    --extern aes_gcm="$OUT/libaes_gcm.rlib" \
    --extern hmac="$OUT/libhmac.rlib" \
    --extern hkdf="$OUT/libhkdf.rlib" \
    --extern oxidefs_core="$OUT/liboxidefs_core.rlib" \
    --extern oxidefs_kernel="$OUT/liboxidefs_kernel.rlib" \
    --extern oxidefs_safe="$OUT/liboxidefs_safe.rlib" \
    --extern oxidefs_nvpair="$OUT/liboxidefs_nvpair.rlib" \
    --extern oxidefs_arena="$OUT/liboxidefs_arena.rlib" \
    --extern oxidefs_zstd="$OUT/liboxidefs_zstd.rlib" \
    -L "$OUT" -L "$OUT/host/target/release/deps" \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_zfs.rlib" "$ROOT/crates/oxidefs-zfs/src/lib.rs"
fi

# ── oxidefs-kmod-adapter (the dispatch entry point the module names;
#    `no_std`) ──────────────────────────────────────────────────
if stale "$OUT/liboxidefs_kmod_adapter.rlib" "$ROOT/crates/oxidefs-kmod-adapter/src" \
     "$OUT/liboxidefs_core.rlib" "$OUT/liboxidefs_kernel.rlib" \
     "$OUT/liboxidefs_nvpair.rlib" "$OUT/liboxidefs_zfs.rlib"; then
  step "oxidefs-kmod-adapter"
  $RUSTC --edition=2021 --crate-name oxidefs_kmod_adapter $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --extern log="$OUT/liblog.rlib" \
    --extern oxidefs_core="$OUT/liboxidefs_core.rlib" \
    --extern oxidefs_kernel="$OUT/liboxidefs_kernel.rlib" \
    --extern oxidefs_nvpair="$OUT/liboxidefs_nvpair.rlib" \
    --extern oxidefs_zfs="$OUT/liboxidefs_zfs.rlib" \
    -L "$OUT" -L "$OUT/host/target/release/deps" \
    --cfg 'feature="no_std"' \
    -o "$OUT/liboxidefs_kmod_adapter.rlib" "$ROOT/crates/oxidefs-kmod-adapter/src/lib.rs"
fi

# ── smoke test: a dependent crate that loads the full rlib chain ───
# Forces rustc to resolve the adapter's metadata through the whole
# closure (oxidefs_zfs → safe/kernel/nvpair/zstd + the crypto / serde /
# log third-party rlibs), and exercises the no_std float-format / errno
# paths that the kernel core cannot format natively.
if [ ! -f "$OUT/libsmoke.rlib" ] \
   || [ -n "$(find "$OUT" -maxdepth 1 -name 'lib*.rlib' -newer "$OUT/libsmoke.rlib" 2>/dev/null | head -1)" ]; then
  step "smoke test"
  mkdir -p "$OUT/smoke"
  cat > "$OUT/smoke/smoke.rs" <<'EOF'
#![no_std]
extern crate alloc;
use alloc::string::ToString;

/// Compile-time + link-level probe of the E0.1 closure.
pub fn probe() -> i32 {
    // errno round-trip through the libc shim (oxidefs_core::error).
    let e = match oxidefs_core::Error::from_errno(2) {
        Some(e) => e,
        None => return 0,
    };
    let n = e.to_errno();

    // no_std float-format paths (kernel core has no f64 Debug/Display).
    let stats = oxidefs_core::dataset::DatasetStats::default();
    let _d = alloc::format!("{:?}", stats);
    let _s = stats.to_string();

    // nicenum integer formatting path (was f64-based on the std build).
    let _k = oxidefs_core::format::zfs_nicenum(10239);
    let _b = oxidefs_core::format::zfs_nicenum_bytes(10239);

    n
}

/// Full-chain probe: loading this type forces rustc to resolve
/// `oxidefs_kmod_adapter`'s metadata (→ `oxidefs_zfs` → the engine /
// crypto / serde closure) — the E0463 guard for the whole closure.
pub fn probe_adapter() -> &'static str {
    core::any::type_name::<oxidefs_kmod_adapter::OxidefsContext>()
}
EOF
  $RUSTC --edition=2021 --crate-name smoke $KFL \
    --extern core="$CORE" --extern alloc="$OUT/liballoc.rlib" \
    --extern oxidefs_core="$OUT/liboxidefs_core.rlib" \
    --extern oxidefs_kmod_adapter="$OUT/liboxidefs_kmod_adapter.rlib" \
    -L "$OUT" -L "$OUT/host/target/release/deps" \
    -o "$OUT/libsmoke.rlib" "$OUT/smoke/smoke.rs"
fi

step "done"
ls -la "$OUT"
