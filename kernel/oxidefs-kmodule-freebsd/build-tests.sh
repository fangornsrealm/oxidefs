#!/bin/sh
# SPDX-License-Identifier: GPL-2.0
# ─────────────────────────────────────────────────────────────────────
# Build + run the OxideFS FreeBSD module's **logic tests** (the pure
# control-plane tests in `oxidefs_main.rs`, the `#[cfg(test)]` module
# at the bottom of that file), **on the host** (no kernel — this is
# the Linux dev box).
#
# Strategy: `oxidefs_main.rs` is a `no_std` binary-less crate that
# references the engine closure's crates (`oxidefs_core` /
# `oxidefs_kmod_adapter` / `oxidefs_kernel` / `oxidefs_zfs` /
# `oxidefs_nvpair` / `oxidefs_zstd` / `oxidefs_safe` /
# `oxidefs_arena`) as `extern crate` paths. The workspace builds
# those crates (with their **default** features — the `std` build,
# the same logic code the `no_std` build compiles, just with the
# `std` allocator + `std::sync` primitives), so we point `rustc`
# at the workspace's `target/debug/deps/` rlibs with `--extern`
# flags and compile `oxidefs_main.rs` as a `--test` crate.
#
# The tests exercise the pure control plane (the `IOC_TABLE`, the
# `dispatch` errno precedence chain, the nvlist pointer rewrite,
# the errno translation) with a `memcpy`-backed `UserAccess` + a
# `RefusingBackend` — no C-shim required (the C-shim is
# kernel-only; its logic mirrors the OpenZFS FreeBSD
# `zfs_file_os.c` / `spl_policy.c` paths verbatim and is exercised
# by the module's own `kldload` + `ioctl` lifecycle on the VM).
#
# Usage:
#   build-tests.sh              build + run all the tests
#   build-tests.sh NAME         build + run only the test(s) whose
#                               name matches `NAME` (a rustc `--test`
#                               filter, e.g. `ioc_table` or
#                               `dispatch_`)
#
# Overridables: RUSTC (default: rustc on PATH), CARGO (default:
# cargo on PATH), PROFILE (default: debug — the tests build fast;
# use release for a speed check).
# ─────────────────────────────────────────────────────────────────────
set -eu

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
DIR=$(cd "$(dirname "$0")" && pwd)
# The `cargo build` (which produces the engine-closure rlibs) and the
# `rustc` test-link MUST use the *same* compiler: rustc embeds a
# per-build metadata signature in each rlib and refuses to link an rlib
# from a different compiler build (E0514). On this host `rustc` /
# `cargo` on PATH are an Arch `1.100.1` build, but the workspace's
# existing rlibs (and the E0514-matched distro chain the Linux
# `build-libs.sh` relies on) are the rustup `1.98.1` build — so pin the
# whole build to the rustup `1.98.1` toolchain (both cargo and rustc
# through `rustup run`). Override with RUSTUP_TOOLCHAIN=... if the
# rlibs were produced by a different build.
RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-1.98.1-x86_64-unknown-linux-gnu}
export RUSTUP_TOOLCHAIN
# `RUSTUP_TOOLCHAIN` routes both the `cargo` and the `rustc` (the bare
# names on PATH, which are rustup shims) through the pinned toolchain —
# the *same compiler build*, so the rlibs the `cargo` step produces
# link under the `rustc` step (no E0514).
RUSTC=${RUSTC:-rustc}
CARGO=${CARGO:-cargo}
PROFILE=${PROFILE:-debug}
FILTER=${1:-}

# Build the engine closure into an **isolated** target dir (the module's
# own `build/test-deps`), not the shared `$ROOT/target`. The shared
# target dir accumulates `oxidefs_kernel` rlibs from *different feature
# sets* (the `cargo test --workspace` runs build the `linux`+`random`
# default; the closure build wants `freebsd`), and `ls -t | head -1`
# would then pick the wrong one → "multiple different versions of crate
# oxidefs_kernel in the dependency graph". An isolated dir has exactly
# one `oxidefs_kernel` (the `freebsd` one), so the adapter and the test
# module link the same instance.
CARGO_TARGET_DIR=$DIR/build/test-deps
# `TARGET_DIR` is the `debug/` subdirectory where cargo puts the rlibs
# (cargo's layout is `$CARGO_TARGET_DIR/$PROFILE/deps/`).
TARGET_DIR=$CARGO_TARGET_DIR/$PROFILE

echo "== building the engine closure (workspace, std build, freebsd) -> $TARGET_DIR"
cd "$ROOT"
# `oxidefs-kernel`'s `default` feature set is `["linux", "random"]`; the
# FreeBSD module needs the `freebsd` backend module instead of `linux`
# (the `oxidefs_kernel::freebsd::FreeBsdTime` path in
# `backend.rs`). `--no-default-features` turns off `linux` + `random`
# (the `random`/getrandom userspace entropy is a `std`-only concern
# the test build doesn't need — the `SplitMixEntropy` fixture is
# always available).
export CARGO_TARGET_DIR
"$CARGO" build --no-default-features --features oxidefs-kernel/freebsd \
    -p oxidefs-kmod-adapter -p oxidefs-core -p oxidefs-nvpair \
    -p oxidefs-kernel -p oxidefs-zfs -p oxidefs-zstd -p oxidefs-safe \
    -p oxidefs-arena

# Find the rlib for a given crate name (the deps dir has one rlib per
# crate; the `-<hash>` suffix varies, so pick the newest by mtime).
rlib() {
    ls -t "$TARGET_DIR"/deps/lib$1-*.rlib 2>/dev/null | grep -v '\.d$' | head -1
}

OX_CORE=$(rlib oxidefs_core)
OX_NVP=$(rlib oxidefs_nvpair)
OX_KERN=$(rlib oxidefs_kernel)
OX_ZFS=$(rlib oxidefs_zfs)
OX_ZSTD=$(rlib oxidefs_zstd)
OX_SAFE=$(rlib oxidefs_safe)
OX_ARNA=$(rlib oxidefs_arena)
OX_ADPT=$(rlib oxidefs_kmod_adapter)
LOG=$(rlib log)

for v in OX_CORE OX_NVP OX_KERN OX_ZFS OX_ADPT; do
    eval "p=\$$v"
    if [ -z "$p" ] || [ ! -f "$p" ]; then
        echo "ERROR: could not find the rlib for $v under $TARGET_DIR/deps/" >&2
        exit 1
    fi
done

echo "== compiling the module's Rust entry as a --test crate"
OUT=$(mktemp -d)
trap 'rm -rf "$OUT"' EXIT

"$RUSTC" --edition 2021 --test \
    --crate-name oxidefs_freebsd_tests \
    --extern oxidefs_core="$OX_CORE" \
    --extern oxidefs_kmod_adapter="$OX_ADPT" \
    --extern oxidefs_kernel="$OX_KERN" \
    --extern oxidefs_zfs="$OX_ZFS" \
    --extern oxidefs_nvpair="$OX_NVP" \
    --extern oxidefs_zstd="$OX_ZSTD" \
    --extern oxidefs_safe="$OX_SAFE" \
    --extern oxidefs_arena="$OX_ARNA" \
    --extern log="$LOG" \
    -L "$TARGET_DIR"/deps \
    -L "$TARGET_DIR" \
    -C debuginfo=1 \
    -o "$OUT/oxidefs_freebsd_tests" \
    "$DIR/oxidefs_main.rs"

echo "== running the tests"
exec "$OUT/oxidefs_freebsd_tests" --nocapture $FILTER
