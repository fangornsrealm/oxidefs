.PHONY: all build test analyze check-data verify gate-k1 clean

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

# K1 green gate: module loads, /dev/oxidefs dispatches all 44 codes to ENOSYS
# (requires root; the script re-execs under sudo if needed)
gate-k1:
	bash tests/kernel/gate_k1.sh

# D01–D04 parity harness (PLAN_integration_test_harness.md §3):
#   make parity                both backends (zfs needs root; oxide does not)
#   make parity BACKEND=oxide  one backend
#   make parity interop=1      also run the interop section (K8; documented)
parity:
	bash tests/parity/run.sh $(if $(BACKEND),--backend=$(BACKEND),) $(if $(interop),--interop,)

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

# Clean build artifacts
clean:
	cargo clean
