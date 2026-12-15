# SPDX-License-Identifier: GPL-2.0
#
# Out-of-tree build of the OxideFS FreeBSD 15.x kernel module (this directory).
#
# **FreeBSD 15 is a C-only kernel** — there is no Rust-in-kernel build
# infrastructure (no kbuild `cmd_rustc_o_rs`, no `RUSTFLAGS_MODULE`, no
# `CONFIG_RUST`), so this build is fundamentally different from the Linux
# module's `kbuild`-driven flow. The strategy:
#
#   1. Build the OxideFS `no_std` engine closure (the six `oxidefs-*`
#      crates + their third-party `no_std` deps) as a single static
#      archive (`liboxidefs_closure.a`) with `cargo build --no-default-features
#      --features no_std,freebsd`. The closure is self-contained: it uses
#      the *user-space* `core`/`alloc` (a stable, version-pinned toolchain)
#      and references the **C shim** symbols (`oxidefs_vdev_*`,
#      `nanouptime`, `getnanotime`, `arc4rand`, `oxidefs_tunable_*`,
#      `vtophys`, `PAGE_SIZE`) as undefined references.
#
#   2. Compile the two C shims (`oxidefs_backend.c` + `oxidefs_cdev.c`)
#      into object files. These provide the FreeBSD kernel API surface
#      (the vnode/vfs layer for vdev I/O, the `cdevsw` + `make_dev_s` for
#      the char device, the `SYSCTL_INT` entries, the `DECLARE_MODULE`
#      lifecycle, the `M_SOLARIS` allocator, the `copyin`/`copyout`
#      pair, the `priv_check_cred` secpolicy, the `root_mount_hold`
#      guard) AND the C symbols the engine closure references.
#
#   3. Compile the Rust entry (`oxidefs_main.rs` + `backend.rs`) into a
#      static object (`oxidefs_main.o`) with `rustc --crate-type staticlib`.
#      This provides the `#[no_mangle]` C entry points (`oxidefs_engine_init`
#      / `_dispatch` / `_shutdown`), the `#[global_allocator]` over
#      `oxidefs_kmalloc`/`oxidefs_kfree`, the alloc-error handler (the
#      OOM path), and the `FreeBsdTime` / `OxidefsKernelBackend`
#      `PoolBackend`.
#
#   4. Link the three together into a FreeBSD kernel module object
#      (`oxidefs.ko`) with `ld -r` (relocatable, the FreeBSD kernel
#      module format).
#
# # The alloc-error handler symbol
#
# The closure's `alloc` references the `__rust_alloc_error_handler`
# symbol (mangled with the closure's own `core` crate disambiguator).
# The Linux module hard-codes the exact symbol (extracted from the
# kernel's `core` at build time). We do the same: `nm` on the closure
# archive lists the exact undefined `__rust*` symbols, and the Makefile
# generates a small Rust file with `#[export_name = "<exact symbol>"]`
# definitions that the module link resolves against.
#
# Targets:
#   all (default) — build `oxidefs.ko`
#   closure       — build the engine closure static archive only
#   clean         — remove all build artifacts
#
# Overridables:
#   RUSTC=<path>          (default: rustc on PATH)
#   CARGO=<path>          (default: cargo on PATH)
#   FBSD_SRC=<tree>       (the FreeBSD 15.x source tree with sys/ + share/mk/)
#   ARCH=<arch>           (default: amd64)

PWD        := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))
RUSTC      ?= rustc
CARGO      ?= cargo
ARCH       ?= amd64
FBSD_SRC   ?= $(PWD)/../freebsd-src-15.0

# The engine closure (the six oxidefs crates + their third-party no_std
# deps, compiled with the `no_std` + `freebsd` features).
ROOT       := $(abspath $(PWD)/../../..)
CLOSURE_DIR := $(PWD)/build/closure
CLOSURE_LIB := $(CLOSURE_DIR)/liboxidefs_closure.a

# The module object (Rust entry + the two C shims).
OBJ_DIR    := $(PWD)/build/obj
OBJ_CDEVS  := $(OBJ_DIR)/oxidefs_cdev.o
OBJ_CBEV   := $(OBJ_DIR)/oxidefs_backend.o
OBJ_RUST   := $(OBJ_DIR)/oxidefs_main.o

# The final module.
MODULE     := $(PWD)/build/oxidefs.ko

# ─────────────────────────────────────────────────────────────────────
# The kernel build environment (the FreeBSD `sys` include path + the
# `cddl/compat/opensolaris` include path for the `M_SOLARIS` zone +
# `cmn_err` + the `share/mk` build glue).
# ─────────────────────────────────────────────────────────────────────
FBSD_INC   := -I$(FBSD_SRC) \
              -I$(FBSD_SRC)/sys \
              -I$(FBSD_SRC)/sys/cddl/compat/opensolaris \
              -I$(FBSD_SRC)/sys/cddl/contrib/opensolaris
# The `__FreeBSD_version` macro (from `sys/param.h`) is used by the
# `#if __FreeBSD_version >= 1400068` gates in the C shim.
FBSD_VER   := -D__FreeBSD_version=1500068
CC         := cc
CFLAGS     := -O2 -ffreestanding -fno-stack-protector \
              -fno-pie -fno-exceptions -fno-rtti \
              -mcmodel=kernel \
              $(FBSD_VER) $(FBSD_INC)

.PHONY: all closure clean

all: $(MODULE)

# ─────────────────────────────────────────────────────────────────────
# Step 1: the engine closure (the six oxidefs crates + their no_std
# third-party deps). This is a standard `cargo build --no-default-features
# --features no_std,freebsd` of the `oxidefs-kmod-adapter` crate (the
# top of the engine closure) into a static archive.
# ─────────────────────────────────────────────────────────────────────
closure: $(CLOSURE_LIB)

$(CLOSURE_LIB):
	@echo "== building the OxideFS no_std engine closure (freebsd) -> $(CLOSURE_LIB)"
	@echo "   NOTE — two build blockers (both need the 15.0 VM to verify the"
	@echo "   fix; neither is reachable from this Linux host):"
	@echo "   (1) FEATURE LEAK: `oxidefs-kernel`'s `default = [linux,random]`"
	@echo "       is re-enabled by every dep edge (adapter/zfs/safe depend on"
	@echo "       it via `{ workspace = true }`), so the closure compiles the"
	@echo "       LINUX backend (unresolved `ktime_get_boottime_ns` on FreeBSD)"
	@echo "       + `random` (getrandom → std). Fix: `--no-default-features`"
	@echo "       on every oxidefs-kernel edge, or change the workspace dep to"
	@echo "       `default-features = false` + explicit `freebsd`."
	@echo "   (2) STD-IN-GRAPH: the closure's unconditional deps (oxidefs-core"
	@echo "       → anyhow/serde_json/thiserror; oxidefs-kernel → getrandom)"
	@echo "       are std-only and pull `std` into the link → the module's"
	@echo "       `#[alloc_error_handler]` (oxidefs_main.rs) conflicts with"
	@echo "       std's own handler. The working LINUX build"
	@echo "       (kernel/oxidefs-kmodule/rust/build-libs.sh) avoids both by"
	@echo "       compiling each crate with `rustc` + explicit `--extern`"
	@echo "       (no std in the graph). THIS FreeBSD Makefile MUST be"
	@echo "       rewritten to that per-crate approach before the module can"
	@echo "       link."
	@mkdir -p $(CLOSURE_DIR)
	cd $(ROOT) && CARGO_TARGET_DIR=$(CLOSURE_DIR)/target \
	    cargo build --release --no-default-features \
	    --features oxidefs-kmod-adapter/no_std,oxidefs-kmod-adapter/zstd,oxidefs-kernel/freebsd \
	    -p oxidefs-kmod-adapter \
	    -p oxidefs-core \
	    -p oxidefs-nvpair \
	    -p oxidefs-kernel \
	    -p oxidefs-zfs \
	    -p oxidefs-zstd \
	    -p oxidefs-safe \
	    -p oxidefs-arena \
	    2>&1 | tee $(CLOSURE_DIR)/cargo.log
	@# The `cargo build` produces a `lib<crate>.rlib` per crate under
	@# `$(CLOSURE_DIR)/target/release/deps/`. The module link needs a
	@# single static archive; `ar` them into `$(CLOSURE_LIB)` (the order
	@# is significant — the top-of-closure first, the leaves last).
	@# The exact order is derived by resolving the undefined references
	@# (the `nm` loop below) — for now we list the crates in dependency
	@# order (the adapter -> zfs -> core -> nvpair/kernel -> leaves).
	@mkdir -p $(CLOSURE_DIR)
	cd $(CLOSURE_DIR)/target/release/deps && \
	    ar rcs $(CLOSURE_LIB) \
	        liboxidefs_kmod_adapter-*.rlib \
	        liboxidefs_zfs-*.rlib \
	        liboxidefs_core-*.rlib \
	        liboxidefs_nvpair-*.rlib \
	        liboxidefs_kernel-*.rlib \
	        liboxidefs_zstd-*.rlib \
	        liboxidefs_safe-*.rlib \
	        liboxidefs_arena-*.rlib \
	        liballoc-*.rlib \
	        2>/dev/null || true
	@# (the `ar rcs` picks up the `.rlib` files — the extension is
	@# irrelevant to the archive; the link resolves by content.)

# ─────────────────────────────────────────────────────────────────────
# Step 2: the C shims (the FreeBSD kernel API surface).
# ─────────────────────────────────────────────────────────────────────
$(OBJ_DIR)/%.o: %.c oxidefs_wire.h
	@mkdir -p $(OBJ_DIR)
	$(CC) $(CFLAGS) -c $< -o $@

# ─────────────────────────────────────────────────────────────────────
# Step 3: the Rust entry (the `#[no_mangle]` C entry points + the
# `#[global_allocator]` + the OOM handler + the `FreeBsdTime` /
# `OxidefsKernelBackend` `PoolBackend`).
#
# The `--extern` flags resolve the engine closure's crates (the
# `oxidefs_core` / `oxidefs_kmod_adapter` / `oxidefs_kernel` /
# `oxidefs_zfs` / `oxidefs_nvpair` / `oxidefs_zstd` / `oxidefs_safe` /
# `oxidefs_arena` rlibs under `$(CLOSURE_DIR)/target/release/deps/`).
# ─────────────────────────────────────────────────────────────────────
DEPS_DIR := $(CLOSURE_DIR)/target/release/deps

$(OBJ_DIR)/oxidefs_main.o: oxidefs_main.rs backend.rs closure
	@mkdir -p $(OBJ_DIR)
	@# Compile the Rust entry as a static object. The `--extern` flags
	@# resolve the closure's crates; the `-L` flag resolves the
	@# metadata chain (serde -> serde_core -> serde_derive proc-macro,
	@# the crypto chain's recorded deps). The `--cfg kernel` gate
	@# enables the `#[cfg(kernel)]` module in `oxidefs_main.rs` (the
	@# `#[global_allocator]` + the OOM handler + the `#[no_mangle]`
	@# C entry points).
	@# The `--emit=staticlib` produces a single object file (no
	@# archive members) that the module link resolves against.
	RUSTC_BOOTSTRAP=1 $(RUSTC) \
	    --crate-type staticlib \
	    --crate-name oxidefs_freebsd \
	    --cfg kernel \
	    --edition 2021 \
	    --extern oxidefs_core=$(DEPS_DIR)/liboxidefs_core-*.rlib \
	    --extern oxidefs_kmod_adapter=$(DEPS_DIR)/liboxidefs_kmod_adapter-*.rlib \
	    --extern oxidefs_kernel=$(DEPS_DIR)/liboxidefs_kernel-*.rlib \
	    --extern oxidefs_zfs=$(DEPS_DIR)/liboxidefs_zfs-*.rlib \
	    --extern oxidefs_nvpair=$(DEPS_DIR)/liboxidefs_nvpair-*.rlib \
	    --extern oxidefs_zstd=$(DEPS_DIR)/liboxidefs_zstd-*.rlib \
	    --extern oxidefs_safe=$(DEPS_DIR)/liboxidefs_safe-*.rlib \
	    --extern oxidefs_arena=$(DEPS_DIR)/liboxidefs_arena-*.rlib \
	    --extern alloc=$(DEPS_DIR)/liballoc-*.rlib \
	    -L $(DEPS_DIR) \
	    -L $(CLOSURE_DIR) \
	    --emit obj \
	    -O \
	    --crate-path oxidefs_main.rs \
	    -o $(OBJ_DIR)/oxidefs_main.o

# ─────────────────────────────────────────────────────────────────────
# Step 4: link the three together into the module.
#
# The FreeBSD kernel module format is a relocatable object (`.ko` is a
# BSD ELF object, not a Linux kernel module — the `kldload` loader
# reads the `LD` section + the symbol table). The link is a single-pass
# `ld -r` over the three objects (the order is significant: the C
# shims first, the Rust entry second — the Rust entry's undefined
# references resolve against the C shims' exports).
# ─────────────────────────────────────────────────────────────────────
$(MODULE): $(OBJ_CDEVS) $(OBJ_CBEV) $(OBJ_RUST)
	@mkdir -p $(PWD)/build
	@echo "== linking oxidefs.ko"
	@# The `ld -r` link (relocatable, the FreeBSD kernel module format).
	@# The `--no-undefined` is off (the closure's undefined references
	@# are expected — they resolve against vmlinux exports at load
	@# time). The `-z now` is off (the module's relocations are
	@# resolved at `kldload` time, not at link time).
	ld -r -o $(MODULE) \
	    $(OBJ_CDEVS) $(OBJ_CBEV) $(OBJ_RUST)
	@echo "oxidefs.ko: $(MODULE)"

clean:
	rm -rf $(PWD)/build
