# SPDX-License-Identifier: GPL-2.0
#
# Out-of-tree build of the oxidefs in-kernel Rust module (this directory).
#
# This Makefile invokes the kernel's out-of-tree module build for the tree in
# KDIR. It is driven in one of two ways:
#
#   (a) by the parent `kernel/Makefile`, which computes and passes (on the make
#       command line) KDIR (the release-rewritten cache), RUSTC (the
#       E0514-matched distro rustc), RUSTFLAGS (the `--cfg kmod_kver_*` Rust
#       surface) and OX_CFLAGS (the `-DKMOD_KVER_*` C surface). Command-line
#       values take precedence over the defaults below.
#
#   (b) standalone (`make -C kernel/oxidefs-kmodule`), where the defaults below
#       auto-detect everything: the running kernel (`uname -r`), the build tree
#       (the parent's cache `../build-$(RELEASE)`), the distro rustc, and the
#       KVER major/minor (from the tree's version.h, falling back to `uname -r`).
#
# In both cases the kernel build receives the KVER cfg surface so that the
# `#[cfg(kmod_kver_* = "...")]` gates in `compat.rs` (Rust) and the
# `#if KMOD_KVER_*` checks in the C shim (`params.c`) resolve against the target
# kernel's major/minor — that is Part A's §1.2 build-system generalization.
#
# The cfg surface is forwarded to the kernel's *user-override* build variables:
#   - Rust  -> RUSTFLAGS_MODULE  (the kernel's module rust rule folds
#                            `RUSTFLAGS_MODULE` into the rustc invocation;
#                            NOTE: the `RUSTFLAGS` *environment* variable is a
#                            cargo construct — rustc itself never reads it,
#                            which is why it must not be used for this)
#   - C     -> EXTRA_CFLAGS  (the standard out-of-tree user C-flag variable;
#                            the kernel appends it, so it cannot clobber internal
#                            KBUILD_CFLAGS)
# using the same *values* the parent computed (received as the transport var
# `RUSTFLAGS` / `OX_CFLAGS`), keeping the parent the single source of truth.
#
# NOTE: `OX_CFLAGS` is deliberately a **non-reserved** name. See the comment on
# the `OX_CFLAGS` default below for why it must not be `KBUILD_CFLAGS`.
#
# NOTE: the parent `kernel/Makefile` owns `prep` (copy the tree to a writable,
# release-rewritten cache) and the E0514 preflight. Run `make` (or `make
# matrix`) from `kernel/` for the full flow; this file is the "build against
# KDIR" step.
#
# Targets:    all (build oxidefs.ko) | clean | insmod | rmmod
# Overridables: KDIR=... RUSTC=... RUSTFLAGS=... OX_CFLAGS=...

PWD         := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))

# ─────────────────────────────────────────────────────────────────────
# Defaults (standalone); overridden when the parent passes them on the make
# command line (command-line values win).
# ─────────────────────────────────────────────────────────────────────
RUN_REL     ?= $(shell uname -r)
RELEASE     ?= $(RUN_REL)
# The (release-rewritten, writable) build tree. The parent's `prep` creates this
# cache under `../build-$(RELEASE)`; standalone use reuses the same location.
# Override with KDIR=<full-tree> to build against a writable full source tree.
# `make -C` runs this Makefile with the module directory as cwd, so a
# relative KDIR is resolved against *that* directory (pass `../build-...`
# or an absolute path); the parent `kernel/Makefile` passes an absolute one.
KDIR        ?= $(PWD)/../build-$(RELEASE)
KDIR        := $(abspath $(KDIR))
# The E0514-matched rustc: the *distro* rustc that built the tree's rmeta, not
# a rustup toolchain (see 44_PLAN_KMOD_ENGINE.md §1.3).
RUSTC       ?= /usr/bin/rustc

# ─────────────────────────────────────────────────────────────────────
# KVER (major/minor) detection — independent of KDIR.
#
# Prefer the running tree's version.h (canonical include/linux/version.h, else
# the generated uapi copy); if neither is present (stripped dist tree), fall
# back to parsing `uname -r` (e.g. 6.18.43-... -> 6.18). This is what the cfg
# surface below encodes.
# ─────────────────────────────────────────────────────────────────────
LIVE_TREE   := $(shell readlink -f /lib/modules/$(RELEASE)/build 2>/dev/null || echo /lib/modules/$(RELEASE)/build)
VERSION_H   := $(wildcard $(LIVE_TREE)/include/linux/version.h)
ifeq ($(strip $(VERSION_H)),)
VERSION_H   := $(wildcard $(LIVE_TREE)/include/generated/uapi/linux/version.h)
endif
KVER_MAJOR  := $(shell sed -nE 's/^[[:space:]]*#[[:space:]]*define[[:space:]]+LINUX_VERSION_MAJOR[[:space:]]+([0-9]+).*/\1/p' $(VERSION_H) 2>/dev/null | head -n1)
KVER_MINOR  := $(shell sed -nE 's/^[[:space:]]*#[[:space:]]*define[[:space:]]+LINUX_VERSION_PATCHLEVEL[[:space:]]+([0-9]+).*/\1/p' $(VERSION_H) 2>/dev/null | head -n1)
ifeq ($(strip $(KVER_MAJOR)),)
KVER_MAJOR  := $(shell echo $(RUN_REL) | sed -nE 's/^([0-9]+)\.([0-9]+).*/\1/p')
KVER_MINOR  := $(shell echo $(RUN_REL) | sed -nE 's/^([0-9]+)\.([0-9]+).*/\2/p')
endif

# ─────────────────────────────────────────────────────────────────────
# KVER cfg surface (standalone defaults; the parent overrides on the command
# line). rustc sees `--cfg kmod_kver_major=6` as the string "6", matching
# `#[cfg(kmod_kver_major = "6")]`; gcc sees `-DKMOD_KVER_MAJOR=6` as a macro.
# ─────────────────────────────────────────────────────────────────────
# `RUSTFLAGS` reaches the module rust rule as `RUSTFLAGS_MODULE`.
# Do **not** override `relocation-model`: the kernel's x86 rust build uses
# `-Crelocation-model=static` (plus `-Ccode-model=kernel`), and that is the
# configuration `arch/x86/kernel/module.c` accepts. `static` materializes
# `&dyn Trait` vtable halves as `R_X86_64_32S`, which the kernel supports
# (`simplify_symbols()` sets `st_value` to the runtime address, then the
# 32S path writes `st_value + addend` — the correct vtable pointer). `pic`
# instead emits `R_X86_64_GOTPCREL`, which the kernel's
# `apply_relocations()` rejects ("Unknown rela relocation" / "Invalid
# module format").
RUSTFLAGS     ?= --cfg kmod_kver_major=\"$(KVER_MAJOR)\" --cfg kmod_kver_minor=\"$(KVER_MINOR)\"
# The `-DKMOD_KVER_*` C surface is transported under a **non-reserved** name
# (`OX_CFLAGS`), NOT `KBUILD_CFLAGS`: make command-line variable overrides are
# inherited by *every* sub-make (via `MAKEOVERRIDES`), so naming it `KBUILD_CFLAGS`
# would override the kernel's own `KBUILD_CFLAGS += -std=gnu11` (command-line
# beats `+=`) and gcc would fall back to C23 — which 6.18's per-cpu headers are
# not compatible with. `OX_CFLAGS` propagates to the kernel make harmlessly (it
# is never referenced there) and is re-emitted as `EXTRA_CFLAGS`, which the
# kernel *appends* and which therefore cannot clobber internal `KBUILD_CFLAGS`.
OX_CFLAGS ?= -DKMOD_KVER_MAJOR=$(KVER_MAJOR) -DKMOD_KVER_MINOR=$(KVER_MINOR)

# ─────────────────────────────────────────────────────────────────────
# E0.1 engine closure (Part B §2.1): the OxideFS `no_std` engine closure
# compiled against this tree's prebuilt `core` rmeta by `rust/build-libs.sh`
# (std `alloc` from rust-src + vendored serde + the `libc` errno shim + the
# crypto / checksum / compression third-party chain + the six oxidefs
# crates). Output lives per-tree under `rust/oxlibs-<tree>` so a
# matrix run builds each tree's closure once and reuses it afterwards
# (the script is idempotent: existing, still-fresh outputs are skipped).
#
# The rlibs are injected into the module's rustc invocation by *appending*
# to `RUSTFLAGS_MODULE` (the same channel the KVER cfg surface already uses):
# `--extern` for the crates the module may name, and the `-L` search paths
# so `oxidefs_core`'s metadata chain (serde -> serde_core -> serde_derive
# proc-macro, alloc) resolves without E0463.
# ─────────────────────────────────────────────────────────────────────
OXLDIR     := $(abspath $(PWD)/rust/oxlibs-$(notdir $(abspath $(KDIR))))
# `-C target-feature=-sse,-sse2`: the kernel's own x86 Rust rule already
# disables SSE/AVX (arch/x86/Makefile:80 `KBUILD_RUSTFLAGS +=
# -Ctarget-feature=-sse,-sse2,...`), which is what keeps the LLVM 22.1.8
# `v16i8`-under-soft-float memcpy mis-lowering out of the glue (and is why
# the bug only bit the closure built by `rust/build-libs.sh`, which invokes
# rustc directly and must mirror that rule itself). Re-stated here so the
# requirement is explicit and survives a KDIR without that line. See
# rust/build-libs.sh (KFL comment) and tests/kernel/rustc-softfloat-miscompile/.
NO_SSE_RUSTFLAGS := -C target-feature=-sse,-sse2
# One `--extern` per crate in the engine closure (name -> `lib<name>.rlib`),
# so the module (and any engine crate it names) resolves every extern without
# depending on search-path discovery; the two `-L`s resolve *metadata*
# dependencies of loaded rlibs (serde -> serde_core -> serde_derive proc-macro,
# the crypto chain's recorded deps), which `--extern` does not cover.
# `=` (recursive) so the `$(shell cat ...serde_derive_dir)` below is expanded at
# *use* time — i.e. at recipe build time, AFTER `rust/build-libs.sh` has written
# that file (a `:=` immediate expansion would evaluate it at parse time, before
# the closure build, and see an empty result).
OX_ENGINE_RUSTFLAGS = \
    --extern alloc=$(OXLDIR)/liballoc.rlib \
    --extern oxidefs_core=$(OXLDIR)/liboxidefs_core.rlib \
    --extern serde=$(OXLDIR)/libserde.rlib \
    --extern serde_core=$(OXLDIR)/libserde_core.rlib \
    --extern libc=$(OXLDIR)/liblibc.rlib \
    --extern log=$(OXLDIR)/liblog.rlib \
    --extern typenum=$(OXLDIR)/libtypenum.rlib \
    --extern generic_array=$(OXLDIR)/libgeneric_array.rlib \
    --extern subtle=$(OXLDIR)/libsubtle.rlib \
    --extern block_buffer=$(OXLDIR)/libblock_buffer.rlib \
    --extern crypto_common=$(OXLDIR)/libcrypto_common.rlib \
    --extern digest=$(OXLDIR)/libdigest.rlib \
    --extern cfg_if=$(OXLDIR)/libcfg_if.rlib \
    --extern cpufeatures=$(OXLDIR)/libcpufeatures.rlib \
    --extern sha2=$(OXLDIR)/libsha2.rlib \
    --extern hmac=$(OXLDIR)/libhmac.rlib \
    --extern hkdf=$(OXLDIR)/libhkdf.rlib \
    --extern lz4_flex=$(OXLDIR)/liblz4_flex.rlib \
    --extern opaque_debug=$(OXLDIR)/libopaque_debug.rlib \
    --extern inout=$(OXLDIR)/libinout.rlib \
    --extern cipher=$(OXLDIR)/libcipher.rlib \
    --extern aes=$(OXLDIR)/libaes.rlib \
    --extern ctr=$(OXLDIR)/libctr.rlib \
    --extern aead=$(OXLDIR)/libaead.rlib \
    --extern universal_hash=$(OXLDIR)/libuniversal_hash.rlib \
    --extern polyval=$(OXLDIR)/libpolyval.rlib \
    --extern ghash=$(OXLDIR)/libghash.rlib \
    --extern aes_gcm=$(OXLDIR)/libaes_gcm.rlib \
    --extern oxidefs_nvpair=$(OXLDIR)/liboxidefs_nvpair.rlib \
    --extern oxidefs_kernel=$(OXLDIR)/liboxidefs_kernel.rlib \
    --extern oxidefs_safe=$(OXLDIR)/liboxidefs_safe.rlib \
    --extern oxidefs_arena=$(OXLDIR)/liboxidefs_arena.rlib \
    --extern oxidefs_zstd=$(OXLDIR)/liboxidefs_zstd.rlib \
    --extern oxidefs_zfs=$(OXLDIR)/liboxidefs_zfs.rlib \
    --extern oxidefs_kmod_adapter=$(OXLDIR)/liboxidefs_kmod_adapter.rlib \
    -L $(OXLDIR) -L $(OXLDIR)/host/target/release/deps \
    $(if $(wildcard $(OXLDIR)/.serde_derive_dir),$(shell cat $(OXLDIR)/.serde_derive_dir),) \
    $(NO_SSE_RUSTFLAGS)

# The closure directory's tree name (the `notdir` of the build tree),
# transported to the Kbuild as a make variable so `oxidefs-y` can list the
# rlibs with module-relative paths (the kernel's `cmd_mod` prepends
# `$(obj)/` to every entry). See Kbuild for why the rlibs are link inputs
# and for the (significant) ordering.
OXLTREE := $(notdir $(abspath $(KDIR)))

# ─────────────────────────────────────────────────────────────────────
# Kernel out-of-tree build.
#
# `RUSTFLAGS_MODULE` carries `--cfg kmod_kver_*` with *string* values: rustc
# requires cfg values to be strings, and each shell layer between this recipe
# and rustc consumes one quote level, so the value is stored with `\"` and
# each recipe passes it in **single quotes** (preserving the backslashes for
# the kernel's recipe shell to turn into the literal `"` rustc wants).
# EXTRA_CFLAGS -> gcc.
# ─────────────────────────────────────────────────────────────────────
.PHONY: all oxlibs ko clean insmod rmmod

# Stack-depth gate (the 2026-12-12 Linux "bluescreen" and the 2026-12-20
# FreeBSD double fault were the same failure class: a `ZfsCmdWire` / zstd
# frame walked the 16 KiB kworker stack into its guard page — a host
# double-fault that costs a full VM reboot). Two checks, both run after
# `modules`:
#   1. AUTHORITATIVE — the chain-aware oracle `tools/stack-audit/stack_audit.py
#      --gate`: sums per-frame allocations along each in-module call chain
#      (seam-aware: a dispatch onto the second kworker resets the budget), and
#      exits non-zero if any chain's worst segment exceeds the kworker stack.
#      This is the real double-fault metric — a single 1 KiB frame is fine, a
#      14 KiB *chain* is not, and only the oracle sees chains.
#   2. SECONDARY — the per-frame `stack-frame-guard.py`: refuses a single
#      function that reserves more than STACK_FRAME_BUDGET. 16384 B is the
#      meaningful floor for this engine (its largest legitimate frame,
#      `ZfsCmd::new`, is 13.7 KiB — a per-frame cap below that, e.g. the old
#      1024 B default, can never be met); the *chain* depth that a small
#      per-frame number was meant to catch is the oracle's job. Override with
#      STACK_FRAME_BUDGET=<bytes>.
STACK_FRAME_BUDGET ?= 16384
STACK_GUARD_PY ?= $(shell command -v python3.12 || command -v python3 || command -v python)
STACK_GUARD ?= ../oxidefs-kmodule-freebsd/stack-frame-guard.py
STACK_AUDIT ?= ../../tools/stack-audit/stack_audit.py

oxlibs:
	@echo "== engine closure: rust/build-libs.sh against $(KDIR) -> $(OXLDIR)"
	sh "$(PWD)/rust/build-libs.sh" "$(KDIR)" "$(OXLDIR)"

# Build the module object against an EXISTING (warm) cache without the
# top-level `prep` recopy. Useful when `make -C kernel` (which wipes + recopies
# the cache, and then kbuild no-ops on the fresh tree) fails — this runs the
# same nested kbuild directly. (The `all` recipe is the normal entry point.)
ko: oxlibs
	RUSTC_BOOTSTRAP=1 $(MAKE) -C "$(KDIR)" M="$(PWD)" RUSTC="$(RUSTC)" \
	    RUSTFLAGS_MODULE='$(RUSTFLAGS) $(OX_ENGINE_RUSTFLAGS)' EXTRA_CFLAGS='$(OX_CFLAGS)' \
	    OXLTREE='$(OXLTREE)' \
	    modules

all: oxlibs
	# RUSTC_BOOTSTRAP=1 lets the module crate use `#![feature(alloc_error_handler)]`
	# (the OOM handler) on the stable toolchain — the same trick `build-libs.sh`
	# uses for the closure; without it kbuild's rustc rejects the feature gate.
	RUSTC_BOOTSTRAP=1 $(MAKE) -C "$(KDIR)" M="$(PWD)" RUSTC="$(RUSTC)" \
	    RUSTFLAGS_MODULE='$(RUSTFLAGS) $(OX_ENGINE_RUSTFLAGS)' EXTRA_CFLAGS='$(OX_CFLAGS)' \
	    OXLTREE='$(OXLTREE)' \
	    modules
	# A regression is a BUILD ERROR here, not a VM reboot on `insmod`.
	# NOTE: this is a *shell* (run-time) check. Do NOT replace it with a
	# make-level guard: make expands function calls in recipe lines even
	# inside comments, so a wildcard/error guard would fire at expansion
	# time (before the nested modules make runs) and abort every cold
	# build (the G-9 "silent no-op" — the live guard had been sitting in
	# the old comment text all along).
	@test -f "$(PWD)/oxidefs.ko" || { echo "oxidefs.ko not found after modules build" >&2; exit 1; }
	# AUTHORITATIVE stack-depth gate (chain-aware, seam-aware) — see the
	# STACK_* block above for why this is the real check.
	@echo "== stack-depth gate: chain-aware oracle (tools/stack-audit) =="
	@$(STACK_GUARD_PY) "$(STACK_AUDIT)" "$(PWD)/oxidefs.ko" --gate
	# Secondary per-frame floor (the oracle cannot see a single oversized frame).
	@$(STACK_GUARD_PY) "$(STACK_GUARD)" "$(PWD)/oxidefs.ko" "$(STACK_FRAME_BUDGET)"

clean:
	$(MAKE) -C "$(KDIR)" M="$(PWD)" clean

insmod: all
	sudo insmod "$(PWD)/oxidefs.ko"
	@echo "loaded: /dev/oxidefs"

rmmod:
	sudo rmmod oxidefs
	@echo "unloaded: oxidefs"
