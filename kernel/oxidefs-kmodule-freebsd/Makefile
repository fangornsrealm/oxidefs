# SPDX-License-Identifier: GPL-2.0
#
# Out-of-tree build of the OxideFS FreeBSD 15.x kernel module (this
# directory).
#
# The real build lives in `build-kmodule.sh` (a plain POSIX `sh` driver,
# not a makefile) — the native FreeBSD `make` (bmake) in this environment
# has a polluted `MAKE`/`MAKEFLAGS` that recursively re-invokes make and
# breaks bmake's `$(MAKE:sh:...)` variable evaluation. A shell script
# sidesteps all of it, and it is the canonical entry point:
#
#   sh build-kmodule.sh          (or: make)
#
# **FreeBSD 15 is a C-only kernel** — there is no Rust-in-kernel build
# infrastructure (no kbuild `cmd_rustc_o_rs`, no `RUSTFLAGS_MODULE`, no
# `CONFIG_RUST`), so the module is built as:
#
#   1. closure  — the OxideFS `no_std` engine closure (the `oxidefs-*`
#                 crates + their `no_std` third-party deps) as `rustc`
#                 rlibs under `build/closure/` (`build-libs.sh`, per-crate
#                 `rustc --extern` — the Linux `build-libs.sh` model).
#   2. C shims  — `oxidefs_backend.c` + `oxidefs_cdev.c` compiled against
#                 the FreeBSD kernel headers (`/usr/src`), `-D_KERNEL`.
#   3. entry    — `oxidefs_main.rs` + `backend.rs` as an object (the
#                 `#[no_mangle]` C entry points, the
#                 `#[global_allocator]` over the kernel malloc, the OOM
#                 handler, the `#[panic_handler]`).
#   4. link     — everything into `build/oxidefs.ko` (a relocatable BSD
#                 ELF object) with `rust-lld -r`, then a check that every
#                 undefined symbol resolves against the live kernel.
#
# Overridables (env): RUSTC, FBSD_SRC (default /usr/src), ARCH (amd64).

all:
	sh $(.CURDIR)/build-kmodule.sh

.PHONY: all
