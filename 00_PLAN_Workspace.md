# OxideFS — Implementation Plan

## Goals

Build a **safe, thread-safe Rust** reimplementation of OpenZFS as a **Linux kernel
module** and a **FUSE userspace filesystem**, backed by a shared workspace of
crates. The C source at `/ssd/src/rust/zfs` is the reference; we reimplement
the MVP surface in idiomatic Rust with strict TDD.

### MVP scope

| Area        | Operations                                              |
|-------------|---------------------------------------------------------|
| Pool        | create, status, destroy, import, export, scrub          |
| Vdev        | single / mirror, attach, add                            |
| Dataset     | create, list, destroy, mount, unmount                   |
| Snapshot    | create, clone, destroy                                  |
| Send/Recv   | full + incremental, raw/replicate                       |
| Scrub       | start, status, resilver                                 |

### Constraints

- **Safe Rust** where possible; `unsafe` confined to FFI boundaries with
  `// SAFETY:` comments.
- **Thread-safe** by default: pointers → `Option<Arc<Mutex<T>>>`.
- **Readable** over clever; strict TDD (roundtrips, state transitions,
  `Send`+`Sync` compile-time assertions).
- CLIs emit a `CommandDescriptor` (ioctl name + numeric code + JSON payload);
  the FUSE / kernel backend dispatches verbatim.

---

## Architecture

```
┌─────────────────────────────────────────────────────────────────┐
│  commands/opool   commands/ofs   (CLI front-ends)              │
├─────────────────────────────────────────────────────────────────┤
│  crates/oxidefs-fuse     (FUSE front-end: /dev/fuse loop +     │
│                          FUSE wire format / opcode shim)       │
│  crates/oxidefs-server   (FUSE-agnostic core: context,         │
│                          control dispatch, engine, tunables)   │
├─────────────────────────────────────────────────────────────────┤
│  crates/oxidefs-safe   (Arc<Mutex<T>> wrappers)                │
│  crates/oxidefs-ioctl  (IocCmd enum + ZFS_IOC_* constants)     │
├─────────────────────────────────────────────────────────────────┤
│  crates/oxidefs-core   (data model, types, error, cabi)        │
│  crates/oxidefs-kernel (OS abstraction: FdIo, errno, sync)     │
├─────────────────────────────────────────────────────────────────┤
│  kernel/               (Linux kernel module, Phase 4)          │
└─────────────────────────────────────────────────────────────────┘

tools/oxidefs-analyze → data/*.json (drives Phase 2 coverage)
```

Dependency rule: a crate may only depend on crates **below** it in the
diagram. `oxidefs-ioctl` is a peer of `oxidefs-safe` (no mutual dep).

---

## Phase 0 — Static-analysis tooling  ✅ DONE

> Goal: produce the three JSON lookup tables from the C tree that drive all
> subsequent phases.

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 0.1 | Implement `tools/oxidefs-analyze` (lexical extractor) | ✅ | `cargo build -p oxidefs-analyze` succeeds; 9 unit tests pass |
| 0.2 | Run against the C tree → `data/struct-children.json` | ✅ | 136 structs, 352 pointer-children; `spa` struct from `spa_impl.h` present |
| 0.3 | Run against the C tree → `data/exported-symbols.json` | ✅ | 1162 `EXPORT_SYMBOL[_GPL]` entries; `spa_open` present |
| 0.4 | Run against the C tree → `data/module-params.json` | ✅ | 42 `module_param[_call]` entries; `icp_aes_impl` present |
| 0.5 | JSON validity + spot-check | ✅ | `python3 -m json.tool` succeeds on all three; fields non-empty |

**Verification:**

```bash
cargo build -p oxidefs-analyze && cargo test -p oxidefs-analyze
cargo run -p oxidefs-analyze -- --tree /ssd/src/rust/zfs --out data
python3 -c "import json; [json.load(open(f'data/{f}')) for f in ['struct-children.json','exported-symbols.json','module-params.json']]"
```

---

## Phase 1 — Core data model + CLI front-ends  ✅ DONE

> Goal: a compiling, fully-tested workspace with the data model, ioctl
> constants, safe wrappers, FUSE stub, and both CLIs.

### 1A. `oxidefs-core` (data model)

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 1A.1 | `types.rs` — `PoolId`, `VdevId`, `DatasetId`, `Txg`, `ObjId` | ✅ | roundtrip, `NONE`/`INITIAL` constants; 145 tests pass |
| 1A.2 | `error.rs` — `Error` enum, `OxideResult`, errno mapping | ✅ | `from_errno`/`to_errno` roundtrip; pool-specific → `ENOENT`/`EBUSY` |
| 1A.3 | `pool.rs` — `Pool`, `PoolConfig`, `PoolState`, `PoolStats`, `VdevConfig` | ✅ | `validate_name`, `utilization_percent()==25` test, `transition_to` state machine |
| 1A.4 | `vdev.rs` — `Vdev`, `VdevRole`, `VdevState`, `VdevStats` | ✅ | role/state enum roundtrip |
| 1A.5 | `dataset.rs` — `Dataset`, `DatasetState`, `DatasetStats`, `SnapshotInfo`, `CloneInfo`, `SendParams`, `ReceiveParams` | ✅ | `SnapshotInfo::parse_name`, `SendParams::full/incremental`, 5-field `CloneInfo` |
| 1A.6 | `cabi.rs` — `#[repr(C)]` wire structs (`ZpoolStat`, `ZfsStat`, `Nvlist`, …) | ✅ | size assertions in tests; `SafePoolStat::from_pool`/`to_pool` roundtrip |

### 1B. `oxidefs-ioctl` (command vocabulary)

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 1B.1 | `IocCmd` enum (Pool/Vdev/Dataset/Send variants) | ✅ | 20 tests pass; `cmd_num()` returns correct `ZFS_IOC_*` code |
| 1B.2 | `ZFS_IOC_*` constants (verified against C headers) | ✅ | `ZFS_IOC_CREATE`=0x5a17, `ZFS_IOC_DESTROY`=0x5a18, etc. |
| 1B.3 | `CommandDescriptor` type (name + cmd_num + JSON payload) | ✅ | serialises to valid JSON |

### 1C. `oxidefs-safe` (thread-safe wrappers)

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 1C.1 | `SharedCell<T>` — `Arc<Mutex<T>>` building block | ✅ | `Send+Sync` compile-time assertion |
| 1C.2 | `SafePool` — wraps `Pool`, holds `Vec<Arc<SafeVdev>>`, `Vec<Arc<SafeDataset>>` | ✅ | `to_capi`/`from_capi` roundtrip; `transition_to` |
| 1C.3 | `SafeVdev` — wraps `Vdev`, children as `Vec<Arc<SafeVdev>>` | ✅ | leaf vs. mirror children |
| 1C.4 | `SafeDataset` — wraps `Dataset` | ✅ | 19 tests pass |

### 1D. `oxidefs-fuse` (FUSE bridge)

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 1D.1 | `FuseContext`, `FileOps`, `ControlOps` trait definitions | ✅ | 6 tests pass |
| 1D.2 | `fuse_errno()` helper | ✅ | `Ok→0`, `Err→-errno` |
| 1D.3 | `run()` and `dispatch_control()` as `todo!()` stubs | ✅ | compile; documented as Phase 3 |

### 1E. CLI front-ends

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 1E.1 | `opool` — create/destroy/import/export/status/scrub | ✅ | 10 tests pass; emits `CommandDescriptor` JSON |
| 1E.2 | `ofs` — create/list/destroy/snapshot/clone/send/receive | ✅ | 8 tests pass; `parse_volume_size` (case-insensitive suffix); `CloneInfo` 5-field |

### 1F. Workspace hygiene

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 1F.1 | `Cargo.toml` workspace + member manifests | ✅ | `cargo build --workspace` succeeds |
| 1F.2 | Zero compiler warnings | ✅ | `cargo build --workspace 2>&1 \| grep -c '^warning:'` → 0 |
| 1F.3 | All tests green | ✅ | `cargo test --workspace` → 220 passed, 0 failed |

**Phase 1 verification (one-shot):**

```bash
cargo build --workspace          # 0 warnings
cargo test --workspace           # 220 passed, 0 failed
cargo run -p opool -- status --pool tank | python3 -m json.tool
cargo run -p ofs   -- list   --pool tank | python3 -m json.tool
```

---

## Phase 2 — Safe-Rust struct coverage  ✅ DONE

> Goal: use `data/struct-children.json` to recursively cover **every** struct
> that appears in an exported function's signature or body with a
> `Safe*` wrapper (pointers → `Option<Arc<Mutex<T>>>`) + `to_capi`/`from_capi`
> roundtrips.

### 2A. Identify the struct set

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 2.1 | Parse `data/exported-symbols.json` → collect the C structs that appear in the exported functions' signatures (grep the C source for the 1162 symbols) | ✅ | A sorted list `data/safe-structs-todo.md` with every struct name, the file(s) it appears in, and its child count from `struct-children.json` |
| 2.2 | Cross-reference with `data/struct-children.json` to build the **reachability DAG** (parent → children, transitive closure) | ✅ | `data/struct-dag.json` — a single JSON object `{ struct: [child, …] }` with no cycles (topologically sortable) |
| 2.3 | Mark structs already covered in `oxidefs-core` + `oxidefs-safe` (Pool, Vdev, Dataset, Snapshot, Clone, ZpoolStat, ZfsStat, …) | ✅ | `data/struct-dag.json` entries have `"covered": true/false`; ≥ 8 marked covered |

### 2B. Implement the missing safe structs (in dependency order)

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 2.4 | For each uncovered struct in topological order: add a `#[repr(C)]` mirror in `oxidefs-core::cabi` **and** a `Safe*` wrapper in `oxidefs-safe` | ✅ | Each new struct has: (a) a `cabi` struct with `size_of` test, (b) a `Safe*` struct with `Send+Sync` assertion, (c) `to_capi`/`from_capi` roundtrip test, (d) all pointer fields are `Option<Arc<Mutex<SafeChild>>>` |
| 2.5 | Maintain `data/struct-dag.json` `"covered"` flags as each struct lands | ✅ | All reachable structs have `"covered": true` |

### 2C. Integration

| # | Job | Status | Completion criteria |
|---|-----|--------|---------------------|
| 2.6 | Every `Safe*` struct is reachable from `SafePool` (transitively) and has a roundtrip test through `ZpoolStat`/`ZfsStat` | ✅ | `cargo test --workspace` still green; new tests ≥ 5 per new struct |
| 2.7 | `data/struct-children.json` is re-generated after any core-model change (CI hook) | ✅ | A `Makefile` target or CI step runs `oxidefs-analyze` and `git diff --exit-code data/` |

**Phase 2 exit gate:**

```bash
# Every struct in the reachability DAG is covered
python3 -c "
import json
dag = json.load(open('data/struct-dag.json'))
assert all(v['covered'] for v in dag.values()), 'uncovered structs remain'
print(f'{len(dag)} structs all covered')
"

cargo test --workspace   # all green, new struct tests present
```

---

## Phase 3 — FUSE userspace bridge  ✅ DONE

> Goal: implement `oxidefs-fuse::run()` and `oxidefs-server::control::dispatch_control()` so that
> `opool` and `ofs` commands are actually executed (not just emitted as
> `CommandDescriptor` JSON) through a FUSE-mounted filesystem.

### 3A. FUSE protocol layer

| # | Job | Completion criteria |
|---|-----|---------------------|
| 3.1 | Open `/dev/fuse`, perform `FUSE_INIT`, negotiate version | `run()` returns `Ok(())` on a real `/dev/fuse` (integration test with `fusermount` or a mock fd) |
| 3.2 | Message read/write loop: `fuse_in_header` + payload → dispatch → `fuse_out_header` + reply | Unit test with a `Pipe`-based mock fd: send a `FUSE_INIT` → receive correct reply; send a `FUSE_GETATTR` → receive stat |
| 3.3 | `fuse_errno()` mapping already exists; wire it into the reply encoder | 100 % of error paths in the reply path use `fuse_errno` |

### 3B. Control-plane dispatch

| # | Job | Completion criteria |
|---|-----|---------------------|
| 3.4 | `dispatch_control()` matches every `IocCmd` variant and calls the corresponding `SafePool`/`SafeDataset`/`SafeVdev` method | For each of the 27 `IocCmd` variants: a unit test that constructs the command, calls `dispatch_control`, and asserts the return value + side-effect on the safe struct |
| 3.5 | `PoolCreate` → `SafePool::new(...)` + register in context | Test: create pool "tank" → `ctx.pools` contains "tank" with correct vdevs |
| 3.6 | `PoolDestroy` / `PoolImport` / `PoolExport` / `PoolScrub` | State-transition tests (Online→Exported→Imported) |
| 3.7 | `Create` / `Destroy` / `Snapshot` / `Clone` / `Send` / `Receive` (dataset ops) | Roundtrip: create → snapshot → clone → destroy; send/receive payload integrity |
| 3.8 | `VdevAdd` / `VdevAttach` / `VdevRemove` | Mirror-vdev test: single → attach → mirror(2) |

### 3C. Data-plane (file I/O)

| # | Job | Completion criteria |
|---|-----|---------------------|
| 3.9 | `FUSE_READ` / `FUSE_WRITE` / `FUSE_CREATE` / `FUSE_OPEN` / `FUSE_CLOSE` handlers backed by `SafeDataset` | Integration test: write 4 KiB → read back → byte-for-byte match |
| 3.10 | `FUSE_MKNOD` / `FUSE_MKDIR` / `FUSE_RMDIR` / `FUSE_UNLINK` | Directory + file create/delete roundtrip |
| 3.11 | `FUSE_STATFS` / `FUSE_SETATTR` / `FUSE_SETXATTR` / `FUSE_GETXATTR` | Statfs returns correct `used`/`free` from `DatasetStats` |

### 3D. CLI integration

| # | Job | Completion criteria |
|---|-----|---------------------|
| 3.12 | `opool` and `ofs` CLIs, when run with a `--mount` flag, open `/dev/fuse` and route commands through `dispatch_control` instead of just printing JSON | `opool create --mount /mnt/tank --pool tank --disk /dev/sda` → pool appears in `mount` |

> **Status:** The `--mount` routing is implemented in both CLIs: each command
> builds its `CommandDescriptor`, normalises the payload via
> `oxidefs_server::control::normalize_payload`, and dispatches through
> `oxidefs_server::control::dispatch_control` against a `FuseContext`.
> The full kernel-mount e2e (`fusermount` + a real mountpoint) requires a
> compatible FUSE-2.0 kernel environment; the dispatch code path it exercises
> is covered by the `oxidefs-fuse` + `oxidefs-server` unit/integration tests (147 passing).
| 3.13 | Without `--mount`, CLIs still emit `CommandDescriptor` JSON (backward-compatible, scriptable) | Existing 10+8 CLI tests still pass unchanged |

**Phase 3 exit gate:**

```bash
# Unit + integration (mock FUSE fd)
cargo test -p oxidefs-fuse -- --nocapture   # all green, ≥ 40 tests

# End-to-end (requires /dev/fuse, fusermount)
cargo run -p opool -- create --mount /tmp/tank --pool tank --disk /dev/loop0
cargo run -p ofs   -- list   --pool tank
cargo run -p ofs   -- snapshot --name s1
cargo run -p ofs   -- clone  tank/snap/tank@/s1 /tank/clone1
cargo run -p ofs   -- destroy --recursive --force /tank/clone1
fusermount -u /tmp/tank
```

---

## Phase 4 — Linux kernel module  ⬜ PENDING

> Goal: a loadable Linux kernel module (`insmod oxidefs.ko`) that exposes the
> same C API as the FUSE path, so the kernel can call `zpool_create`,
> `zfs_snapshot`, `zfs_send`, … directly.

### 4A. Kernel build scaffolding

| # | Job | Completion criteria |
|---|-----|---------------------|
| 4.1 | `kernel/Cargo.toml` with `no_std` + `kernel` crate; `Makefile` wrapping `cargo build` via `cargo-kbuild` or `xchg` | `make -C kernel` produces `oxidefs.ko` on a 6.x kernel tree |
| 4.2 | `kernel/src/lib.rs` — `#[no_mangle] pub extern "C"` entry points matching every `EXPORT_SYMBOL` in `data/exported-symbols.json` | Symbol count in `nm oxidefs.ko \| grep ' T '` ≥ 1162 |
| 4.3 | `kernel/src/params.rs` — `module_param!` / `module_param_call!` for every entry in `data/module-params.json` | `modprobe oxidefs` shows ≥ 42 tunables under `/sys/module/oxidefs/parameters/` |

### 4B. Core port (no_std)

| # | Job | Completion criteria |
|---|-----|---------------------|
| 4.4 | Port `oxidefs-core` to `no_std` (replace `std::collections` → `heapless` or `arrayvec`; `std::string` → `alloc` or fixed buffers) | `cargo build -p oxidefs-core --target x86_64-unknown-linux-gnu --features no_std` compiles with `no_std` |
| 4.5 | Port `oxidefs-safe` to `no_std` (`Arc<Mutex<T>>` → `spin::Mutex` + raw-pointer refcount, or `kernel::arc`) | `Send+Sync` assertions still compile under `no_std` |

### 4C. Kernel I/O

| # | Job | Completion criteria |
|---|-----|---------------------|
| 4.6 | Block-I/O layer: `blkdev_issue_*` for vdev read/write/flush | Write 4 KiB to a loop device → `md5sum` matches |
| 4.7 | Transaction-glob (txg) commit: `spa_sync` equivalent — gather mutations, write to disk, update txg | Create pool → write dataset → unmount → `insmod` → pool is Online with dataset intact |
| 4.8 | Scrub / resilver: `spa_scrub` equivalent — checksum all blocks, repair from mirror | Corrupt one mirror leg → scrub → data recovered |

### 4D. Integration

| # | Job | Completion criteria |
|---|-----|---------------------|
| 4.9 | `opool` CLI detects kernel module presence (`/sys/module/oxidefs`) and routes commands via `ioctl()` on `/dev/oxidefs` instead of FUSE | `opool status` → correct output whether kernel module or FUSE is active |
| 4.10 | Kernel module + FUSE coexist: module handles data-plane, FUSE handles control-plane (or vice-versa) | Concurrent `opool status` + `cat /mnt/tank/file` works |

**Phase 4 exit gate:**

```bash
make -C kernel
sudo insmod kernel/oxidefs.ko
lsmod | grep oxidefs
ls /sys/module/oxidefs/parameters/   # ≥ 42 params
opool create --pool tank --disk /dev/loop0
ofs create --pool tank --name data
echo "hello" > /mnt/tank/data/hello.txt
cat /mnt/tank/data/hello.txt         # "hello"
ofs snapshot --name s1
ofs clone tank/snap/tank@/s1 /tank/clone1
opool scrub --pool tank
opool status --pool tank
sudo rmmod oxidefs
```

---

## Phase 5 — Hardening & docs  ⬜ PENDING

| # | Job | Completion criteria |
|---|-----|---------------------|
| 5.1 | `clippy --all-targets -- -D warnings` passes | 0 clippy warnings |
| 5.2 | `cargo fmt --all -- --check` passes | 0 diffs |
| 5.3 | `cargo doc --no-deps` with 0 broken intra-doc links | `cargo doc` exits 0 |
| 5.4 | `README.md` with quickstart, architecture diagram, crate map | Present at repo root |
| 5.5 | Fuzzing / property tests for `cabi` roundtrips and `SnapshotInfo::parse_name` | `cargo fuzz run` 1 h with no crash |
| 5.6 | CI: build + test + clippy + fmt + analyze (regenerate `data/`) on every PR | `.github/workflows/ci.yml` green |

---

## Verification matrix (run at each phase boundary)

```bash
# Phase 0
cargo build -p oxidefs-analyze && cargo test -p oxidefs-analyze

# Phase 1 (and after every subsequent phase)
cargo build --workspace 2>&1 | grep -c '^warning:'   # must be 0
cargo test --workspace                                # all pass

# Phase 2
python3 -c "import json; d=json.load(open('data/struct-dag.json')); assert all(v['covered'] for v in d.values())"

# Phase 3
cargo test -p oxidefs-fuse -- --nocapture

# Phase 4
make -C kernel && sudo insmod kernel/oxidefs.ko && lsmod | grep oxidefs

# Phase 5
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
cargo doc --no-deps
```

---

## File map (current state)

```
oxidefs/
├── Cargo.toml                        # workspace
├── Makefile                          # build/test/verify targets (Phase 2.7)
├── plan.md                           # THIS FILE
├── data/
│   ├── struct-children.json          # 136 structs, 352 children
│   ├── exported-symbols.json         # 1162 symbols
│   ├── module-params.json            # 42 params
│   ├── struct-dag.json               # reachability DAG (22 structs, all covered)
│   └── safe-structs-todo.md          # Phase 2.1 struct checklist
├── crates/
│   ├── oxidefs-core/                 # types, error, pool, vdev, dataset, cabi
│   ├── oxidefs-ioctl/                # IocCmd, ZFS_IOC_*
│   ├── oxidefs-safe/                 # SafePool, SafeVdev, SafeDataset, SafeDrr*
│   └── oxidefs-fuse/                 # FUSE bridge (Phase 3)
├── commands/
│   ├── opool/                        # pool CLI (10 tests)
│   └── ofs/                          # dataset CLI (8 tests)
├── tools/
│   └── oxidefs-analyze/              # C-tree static analyzer (9 tests)
├── kernel/                           # (Phase 4: Linux kernel module)
└── tests/                            # (integration / e2e)
```

---

## Conventions

- **TDD**: write the failing test first, then the implementation. Every public
  function has ≥ 1 unit test.
- **Safe pointers**: every C `struct X *` becomes `Option<Arc<Mutex<SafeX>>>`
  in the safe layer. Leaf scalars stay as-is.
- **C-ABI isolation**: `#[repr(C)]` structs live **only** in
  `oxidefs-core::cabi`. No other crate defines FFI layouts.
- **Error handling**: `OxideResult<T>` everywhere; errno mapping in
  `oxidefs-core::error`. No `unwrap()` in non-test code.
- **Naming**: `Safe*` prefix for thread-safe wrappers; `Zpool*`/`Zfs*` prefix
  for C-ABI wire structs; camelCase for safe Rust, snake_case for C-ABI fields.