# SPDX-License-Identifier: GPL-2.0
#
# kernel/ — in-kernel Rust module build tooling (generalized).
#
# This is the top-level build driver for the OxideFS in-kernel Rust module
# (oxidefs-kmodule). It implements Part A's build-system generalization from
# 44_PLAN_KMOD_ENGINE.md §1.2/§1.3:
#
#   1. Auto-detect the running kernel (`uname -r`) and its build tree, instead
#      of hardcoding a single `-lts` release string.
#   2. Parse KERNEL_VERSION (major/minor) from the tree's `version.h` and feed
#      it to BOTH compilers — as `-DKMOD_KVER_*` (C shim) and as
#      `--cfg kmod_kver_*` (Rust) — so `compat.rs` can `#[cfg]`-gate the
#      version-volatile kernel APIs.
#   3. Resolve + enforce the correct rustc (E0514 discipline): the rustc that
#      builds the module must be the same version (full string, including
#      packager suffix) as the one that built the tree's prebuilt rmeta.
#      Default to the *distro* rustc; fail fast with a clear diagnostic on
#      mismatch (not a cryptic rmeta error).
#   4. Provide `make matrix` — iterate every installed kernel build tree and
#      build the module against each, reporting per-tree PASS/FAIL. This is the
#      standing "compiles for 6.18 / 6.19 / 7.x" CI gate.
#
# Environment caveat: some distros ship a *stripped* build tree (read-only, no
# `rust/` sources, no `scripts/generate_rust_target`). On such a host the
# in-kernel Rust module cannot be built; the `check-*` preflight targets below
# detect this and fail fast with an actionable message instead of a cryptic
# "target.json does not exist" / "Permission denied" deep in the build.
#
# Targets:
#   help           — this summary
#   version        — print detected kernel / rustc / config (no build)
#   check-tree     — preflight: tree readable, rust tooling present, cache writable
#   check-rustc    — preflight: rustc resolved + E0514 version match (fail fast)
#   check          — check-tree + check-rustc
#   prep           — copy the tree to a writable cache + rewrite release strings
#   build          — prep + build oxidefs.ko (with cfg flags + resolved rustc)
#   all            — check + build   (the default goal)
#   matrix         — build against every installed tree; per-tree PASS/FAIL
#   insmod/rmmod   — load / unload (needs root)
#   clean          — remove module objects (keep the cached tree)
#   clean-all      — clean + remove the cached tree
#
# Overridables (make VAR=...):
#   RELEASE   — kernel release string          (default: `uname -r`)
#   SRC_TREE  — build tree                     (default: /lib/modules/$(RELEASE)/build)
#   RUSTC     — rustc to use                   (default: /usr/bin/rustc, the distro toolchain)

.DEFAULT_GOAL := all

# ─────────────────────────────────────────────────────────────────────
# Paths
# ─────────────────────────────────────────────────────────────────────
MAKEFILE_DIR := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))
# NB: `abspath` strips the trailing slash, so the sub-path components below
# must start with an explicit `/`.
MOD_DIR      := $(MAKEFILE_DIR)/oxidefs-kmodule

# 1. Auto-detect the running kernel + its build tree.
RUN_REL  ?= $(shell uname -r)
RELEASE  ?= $(RUN_REL)
SRC_TREE ?= /lib/modules/$(RELEASE)/build
# Resolve symlinks (a `/lib/modules/<rel>/build` may be a link to /usr/src/..):
# cp -a of a symlink would copy the link, not the tree, so we need the real dir.
REAL_TREE := $(shell readlink -f "$(SRC_TREE)" 2>/dev/null || echo "$(SRC_TREE)")

# Writable cache `prep` populates. We build a *copy* (dist trees are read-only
# and/or stripped), never in place.
CACHE     := $(MAKEFILE_DIR)/build-$(RELEASE)

# ─────────────────────────────────────────────────────────────────────
# 2. KERNEL_VERSION detection (major/minor) from the tree's version.h
# ─────────────────────────────────────────────────────────────────────
# Prefer the canonical include/linux/version.h; fall back to the generated uapi
# copy, then a content search (some distros ship only the generated copy).
VERSION_H := $(wildcard $(REAL_TREE)/include/linux/version.h)
ifeq ($(strip $(VERSION_H)),)
VERSION_H := $(wildcard $(REAL_TREE)/include/generated/uapi/linux/version.h)
endif
ifeq ($(strip $(VERSION_H)),)
VERSION_H := $(shell grep -rls 'LINUX_VERSION_MAJOR' $(REAL_TREE)/include 2>/dev/null | head -n1)
endif

KVER_MAJOR := $(shell sed -nE 's/^[[:space:]]*#[[:space:]]*define[[:space:]]+LINUX_VERSION_MAJOR[[:space:]]+([0-9]+).*/\1/p' $(VERSION_H) 2>/dev/null | head -n1)
KVER_MINOR := $(shell sed -nE 's/^[[:space:]]*#[[:space:]]*define[[:space:]]+LINUX_VERSION_PATCHLEVEL[[:space:]]+([0-9]+).*/\1/p' $(VERSION_H) 2>/dev/null | head -n1)

# ─────────────────────────────────────────────────────────────────────
# 3. Rustc resolution + E0514 enforcement
# ─────────────────────────────────────────────────────────────────────
# The rustc that compiles the module must be the same version (full string,
# incl. packager suffix) as the one that built the tree's rmeta; rustc's E0514
# metadata check enforces this. Per §1.3 that is the *distro* rustc, not a
# rustup toolchain.
RUSTC       ?= /usr/bin/rustc
RUSTC_VER   := $(shell $(RUSTC) --version 2>/dev/null | awk '{print $$2}')

# The version the tree's .config records it built with, e.g.
# CONFIG_RUSTC_VERSION=109500. Decoded per the kernel's encoding
# (major*100000 + minor*100 + patch) -> "1.95.0". Used for the fail-fast check.
CONFIG_RUSTC_VER   := $(shell sed -nE 's/^[[:space:]]*CONFIG_RUSTC_VERSION=([0-9]+).*/\1/p' $(REAL_TREE)/.config 2>/dev/null | head -n1)
EXPECTED_RUSTC_VER := $(shell [ -n "$(CONFIG_RUSTC_VER)" ] && n=$(CONFIG_RUSTC_VER); echo $$(($$n/100000)).$$(( $$n%100000/100 )).$$(( $$n%100 )) )

# ─────────────────────────────────────────────────────────────────────
# cfg surface fed to the compilers so `compat.rs` can gate per-version.
# (Unquoted values; the whole thing is quoted as a single make argument below,
# so the sub-make / rustc see `--cfg kmod_kver_major=6` — a string "6".)
# ─────────────────────────────────────────────────────────────────────
KMOD_CFLAGS    := -DKMOD_KVER_MAJOR=$(KVER_MAJOR) -DKMOD_KVER_MINOR=$(KVER_MINOR)
KMOD_RUSTFLAGS := --cfg kmod_kver_major=\"$(KVER_MAJOR)\" --cfg kmod_kver_minor=\"$(KVER_MINOR)\"

# ─────────────────────────────────────────────────────────────────────
# Help / introspection
# ─────────────────────────────────────────────────────────────────────
.PHONY: help version
help:
	@echo "OxideFS in-kernel Rust module build (generalized, 6.18/6.19/7.x)"
	@echo
	@echo "  make              check + build oxidefs.ko for $(RELEASE)"
	@echo "  make version      show detected kernel / rustc / config (no build)"
	@echo "  make check        preflight: tree + rustc/E0514"
	@echo "  make check-tree   preflight: build tree + rust tooling"
	@echo "  make check-rustc  preflight: rustc resolved + E0514 match"
	@echo "  make matrix       build against every installed tree (PASS/FAIL)"
	@echo "  make clean        remove module objects (keep cached tree)"
	@echo "  make clean-all    clean + remove the cached tree"
	@echo
	@echo "Overridables: RELEASE=...  SRC_TREE=...  RUSTC=..."

version:
	@echo "running kernel : $(RUN_REL)"
	@echo "release        : $(RELEASE)"
	@echo "src tree       : $(SRC_TREE)"
	@echo "real tree      : $(REAL_TREE)"
	@echo "cache          : $(CACHE)"
	@echo "version.h      : $(VERSION_H)"
	@echo "KVER           : $(KVER_MAJOR).$(KVER_MINOR)"
	@echo "KMOD_CFLAGS    : $(KMOD_CFLAGS)"
	@echo "KMOD_RUSTFLAGS : $(KMOD_RUSTFLAGS)"
	@echo "rustc          : $(RUSTC)  [$(RUSTC_VER)]"
	@echo "expected rustc : $(EXPECTED_RUSTC_VER)  (CONFIG_RUSTC_VERSION=$(CONFIG_RUSTC_VER))"

# ─────────────────────────────────────────────────────────────────────
# Preflight (fail fast with clear, actionable diagnostics)
# ─────────────────────────────────────────────────────────────────────
.PHONY: check check-tree check-rustc

check-tree:
	@echo "== preflight: build tree =="; \
	case "$(KVER_MAJOR)" in ''|*[!0-9]*) echo "  ERROR: KVER_MAJOR not numeric (got '$(KVER_MAJOR)')"; exit 1;; esac; \
	case "$(KVER_MINOR)" in ''|*[!0-9]*) echo "  ERROR: KVER_MINOR not numeric (got '$(KVER_MINOR)')"; exit 1;; esac; \
	echo "  KVER  : $(KVER_MAJOR).$(KVER_MINOR)  (from $(VERSION_H))"; \
	if ! test -d "$(REAL_TREE)"; then echo "  ERROR: build tree not found: $(SRC_TREE)"; exit 1; fi; \
	echo "  tree  : $(REAL_TREE)"; \
	if ! test -r "$(REAL_TREE)"; then echo "  ERROR: build tree not readable: $(REAL_TREE)"; exit 1; fi; \
	if ! test -w "$(MAKEFILE_DIR)"; then echo "  ERROR: cannot write cache under $(MAKEFILE_DIR)"; exit 1; fi; \
	if ! test -x "$(REAL_TREE)/scripts/generate_rust_target"; then \
	    echo "  ERROR: $(REAL_TREE)/scripts/generate_rust_target is missing."; \
	    echo "         This dist tree ships without the Rust build tooling, so the"; \
	    echo "         in-kernel Rust module cannot be built from it. Provide a full"; \
	    echo "         kernel source tree (rust/ + scripts/generate_rust_target)."; \
	    exit 1; fi; \
	if ! test -f "$(REAL_TREE)/rust/libkernel.rmeta"; then \
	    echo "  ERROR: $(REAL_TREE)/rust/libkernel.rmeta (prebuilt kernel Rust crates)"; \
	    echo "         is missing. The out-of-tree Rust build needs the tree's prebuilt"; \
	    echo "         rust/ rmetas (libcore/libkernel/...). Note: the *stdlib sources*"; \
	    echo "         (rust/libs) are NOT required — many dist trees strip them and"; \
	    echo "         ship only the rmetas, which is all the module build needs."; \
	    exit 1; fi; \
	if ! test -f "$(REAL_TREE)/scripts/target.json"; then \
	    echo "  (note) $(REAL_TREE)/scripts/target.json is absent; the build will"; \
	    echo "          regenerate it via scripts/generate_rust_target)"; \
	fi; \
	echo "  [ok] tree readable + rust tooling present"

check-rustc:
	@echo "== preflight: rustc / E0514 =="; \
	if ! test -x "$(RUSTC)"; then echo "  ERROR: rustc not found: $(RUSTC)"; exit 1; fi; \
	echo "  rustc (resolved): $(RUSTC)  [$(RUSTC_VER)]"; \
	echo "  expected (tree) : $(EXPECTED_RUSTC_VER)  (CONFIG_RUSTC_VERSION=$(CONFIG_RUSTC_VER))"; \
	if [ -z "$(EXPECTED_RUSTC_VER)" ]; then \
	    echo "  [warn] tree records no CONFIG_RUSTC_VERSION; E0514 will be checked at build time"; \
	    exit 0; fi; \
	if [ "$(RUSTC_VER)" != "$(EXPECTED_RUSTC_VER)" ]; then \
	    echo; \
	    echo "  E0514 TOOLCHAIN MISMATCH (fail-fast)"; \
	    echo "  The tree records rustc $(EXPECTED_RUSTC_VER); the resolved rustc is $(RUSTC_VER)."; \
	    echo "  rustc's E0514 metadata check compares the FULL version string (incl."; \
	    echo "  packager suffix) against the tree's prebuilt rmeta and rejects a mismatch."; \
	    echo "  Use the *distro* rustc that matches the tree, e.g.:"; \
	    echo "      make RUSTC=<path-to-rustc-$(EXPECTED_RUSTC_VER)>"; \
	    exit 1; fi; \
	echo "  [ok] rustc version matches the tree ($(RUSTC_VER))"

check: check-tree check-rustc
	@echo "== preflight OK: $(RELEASE) (KVER $(KVER_MAJOR).$(KVER_MINOR)), rustc $(RUSTC_VER) =="

# ─────────────────────────────────────────────────────────────────────
# Build
# ─────────────────────────────────────────────────────────────────────
.PHONY: prep build all

prep:
	@echo "== prep: copy $(REAL_TREE) -> $(CACHE) and rewrite release strings =="
	@rm -rf "$(CACHE)"
	@cp -a "$(REAL_TREE)" "$(CACHE)"
	@rm -f  $(CACHE)/localversion.*
	@echo "$(RELEASE)" > $(CACHE)/include/config/kernel.release
	@printf '#define UTS_RELEASE "$(RELEASE)"\n' > $(CACHE)/include/generated/utsrelease.h
	@echo "  [ok] cache ready at $(CACHE) (release=$(RELEASE))"

build: prep
	@echo "== build: $(MOD_DIR) against cache $(CACHE) =="
	@{ \
	log="$(MAKEFILE_DIR)/build-$(RELEASE).log"; \
	if $(MAKE) --no-print-directory -C "$(MOD_DIR)" KDIR="$(CACHE)" RUSTC="$(RUSTC)" \
	    RUSTFLAGS='$(KMOD_RUSTFLAGS)' OX_CFLAGS='$(KMOD_CFLAGS)' \
	    all >"$$log" 2>&1; then \
	    echo "    --> build OK (log: $$log)"; \
	else \
	    rc=$$?; \
	    echo; echo "---- last 25 lines of $$log ----"; tail -n 25 "$$log"; \
	    if grep -qE 'E0514|E0511|mismatched|target\.json|generate_rust_target|Permission denied|No such file|cannot find' "$$log"; then \
	        echo; echo "  => Rust toolchain / E0514 / missing-tooling issue."; \
	        echo "     Run 'make check-tree' and 'make check-rustc' for a clear diagnosis."; \
	    fi; \
	    exit $$rc; \
	fi; \
	}

all: check build
	@echo
	@echo "Done for $(RELEASE): module at $(CACHE)/oxidefs.ko"

# ─────────────────────────────────────────────────────────────────────
# Multi-tree matrix (6.18 / 6.19 / 7.x gate)
# ─────────────────────────────────────────────────────────────────────
.PHONY: matrix
matrix:
	@rc=0; total=0; pass=0; \
	for d in /lib/modules/*; do \
	    if [ -d "$$d/build" ]; then \
	        rel=$$(basename "$$d"); \
	        total=$$((total+1)); \
	        echo; echo "======================================================================="; \
	        echo " TREE: $$rel"; \
	        echo "======================================================================="; \
	        if $(MAKE) --no-print-directory RELEASE="$$rel" SRC_TREE="$$d/build" all; then \
	            echo "    --> $$rel: PASS"; pass=$$((pass+1)); \
	        else \
	            echo "    --> $$rel: FAIL"; rc=1; \
	        fi; \
	    fi; \
	done; \
	echo; echo "======================================================================="; \
	echo " matrix: $$pass/$$total tree(s) passed"; \
	echo "======================================================================="; \
	exit $$rc

# ─────────────────────────────────────────────────────────────────────
# Load / unload / clean
# ─────────────────────────────────────────────────────────────────────
.PHONY: insmod rmmod clean clean-all

insmod: all
	@sudo insmod "$(CACHE)/oxidefs.ko"
	@echo "loaded: /dev/oxidefs"

rmmod:
	@sudo rmmod oxidefs
	@echo "unloaded: oxidefs"

clean:
	@if [ -d "$(CACHE)" ]; then \
	    $(MAKE) -C "$(MOD_DIR)" KDIR="$(CACHE)" clean; \
	else \
	    echo "nothing to clean (no cache at $(CACHE))"; \
	fi

clean-all: clean
	@rm -rf "$(CACHE)" "$(MAKEFILE_DIR)/build-$(RELEASE).log"
	@echo "removed cache $(CACHE)"
