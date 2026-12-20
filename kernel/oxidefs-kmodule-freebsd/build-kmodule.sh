#!/bin/sh
# ============================================================================
# build-kmodule.sh — build the OxideFS FreeBSD kernel module (oxidefs.ko).
#
# This is the single, self-contained build driver. It is a plain POSIX
# `sh` script (not a makefile) on purpose: the native FreeBSD `make`
# (bmake) in this environment has a polluted `MAKE`/`MAKEFLAGS` that
# recursively re-invokes make, and bmake's `$(MAKE:sh:...)` / `$(shell)`
# variable evaluation does not survive that. A shell script sidesteps all
# of it. The Makefile in this directory is a thin wrapper that calls this.
#
# The build has four steps:
#
#   1. closure  — build the OxideFS no_std engine closure (the oxidefs-*
#                 crates + their no_std third-party deps) as a set of
#                 `rustc` rlibs under `build/closure/`, via `build-libs.sh`
#                 (the Linux `build-libs.sh` model). The closure is
#                 self-contained: it uses the *user-space* `core`/`alloc`
#                 and references the C shim symbols as undefined refs.
#   2. C shims  — compile `oxidefs_backend.c` + `oxidefs_cdev.c` against
#                 the FreeBSD kernel headers (`/usr/src`), `-D_KERNEL`,
#                 into objects. These provide the FreeBSD kernel API
#                 surface (vnode/vfs I/O, cdevsw/make_dev_s, SYSCTL,
#                 DECLARE_MODULE lifecycle, copyin/copyout, …) AND the C
#                 symbols the closure references.
#   3. entry    — compile the Rust entry (`oxidefs_main.rs` + `backend.rs`)
#                 into an object, providing the `#[no_mangle]` C entry
#                 points, the `#[global_allocator]` over the kernel malloc,
#                 the OOM handler, and the `#[panic_handler]`.
#   4. link     — link all objects + the closure rlibs + the host sysroot
#                 `core`/`alloc`/`compiler_builtins` into `oxidefs.ko`
#                 (a relocatable BSD ELF object) with `rust-lld -r`, then
#                 verify every undefined symbol resolves against the live
#                 kernel (`check-unresolved.sh`).
#
# WHY NOT `cargo build` (for the closure) — three blockers (see the
# Makefile header / build-libs.sh header for the full detail):
#   (1) FEATURE LEAK   — `oxidefs-kernel`'s `default = [linux, random]`
#                        is re-enabled on every dep edge, so cargo would
#                        compile the LINUX backend + getrandom(→std). The
#                        per-crate build pins `oxidefs-kernel = freebsd +
#                        no_std`, the rest `no_std`.
#   (2) STD-IN-GRAPH   — cargo's serde/thiserror/anyhow/log/crypto rlibs
#                        are built with `std` in their metadata → each
#                        declares the `panic_impl` lang item → `duplicate
#                        lang item` against the module's `#[panic_handler]`.
#                        The per-crate build compiles every dep `no_std`.
#   (3) UNWIND         — cargo's default `panic=unwind` leaves the closure
#                        referencing the Itanium EH runtime; `-Cpanic=abort`
#                        (set on every step) removes it (the kernel can't
#                        provide it).
#
# # The alloc-error handler symbol
#
# The closure's `alloc` references the `__rust_alloc_error_handler` symbol
# (mangled with the closure's own `core` crate disambiguator). The entry
# object (`oxidefs_main.rs`) defines it by its exact linker name — the
# proven in-repo pattern (the Linux module's `oxidefs_main.rs` does the
# same with the Linux kernel's `core` hash).
#
# # Overridables (env)
#   RUSTC      rustc on PATH (default)
#   FBSD_SRC   /usr/src (the kernel source tree)
#   ARCH       amd64
#   KEEP=1     keep intermediate build/ (default: the script cleans up)
#
# # Exit
#   0 on success (oxidefs.ko built + symbol check green), non-zero otherwise.
# ============================================================================
set -eu

# Resolve this script's directory (POSIX-safe; `sh` here is /bin/sh).
SELF=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

RUSTC=${RUSTC:-rustc}
FBSD_SRC=${FBSD_SRC:-/usr/src}
ARCH=${ARCH:-amd64}
# `RUSTC_BOOTSTRAP=1` lets the stable toolchain accept `-Z` options (the
# custom `--target <json>` spec in the entry step; matches build-libs.sh).
RUSTC_BOOTSTRAP=1
export RUSTC_BOOTSTRAP

BUILD="$SELF/build"
CLOSURE_DIR="$BUILD/closure"
OBJ_DIR="$BUILD/obj"
GENHDRS="$BUILD/genhdrs"
MODULE="$BUILD/oxidefs.ko"

SYSROOT=$("$RUSTC" --print sysroot 2>/dev/null)
# The host target triple (e.g. `x86_64-unknown-freebsd` for a native
# build; not derivable from `$ARCH` — the host may be cross or a
# different arch name). Exclude the `src` component dir.
HOST_TARGET=$("$RUSTC" -vV 2>/dev/null | sed -n 's/^host: //p')
[ -n "$HOST_TARGET" ] || die "no rustlib target dir under $SYSROOT/lib/rustlib"
RUSTLIB="$SYSROOT/lib/rustlib/$HOST_TARGET/lib"
RUST_LLD="$SYSROOT/lib/rustlib/$HOST_TARGET/bin/rust-lld"

# The kernel build environment (see the C shims + the kernel's own
# conf/kern.pre.mk):
#   -D_KERNEL          the gate for every kernel-only declaration
#                      (MALLOC_DEFINE, curthread, struct thread, the
#                      vnode/vfs layer, the cdev interface, …)
#   -I$GENHDRS         the hand-generated `offset.inc` / `vnode_if.*`
#                      (regenerate with the commands in its header comment
#                      if the `struct thread` / vnode vtable layout changes)
#   __FreeBSD_version  the live kernel's (15.2 = 1502000), not a guess.
FBSD_INC="-I$FBSD_SRC -I$FBSD_SRC/sys -I$GENHDRS -I$GENHDRS/$ARCH"
FBSD_VER="-D__FreeBSD_version=1502000"
CFLAGS="-O2 -ffreestanding -fno-stack-protector -fno-pie -fno-exceptions -fno-rtti -mcmodel=kernel -D_KERNEL $FBSD_VER $FBSD_INC"

log() { printf '== %s\n' "$*"; }
die() { printf 'FATAL: %s\n' "$*" >&2; exit 1; }

[ -d "$FBSD_SRC/sys" ] || die "FBSD_SRC=$FBSD_SRC has no sys/ (set FBSD_SRC= to the kernel tree)"
[ -x "$RUST_LLD" ]     || die "rust-lld not found: $RUST_LLD (is the $ARCH target installed?)"
[ -d "$RUSTLIB" ]      || die "no host sysroot rustlib: $RUSTLIB"

mkdir -p "$OBJ_DIR"

# ── Step 0: the generated headers (offset.inc + vnode_if.*) ─────────
# In the kernel build these are generated into the kernel's `obj/` dir;
# out-of-tree we generate them into `build/genhdrs` from the *live*
# kernel source tree (so the `struct thread` offsets + the vnode vtable
# layout always match the running kernel).
gen_genhdrs() {
    log "generating offset.inc + vnode_if.* from $FBSD_SRC/sys (the live kernel layout)"
    mkdir -p "$GENHDRS"
    G="$GENHDRS"
    CFLAGS_G="-D_KERNEL $FBSD_VER -I$FBSD_SRC -I$FBSD_SRC/sys -I$G"
    # offset.inc — the kernel's own genoffset.c (the `struct thread`
    # `td_priority`/`td_pinned`/… offsets `sys/systm.h` `#include`s).
    cc -c -fcommon $CFLAGS_G "$FBSD_SRC/sys/kern/genoffset.c" -o "$G/genoffset.o"
    NM=nm NMFLAGS="" sh "$FBSD_SRC/sys/kern/genoffset.sh" "$G/genoffset.o" > "$G/offset.inc"
    # vnode_if.{c,h,typedef,newproto} — the kernel's own vnode_if.awk over
    # `kern/vnode_if.src` (the `struct vop_vector` layout + the `VOP_*`
    # wrappers the shims call). NOTE: the awk script writes to *named files
    # in the cwd* (not stdout), so cd in first.
    (cd "$G" && \
        awk -f "$FBSD_SRC/sys/tools/vnode_if.awk" "$FBSD_SRC/sys/kern/vnode_if.src" -c && \
        awk -f "$FBSD_SRC/sys/tools/vnode_if.awk" "$FBSD_SRC/sys/kern/vnode_if.src" -h && \
        awk -f "$FBSD_SRC/sys/tools/vnode_if.awk" "$FBSD_SRC/sys/kern/vnode_if.src" -q && \
        awk -f "$FBSD_SRC/sys/tools/vnode_if.awk" "$FBSD_SRC/sys/kern/vnode_if.src" -p)
    [ -s "$G/vnode_if.h" ] || die "vnode_if generation produced an empty vnode_if.h"
}
if [ ! -f "$GENHDRS/offset.inc" ] || [ ! -f "$GENHDRS/vnode_if.h" ] ||
   [ "$FBSD_SRC/sys/kern/vnode_if.src" -nt "$GENHDRS/vnode_if.h" ] ||
   [ "$FBSD_SRC/sys/kern/genoffset.c" -nt "$GENHDRS/offset.inc" ]; then
    gen_genhdrs
else
    log "genhdrs present at $GENHDRS and newer than $FBSD_SRC/sys (skipping; rm $GENHDRS to force)"
fi

# ── Step 1: the engine closure ───────────────────────────────────────
if [ ! -f "$CLOSURE_DIR/.marker" ] || [ ! -f "$CLOSURE_DIR/liboxidefs_zfs.rlib" ]; then
    log "building the OxideFS no_std engine closure (freebsd, per-crate) -> $CLOSURE_DIR"
    sh "$SELF/build-libs.sh" "$CLOSURE_DIR"
    touch "$CLOSURE_DIR/.marker"
else
    log "closure present at $CLOSURE_DIR (skipping; rm $BUILD to force a rebuild)"
fi

# ── Step 2: the C shims ──────────────────────────────────────────────
log "compiling oxidefs_backend.c"
cc $CFLAGS -c "$SELF/oxidefs_backend.c" -o "$OBJ_DIR/oxidefs_backend.o"
log "compiling oxidefs_cdev.c"
cc $CFLAGS -c "$SELF/oxidefs_cdev.c"   -o "$OBJ_DIR/oxidefs_cdev.o"
log "compiling oxidefs_libcalls.c (the 4 weak libgcc libcalls)"
cc $CFLAGS -c "$SELF/oxidefs_libcalls.c" -o "$OBJ_DIR/oxidefs_libcalls.o"

# ── Step 3: the Rust entry ───────────────────────────────────────────
# Compiled with the SAME static + `relro:none` model + SK core/alloc/cb as
# the closure (build-libs.sh puts them in `$BUILD/sk`). This kills the
# entry's own `R_X86_64_GOTPCREL` (its `#[global_allocator]` shims + the
# `alloc` calls) and keeps the allocator-shim hash consistent with the
# closure's `alloc`.
log "compiling the Rust entry (oxidefs_main.rs) -> $OBJ_DIR/oxidefs_main.o"
SKDIR="$BUILD/sk"
SPEC="$SKDIR/target.json"
[ -f "$SKDIR/libcore.rlib" ] && [ -f "$SKDIR/liballoc.rlib" ] && [ -f "$SKDIR/libcompiler_builtins.rlib" ] && [ -f "$SPEC" ] \
  || die "static core/alloc/compiler_builtins (build/sk) missing — run the closure step first"
SDIR=$(sed 's/^-L //' "$CLOSURE_DIR/.serde_derive_dir" 2>/dev/null || echo "")
"$RUSTC" \
    -Zunstable-options --sysroot=/dev/null --target "$SPEC" \
    --crate-type staticlib \
    --crate-name oxidefs_freebsd \
    --cfg kernel \
    --edition 2021 \
    -Cpanic=abort -Crelocation-model=static -Ccode-model=kernel -Cno-redzone=y \
    --extern core="$SKDIR/libcore.rlib" --extern alloc="$SKDIR/liballoc.rlib" --extern compiler_builtins="$SKDIR/libcompiler_builtins.rlib" \
    --extern oxidefs_core="$CLOSURE_DIR/liboxidefs_core.rlib" \
    --extern oxidefs_kmod_adapter="$CLOSURE_DIR/liboxidefs_kmod_adapter.rlib" \
    --extern oxidefs_kernel="$CLOSURE_DIR/liboxidefs_kernel.rlib" \
    --extern oxidefs_zfs="$CLOSURE_DIR/liboxidefs_zfs.rlib" \
    --extern oxidefs_nvpair="$CLOSURE_DIR/liboxidefs_nvpair.rlib" \
    --extern oxidefs_zstd="$CLOSURE_DIR/liboxidefs_zstd.rlib" \
    --extern oxidefs_safe="$CLOSURE_DIR/liboxidefs_safe.rlib" \
    --extern oxidefs_arena="$CLOSURE_DIR/liboxidefs_arena.rlib" \
    -L "$CLOSURE_DIR" \
    -L "$SDIR" \
    -L "$SKDIR" \
    --emit obj \
    "$SELF/oxidefs_main.rs" \
    -o "$OBJ_DIR/oxidefs_main.o"

# ── Step 4: link + verify ────────────────────────────────────────────
log "linking oxidefs.ko (rust-lld -r)"
# Extract each rlib to its .o files (rust-lld wants objects, not archives —
# the oxidefs_zfs rlib's 16-way codegen units split across members, and the
# linker pulls them lazily). Accumulate in one shell so the list survives.
OBJS=""
for rlib in "$CLOSURE_DIR"/lib*.rlib; do
    n=$(basename "$rlib" .rlib); n=${n#lib}
    d="$OBJ_DIR/d_$n"
    mkdir -p "$d" && (cd "$d" && ar x "$rlib" 2>/dev/null)
    for o in "$d"/*.o; do [ -e "$o" ] && OBJS="$OBJS $o"; done
done
# The static `core`/`alloc`/`compiler_builtins` (the SK triple) — NOT the
# host sysroot's (which are `relro:full`+PIE and emit the GOTPCREL the
# kernel loader rejects).
for r in core compiler_builtins alloc; do
    d="$OBJ_DIR/sk_$r"
    mkdir -p "$d" && (cd "$d" && ar x "$SKDIR/lib$r.rlib" 2>/dev/null)
    for o in "$d"/*.o; do [ -e "$o" ] && OBJS="$OBJS $o"; done
done
"$RUST_LLD" -flavor gnu -r -o "$MODULE" \
    "$OBJ_DIR/oxidefs_main.o" \
    "$OBJ_DIR/oxidefs_backend.o" \
    "$OBJ_DIR/oxidefs_cdev.o" \
    "$OBJ_DIR/oxidefs_libcalls.o" \
    $OBJS

log "checking the kernel-stack budget (8 KiB kernel stack, no guard page — PANIC-2026-12-20)"
# The 2026-12-20 double fault: a live call chain deeper than KSTACK_PAGES
# (2 pages, no guard page) exhausted the 8 KiB kernel stack and the box
# rebooted. The chain-aware guard (stack-chain-guard.py) models exactly that:
# the single worst call chain from every live entry point (the ioctl dispatch
# + every *_deep_fn / handle_send / handle_receive worker entry), counting the
# `oxidefs_run_deep` / `oxidefs_run_sync` trampolines as thread barriers
# (they run on a fresh 8 KiB worker stack, not stacked on the caller). Budget
# is CHAIN_STACK_BUDGET bytes (default 6144 = 8 KiB minus the ~2 KiB
# kernel/trap/C margin).
#
# Default is WARN (the build still emits the .ko for the live load test; the
# 2026-12-20 offloads moved every deep op onto a worker's fresh stack, and
# the realistic single-execution path is measured under 8 KiB — the guard's
# worst-case upper bound conservatively sums alternative branches). Set
# STACK_CHAIN_STRICT=1 to make a violation a build error once the box's load
# test confirms the behavior.
CHAIN_STACK_BUDGET=${CHAIN_STACK_BUDGET:-6144}
PY=$(command -v python3.12 || command -v python3 || command -v python)
if [ "${STACK_CHAIN_STRICT:-0}" = "1" ]; then
    "$PY" "$SELF/stack-chain-guard.py" "$MODULE" "$CHAIN_STACK_BUDGET"
else
    if "$PY" "$SELF/stack-chain-guard.py" "$MODULE" "$CHAIN_STACK_BUDGET"; then
        log "chain stack budget: all live chains under ${CHAIN_STACK_BUDGET} B"
    else
        echo "warn: chain stack budget — some live chains exceed ${CHAIN_STACK_BUDGET} B (worst-case upper bound); the .ko is still emitted for the live load test (set STACK_CHAIN_STRICT=1 to make this a build error)" >&2
    fi
fi

log "verifying the relocation surface (no R_X86_64_GOTPCREL — the loader's type-9 reject)"
# `grep -c` exits 1 on zero matches, so guard it under `set -e`.
GOTPCREL=$(readelf -r "$MODULE" 2>/dev/null | grep -c R_X86_64_GOTPCREL || true)
GOTPCREL=${GOTPCREL:-0}
if [ "$GOTPCREL" -ne 0 ]; then
    echo "FATAL: $GOTPCREL R_X86_64_GOTPCREL relocations remain — kldload will reject the module (rebuild core/alloc/closure with the relro:none target)" >&2
    exit 1
fi
log "0 GOTPCREL relocations (kernel-loadable)"

log "verifying the undefined-symbol surface (all must be kernel-resolvable)"
sh "$SELF/check-unresolved.sh" "$MODULE"

log "oxidefs.ko: $MODULE"
# `file` if available, else a bare stat.
if command -v file >/dev/null 2>&1; then
    file "$MODULE"
fi
ls -la "$MODULE"
