# 70 — Plan: user-space unit tests for in-kernel functionality (ioctl C-ABI + nvlist wire + byte-vector replay)

> Part of the split MVP-parity plan family. Companion to
> `03_PLAN_integration_test_harness.md` (the CLI-level `tests/parity/`
> harness) and `02_PLAN_binary_compatibility.md`. This plan is the
> **in-process / byte-level** layer beneath the shell parity harness: it
> exercises and lets us *debug* the in-kernel functionality (the `ioctl`
> C-ABI surface and the nvlist wire codec that the kernel module speaks)
> **entirely in user space**, with no kernel module loaded and no root.
>
> **Status:** implemented. L0 (§5.4 unit suites) + L1 (§5 the 44-row
> `dispatch_control` matrix, `crates/oxidefs-fuse/tests/userspace.rs`) + the
> `record.sh`/`replay.sh`/`mask_compare.py`/`decode_resp.py` harness
> (`tests/userspace-kernel/`) are in place. G1–G3 are green (no root); G4 (the
> L2 kernel-replay leg) is structural and degrades to a documented SKIP in the
> MVP (the K1 stub module returns `ENOSYS` for every handler) with refcount 0
> at exit. Run: `make userspace-test` (G1–G3) / `make userspace-replay` (G4).
>
> **Why this is separable from `tests/parity/`:** `tests/parity/` asserts
> CLI *behaviour* (exit codes, rendered output, file md5) and needs root +
> OpenZFS for the `zfs` leg. This plan asserts the **wire contract** — the
> exact bytes the kernel reads from / writes to a `ZfsCmd` — and is fully
> deterministic, root-free, and replayable against the *real* kernel module
> to close the gap that the parity harness currently self-skips (I01/I02,
> K8-blocked).

---

## 1. What "in-kernel functionality" means here, and the testable seam

The only thing that actually crosses the user/kernel boundary is a single
`ioctl(fd, ZFS_IOC_*, &zc)` call where `zc` is a
`oxidefs_core::cabi::ZfsCmd` (the `#[repr(C)]` struct in
`oxidefs/crates/oxidefs-core/src/cabi.rs` L2748). Three byte-level
contracts are pinned by that call:

1. **The command number** — `IocCmd::to_u32()` (`oxidefs-ioctl/src/lib.rs`
   L408). Already unit-tested (`zfs_cmd_t_size_matches_c_static_assert`,
   `all_constants_match_header`).
2. **The request bytes** — `zc_name` (NUL-terminated), `zc_nvlist_src`
   (a packed nvlist at an address the kernel `copy_from_user`s), and the
   scalar fields (`zc_cookie`, `zc_obj`, `zc_iflags`, `zc_begin_record`,
   …). The nvlist packing is done by
   `oxidefs_nvpair::Nvlist::pack()` / `pack_xdr()` (`oxidefs-nvpair/src/lib.rs`).
3. **The response bytes** — the kernel packs a dst nvlist into
   `zc_nvlist_dst` and sets `zc_nvlist_dst_filled` / `zc_nvlist_dst_size`,
   plus scalar out-fields (`zc_objset_stats`, `zc_cookie` = real errno /
   zap cursor, `zc_begin_record`). The client unpacks via
   `Nvlist::unpack()`.

The **testable seam** is: *given the same request bytes, a conforming
kernel must produce the same response bytes (errno + dst nvlist + scalar
out-fields).* That is exactly the property the user's byte-vector idea
exploits, and it is what makes the tests both **unit-testable in user
space** (against a deterministic fake) and **replayable against the real
kernel module** (the record is the input; the kernel is the oracle).

> Note on naming: the codebase uses `ZfsCmd` / `to_capi` / `from_capi`
> (in `oxidefs-core/src/cabi.rs` and `oxidefs-safe`) as the C-ABI
> boundary. The "capi.rs" in the request refers to this `cabi.rs` C-ABI
> surface; the byte vector we record is the serialized `ZfsCmd` request
> (and the kernel's `ZfsCmd` response) as they cross `ioctl(2)`.

---

## 2. The two candidate strategies, and the recommendation

### 2.1 Strategy A — **Record the raw byte vector across the C-ABI** (RECOMMENDED as primary)

Capture, for every command, the **exact bytes** that the kernel would see:

- the **request vector** = a canonical serialization of the `ZfsCmd`
  request (see §4.1), i.e. `cmd_num`, `zc_name`, `src nvlist` (packed
  native or XDR), and the scalar in-fields;
- the **response vector** = `errno` (from `zc_cookie`), the packed
  `dst nvlist`, and the scalar out-fields.

**Advantages (the user's stated point, confirmed by the code):**

- **Replayable against the real kernel module.** The request vector is
  backend-agnostic: we can feed the *identical* bytes to (a) the Rust
  fake/oracle in user space and (b) the C OpenZFS kernel module via
  `oxidefs-user::ioctl::ioctl_call_on`, and **compare the two responses
  byte-for-byte**. No stored "correct result" is needed — the kernel *is*
  the oracle. This directly unblocks the I01/I02 interop tests that
  `03_PLAN_integration_test_harness.md` §3 currently self-skips for lack
  of a kernel module / on-disk compat.
- **Debuggable in isolation.** A failing replay localizes the bug to
  either (i) our request packing (we send different bytes) or
  (ii) our response unpacking / handling (we misread the same bytes).
- **Deterministic and root-free for the fake leg.** Only the *replay*
  leg (feeding the record to the real module) needs root + a loaded
  module; the record + fake-oracle leg is a pure `cargo test`.
- **Catches ABI drift.** If `ZfsCmd` field order/size changes in `cabi.rs`,
  the recorded request no longer reproduces the recorded response → red.

**Caveat (handled):** responses can contain *non-deterministic* fields
(GUIDs, wall-clock, txg counters, vdev `path`, hostid). We do not compare
those raw; we **mask** them (same mask set `03_PLAN` §3 already uses:
`uuid`, `path`, `serial`, txg counters) *before* the byte compare. This is
why §6 defines a `mask_and_compare` step rather than a raw `==`.

### 2.2 Strategy B — **Build a fake data structure as extracted from the byte vector** (RECOMMENDED as the in-process oracle)

Instead of (or in addition to) byte comparison, **decode** the response
byte vector into the safe Rust data structures
(`oxidefs-safe::SafePool` / `SafeDataset` / `Nvlist`) — i.e. exercise
`Nvlist::unpack()` + `SafePool::from_capi()` / `SafeDataset::from_capi()`
— and assert on the *values* (pool name, vdev topology, property keys,
`errno`). This is what `oxidefs-server/src/control.rs` already does when it
consumes a `DispatchResult` payload, and what `oxidefs-user/src/ioctl.rs`
does via `Nvlist::unpack`.

**Advantages:**

- The **primary user-space unit test surface**: fast, readable
  (`assert_eq!(pool.name, "tank")`), no binary diffs, and it exercises the
  *same* `from_capi` / `unpack` code paths the kernel module uses.
- It **decomposes** the byte contract into typed assertions, so a failure
  points at a specific field, not a byte offset.

**Caveat (handled):** a typed assertion can pass even when the *raw* bytes
would be rejected by the C kernel (e.g. we "unpack" leniently but the C
`nvlist_unpack` is stricter). Hence Strategy B is a **subset** of Strategy
A's guarantee, and we keep A as the *authoritative* cross-implementation
check and B as the *debuggable* check.

### 2.3 Decision

**Do both, layered:**

| Layer | What it proves | Needs root? | Where it lives |
|---|---|---|---|
| **L0** unit | `pack`/`unpack` round-trip; `to_capi`/`from_capi` round-trip; `IocCmd` codes | No | `oxidefs-nvpair`, `oxidefs-safe`, `oxidefs-ioctl` (already present) |
| **L1** fake-oracle | Request bytes → fake handler → response **struct** (Strategy B) + response **bytes** (Strategy A, vs stored golden) | No | new `tests/userspace-kernel/` + `oxidefs-fuse` integration tests |
| **L2** kernel-replay | **Same** request bytes → **real** C module → compare response bytes (Strategy A, kernel as oracle) | Yes + module | `tests/userspace-kernel/replay.sh` (opt-in, timeout-bounded like `gate3.sh`) |

L0 is the existing `#[cfg(test)]` suites. L1 is the new unit-test harness
(this plan's main deliverable). L2 is the opt-in replay that closes the
K8 interop gap.

---

## 3. Test matrix (commands × strategy)

Mirrors the `IocCmd::ALL` 44-variant set (`oxidefs-ioctl/src/lib.rs` L305)
and the `tests/parity/` D/S/P test list. For each command we specify the
**request fixture**, the **assertions (L1)**, and the **replay oracle (L2)**.

| Cmd | IocCmd | Request fixture (src nvlist / scalars) | L1 fake-oracle assertion | L2 kernel replay |
|---|---|---|---|---|
| 0x5a00 | `PoolCreate` | name=`tank`, src={`root_vdevs`:[{`path`}], `feature@…`} | rc=0; response struct has pool `tank`, 1 leaf | yes (compare masked dst) |
| 0x5a01 | `PoolDestroy` | name=`tank` | rc=0 on existing, `ENOENT` after | yes |
| 0x5a02 | `PoolImport` | name=`tank`, `force`, `hostid` | rc=0; state ONLINE | yes |
| 0x5a03 | `PoolExport` | name=`tank` | rc=0 | yes |
| 0x5a04 | `PoolConfigs` | name="" | ≥1 pool name; each has `vdev_tree` | yes |
| 0x5a05 | `PoolStats` | name=`tank` | `config`+`state` present; `hostid` masked | yes |
| 0x5a06 | `PoolTryImport` | name="" | lists exported, read-only | yes |
| 0x5a07 | `PoolScan` | name=`tank`, `func` | rc=0 (MVP) | yes |
| 0x5a0b | `VdevAdd` | name=`tank`, src={new vdev} | topology grows | yes |
| 0x5a0e | `VdevAttach` | name=`tank`, `attach` path | child added | yes |
| 0x5a17 | `Create` | name=`tank/data`, `type`, `properties` | rc=0; silent; dup → `EEXIST` text | yes |
| 0x5a18 | `Destroy` | name=`tank/data`, `recursive`, `force` | rc=0; EBUSY on hold | yes |
| 0x5a23 | `Snapshot` | name=`tank/data@snap` | appears in `SnapshotListNext` | yes |
| 0x5a42 | `Clone` | name=`tank/clone`, src={origin} | origin unchanged after modify | yes |
| 0x5a1c | `Send` | name=`tank/data`, `from`, `raw` | stream begins `DrrBegin` magic | yes |
| 0x5a1b | `Receive` | name=`tank/recv`, fd | rc=0; md5 of payload | yes |
| 0x5a16 | `SetProp` | name=`tank/data`, `prop`, `value` | round-trips via `PoolGetProps` | yes |
| 0x5a14 | `DatasetListNext` | name=`tank`, cursor | enumeration order + `ESRCH` end | yes |
| 0x5a12 | `ObjsetStats` | name=`tank/data` | `dds_type`, `dds_origin` set | yes |
| 0x5a55 | `VdevGetProps` | name=`tank`, `vdev` | `path`/`state` present | yes |
| (rest) | … | … | `Err(NotSupported)` where `dispatch_control` reports it | record as `SKIP` (parity: unregistered → `ENOTTY`) |

> The full 44 rows are generated by a single table-driven loop (L1), so the
> table above is the *illustrative* core. Unregistered slots must map to
> `IocLookupError::Unregistered` / `ENOTTY` (see
> `oxidefs-kernel/src/cdev.rs` L54) — a good negative-test source.

---

## 4. Wire format for the recorded byte vector (Strategy A)

### 4.1 Request record (what the kernel reads)

A deterministic, versioned envelope so a record is self-describing and
stable across `ZfsCmd` layout changes:

```
u32  magic        = 0x4F465352  ("OSR" + 'R' = OxideFS Record)
u16  version      = 1
u16  flags        (bit0: src is XDR, else native)
u32  cmd_num      (IocCmd::to_u32, e.g. 0x5a17)
u8   name_len     (≤ 255)
u8   name[name_len]      // zc_name (NUL not included; recorded verbatim)
u32  src_len      // 0 if no src nvlist
u8   src[src_len] // Nvlist::pack() or pack_xdr() output (the zc_nvlist_src payload)
u32  n_scalars    // number of (field_id, u64) scalar in-fields
  (u16 field_id, u64 value) * n_scalars
u32  request_crc32   // over all preceding bytes (endian-stable)
```

- `field_id` uses a **stable id table** (not the `ZfsCmd` field pointer) so
  the record survives re-ordering of `ZfsCmd` fields; ids are assigned in
  declaration order in a new `oxidefs-core/src/cabi_fields.rs` (see §7).
- The record is **canonical** (sorted scalar list, fixed endianness
  little-endian, explicit lengths) so two producers emit identical bytes.

### 4.2 Response record (what the kernel writes)

```
u32  magic        = 0x4F465352
u16  version      = 1
u16  flags        (bit0: dst is XDR, else native)
u32  cmd_num
i32  errno        // from zc_cookie (0 on success) — the authoritative result
u32  dst_len
u8   dst[dst_len] // packed dst nvlist (zc_nvlist_dst payload)
u32  n_out_scalars
  (u16 field_id, u64 value) * n_out_scalars   // zc_objset_stats, zc_begin_record, zc_cookie(cursor), …
u32  response_crc32
```

### 4.3 Fixture directory layout

```
tests/userspace-kernel/
├── README.md
├── record.sh                 # L1: drive every command, emit .req/.resp fixtures
├── replay.sh                 # L2: opt-in, feed .req to the real module, diff .resp
├── mask_compare.py           # shared masked byte-compare (Strategy A)
├── decode_resp.py            # Strategy B: decode .resp → JSON of the safe structs
├── lib.sh                    # small harness helpers (assert, rc, cleanup)
└── fixtures/
    ├── d01_create.req        /  d01_create.resp
    ├── d01_create_dup.req    /  d01_create_dup.resp      # negative (EEXIST)
    ├── p01_pool_create.req   /  p01_pool_create.resp
    ├── s01_snapshot.req      /  s01_snapshot.resp
    ├── …                     # one .req/.resp pair per (command × case)
    └── manifest.tsv          # fixture  cmd  case  errno  notes   (index for L2)
```

> **Golden vs replay:** `*.resp` are *goldens* for the L1 fake leg. For the
> L2 kernel-replay leg the `*.resp` is only a *sanity* baseline; the
> **authoritative** expected value is whatever the real module returns for
> the identical `*.req`. This is the user's key advantage: *the record need
> not contain the "correct" answer to be meaningful* — it carries the
> **input**, and the kernel supplies the **truth**.

---

## 5. L1 — the user-space unit-test harness (no root, deterministic)

### 5.1 In-process oracle (Strategy B, primary assertion surface)

A new **fake kernel** that implements the `ioctl` contract in pure Rust,
reusing the *real* codec + data-model code so we are not testing a mock of
a mock:

- **Request path:** deserialize the record (§4.1) → rebuild the exact
  `ZfsCmd` fields (via the stable `field_id` table) → `Nvlist::unpack(src)`
  → dispatch through the **existing** `oxidefs-server::control::dispatch_control`
  (the same function `opool`/`ofs` call today) against a fresh
  `FuseContext`. This re-uses the real `SafePool` / `SafeDataset` / `Nvlist`
  code paths.
- **Response path:** take the `DispatchResult` payload → `Nvlist::unpack`
  (the **same** unpack the kernel-facing client uses) → assert on the
  **safe structs** (`SafePool::from_capi`, `SafeDataset::from_capi`,
  `Nvlist` value getters). Then **re-pack** and compare to the golden
  `.resp` byte vector with the mask applied (§5.3).

> Why route through `dispatch_control` and not hand-write the fake? Because
> `dispatch_control` *is* the user-space embodiment of the in-kernel
> dispatcher (see `oxidefs-server/src/control.rs` L43). Testing the real
> dispatcher against recorded bytes is what makes these **unit tests of the
> in-kernel functionality**, not of a reimplementation.

### 5.2 The test cases (table-driven, one per fixture)

Each test:

1. loads `fixtures/<name>.req` → reconstructs the request;
2. runs it through the L1 oracle (§5.1);
3. asserts the **errno / rc** equals the case's expected value (e.g. `0`
   for success, `EEXIST` for duplicate create — matching the C parity
   wording already pinned in `tests/parity/d01_create.sh`);
4. asserts the **typed response** (Strategy B): pool name, vdev count,
   property keys, `dds_type`, enumeration order, end-of-cursor `ESRCH`;
5. asserts the **byte response** (Strategy A): masked re-pack equals the
   golden `.resp`.

Negative cases are first-class (they are where C-parity wording matters):
duplicate create, destroy-with-hold (`EBUSY`), import-missing (`ENOENT`),
unregistered command (`ENOTTY`), name not NUL-terminated (`EINVAL`,
`oxidefs-kernel::cdev::name_check`).

### 5.3 Masked byte-compare (Strategy A, L1)

`mask_compare.py` (or a Rust twin for `cargo test`) normalizes both the
golden and the produced response before the `==`:

- zero out: every `GUID` field, wall-clock (`hstime`, `creation_time`),
  txg counters, vdev `path`, `hostid`, `serial`;
- then a structural diff that reports the **first** divergent nvpair
  (name + type) for a readable failure, not a raw hex delta.

This is the same mask set `03_PLAN` §3 already standardizes, so the L1 and
parity-harness notions of "equal" agree.

### 5.4 Where the Rust unit tests live

- **`oxidefs-nvpair/src/lib.rs`** — add `pack→unpack→pack` idempotence and
  **cross-encoding** (native vs XDR) golden-byte tests (the on-disk label
  path uses XDR, the ioctl path uses native — pin both).
- **`oxidefs-core/src/cabi.rs`** — add `ZfsCmd` **size + field-offset**
  const assertions against a C `static_assert` (the `zfs_cmd_t_size_…`
  test already exists in `oxidefs-ioctl`; extend to *offsets* so a field
  re-order is caught, not just a size change).
- **`oxidefs-server/src/control.rs`** — the L1 table-driven suite (driven by
  the fixture manifest), each case a `#[test]`.
- **`oxidefs-user/src/ioctl.rs`** — keep the existing pure-Rust tests; add
  a `ZfsCmd` reconstruction-from-record test (Strategy B on the request side).

---

## 6. L2 — replay against the real kernel module (opt-in, root, timeout-bounded)

This is the leg that **closes the K8 interop gap** the parity harness
currently self-skips (`03_PLAN` §3: "I01/I01 remain K8-blocked").

`replay.sh` (modeled on `gate3.sh`'s discipline — `timeout`-bounded C calls,
clean `EXIT` teardown, **never run while the other backend owns the pool**):

1. preconditions: `zfs` module present, a throw-away loop/file vdev, root
   (re-execs under `sudo`, as `run.sh` does);
2. for each `fixtures/*.req` whose `manifest.tsv` marks `replay=yes`:
   - build the **identical** `ZfsCmd` from the record (native bytes, same
     `zc_nvlist_src` layout) using `oxidefs-user::ioctl::ioctl_call_on`
     (or a tiny `replay` binary in `tools/`),
   - capture the real `errno` + dst nvlist + out-fields → produce a
     `.resp.live` in the record format,
   - run `mask_compare.py fixtures/<name>.resp fixtures/<name>.resp.live`
     → PASS/FAIL (masked), with the structural diff on failure;
3. classify outcomes exactly as `gate3.sh` does — **PASS** (byte-for-byte
   modulo mask), **DIFF** (report the divergent nvpair), **SKIP**
   (unregistered command — expect `ENOTTY`), and record a `summary.tsv`
   next to `tests/parity/results/`.

> **Safety (carried over from `03_PLAN` §3):** the C import of a Rust-built
> pool can wedge the `zfs` module (documented `gate3` finding:
> `zio_buf_alloc(0)` panic). Therefore the L2 replay is **strictly
> opt-in** (`REPLAY_KERNEL=1`), every C call is `timeout`-bounded, and the
> script asserts the `zfs` module refcount is 0 at the end. It is *not*
> part of the default `cargo test` / `make test` path.

### 6.1 What L2 proves that L1 cannot

- The **C kernel's** `nvlist_unpack` accepts our exact `src` bytes (strict
  superset of our lenient `Nvlist::unpack`);
- The **C kernel's** dispatcher produces the **same** masked response for
  the same request (true binary parity, the K8 bar);
- End-to-end **errno semantics** (the `zc_cookie` real-errno channel) match
  C for the negative cases.

---

## 7. Concrete deliverables (ordered)

1. **`oxidefs-core/src/cabi_fields.rs`** (new) — the stable
   `field_id ↔ ZfsCmd` field table + (de)serialize helpers for the
   §4.1/§4.2 request/response envelopes. This is the single source of truth
   for "which bytes are the request," decoupled from struct field order.
   *Catches ABI drift by construction.*
2. **`oxidefs-nvpair` / `oxidefs-core` unit tests** — pack/unpack
   idempotence, native↔XDR goldens, `ZfsCmd` offset const-asserts (§5.4).
3. **`tests/userspace-kernel/record.sh` + `fixtures/*`** — record the
   D/S/P/P core cases from the `tests/parity/` matrix into `.req`/`.resp`
   goldens (Strategy A) via the L1 oracle (Strategy B assertions).
4. **`oxidefs-server/src/control.rs` L1 table-driven suite** — one `#[test]`
   per manifest row; asserts errno + typed response + masked byte
   response (§5.2, §5.3).
5. **`tests/userspace-kernel/decode_resp.py` + `mask_compare.py`** — the
   shared Strategy B decoder and Strategy A masked comparator (reused by
   `record.sh`, `replay.sh`, and the Rust tests via `std::process`).
6. **`tests/userspace-kernel/replay.sh`** — the opt-in L2 kernel-replay
   leg (§6), wired as a new `Makefile` target `userspace-replay`
   (opt-in, `REPLAY_KERNEL=1`, timeout-bounded).
7. **Makefile + docs** — `make userspace-test` (L0+L1, no root) and
   `make userspace-replay` (L2, root + module), cross-linked from
   `03_PLAN_integration_test_harness.md` §3 and `02_PLAN_binary_compatibility.md`.

---

## 8. Green gates (acceptance)

- **G1 (L0):** `cargo test -p oxidefs-nvpair -p oxidefs-core -p oxidefs-ioctl
  -p oxidefs-safe` green; `ZfsCmd` offset const-asserts pass.
- **G2 (L1):** `cargo test -p oxidefs-fuse --test userspace` (or the
  control-suite) green for **all 44** `IocCmd` rows — registered commands
  return the masked-golden response + correct errno; unregistered return
  `ENOTTY`; negative cases return the C-parity errno **and** wording.
- **G3 (L1 record):** `bash tests/userspace-kernel/record.sh` emits a
  complete `fixtures/` set + `manifest.tsv` with no `FAIL`.
- **G4 (L2 replay):** `REPLAY_KERNEL=1 bash tests/userspace-kernel/replay.sh`
  reports **PASS** (or an explicitly-documented **SKIP/DIFF**) for every
  `replay=yes` row, `zfs` module refcount 0 at exit. A **DIFF** that is
  *not* in the documented-mask set is a real regression and FAILs (this is
  the K8 binary-compat bar the parity harness currently self-skips).

---

## 9. Failure-localization cheat sheet (the "debugging" goal)

| Symptom | Suspect (this plan pins it to) |
|---|---|
| L1 errno wrong, bytes right | `dispatch_control` handler logic (`oxidefs-server/src/control.rs`) |
| L1 typed-assert wrong, errno right | `Nvlist::unpack` / `from_capi` mapping (`oxidefs-nvpair`, `oxidefs-safe`) |
| L1 byte-diff at an nvpair | `Nvlist::pack` layout / `pack_xdr` (`oxidefs-nvpair`) |
| L1 byte-diff at a scalar out-field | `ZfsCmd` field id/order (`oxidefs-core/cabi.rs` + `cabi_fields.rs`) |
| L2 DIFF only (L1 PASS) | C `nvlist_unpack` is stricter than ours, or C dispatcher differs → **true binary-parity gap** (K8), not a Rust bug |
| Command `ENOTTY` on L2, `NotSupported` on L1 | registration mismatch (`IocCmd::ALL` vs kernel `IOC_TABLE`, `oxidefs-kernel/cdev.rs`) |

The byte-vector record (Strategy A) is what turns each of these from a
"the pool is weird" observation into a one-field, one-file, root-free
reproduction — and the kernel-replay leg (L2) is what separates *"we are
wrong"* from *"C is stricter than we thought."*

---

## 10. Relationship to existing work (do-not-duplicate)

- **`03_PLAN_integration_test_harness.md`** stays the CLI-behaviour harness
  (exit codes, rendered output, file md5). This plan is the **byte-level**
  layer beneath it; `replay.sh` reuses `gate3.sh`'s safety discipline and
  `tests/parity/lib.sh`'s helpers, and the mask set is shared.
- **`02_PLAN_binary_compatibility.md`** defines *what* binary compat means;
  L2 (G4) is the *mechanism* that finally proves it without needing a
  pre-existing C pool.
- Existing `#[cfg(test)]` suites in `oxidefs-ioctl` / `oxidefs-kernel` /
  `oxidefs-fuse` are **L0** and are the base G1 extends, not replaced.

---

*See the directory `oxidefs/tests/userspace-kernel/` (the harness home):
`README.md`, `record.sh`, `replay.sh`, `mask_compare.py`, `decode_resp.py`,
`_record.py`, `lib.sh`, and the `fixtures/` tree (44 `.req`/`.resp` pairs +
`manifest.tsv`), all landed per §7. Makefile targets: `userspace-test` (G1–G3,
no root) and `userspace-replay` (G4, opt-in).*
