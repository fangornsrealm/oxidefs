# pool_hostleg.mk — the host-leg (std, ASan/UBSan) build for the oxidefs pool
# test. Usage (from the repo root):
#
#   make -f tests/pool_hostleg.mk test
#
# This compiles tests/pool_hostleg.c (which #include's the REAL pool logic
# from kernel/oxidefs-kmodule/backend.c, via the kernel header stubs in
# tests/shim/linux/) with AddressSanitizer + UndefinedBehaviorSanitizer, and
# runs it. It is the divergence-free verification of the 15.05 pool invariants
# + the 15.07a never-NULL reserve + the 15.06 re-entry guard.
#
# The build is host-only (no kernel, no insmod) — safe to run anytime.
#
# The host-leg test CAUGHT a real bug (the `total - OX_POOL_RESERVE_BYTES`
# underflow in ox_reserve_pop's degenerate exhaustion path, when the backing
# is smaller than OX_POOL_RESERVE_BYTES). That is exactly its purpose: to
# verify the pool + reserve against ASan/UBSan before the (box-risky) live
# kernel-leg test.

CC      ?= cc
CFLAGS  ?= -std=gnu11 -g -O1 -fsanitize=address,undefined -fno-sanitize-recover=all -DHOSTLEG
CPPFLAGS ?= -Itests/shim -I. -Ikernel/oxidefs-kmodule

POOL_HOSTLEG_BIN := /tmp/pool_hostleg
POOL_HOSTLEG_SRC := tests/pool_hostleg.c

.PHONY: test clean

test: $(POOL_HOSTLEG_BIN)
	@echo "=== running the oxidefs pool host-leg test (ASan/UBSan) ==="
	$(POOL_HOSTLEG_BIN)

$(POOL_HOSTLEG_BIN): $(POOL_HOSTLEG_SRC) kernel/oxidefs-kmodule/backend.c tests/shim/linux/*.h
	$(CC) $(CFLAGS) $(CPPFLAGS) $(POOL_HOSTLEG_SRC) -o $@

clean:
	rm -f $(POOL_HOSTLEG_BIN)
