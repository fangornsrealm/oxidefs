# tests/bench — the full-lifecycle benchmark

The **benchmark** counterpart to the full-lifecycle **parity** suite
(`../parity/lifecycle/`). Where the parity suite answers
*"does OxideFS reach the same state as OpenZFS on every op, on every
vdev type, across every driver leg?"*, this one answers
*"how long does each of those ops take, per backend?"*.

It drives the **same op registry** the parity suite asserts on —
`lifecycle_ops.sh:lc_ops_for`, the single source of truth — but as a
throughput bar: every op is timed, and the result is a **table with
columns = the iterations (the suite's ops, in the suite's order) and rows
= the backends (the suite's six)**.

## What it runs

For every **vdev type** × **algorithm (feature)** × **backend**, one full
iteration of the op pass (repeatable `R` times; the statistic is the
**median** per op over the repeats).

| axis | values |
|------|--------|
| vdev types | `single mirror raidz1 raidz2 raidz3 draid1 draid2 draid3` (the parity suite's data-vdev matrix; the `spare/special/log/cache` add-on cells are parity-specific and out of scope here) |
| algorithms | the parity suite's feature-matrix values (`lifecycle_features.sh`): `defaults` (the baseline), `checksum=fletcher2/sha256/sha512/skein/edonr/blake3/noparity`, `compression=lz4/zle/lzjb/gzip-1/gzip-7/gzip-8/gzip-9`, `encryption=aes-{128,192,256}-{ccm,gcm}` |
| backends | the parity suite's six — `zfs` (the C kernel oracle), `oxide-fuse` (the FUSE backend), `oxide-kernel` (the linux kernel module), `oxide-fuse-driver` (the FUSE driver), `freebsd-kmod` (the FreeBSD kernel module), `freebsd-fuse` (the FreeBSD FUSE driver) |

## The backends (the rows)

The rows are the **suite's** backends, mapped onto the suite's
`LC_DRIVER` legs (`crates/oxidefs-user/src/driver.rs`, the `--driver`
option, and the shell harness's `--driver=` flag):

| row | what it is | how it's driven |
|-----|-----------|-----------------|
| `zfs` | the C OpenZFS kernel module (the oracle) | `zpool`/`zfs` under sudo (the parity cell's builder) |
| `oxide-fuse` | the OxideFS **FUSE backend** — the in-process engine over `oxidefs-server::control` | `opool`/`ofs` with `OFS_ROOT` set (the parity `--driver=fuse` leg) |
| `oxide-kernel` | the OxideFS **linux kernel module** — `oxidefs.ko` over `/dev/oxidefs` | `opool`/`ofs --driver=kernel --dev /dev/oxidefs` (the parity `--driver=kernel` leg) |
| `oxide-fuse-driver` | the OxideFS **FUSE driver** — the full FUSE loadable filesystem: `oxidefsd` over a live `/dev/fuse` mount (the data plane goes through the kernel's FUSE request path) | the parity `--driver=fusefull` leg (`lc_fusefull_mount` + `oxidefsd`) |
| `freebsd-kmod` | the OxideFS **FreeBSD kernel module** (the `--driver=freebsd` leg) | same `/dev/oxidefs` ioctl surface (the CLI's `driver_is_kernel()` covers both `Kernel` and `FreeBSD` — `commands/opool/src/common.rs`); **SKIPs on a non-FreeBSD host** (the module is FreeBSD-only) |
| `freebsd-fuse` | the OxideFS **FreeBSD FUSE driver** (`oxidefsd` on FreeBSD) | the fusefull leg on a FreeBSD host; **SKIPs on a non-FreeBSD host** |

The two `freebsd-*` rows are **documented SKIPs on this (Linux) host** —
they exist so the table is complete and the legs are *ready the moment
the benchmark runs on a FreeBSD box* (the parity suite's `--driver=freebsd`
contract: "on FreeBSD this would insmod the module and drive it like
`kernel`").

## The iterations (the columns)

The columns are the parity suite's **op registry**, in its canonical
order (the union the suite cross-checks against the Rust `OP_STEPS`,
`commands/ofs/tests/lifecycle_parity.rs`):

```
create_pool  create_dataset  mount  create_dirs  create_files
rename_file  rename_dir  remove_file  remove_dir
change_permissions  change_timestamps
snapshot_s1  clone  snapshot_s2  destroy_clone  destroy_snapshot_s2
hold_release  recursive_snapshot  defer_destroy  promote
send_recv_full  send_recv_incremental  send_recv_raw  send_recv_resume  send_recv_force
attach_second_leg  scrub_after_attach          (the single tail)
corrupt_rebuild  add_vdev                      (the redundant tail)
umount  export_pool
```

Two of the registry's ops are **folded into one column** (the registry's
union is 35 ops; a benchmark cell runs exactly one of each folded pair):

- **`add_vdev`** — the single tail's `add_mixed_size_vdevs` and the
  redundant tail's `add_same_layout_vdev` are the same op class
  (top-level vdev addition); a cell runs exactly one.
- **`corrupt_rebuild`** — the redundant tail's `corrupt_leg` →
  `import_pool` → `scrub_rebuild` (the corrupt → import → scrub dance)
  is one benchmark iteration (the whole point is the repair throughput).

The `single` and `mirror/raidz/draid` tails differ (the parity suite's
`lc_ops_for`): `single` runs `attach_second_leg` + `scrub_after_attach`
+ `add_mixed_size_vdevs`; the redundant types run
`umount` → `export_pool` (the pool OFFLINE — corruption + re-import
require it) → `corrupt_rebuild` → `add_same_layout_vdev` → `umount` →
`export_pool`. The table's `attach_second_leg`/`scrub_after_attach`
columns render `–` on the redundant vdevs and `corrupt_rebuild` `–` on
`single` (not in that vdev's tail).

## The bar (per cell)

Each op runs under the **parity suite's assertions** (the rc + the
observable effect — the bar is the op *and* its proof, as in the
parity suite), so a `PASS` cell is a **correct** op, not merely a fast
one. The per-op status:

| status | meaning |
|--------|---------|
| `PASS` | the op completed green (the assertion held) |
| `SKIP` | a documented row (see the boundary classes below) |
| `FAIL` | a hard failure — a **genuine red** (a regression the benchmark surfaced; the pass stops there and the cell's later ops are `–`). This is what the benchmark exists to catch |

### The documented-SKIP boundary classes

A `SKIP` is a **documented** limitation, never a hidden red. The classes
this benchmark records (as of the G-1..G-4 closure work):

1. **The kernel leg's single-vdev create (G-4)** — the oxide kernel
   module's `create_pool` opens a **single** vdev file; a redundant
   (mirror/raidz/draid) `create_pool` is a `99` on the `oxide-kernel` leg
   (`opool create --mirror/--raidz/--draid` not implemented there). The
   engine itself supports it (it works on the `oxide-fuse` /
   `oxide-fuse-driver` legs — `opool create … --mirror` → `mirror-0`,
   `rc 0`), but the kernel backend does not, so on **that** leg the pool
   is never established and **every later op is unreachable** — the pass
   records the rest as `SKIP (unreachable: create_pool
   not-implemented)` and ends the cell (the parity suite's own
   "cell compromised → remaining ops SKIP" rule). This is the kernel leg's
   documented boundary, not a cascade of reds. (The kernel leg's deep
   create/import frames — 10–768 KiB, over the 16 KiB kernel task stack —
   must be heap-allocated and the multi-vdev spec threaded through the wire
   before the redundant cells become reachable there: **G-4**.)
2. **The zfs cell's encryption + redundant tail** — the C kernel (the
   oracle) refuses to unmount/export a **live encrypted** dataset, so the
   redundant tail (umount → export → corrupt → add, which needs the pool
   *offline*) and the scrub-repair block locator (which needle-matches the
   plaintext bytes on the leg, but the stored bytes are ciphertext) are
   SKIP on the **zfs cell's** encryption features. This is a C-oracle
   limitation, not an oxide gap: the oxide legs **run** these now — oxide
   supports end-to-end dataset encryption (**G-2**) and its scrub does not
   locate by plaintext needle.

The former oxide-side feature boundaries are **closed** in the engine:

- **compression (G-1)** — the oxide legs model the full implemented codec
  set (`off`, `lz4`, `zle`, `lzjb`, `zstd`, `gzip-1..9`). The benchmark's
  own path — `ofs create <ds>` then `ofs set compression=<codec>` — now
  works end-to-end, so those cells **`PASS`** (no longer a documented
  SKIP): the mutating verbs (snapshot / clone / destroy / send-receive)
  run on the compressed dataset.
- **draid add (G-3)** — `opool add <pool> draid1..3 <legs…>` adds a draid
  top to an existing pool, so the benchmark's `add_vdev` op runs on the
  draid cells (no longer a documented SKIP).

- **encryption (G-2)** — the engine now supports end-to-end dataset
  encryption: `ofs create <ds> --prop
  encryption=aes-{128,192,256}-{ccm,gcm}` (+ `OFS_DATASET_KEY`) creates an
  encrypted dataset, and the snapshot/clone/destroy/send/receive verbs work
  on it (the no-key read is refused; the ciphertext is on the vdev). Note
  this is a **create-time** property (immutable, as in ZFS): the
  benchmark's post-`create` `ofs set encryption=…` path is *not* the surface
  it engages (it still refuses, as C does), so the **encryption cells are
  still a documented SKIP in the benchmark** until its feature-application
  switches to the `--prop` create-time path. (The C-oracle limitation in
  class 2 above is independent of this.)

The per-op time is bash wall clock (`date +%s%N`) around the op **and
its assertions**, bounded by a per-op watchdog (`BENCH_OP_TIMEOUT_S`,
default 600 s — the parity suite's C-call bound protocol: a hang must
not wedge the harness). The statistic over `R` repeats is the **median**
(the mean is noisy against the C kernel's txg pacing; the median is the
parity suite's own stress-bar statistic — `lifecycle_run.sh --repeat=N`).

## Run it

```
make bench-lifecycle                      # the full matrix (all axes), repeat=3
# filters (comma-separated, one invocation so the records accumulate):
make bench-lifecycle BENCH_VDEV=single,mirror BENCH_BACKEND=zfs,oxide-fuse BENCH_REPEAT=5
bash tests/bench/bench_lifecycle.sh --vdev=mirror --feature=checksum=sha256 \
     --backend=oxide-kernel --repeat=3
```

Results land in `tests/bench/results/`:

| file | what it is |
|------|-----------|
| `bench_ops.tsv` | the **raw per-op records** — `backend, vdev, feature, op, PASS/SKIP/FAIL, ms` (one row per op per repeat; the table's source of truth) |
| `bench_table.tsv` | the **table** — rows = backends, columns = the iterations (one block per vdev×feature) |
| `bench_table.md` | the same, Markdown |
| `work/` | the cell scratch (legs, altroot, OFS_ROOT) — `--keep` retains on FAIL |

The `freebsd-*` rows are **SKIP** on this host (not a FreeBSD box); they
run when the benchmark is pointed at a FreeBSD host with the module/daemon
built. The `oxide-kernel` row needs `oxidefs.ko` loadable (the parity
suite's `build-kmodule.sh`); the `oxide-fuse-driver` row needs `/dev/fuse`
+ `fuse3` + `oxidefsd` (the parity suite's `--driver=fusefull` leg).

## Files

| file | what it is |
|------|-----------|
| `bench_lifecycle.sh` | the driver — the axes (vdev × feature × backend), the backend availability gates, the cell loop, the repeat driver, the table render |
| `bench_ops.sh` | the op pass — `run_cell` (one (backend, vdev, feature) cell) + the per-op wrappers (`bench_op_*`), the feature application, the timing/record, the idempotent umount/export, the redundant-tail `corrupt_rebuild` + `add_vdev` folds |
| `bench_table.py` | the table renderer (rows = backends, columns = the iterations; the median + worst-status cell) |

## The suite's ops, unchanged

The benchmark does **not** re-implement the ops: it sources the parity
suite's `lifecycle_lib.sh` + `lifecycle_ops.sh` and runs the suite's
`lc_op_*` verbatim (the `bench_op_*` wrappers add only the timing/record,
the feature application, the `corrupt_rebuild`/`add_vdev` folds, and the
idempotent umount/export for the redundant tail's second pair). The
parity suite's safety protocol is inherited: the C calls are
`timeout`-bounded (`lc_run_c`), the dmesg guard runs, the legs are sparse
`truncate`d files (teardown is an instant `rm -rf`), and **`opool destroy`
is never run on a formatted SPA dataset** (the parity suite's rule 4 — the
teardown is `rm -rf $CELL_DIR` on the oxide leg, `zpool destroy` on the
zfs leg).
