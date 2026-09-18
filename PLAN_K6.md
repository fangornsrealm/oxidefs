# K6 — Send / receive

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §5/§6/§7-K6).
> **Prerequisite: K5 green** (snapshots/clones — send streams are anchored on snapshots).
> **Interop caveat:** the cross-backend half where **OpenZFS imports/reads an
> OxideFS-created pool** (e.g. receiving a stream onto an OxideFS pool) is gated
> on **K8a** (MOS persistence, `PLAN_K8.md` §2).

**Phase goal / scope**
- Stream a dataset between pools/hosts and reconstruct it: `send`
  (full / incremental / raw / replicate) and `receive` (incl. `-F`, resume).
- The kernel writes the stream into the **caller's fd** (same mechanism as C
  `fdget()` in `zcp_get.c`).

---

## 1. Implementation (work items)

### 1.1 Port list (send/recv)
```
dmu_send.c, dmu_recv.c, zcp_get.c   → oxidefs-zfs::sendrecv  (K6)
```
Plus `oxidefs-kernel::fd::write_user` — the kernel writing to a user fd (same
mechanism as C `fdget()` in `zcp_get.c`).

### 1.2 Send (full / incremental / raw / replicate) (§5.15)
```
C path:
  zfs_do_send → zfs_send (lib/libzfs/libzfs_sendrecv.c)
    → ZFS_IOC_SEND_NEW (0x5a40) → zfs_ioc_send_new (module/zfs/zfs_ioctl.c:7398)
       (reads innvl: fd, fromsnap, resume_object/offset, flags)
    → module/zfs/zcp_get.c: zcp_init, zcp_send → dmu_send.c
       (dmu_send_object, records), stream = zpool_sendmsg_t header +
       per-dataset drr/zpool records → written into the caller's fd
    → legacy: ZFS_IOC_SEND (0x5a1c) zfs_ioc_send (zfs_ioctl.c:6375)
Rust targets:
  oxidefs-zfs::send::{zcp,init,send,write}
  oxidefs-zfs::dmu::send::*
  oxidefs-kernel::fd::write_user
```

### 1.3 Receive (§5.16)
```
C path:
  zfs_do_recv → ZFS_IOC_RECV (0x5a1b) / ZFS_IOC_RECV_NEW (0x5a46)
    → zfs_ioc_recv_impl (module/zfs/zfs_ioctl.c:5743) / zfs_ioc_recv_new (6193)
    → dmu_recv.c: dmu_recv_begin/progress/done, rollback (-F),
       dsl_dataset create/origin handling, drr_begin parsing,
       dsl_dataset_promote for receiving onto a clone
Rust targets:
  oxidefs-zfs::recv::{begin,progress,done,rollback}
  oxidefs-zfs::dmu::recv::*
  stream parser for drr_begin / records
```

**Wire structs (already mirrored in K0, W6):** `drr_begin` / send-record structs
from `dmu_recv.h`, `zcp_get.h` → `oxidefs-core::cabi`.

**Reference anchors (verified):**
- `module/zfs/zfs_ioctl.c:7398` — `zfs_ioc_send_new`
- `module/zfs/zfs_ioctl.c:6375` — `zfs_ioc_send` (legacy)
- `module/zfs/zfs_ioctl.c:5743` — `zfs_ioc_recv_impl`; `:6193` `zfs_ioc_recv_new`
- `module/zfs/zcp_get.c`, `module/zfs/dmu_send.c`, `module/zfs/dmu_recv.c`

> Note: `ZFS_IOC_SEND_NEW` / `ZFS_IOC_RECV` / `ZFS_IOC_RECV_NEW` were among the
> wrong pre-K0 constants (e.g. `ZFS_IOC_CLONE` 0x5a1b collided with `ZFS_IOC_RECV`).
> K0 fixed the table; use the regenerated values, never the old dense-sequence ones.

---

## 2. Checking (green gate)

**Gate — K6 is done when ALL of the following hold:**
1. **X01–X04** (test IDs in `PLAN_integration_test_harness.md`) green, **including
   full cross-backend send→recv in both directions**, incremental chain, raw +
   replicate — *the direction that imports/reads an OxideFS-created pool in OpenZFS
   is **gated on K8a** (`PLAN_K8.md` §2):*
   - **X01** send full → receive: send; recv; `list`+md5 identical; cross-backend both directions.
   - **X02** send incremental → receive: s1→s2 chain on target; cross-backend both directions.
   - **X03** send raw / replicate → receive: flags `--raw`, `--replicate`; cross-backend both directions.
   - **X04** receive -F / resume: recv onto diverged target with `-F`; resume token on interrupted send.
2. **Stream equivalence** (binary-compat method — detail in `PLAN_binary_compatibility.md`
   item 4): for the same snapshot set, `zfs send | zfs recv` and cross-backend recv
   must converge to **identical `zfs get -o value` property sets** and **identical
   file md5s**. (Stream *bytes* may legitimately differ in resume-txg metadata;
   state must not.)
3. **Acceptance detail (from the operation plans):**
   - send: `ofs send` full/incremental/raw/replicate streams are accepted by OpenZFS
     `zfs receive` and vice versa; resumed send (`-t` token) at least for full;
     incremental chain (s1→s2→s3) round-trips.
   - receive: `ofs receive` (and `-F`, incremental, `-s` size) on data sent by the
     other backend; resulting dataset state (`list`, `get`, file md5s) identical to
     same-implementation result.

**Success criteria this phase satisfies:**
- **Send/Recv parity** — a stream produced by `zfs send` is accepted by `ofs receive`
  and vice versa, including incremental and raw modes.

**Risk (this phase):** send stream nondeterminism → assert on *received state* +
property sets, **not** byte equality (see `PLAN_binary_compatibility.md` item 4).

**See also:** `PLAN_integration_test_harness.md` (X01–X04),
`PLAN_K5.md` (snapshots it anchors on), `PLAN_K8.md` §2 (K8a — gates the
OpenZFS-reads-OxideFS interop half), `PLAN_K7.md` (scrub/vdev next).
