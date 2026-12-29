.PHONY: all build test analyze check-data golden verify gate-k1 parity parity-algs parity-lifecycle bench-lifecycle clean userspace-test userspace-replay

all: build test

# Build the entire workspace (zero warnings required)
build:
	cargo build --workspace 2>&1 | tee /tmp/oxidefs-build.log
	@test $$(grep -c '^warning:' /tmp/oxidefs-build.log 2>/dev/null) -eq 0

# Run all tests
test:
	cargo test --workspace

# Regenerate data/ JSON files from the C tree.
# NB: `--tree ..` is the committed convention — the generated `root` field
# must stay `".."` or `check-data` will diff.
analyze:
	cargo run -p oxidefs-analyze -- --tree .. --out data

# Verify that data/ files are up-to-date (CI hook for 2.7)
# Regenerates the JSON files, then checks that git sees no diff.
check-data:
	cargo run -p oxidefs-analyze -- --tree .. --out data
	git diff --exit-code data/

# Regenerate the C-oracle golden artifacts (43-plan §6 layer 2, §9 green gate).
# Compiles + runs the C oracles in tests/oracle/ and rewrites the golden
# artifacts, then asserts (git diff --exit-code) that the committed artifacts
# are current — the check-data-style freshness hook:
#   fletcher2_golden.c    -> golden_vectors.rs   (FLETCHER2_VECTORS table)
#   fletcher4_golden.c    -> golden_vectors.rs   (FLETCHER4_VECTORS table)
#   aes_gcm_golden.c      -> golden/aes{128,192,256}_gcm_512.hex
#   ccm_golden.c          -> golden/ccm{128,192,256}_512.hex   (AAD-bound, written by the oracle)
#                            golden/ccm{128,192,256}_noadad_512.hex (captured from stdout)
#   zle_golden.c          -> golden/zle.txt
#   lzjb_golden.c         -> golden/lzjb.txt
#   gzip_golden.c         -> golden/gzip.txt
#   hkdf_keywrap_golden.c -> golden/hkdf_keywrap.txt
#   eck_golden.c          -> golden/eck.txt
# zstd is intentionally NOT regenerated here: it depends on the system
# libzstd, and the no_std zstd codec (T4b/T4c) is pinned by the
# `zstd_oracle` integration test instead (`cargo test -p oxidefs-zfs
# --test zstd_oracle` — the codec is now unconditional, no feature flag).
# Requires gcc/cc + OpenSSL headers (-lcrypto).
golden:
	python3 tests/oracle/generate_golden.py
	git diff --exit-code \
		crates/oxidefs-zfs/src/chksum/golden_vectors.rs \
		tests/oracle/golden/

# Phase 2 exit gate: DAG coverage assertion + full test suite
verify:
	@echo "=== Phase 2 exit gate ==="
	python3 -c "\
		import json; \
		dag = json.load(open('data/struct-dag.json')); \
		assert all(v['covered'] for v in dag.values()), 'uncovered structs remain'; \
		print(f'{len(dag)} structs all covered')"
	cargo test --workspace
	@echo "=== Phase 2 exit gate: PASSED ==="

# K1/M2 green gate: module loads, /dev/oxidefs dispatches all 58 codes with
# the M2 classification (10 implemented / 34 ENOTSUP / 14 ENOTTY)
# (requires root; the script re-execs under sudo if needed)
gate-k1:
	bash tests/kernel/gate_k1.sh

# D01–D04 + S01–S03 + X01–X04 parity harness (PLAN_integration_test_harness.md §3):
#   make parity                both backends (zfs needs root; oxide does not)
#   make parity BACKEND=oxide  one backend
#   make parity interop=1      also run the interop section (K8; documented)
#   make parity cross=1        also run the cross section (implies both
#                              backends; the X01–X04 rows are documented
#                              SKIPs — K8a / K6-13 engine gaps)
parity:
	bash tests/parity/run.sh $(if $(BACKEND),--backend=$(BACKEND),) $(if $(interop),--interop,) $(if $(cross),--cross,)

# K2 gate-2 structural label parity (PLAN_integration_test_harness.md §3):
# create the same-named pool on live OpenZFS (C oracle) + the K2 SPA engine,
# then byte-compare the four label sets (label_compare.py).  Root required
# for the C backend.
#   make parity-label            both backends, 64M vdev
#   make parity-label G2SIZE=128M G2POOL=myname
parity-label:
	bash tests/parity/gate2.sh

# K2 pool-lifecycle CLI parity (PLAN_integration_test_harness.md §2; K2 green
# gate P01/P03/P04): same-named pool on live OpenZFS (C oracle) + K2 SPA
# engine; assert create/status/status -v/list/destroy parity.  Root required
# for the C backend.
#   make parity-pool            64M vdev, pool name `pooltest`
#   make parity-pool PLSIZE=128M PLPOOL=myname
parity-pool:
	bash tests/parity/pool_lifecycle.sh

# K3 import/export CLI parity (PLAN_K3.md green gate P05/P06): same-named
# pool on live OpenZFS (C oracle) + K3 SPA engine in *separate* device
# directories (the C backend must never probe the Rust-created pool);
# assert export/re-export parity, tryimport-list parity, import/rename
# parity, and the engine ACTIVE gate (`-F`).  Root required for the C
# backend; C kernel calls are timeout-bounded (kernel-module wedge guard).
#   make parity-io              64M vdev, pool name `ioexp`
#   make parity-io IOSIZE=128M IOPOOL=myname IOCTIMEOUT=30
parity-io:
	bash tests/parity/import_export.sh

# K2 gate-3 interop (PLAN_K2.md §2 item 3): safe, kernel-free byte-for-byte
# compare — the K2 SPA engine and the C oracle each create a pool of the same
# name + size; label_compare.py MUST pass (C reads K2's labels),
# --compare-rootbp MUST show the single expected diff (ub_rootbp), and
# mos_dump.py MUST show C's MOS present (NON-HOLE) vs K2's HOLE (K2 keeps its
# MOS in memory — the K8-scope gap, PLAN_K8.md item 6).  PASSING bar:
# DISCOVERED (labels C-readable, only gap ub_rootbp/MOS).  The C ONLINE import
# (IMPORTED) is *opt-in* only (G3_IMPORT=1, REBOOT-EXPECTED): both list and
# by-name `zpool import` of a K2 pool panic the kernel at MOS load and wedge
# the zfs module until a reboot — the earlier "list mode is a safe userland
# scan" assumption was disproved.  Root required for the C backend (a free
# loop device only for the G3_IMPORT=1 probe).
#   make parity-interop         64M vdev, pool name `g3interop` (DISCOVERED bar)
#   make parity-interop G3SIZE=128M G3POOL=myname
#   make parity-interop G3_IMPORT=1   probe the (currently failing) ONLINE import
parity-interop:
	bash tests/parity/gate3.sh

# 43-plan §6 layer 5 (parity algorithm matrix, §9 green gate): for each
# user-selectable Layer-1 algorithm — fletcher2, noparity (= checksum=off),
# aes-192-gcm, aes-128/192/256-ccm, zstd (compression=zstd) — create a live
# OpenZFS pool with that option, assert it is engaged, write + read back
# 4 MiB (cmp), assert "No known data errors", and tear down. Root required
# for the C backend; zilog/zilog2/label/gang_header are internal (not
# user-selectable) and the A→B/B→A block-level Rust↔C exchange is the K8/K9
# gate — both recorded as documented SKIPs (parity pinned by the C-oracle
# golden vectors instead); zstd byte-parity is additionally pinned by the
# `zstd_oracle` C-oracle test (both directions) + the `no_std`+`zstd`
# round-trip tests (T4b/T4c done). If the ZFS mount is unavailable,
# the live rows are recorded SKIP (documented) and the gate exits 0.
#   make parity-algs
parity-algs:
	bash tests/parity/alg_matrix.sh

# Full-lifecycle parity suite (tests/parity/lifecycle/): for every vdev
# type (single / mirror / raidz1 / raidz2 / raidz3), TWO cells run the full
# op registry — one built by OxideFS (opool/ofs), one by live OpenZFS — then
# assert state parity (tree / file size+md5 / snapshots / topology) and the
# zfs→OxideFS interop read-back (the green bar). The OxideFS→OpenZFS interop
# runs by default: bounded, dmesg-guarded, image-poisoning on wedge (the K8a
# closure bar; live evidence in tests/parity/lifecycle/README.md).
# Root required for the zfs backend. See tests/parity/lifecycle/README.md.
#   make parity-lifecycle                 all 5 vdev types
#   make parity-lifecycle LC_VDEV=mirror  one vdev type (single|mirror|raidz1|raidz2|raidz3)
#   LC_DRIVER=fuse|fusefull|kernel|freebsd|auto
#                                     the oxide cell's driver leg (default auto →
#                                     FUSE if /dev/fuse exists, else the loaded module)
#                                     fuse     = in-process FUSE MVP (opool/ofs CLI)
#                                     fusefull = the FULL FUSE loadable driver (oxfuser
#                                               helper + target/debug/oxidefsd; needs the
#                                               `fuse` kernel module + fusermount3)
#                                     kernel   = the in-kernel oxidefs.ko module (Linux)
#                                     freebsd  = the FreeBSD oxidefs kmod (NOT YET
#                                               AVAILABLE — on Linux the oxide cell is a
#                                               documented SKIP, the zfs cell still runs)
#   LC_REPEAT=N                           run the whole matrix N times (the box-kill
#                                         stress bar; kernel leg: a fresh insmod → ops →
#                                         rmmod cycle per iteration, evidence-flag armed
#                                         per iteration — a clean iteration disarms it)
parity-lifecycle:
	bash tests/parity/lifecycle/lifecycle_run.sh $(if $(LC_VDEV),--vdev=$(LC_VDEV),) $(if $(LC_DRIVER),--driver=$(LC_DRIVER),) $(if $(LC_REPEAT),--repeat=$(LC_REPEAT),)

# The full-lifecycle BENCHMARK (tests/bench/): the suite's op registry as a
# throughput bar — the full iteration for every vdev type and algorithm
# (checksum/compression/encryption) type, on every available backend
# (zfs, oxide FUSE backend, oxide linux-kmod, oxide FUSE driver,
# freebsd-kmod, freebsd-fuse — the unavailable ones record SKIP), and a
# table with columns = the iterations (ops) and rows = the backends
# (median ms over LC_REPEAT, default 3). Results: tests/bench/results/
#   bench_table.tsv/.md. Usage:
#   make bench-lifecycle
#   make bench-lifecycle BENCH_VDEV=mirror BENCH_FEATURE=checksum=sha256
#   make bench-lifecycle BENCH_BACKEND=zfs BENCH_REPEAT=5
bench-lifecycle:
	bash tests/bench/bench_lifecycle.sh $(if $(BENCH_VDEV),--vdev=$(BENCH_VDEV),) $(if $(BENCH_FEATURE),--feature=$(BENCH_FEATURE),) $(if $(BENCH_BACKEND),--backend=$(BENCH_BACKEND),) $(if $(BENCH_REPEAT),--repeat=$(BENCH_REPEAT),)

# Userspace-kernel unit tests (70_PLAN_userspace_kernel_unit_tests.md §7/§8):
#   L0 (G1) — nvpair/core/ioctl/safe unit suites + ZfsCmd offset const-asserts
#   L1 (G2) — the 58-row dispatch_control matrix (crates/oxidefs-fuse/tests/userspace.rs)
#   G3    — record.sh: emit the fixtures/*.req/.resp goldens + manifest.tsv, no FAIL
# All three are NO-ROOT: `cargo test` + record.sh only. Usage:
#   make userspace-test
userspace-test:
	cargo test -p oxidefs-nvpair -p oxidefs-core -p oxidefs-ioctl -p oxidefs-safe
	bash tests/userspace-kernel/record.sh
	cargo test -p oxidefs-fuse --test userspace

# L2 kernel-replay leg (70_PLAN §6/§8 G4) — strictly opt-in: root (re-execs under
# sudo), timeout-bounded oracle probe, PASS/DIFF/SKIP → summary.tsv, asserts the
# oxidefs module refcount is 0 at exit. In the MVP it degrades to a documented
# SKIP (the K1 stub module returns ENOSYS for every handler; see the README).
# Not part of the default `make test` path. Usage:
#   make userspace-replay            # REPLAY_KERNEL=1 by definition
#   make userspace-replay REPLAY_DEV=/dev/oxidefs IOCTL_TIMEOUT=30
userspace-replay:
	REPLAY_KERNEL=1 bash tests/userspace-kernel/replay.sh

# Clean build artifacts
clean:
	cargo clean
