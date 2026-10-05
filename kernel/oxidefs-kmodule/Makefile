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
KDIR        ?= $(PWD)/../build-$(RELEASE)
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
# E0.1 engine closure (Part B §2.1): the OxideFS `no_std` engine crates
# compiled against this tree's prebuilt `core` rmeta by `rust/build-libs.sh`
# (std `alloc` from rust-src + vendored serde + the `libc` errno shim +
# `oxidefs-core`). Output lives per-tree under `rust/oxlibs-<tree>` so a
# matrix run builds each tree's closure once and reuses it afterwards
# (the script is idempotent: existing outputs are skipped).
#
# The rlibs are injected into the module's rustc invocation by *appending*
# to `RUSTFLAGS_MODULE` (the same channel the KVER cfg surface already uses):
# `--extern` for the crates the module may name, and the `-L` search paths
# so `oxidefs_core`'s metadata chain (serde -> serde_core -> serde_derive
# proc-macro, alloc) resolves without E0463.
# ─────────────────────────────────────────────────────────────────────
OXLDIR     := $(abspath $(PWD)/rust/oxlibs-$(notdir $(abspath $(KDIR))))
OX_ENGINE_RUSTFLAGS := \
    --extern oxidefs_core=$(OXLDIR)/liboxidefs_core.rlib \
    --extern alloc=$(OXLDIR)/liballoc.rlib \
    --extern serde=$(OXLDIR)/libserde.rlib \
    --extern libc=$(OXLDIR)/liblibc.rlib \
    -L $(OXLDIR) -L $(OXLDIR)/host/target/release/deps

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
.PHONY: all oxlibs clean insmod rmmod

oxlibs:
	@echo "== engine closure: rust/build-libs.sh against $(KDIR) -> $(OXLDIR)"
	sh "$(PWD)/rust/build-libs.sh" "$(KDIR)" "$(OXLDIR)"

all: oxlibs
	$(MAKE) -C "$(KDIR)" M="$(PWD)" RUSTC="$(RUSTC)" \
	    RUSTFLAGS_MODULE='$(RUSTFLAGS) $(OX_ENGINE_RUSTFLAGS)' EXTRA_CFLAGS='$(OX_CFLAGS)' \
	    modules

clean:
	$(MAKE) -C "$(KDIR)" M="$(PWD)" clean

insmod: all
	sudo insmod "$(PWD)/oxidefs.ko"
	@echo "loaded: /dev/oxidefs"

rmmod:
	sudo rmmod oxidefs
	@echo "unloaded: oxidefs"
