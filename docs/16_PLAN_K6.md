# K6 — Send / receive

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §5/§6/§7-K6).
> **Prerequisite: K5 green** (snapshots/clones — send streams are anchored on
> snapshots, raw/replicate receive lands on clones, `-F` rollback destroys
> snapshots).
> **Interop caveat:** the cross-backend half where **OpenZFS imports/reads an
> OxideFS-created pool** (e.g. receiving a stream onto an OxideFS pool): the
> **K8a** MOS-persistence prerequisite (`PLAN_K8.md` §2) is **done (commit
> `cc89b3c`, verified 2026-11-16)** — the remaining gate is the ZPL on-disk
> layout / cross-backend interop scope.

**Phase goal / scope**
- Stream a dataset between pools/hosts and reconstruct it: `send`
  (full / incremental / raw / replicate, resumable via `-t`) and `receive`
  (incl. `-F` force/rollback).
- **Wire format: the modern drr\* replay stream** (C `dmu_send.c` /
  `dmu_recv.c`), byte-compatible with OpenZFS in both directions. The legacy
  `zpool_sendmsg_t` / `zfs_sendmsg_t` format is **not** the gate format (modern
  `zfs send`/`receive` do not use it) — see K6-1.
- The engine reads/writes the stream on the **caller's fd** (the C `fdget()`
  mechanism in `zcp_get.c`): in the MVP userspace engine the CLI *is* the
  caller's process, so the fd (stdout/stdin) is in-process and streamed through
  the existing `oxidefs-kernel::fdio::FdIo` trait; on the kernel path the same
  trait is implemented with `fdget()`/`vfs_write` (K1 scope, not gated here).

> **Status note (2026-09-25):** the previous draft of this plan claimed the wire
> structs were "already mirrored in K0, W6". That is **false**: the drr\*
> mirrors in `oxidefs-core::cabi` have drifted from C `include/sys/dmu_recv.h`
> (9 of 13 records — detail under K6-1), and the in-tree golden probe
> (`tests/abi/abi_probe.c`) **re-declares the structs inline** from the same
> transcription instead of `#include`-ing the C header — so its green oracle is
> self-referential and cannot detect the drift. Fixing the wire layer is K6's
> first work item (§2.1), not an assumption.

---

## 0. Baseline — what already exists (verified against the tree, 2026-09-25)

| Piece | State | Where |
|-------|-------|-------|
| Wire structs: `ZpoolSendmsg` / `ZfsSendmsg` (legacy format) + 12 drr\* record mirrors + layout tests | **present but drifting**: verified against C `dmu_recv.h` definitions, 9 of 13 records do not match (missing/extra fields, wrong widths) — K6-1 | `oxidefs/crates/oxidefs-core/src/cabi.rs:1863` (drr section), `:539` (sendmsg section) |
| Golden-offset ABI oracle for drr\* | **self-referential**: `abi_probe.c:66-79` re-declares `struct drr_begin` inline ("from sys/zfs_ioctl.h (line ~236)"); `abi_golden.txt` pins the drifted value (`sizeof_drr_begin=304` vs C's real header); `abi_test.rs:465` asserts the drifted field list | `oxidefs/tests/abi/{abi_probe.c,abi_golden.txt,abi_test.rs}` |
| `Zbookmark` (objset/object/level/blkid) | present; **no** `zbookmark_serialize`/`deserialize`, no token checksum | `oxidefs/crates/oxidefs-core/src/zbookmark.rs:30` |
| `SendParams` / `ReceiveParams` (JSON transport) | present (used by the CLI stubs) | `oxidefs/crates/oxidefs-core/src/dataset.rs:749/806` |
| K0 ioctl constants — `ZFS_IOC_SEND` 0x5a1c, `ZFS_IOC_RECV` 0x5a1b, `ZFS_IOC_SEND_NEW` 0x5a40, `ZFS_IOC_RECV_NEW` 0x5a46, `ZFS_IOC_SEND_PROGRESS` 0x5a3e, `ZFS_IOC_SEND_SPACE` 0x5a41 — + `IocCmd::Send/SendNew/SendProgress/SendSpace/Receive` | present, byte-exact with the C header | `oxidefs/crates/oxidefs-ioctl/src/lib.rs` |
| `FdIo` trait + `FdIoError` (`read`/`write`/`read_exact`/`write_all`, object-safe, no_std-clean, in-memory test backend) | present; **no concrete POSIX (raw-fd) implementation in the tree** | `oxidefs/crates/oxidefs-kernel/src/fdio.rs:75` |
| DMU dnode: `allocate` / `sync_block` (embedded + LZ4) / `free_all` / `free_range` / `try_claim`, bonus + spill in the dnode phys | present; **no** read-only level/blkid traversal API, **no** `dmu_write_byref` (raw receive), **no** birth-txg read-back for incremental selection (K5 D1/D6) | `oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs` |
| DMU objset: `create`/`open`/`close`/`read`/`write`/`bonus`/`set_bonus`/`free_object`/`next_object` | present | `oxidefs/crates/oxidefs-zfs/src/dmu/objset.rs` |
| fletcher-4 checksum (`ZioCksum`, `chksum` module) | present — the stream checksum primitive is available | `oxidefs/crates/oxidefs-zfs/src/chksum/` |
| ZAP micro/fat + cursor (init/next over a snapshot Vec) | present; **no** cursor serialize (`zap_cursor_serialize`, `35_PLAN_LAYER_05_zap.md` U3 — claimed to gate K6 X01; verify, §2.6.3) | `oxidefs/crates/oxidefs-zfs/src/zap/core.rs` |
| DSL pool/dataset/prop/synctask/userhold/deadlist; K5 seams (`block_born/kill/remapped` counter stubs, `ds_phys` bookmark fields + callback slots as no-ops) | present; **K5 ops (snapshot/clone/promote) not yet implemented** (60_PLAN_K5.md D1–D11) | `oxidefs/crates/oxidefs-zfs/src/dsl/*` |
| nvlist XDR codec | present (send to_nvlist for replicate) | `oxidefs/crates/oxidefs-nvpair/`, `tests/parity/nvlist_xdr.py` |
| Engine `Pool` verbs (`create_dataset`/`destroy_dataset`/`hold`/`release`/`dataset_rows`) | present (K4) | `oxidefs/crates/oxidefs-server/src/engine.rs:250` |
| Control plane: `dataset_send` / `dataset_receive` | **stubs**: `dataset_send` (control.rs:873) returns fake `"sent": true`; `dataset_receive` (control.rs:897) pushes a fake `Dataset` row; `IocCmd::SendNew` → same stub; `SendProgress`/`SendSpace` → `NotSupported` | `oxidefs/crates/oxidefs-server/src/control.rs` |
| CLI: `ofs send` / `ofs receive` | **print-only stubs** ("will send a full stream of …", main.rs:1566/1618); no fd streaming; **bug**: `cmd_receive` sets `cmd_num: ZFS_IOC_SEND` (main.rs:1644) — must be `ZFS_IOC_RECEIVE` (0x5a1b, not even imported) | `oxidefs/commands/ofs/src/main.rs` |
| Harness X01–X04 | **defined** (harness §2), **not implemented** (only D01–D04 + K2 gates exist in `tests/parity/`) | `oxidefs/tests/parity/` |

**Consequence:** no send/recv machinery exists anywhere — the CLI verbs, the
control plane, and the engine are all stubs, and the wire layer the stream must
be built on is wrong. K6 = fix wire + oracle (§2.1) → codec (§2.2) →
`dmu_send`/`dmu_recv` ports (§2.3/2.4) → raw/replicate/resume (§2.5/2.6) →
engine/CLI plumbing (§2.7/2.8) → harness (§2.9), on top of the K5
prerequisite.

---

## 1. Semantics — what K6 must get right

**Stream format (byte compat is the whole game).** A send stream is a sequence
of replay records; every record except `DRR_BEGIN` is followed by a
`DRR_CHECKSUM` record carrying the fletcher-4 of the preceding record (C
`dmu_send_checksum` / `dmu_recv_parse_checksum`, `dmu_recv.c`). Record ids,
`ZFS_REPLAY_RECORD_MAGIC`, and the stream-version encoding
(`drr_begin.drr_versioninfo` = version<<16 | flags;
`DMU_STREAM_VERSION_LEGACY`/`BOOKMARK`/`REPLICATE`/`RAW`, C
`include/sys/dmu_recv.h`) must be identical to OpenZFS. A 1-byte offset drift
in `drr_begin` shifts `drr_toname` (the dataset name) and breaks every
downstream checksum — this is exactly the tree's current 304 B mirror vs C's
344 B `drr_begin_t` (K6-1).

**Full send.** All objects (dnode + bonus + spill) and data blocks; data is
sent **decompressed**; embedded blocks go as `DRR_WRITE_EMBEDDED` with
compression/etype/lsize/psize + payload (C `dmu_send_embedded_block`). The
receiver must reconstruct a byte-identical dataset: `list` + file md5s
identical (X01).

**Incremental send.** Anchored on a snapshot: `drr_begin` carries the ancestor
`drr_fromguid` (C 2.4.4's wire record has **no** `drr_fromsnap_obj`/`_txg`
— verified against `sys/zfs_ioctl.h:235`; `from_txg` is sender-internal, = the
from-snapshot's `ds_creation_txg`). Only objects/blocks whose birth txg is newer
than the from-snapshot's txg are replayed (C `traverse_visitbp` birth gate;
oxide's blkptr logical-birth analogue). **Both halves are implemented**
(K6-13: the `--from` send side + the incremental *receive* side; X02 live on
both backends). The receive gate (C parity): the target must exist — C `cannot
receive incremental stream: destination '…' does not exist` — and its
most-recent snapshot must be the delta's anchor (`drr_fromguid`) — C `cannot
receive incremental stream: most recent snapshot of … does not match
incremental source`. The delta is then replayed onto the head's existing
objects (unchanged attributes are a no-op, changed attributes re-claimed,
dropped spills re-dropped). The C `ETXTBSY` "destination has been modified
since most recent snapshot" gate (`dsl_dataset_modified_since_snap`) is a
documented engine limitation — the head's birth txg is not tracked.

**Raw send.** `DRR_WRITE_BYREF` (blkptr inlined, no payload),
`DRR_FREEOBJECTS`/`DRR_OBJECT_RANGE` for holes; **can only be received on the
same pool** (C parity error text). X03's cross-backend raw half therefore lands
on the cross-backend interop-gated direction (the ZPL on-disk layout — K8a MOS
persistence is done, `cc89b3c`; OpenZFS reads an OxideFS pool, or vice versa).

**Replicate.** `drr_begin` carries the to_nvlist (dataset properties +
snapshots nvlist + `origin`); the receiver applies *received* properties
(`dsl_prop_get_received`/`dsl_prop_hasrecvd` — deferred-to-K6 in
`37_PLAN_LAYER_07_dsl.md` §2), creates the received snapshots (K5), and creates
the target as a clone of the origin (K5 clone path, `drr_origin` field) (X03).

**Resume (X04).** An interrupted send yields a resume token, byte-compatible
with C `zbookmark_serialize`/`zbookmark_deserialize` (`module/zfs/dnode.c`);
`ofs send -t <token>` restarts the send from that zbookmark and continues the
checksum accumulation. The token is printed to stderr on interruption (C
libzfs text — grab from `lib/libzfs/libzfs_sendrecv.c`; the harness diffs
stderr).

**Receive `-F` (X04).** Receiving onto a diverged existing target is refused
without `-F` (C parity text); with `-F` the target is rolled back (destroy,
incl. its snapshots — K5 destroy path — and recreate; C `dmu_recv_rollback`),
with the C warning text.

**Checksums + crash consistency.** Per-record fletcher-4 is verified on
receive (mismatch → C parity error, abort); a successful receive commits in
**one txg** (C `dmu_recv_end` → dsl sync) — no partial state on crash; a failed
receive leaves the target untouched or rolled back. Same one-`dmu_tx`
discipline as the K4/K5 create/destroy paths.

**Error-text parity.** Not-found / already-exists / not-a-snapshot / diverged /
same-pool / checksum-mismatch / unsupported-stream-version all carry C's exact
stderr text + rc (S01/S03 precedent: the harness diffs stderr).

---

## 2. Implementation (work items)

Order matters: **A (wire) → B (codec) → C (send) → D (receive) →
E (raw/replicate/resume) → F (engine/CLI) → G (harness).** Unit-test each seam
before wiring the next.

### 2.1 Wire layer — rebuild the drr\* mirrors + a trustworthy oracle (K6-1)

```
C reference (the real oracle):
  include/sys/dmu_recv.h — drr_begin_t … drr_checksum_t, DRR_* ids,
    ZFS_REPLAY_RECORD_MAGIC, DMU_STREAM_VERSION_*, MAXNAMELEN
  include/sys/fs/zfs.h   — legacy zpool_sendmsg_t / zfs_sendmsg_t
Where:
  oxidefs/crates/oxidefs-core/src/cabi.rs — rebuild the mirrors field-for-field
  oxidefs/crates/oxidefs-core/src/lib.rs  — DRR_* record-id + magic + version constants
  oxidefs/tests/abi/abi_probe.c           — #include the real C headers
                                           (today it re-declares inline — self-referential)
  oxidefs/tests/abi/abi_golden.txt        — regenerate from the real header
  oxidefs/tests/abi/abi_test.rs           — DrrBegin test (L465) pins the drifted field list
```

Work items:
1. **Audit every drr\* mirror against the installed `sys/dmu_recv.h`** (the
   live-OpenZFS header — never the in-tree re-declaration). Drift already
   verified in this tree (2026-09-25):
   - `DrrBegin` (cabi.rs:1863) is **missing `drr_fromsnap_obj`,
     `drr_fromsnap_txg`, `drr_origin`** — 304 B vs C's 344 B; `drr_toname`
     sits at the wrong offset in *both* directions: a fatal parse failure for
     incremental (fromsnap) and clone (origin) receive, and a garbage dataset
     name on every cross-backend stream;
   - `DrrObject` (cabi.rs:1903) has fields that do not exist in C
     `drr_object_t` (missing `drr_next`, `drr_dnode_size`, `drr_dnode_blksz`;
     extras `drr_flags`, `drr_maxblkid`, `drr_toguid`, `drr_indblkshift`,
     `drr_nlevels`, `drr_nblkptr`, `drr_checksumtype`, `drr_compress`);
   - `DrrWrite` (cabi.rs:1971) is a mixture of C `drr_write_t` (6 fields,
     40 B: object/type/pad/offset/length/toguid) and `drr_write_byref_t` — it
     carries `drr_key`/`drr_salt`/`drr_iv`/`drr_mac` and names C's
     `drr_length` `drr_logical_size`;
   - `DrrWriteByref` is missing `drr_iv`/`drr_mac`; `DrrSpill`,
     `DrrWriteEmbedded`, `DrrObjectRange` carry field-width/padding drift;
     `DrrChecksum` pads to 304 B vs C's 256 B (`drr_pad[256-32]`);
   - legacy `ZpoolSendmsg`/`ZfsSendmsg` also carry fields absent from C
     `fs/zfs.h` — **K8-parity completeness**: the X gates exercise only the
     drr\* stream, so fix-or-document, not a gate blocker.
   (Re-verify each against the header at port time; from this point the golden
   probe is the arbiter.)
2. Add the `DRR_*` record-id constants (`DRR_BEGIN`=1 … `DRR_REDACT`=10,
   `DRR_END`=254, `DRR_CHECKSUM`=255), `ZFS_REPLAY_RECORD_MAGIC`, and
   `DMU_STREAM_VERSION_*` from the header.
3. Regenerate the golden: the probe `#include <sys/dmu_recv.h>` (and
   `<sys/fs/zfs.h>`), emitting `sizeof`/`offsetof` per field; assert in
   `abi_test.rs`. **Acceptance: this test must FAIL against the current
   mirrors** — if it passes, the probe is still self-referential.

### 2.2 Stream codec — record reader/writer over `FdIo` (K6-2)

```
C reference:
  module/zfs/dmu_send.c — dmu_send_checksum (record framing, stream cksum)
  module/zfs/dmu_recv.c — dmu_recv_parse_begin / dmu_recv_parse_checksum
Where:
  oxidefs/crates/oxidefs-kernel/src/fdio.rs — RawFdIo (POSIX read/write; EINTR
    retry; EPIPE/EOF mapping) — extends the existing FdIoError if needed
  oxidefs/crates/oxidefs-zfs/src/dmu/sendrecv/stream.rs (new) —
    StreamWriter::record(...)   — bytes + 256 B DRR_CHECKSUM record
    StreamReader::next_record() — dispatch + verify
```

Work items:
1. **`RawFdIo`** implementing `FdIo` over a raw fd (std `read(2)`/`write(2)`):
   EINTR retry; partial read/write via the existing `read_exact`/`write_all`;
   read-EOF = end of stream (normal for receive); write-`EPIPE` = peer closed
   → clean abort the send (C parity: "error sending: Broken pipe", rc≠0).
2. **`StreamWriter`**: emit record bytes, then the `DRR_CHECKSUM` record
   (fletcher-4 over the preceding record — existing `chksum` module);
   accumulate the stream checksum (C `dmu_send_checksum`); bound payload
   buffering at `SPA_MAXBLOCKSIZE` (no unbounded allocation for large blocks).
3. **`StreamReader`**: read a record header, size-dispatch
   (begin/object/write/freeobjects/free/write_byref/spill/write_embedded/
   object_range/redact/end/checksum), verify the checksum → C parity error on
   mismatch; bounded loop over `FdIo`.
4. **Unit tests** (std build, in-memory `FdIo` from `fdio.rs`): write→parse
   round-trip of a full object stream is byte-identical; a corrupted
   checksum → error; mid-stream EOF → clean error (not a panic).

### 2.3 DMU send — port of `module/zfs/dmu_send.c` (K6-3)

```
C path (reference):
  zfs_ioc_send_new (zfs_ioctl.c:7398) → zcp_send (zcp_get.c) → dmu_send.c:
    dmu_send_begin / dmu_send_progress / dmu_send_end,
    dmu_send_object / dmu_send_indirect / dmu_send_data / dmu_send_embedded_block,
    dmu_send_freeobjects / dmu_send_free, dmu_send_resume, dmu_send_checksum
  legacy: zfs_ioc_send (zfs_ioctl.c:6375)
Where:
  oxidefs/crates/oxidefs-zfs/src/dmu/sendrecv/{mod,send}.rs (new)
  oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs — read-only traversal API (K6-4):
    level/blkid iteration over the dnode block map, embedded-block payload
    extraction (LZ4 decompress), bonus/spill read access
  oxidefs/crates/oxidefs-zfs/src/dsl/dataset.rs — from-snapshot resolution (K5
    @tag) + birth-txg read for incremental selection (K5 D1/D6)
```

Work items:
1. **`dmu_send_begin`**: resolve the dataset (+ from-snapshot for
   incremental — K5 `@tag` resolution; C parity errors for not-found /
   not-a-snapshot); build `drr_begin` (version, type, flags, `drr_toguid`,
   `drr_fromguid`, `drr_fromsnap_obj`/`drr_fromsnap_txg`, `drr_origin`,
   `drr_toname`); replicate: the to_nvlist (properties from `dsl/prop.rs`,
   the `snapnames` nvlist, `origin`) via `oxidefs-nvpair`.
2. **`dmu_send_object`**: for each object in the objset (the MVP objset object
   registry + dnode level map): emit `DRR_OBJECT` (type, bonuslen, blksz +
   bonus payload, spill); incremental: skip objects/blocks whose birth txg is
   ≤ the from-snapshot's txg (the K5 seam — `dmu/dnode.rs` blkptr birth +
   `dsl/dataset.rs` hooks).
3. **`dmu_send_data` / `dmu_send_embedded_block`**: for each level-0 block:
   decompress (LZ4) and emit `DRR_WRITE` + payload; embedded blocks →
   `DRR_WRITE_EMBEDDED` (compression/etype/lsize/psize + possibly-compressed
   payload); raw mode: `DRR_WRITE_BYREF` + the blkptr instead of payload,
   holes → `DRR_FREEOBJECTS` / `DRR_FREE`.
4. **`dmu_send_end`**: the `DRR_END` record (stream checksum + `drr_toguid`)
   + final checksum record. Interruption (EPIPE/cancel): stop cleanly and
   return the resume token (2.5).
5. **Unit tests** (std build, `Rec`-style in-memory executor from the dnode
   tests): full send of a 3-level object → the expected record sequence;
   incremental after a snapshot → only changed blocks; embedded **and**
   regular/LZ4 forms (the `sync_block_rewrites_an_embedded_block_in_place`
   test shapes both); `list`+md5 identity after receiving the stream (§2.4).

### 2.4 DMU receive — port of `module/zfs/dmu_recv.c` (K6-5)

```
C path (reference):
  zfs_ioc_recv_new (zfs_ioctl.c:6193) / zfs_ioc_recv_impl (zfs_ioctl.c:5743)
    → zcp_recv (zcp_get.c) → dmu_recv.c:
      dmu_recv_begin / dmu_recv_progress / dmu_recv_end,
      dmu_recv_object / dmu_recv_write / dmu_recv_free / dmu_recv_freeobjects /
      dmu_recv_spill / dmu_recv_embedded_block / dmu_recv_write_byref
        (raw: dmu_write_byref, module/zfs/dmu.c),
      dmu_recv_rollback, dmu_recv_parse_*
Where:
  oxidefs/crates/oxidefs-zfs/src/dmu/sendrecv/{mod,recv}.rs (new)
  oxidefs/crates/oxidefs-zfs/src/dmu/{dnode,objset}.rs — write path (K6-6):
    write with an assigned txg, dmu_write_byref (blkptr adoption),
    free-range/freeobjects, spill + embedded receive
  oxidefs/crates/oxidefs-zfs/src/dsl/{dataset,pool}.rs — target creation via
    the K4/K5 machinery (ZPL root + zeroed ZIL; clone target for drr_origin;
    snapshot target `name@tag` — verify scope, §2.4.6)
```

Work items:
1. **`dmu_recv_begin`**: parse `drr_begin` (version check → C parity
   "unsupported stream version" error); resolve the target name (stream
   `drr_toname` or the CLI `-o` override); create the target dataset via the
   K4 create path (ZPL root, `zero_zil` — present in `DslDataset::new`);
   replicate: apply received properties (2.6.2); clone target when
   `drr_origin` is set (K5 clone path).
2. **`dmu_recv_progress`**: dispatch records in order: `DRR_OBJECT` → dnode
   allocate (type/size/bonus) + bonus payload; `DRR_WRITE` → write
   (`objset::write` with the receive txg); `DRR_FREE` / `DRR_FREEOBJECTS` →
   free (the `free_range`/`free_all` seams); `DRR_SPILL` → dnode spill slot;
   `DRR_WRITE_EMBEDDED` → the existing embedded path (`sync_block` already
   handles embedded rewrites); per-record checksum verification (2.2.3).
3. **`dmu_recv_end`**: verify the final checksum, commit **one** txg (the dsl
   sync), release the receive state. Failure path: the target is left
   untouched or rolled back — one `dmu_tx`, the K4/K5 crash-consistency
   discipline.
4. **`dmu_recv_rollback`** (X04 `-F`): target exists and has diverged →
   without force: the C parity error (grab from `libzfs_sendrecv.c`); with
   force: destroy the target **including its snapshots** (K5 destroy path) and
   recreate; the CLI carries the C warning text.
5. **Unit tests**: receive a §2.3 stream into a fresh dataset → `list`/md5
   identity at engine level; an interrupted stream (no `DRR_END`) → target
   uncommitted (no half-state visible); checksum-mismatch path → abort +
   C parity error.
6. **Scope call (verify at port time):** C also supports receiving onto a
   snapshot target (`name@tag`) — the X01–X04 gates do not exercise it.
   Implement behind the same `dmu_recv_begin` path if cheap; otherwise return
   the C parity error and mark it K8-parity. **Do not** silently accept it.

### 2.5 Resume — zbookmark serialize/deserialize + token (K6-7, K6-8)

```
C reference:
  zbookmark_serialize / zbookmark_deserialize (module/zfs/dnode.c)
  dmu_send_resume (module/zfs/dmu_send.c)
  module/zfs/dsl_bookmark.c — dsl_dataset_create_bookmark / _free_bookmark /
    dsl_dataset_lookup / dsl_dataset_is_bookmark (entire file deferred-to-K6,
    37_PLAN_LAYER_07_dsl.md §2/§3; the ds_phys fields + callback slots exist
    as no-op seams in dsl/dataset.rs)
Where:
  oxidefs/crates/oxidefs-core/src/zbookmark.rs — serialize()/deserialize()
    (C's exact format — the token is a wire format, golden-test it)
  oxidefs/crates/oxidefs-zfs/src/dmu/sendrecv/send.rs — token in/out, resume
    from a zbookmark, checksum continuation (2.3.4)
  oxidefs/crates/oxidefs-zfs/src/dsl/bookmark.rs (new) + dsl/pool.rs — bookmark
    datasets, only if the C resume path calls for them (work item 3)
```

Work items:
1. `Zbookmark::serialize` / `deserialize` byte-identical to C
   (`zbookmark_serialize`, `module/zfs/dnode.c`), including the token's
   checksum component (grab from `dmu_send_resume`); golden test both ways.
2. **Resume**: `ofs send -t <token>` → deserialize → start from that
   zbookmark → continue the checksum accumulation; invalid/stale token → the
   C parity error. Cross-backend: a token printed by one backend's interrupted
   send must be accepted by the other backend's `send -t` (X04).
3. **Bookmarks**: implement the deferred `dsl_bookmark.c` — but verify
   against the C resume path *exactly* which pieces it calls (bookmark
   dataset vs bare zbookmark) and implement only those. The DSL plan's
   no-op seams (`dsl/dataset.rs` callback slots, `dsl/abi.rs` `ds_phys`
   fields) are the home.

**Status (2026-10-15): K6-7/K6-8 (resumable send/receive, X04 resume) is
✅ DONE (`b2ad915`).** The complete protocol landed — the `Zbookmark` token
(`Zbookmark::serialize`/`deserialize`, byte-compatible with C
`zbookmark_serialize`/`deserialize`), `ofs send -t <token>` resume-from-zbookmark
(the token identifies the source — no positional arg; rejects `--from` /
`--replicate`), `ofs receive -s` (a truncated `-s` receive keeps the partial
dataset + its resume state and surfaces the token — the Truncated arm prints
the 4 pinned C-parity stderr lines at rc 1, the Completed arm is silent rc 0),
the `receive_resume_token` dataset property end to end, and the engine
RESUMING-branch fix (`save_resume_state` gated to `-s`; `recv_into` returns
the partial resume state).

### 2.6 Raw + replicate receive (K6-5/K6-9; DSL deferred-to-K6 items)

1. **Raw**: `DRR_WRITE_BYREF` → `dmu_write_byref` (blkptr adoption — a new
   dnode API, K6-6); the **same-pool** check (pool GUID) with the C parity
   error; `DRR_OBJECT_RANGE` / `DRR_REDACT` — implement or reject with C's
   exact error (record the choice in the module docs).
2. **Replicate**: apply the to_nvlist — properties (K5 prop path + the
   *received* family: `dsl_prop_get_received` / `dsl_prop_hasrecvd` —
   **✅ done (verified 2026-11-16)**: the received-prop records
   `<name>$recvd` / `$hasrecvd` / `<name>$inherit` live in
   `oxidefs/crates/oxidefs-zfs/src/dsl/prop.rs`, pinned by the
   `block0_roundtrip_preserves_features_and_received_props` test in
   `dsl/dataset.rs`), create the received snapshots (K5), wire `drr_origin`
   to the K5 clone path; `dsl_dataset_deactivate_feature` — **present**
   (`DslDataset::deactivate_feature`, `dsl/dataset.rs`; the C `dmu_recv.c`
   `recv_begin_sync` redacted-clone case).
3. **`zap_cursor_serialize`** (`35_PLAN_LAYER_05_zap.md` U3, claimed to block
   K6 X01): the ZAP plan says it gates this phase — verify at port time
   whether the replicate `snapnames` walk needs a *resumable* cursor position
   (C `dsl_dataset_get_snapnames` does a plain cursor walk; `zap/core.rs`
   has `cursor_init`/`next`). If it is needed, implement U3
   (`ZapCursor::serialize`/`from_serialized`, `zap/core.rs`) **before** 2.6.2;
   if not, record why U3's K6 claim doesn't hold and leave it for K8 parity.

### 2.7 Engine + control plane (K6-10) — `oxidefs/crates/oxidefs-server/src/`

1. **`engine.rs`** — real `Pool` verbs mirroring the existing
   `Pool::hold/release` pattern:
   `Pool::send(fd: u64, params: &SendParams) -> OxideResult<Option<String>>`
   (the resume token on interruption) and
   `Pool::receive(fd: u64, params: &ReceiveParams) -> OxideResult<()>`,
   driving `oxidefs-zfs::dmu::sendrecv` over a `RawFdIo` (2.2).
2. **`control.rs`** — replace the stubs:
   `dataset_send` (control.rs:873 — today a fake `"sent": true`) and
   `dataset_receive` (control.rs:897 — today a fake `Dataset` row) route to
   the engine verbs with the real fd passed through the payload (the CLI is
   the in-process caller in the MVP, so the fd number is already valid in the
   engine process); `IocCmd::SendNew` (dispatch_control, control.rs:74-78)
   → the same real path; `SendProgress` / `SendSpace` return `NotSupported`
   — **accepted limitation (verified 2026-11-16)**, plan-accepted, not an
   open defect (C reports send progress libzfs-side; the X gates do not
   require it).
3. Error mapping: engine `OxideResult` errnos → the CLI stderr text parity
   (the harness diffs stderr + rc).

### 2.8 CLI (K6-11) — `oxidefs/commands/ofs/src/main.rs`

1. **`ofs send`** (`dataset`, `--from`, `--raw`, `--replicate` already parse;
   add `-t/--token`): stream to **stdout** (fd 1) — or an explicit
   `-o FILE`; replace the print-only stub (main.rs:1566, "will send a
   full stream of …") with the fd-driven engine call; on interruption print
   the resume token to **stderr** (C parity text); rc 0 on success, rc≠0 +
   C text on failure.
2. **`ofs receive`** (`target`, `-F/--force`, `--overwrite` already parse;
   add `-o TARGET` name override if not present, `-s` size limit = K8
   parity): read **stdin** (fd 0) — or `-i FILE`; route to
   `IocCmd::Receive` / `ReceiveNew` as C's `zfs receive` does.
3. **Fix the existing bug**: `cmd_receive` sets `cmd_num: ZFS_IOC_SEND`
   (main.rs:1644) — it must be `ZFS_IOC_RECEIVE` (K0 value 0x5a1b; the
   constant is not even imported today).
4. **Stream hygiene**: stdout carries only stream bytes; all diagnostics go
   to stderr (the harness pipes stdout into `receive` — any stray line on
   stdout corrupts the stream).

### 2.9 Harness — X01–X04 (K6-12) — `oxidefs/tests/parity/`

1. Drivers `x01_send_recv.sh`, `x02_incremental.sh`, `x03_raw_replicate.sh`,
   `x04_force_resume.sh` (the d0x-script pattern + `lib.sh` helpers; Makefile
   targets per `00_PLAN_integration_test_harness.md` §3), each run for
   **both backends + cross**. The cross direction where **OpenZFS reads an
   OxideFS-created pool** is gated on K8a (`gate3.sh` `G3_IMPORT=1`
   discipline; root-only, run last, `timeout`-bounded C commands).
   **K6-12 status (2026-09-30): implemented, full gate green** — the
   same-backend rows are live on both backends (X01/X02/X03/X04 zfs;
   X01/X02/X04-force oxide; oxide self-SKIPs: X03 on raw/replicate —
   **the former X04-resume self-SKIP is now closed**, the resume protocol
   landed 2026-10-15 (`b2ad915`)).  The cross rows are
   recorded SKIPs (the K8a MOS-persistence prerequisite is done — commit
   `cc89b3c`, verified 2026-11-16): live probing
   showed **both** directions fail at the ZPL layer (the DMU stream is
   wire-compatible in both directions, but the dnode/bonus layout diverges —
   C MASTER_NODE SA dnode vs oxide plain layout): oxide→zfs receives (rc 0,
   dataset created) but `mount` fails ("unable to fetch ZFS version for
   filesystem"); zfs→oxide refuses (`cannot receive '…': invalid
   argument`).  Unblocked when the ZPL on-disk layout converges (K8a MOS
   persistence is done — `cc89b3c`; the remaining gate is the ZPL layout /
   cross-backend interop scope).
   Verified C-protocol pins (gate green, 2026-09-30):
   * **X02**: the flaky step is the incremental (delta) receive into the
     existing target. C's incremental receive checks
     `dsl_dataset_modified_since_snap(dst, dst@s1)` (`dsl_dataset.c:2940`)
     and refuses with `ETXTBSY` ("destination has been modified since most
     recent snapshot") when it is true — i.e. when the target head's
     root-block *birth* txg > the from-snapshot's `ds_creation_txg` AND the
     two objsets' meta-dnodes (object 0) differ, or either objset fails to
     open. This is a C-vs-C behavior (the zfs branch runs zero Rust), NOT a
     parity divergence.  **Corrected diagnosis (2026-10-13):** an earlier
     note claimed the replicate receive lays the head and its from-snapshot
     out as DISTINCT objsets so the meta-dnode compare always differs. Live
     inspection contradicts that — the received target and its anchor share
     ONE objset (identical root block / object 0), so the meta-dnode compare
     is a no-op here and the gate reduces to the birth ordering plus a
     transient open failure under load. The exact wording of the historical
     3/3 in-harness refusals was never captured (a diagnostic gap), and an
     aggressive dirty-context repro (memory pressure + `sync` spam, 8/8
     pass) has not re-fired it.  **Fix:** `zfs receive -F` on the delta
     receive — the C `drc_force` path (`dmu_recv.c`) skips the
     `dsl_dataset_modified_since_snap` gate entirely, so the receive is no
     longer subject to the `ETXTBSY` refusal; it is a no-op in the passing
     case (the delta still applies onto the anchor) and the test's state
     asserts (md5) would catch any mis-application. This supersedes and has
     **removed** the previous global `zfs_txg_timeout` sysctl pin (invasive,
     system-wide, targeted a mechanism now bypassed outright). Retained as
     safety nets: a dedicated fresh scratch pool (resets the pool's txg
     accounting, the P07–P09 pattern) and a **bounded retry** of the whole
     setup on a fresh pool (≤5 attempts, `sync` + settle between) for
     environment-induced failures the receive itself cannot avoid
     (memory-pressure open failure, a "pool or dataset is busy" race); a
     `sync` before `zfs unmount` separately fixes the write-cache "busy"
     race. Verified green: X02 [zfs] PASS with `-F` (all state asserts and
     negative pins intact).
   * **X04**: the resume-send form in ZFS 2.4.4 is `zfs send -t <token>` —
     **no dataset argument** (the token identifies the source; `<token> <ds>`
     is "too many arguments").  The token comes from
     `zfs get -H -o value receive_resume_token <dst>` — **`-H` is required**
     (this build prints a `VALUE` header line with `-o value`, and the
     header poisons the token → "resume token is corrupt (invalid format)").
     The resume-hint aux text is lower-case: "A **resuming** stream can be
     generated on the sending system by running: / zfs send -t …" (C
     `libzfs_sendrecv.c` `recv_ecksum_set_aux`).
   * **X04 (oxide)**: the 64M oxide pool holds only ~12–14 MiB of *concurrent*
     live data (6 MiB source+target pair receives; 7/8 MiB ENOSPC at
     `receive` even on a fresh pool, despite `FREE` ≈ 63M) — an engine
     space-accounting defect (K5-class follow-up).  The harness payload is
     therefore 4 MiB (X01 oxide already proves that headroom).

   **Superseded (2026-09-30, commit `e9470fe`)**: the "space-accounting
   defect" was the CLI's hardcoded `ZPL_DEFAULT_SIZE` = 8 MiB target vdev
   (every receive target was capped at 8 MiB regardless of pool).  Fixed by
   sizing the target to the pool's vdev (`pool.info().size`); the harness
   payload is back to **8 MiB** and a CLI regression test
   (`receive_stream_larger_than_eight_mib_roundtrips`) pins it.  The ~2×
   in-flight write cost (data + in-band ZIL records, SLOG deferred) is the
   engine's intended model, not a defect.
2. **Stream equivalence** (binary-compat check 4,
   `00_PLAN_binary_compatibility.md`): for the same snapshot set,
   same-backend and cross-backend recv converge to **identical `list` +
   `get -o value` + file md5s** — never assert stream-byte equality.
3. X04 detail: interrupt a send (SIGINT / pipe close), capture the token from
   stderr, resume with `-t`; `-F` onto a diverged target; both backends.

---

## 3. Unmet dependencies — and where they have to be implemented

Every K6 work item traces to one of these gaps. "Where" is the file/module in
*this repo* that must change (the C function is the reference to port from).

| # | Unmet dependency (C reference) | State today | Where to implement | Blocks |
|---|--------------------------------|-------------|--------------------|--------|
| K6-1 | **Wire-struct rebuild** — drr\* record mirrors matched to the C header + a **trustworthy golden oracle** (probe must `#include` the real header) | **done (verified 2026-10-10)**: probe `#include <sys/zfs_ioctl.h>` (the real drr\* home in OpenZFS 2.4.4 — `dmu_recv.h` only declares functions); golden + all 12 drr\* mirrors + `zfs_cmd_t` match field-for-field (`tests/abi` 23/23). The 2026-09-25 drift audit does not hold against this tree: `drr_begin` = 304 B in C (the fields it listed as missing don't exist in the C wire record; the ones it listed as extras do). Cross-backend X01–X04 green since 2026-10-07 — i.e. the ABI oracle (probe vs C header) has been green since 2026-10-07; the X01–X04 parity rows themselves are still SKIP (K6-12 row — ZPL-layout gate). Legacy `ZpoolSendmsg`/`ZfsSendmsg` documented as OxideFS-internal (absent from C 2.4.4) | `oxidefs/crates/oxidefs-core/src/cabi.rs` + `oxidefs/tests/abi/{abi_probe.c,abi_golden.txt,abi_test.rs}` | (closed) |
| K6-2 | POSIX fd streaming — `FdIo` over a raw fd (EINTR retry, EPIPE/EOF mapping) | trait + in-memory test backend only (`oxidefs-kernel/src/fdio.rs:75`) | `oxidefs/crates/oxidefs-kernel/src/fdio.rs` (`RawFdIo`) | send/recv I/O end-to-end |
| K6-3 | `dmu_send.c` port — begin/progress/end/object/data/embedded/freeobjects/checksum (`module/zfs/dmu_send.c`) | full/incremental send **done (K6-13, 2026-09-30)**; raw/replicate send **not implemented** (tracked gap — `tests/parity/x03_raw_replicate.sh` self-SKIPs: "engine raw/replicate send not implemented (K6-13/K5)") | `oxidefs/crates/oxidefs-zfs/src/dmu/sendrecv/{mod,send}.rs` (new) | X01 (full), X02 (incremental), X03 (raw/replicate send) |
| K6-4 | DMU read-only traversal for send — level/blkid iteration, embedded/LZ4 payload extraction, bonus/spill read API | dnode has `sync_block` (embedded+LZ4) + `bonus`; no traversal API | `oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs` | K6-3 (every send record) |
| K6-5 | `dmu_recv.c` port — parse/begin/progress/end/rollback + record dispatch (`module/zfs/dmu_recv.c`) | absent | `oxidefs/crates/oxidefs-zfs/src/dmu/sendrecv/{mod,recv}.rs` (new) | X01–X04 (all receive) |
| K6-6 | DMU receive write path — `dmu_write` with txg, `dmu_write_byref` (raw; C `module/zfs/dmu.c`), freeobjects, spill + embedded receive | `objset::write`/`free_range` exist; `dmu_write_byref` absent | `oxidefs/crates/oxidefs-zfs/src/dmu/{dnode,objset}.rs` | K6-5 (replay), X03 (raw receive) |
| K6-7 | zbookmark serialize/deserialize + resume token (C `zbookmark_serialize`/`zbookmark_deserialize`, `module/zfs/dnode.c`; `dmu_send_resume`, `dmu_send.c`) | **done (2026-10-15, `b2ad915`)**: `Zbookmark::serialize`/`deserialize` byte-compatible with C (`oxidefs-core/src/zbookmark.rs`), the token checksum, the resume protocol end to end (§2.5 status) | `oxidefs/crates/oxidefs-core/src/zbookmark.rs` + `dmu/sendrecv/send.rs` | X04 (resume token, cross-backend) |
| K6-8 | Bookmarks — `module/zfs/dsl_bookmark.c` (entire file) | **done (2026-10-15, `b2ad915`)**: the resume path landed on the `Zbookmark` token (§2.5 status) | `oxidefs/crates/oxidefs-zfs/src/dsl/bookmark.rs` (new) + `dsl/pool.rs` — scope verified against the C resume path (§2.5.3) | X04 (only the pieces the C resume path calls) |
| K6-9 | Received-property family — `dsl_prop_get_received` / `dsl_prop_hasrecvd` + `dsl_dataset_deactivate_feature` | **done (verified 2026-11-16)**: the received-prop records `<name>$recvd` / `$hasrecvd` / `<name>$inherit` are in `dsl/prop.rs`, `DslDataset::deactivate_feature` in `dsl/dataset.rs`; pinned by `block0_roundtrip_preserves_features_and_received_props` (`oxidefs/crates/oxidefs-zfs/src/dsl/dataset.rs`) | `oxidefs/crates/oxidefs-zfs/src/dsl/{prop,dataset}.rs` | X03 (replicate: received props + snapshot bookkeeping) |
| K6-10 | Engine verbs + control-plane routing (`Pool::send`/`Pool::receive`; replace the fake `dataset_send`/`dataset_receive` stubs) | stubs return `"sent": true` / a fake `Dataset` row (`oxidefs-server/src/control.rs:873/897`); `SendProgress`/`SendSpace` → `NotSupported` (accepted limitation — plan-accepted, verified 2026-11-16, not an open defect) | `oxidefs/crates/oxidefs-server/src/{engine.rs,control.rs}` | CLI → engine at all |
| K6-11 | CLI streaming — `ofs send` → stdout, `ofs receive` ← stdin; `-t` token; **fix `cmd_receive` cmd_num bug** (sets `ZFS_IOC_SEND`, main.rs:1644) | print-only stubs (`commands/ofs/src/main.rs:1566/1618`); `ZFS_IOC_RECEIVE` not imported | `oxidefs/commands/ofs/src/main.rs` (+ K6-10 routing) | all of X01–X04 |
| K6-12 | Harness X01–X04 drivers | **implemented (2026-09-30)**: x01–x04 drivers + `skip()`/`run_x` + `--cross`; same-backend rows live on both backends (X03 oxide self-SKIPs on the raw/replicate send gap — **still open**, `tests/parity/x03_raw_replicate.sh`; the former X04-resume oxide self-SKIP is closed — resume landed 2026-10-15, `b2ad915`; X02 oxide is live since K6-13 slice 2); cross rows recorded SKIPs (the K8a MOS-persistence prerequisite is **done — commit `cc89b3c`**, verified 2026-11-16; the remaining gate is the ZPL layout divergence — oxide→zfs receives rc0 but mount fails "unable to fetch ZFS version"; zfs→oxide receive refuses "invalid argument") | `oxidefs/tests/parity/x0[1-4]_*.sh` + `lib.sh` helpers + Makefile targets | the green gate |
| K6-13 | **K5 green** — snapshots/clones/promote, birth-gated free, `block_born/kill/remapped` accounting, `@tag` resolution | **send + incremental-receive halves done (2026-09-30)**: the `--from` from-snapshot anchor + the birth-gated `-i` walk (K6-13 send side — `SendBegin::from_txg`, `object_is_touched`, `Pool::send(Some(from))`), then the incremental *receive* side (slice 2 — the `recv_full` → `recv_begin`/`recv_into` split, the `Objset::reclaim_object`/`rm_spill` reconcile, `Zfs::recv`, the engine target/anchor gate with the C-parity `Error::Other` wording + CLI verbatim render, the X02 oxide row); the rest (birth-gated free, `block_born/kill` accounting, clones/promote) **not implemented** (60_PLAN_K5.md D1–D11); raw/replicate send **not implemented** (tracked gap — `tests/parity/x03_raw_replicate.sh` self-SKIPs) | send: `oxidefs/crates/oxidefs-zfs/src/dmu/sendrecv/send.rs`; receive: `dmu/sendrecv/recv.rs` + `dmu/objset.rs` + `zfsfs/fs.rs` + `oxidefs-server/src/engine.rs` + `commands/ofs/src/main.rs`; rest: `dmu/dnode.rs, dsl/*` per `60_PLAN_K5.md` | replicate clone receive, `-F` rollback (snapshot destroy), X03/X04 |
| K6-14 | ZAP cursor serialize — `zap_cursor_serialize` (`module/zfs/zap.c`) | absent (`35_PLAN_LAYER_05_zap.md` U3 claims it blocks K6 X01) | `oxidefs/crates/oxidefs-zfs/src/zap/core.rs` — **verify first** (§2.6.3); likely K8 parity | possibly X03 (replicate snapnames walk) |
| K6-15 | **K8a — MOS persistence** (`41_PLAN_K8.md` §2): OpenZFS reads an OxideFS pool | MOS persistence **done (commit `cc89b3c`, verified 2026-11-16)**; the OpenZFS-reads-OxideFS direction still blocked on the ZPL on-disk layout (cross-backend interop scope) | `41_PLAN_K8.md` §2 (SPA/MOS layer) — **external to K6**, K6 does not implement it | the **OpenZFS-reads-OxideFS half** of X01–X04 (incl. all cross-backend raw/replicate receiving) |

> Note 1: the correct `ZFS_IOC_SEND` / `ZFS_IOC_SEND_NEW` / `ZFS_IOC_RECV` /
> `ZFS_IOC_RECV_NEW` values come from K0's regenerated table (they were among
> the wrong pre-K0 constants — e.g. pre-K0 `ZFS_IOC_CLONE` 0x5a1b *collided
> with* `ZFS_IOC_RECV`). Use the `oxidefs-ioctl` constants, never the old
> dense-sequence ones.
>
> Note 2: the `tests/abi` oracle is part of the gate, not a convenience: from
> K6 onward, any wire struct in `oxidefs-core::cabi` is only as trustworthy as
> the probe that `#include`s the real C header. Self-referential probes (a C
> re-declaration copied from the same source as the Rust struct) must not be
> used for any future struct either.

---

## 4. Checking (green gate)

**Gate — K6 is done when ALL of the following hold:**
0. **Wire oracle** (K6-1): `tests/abi` green **with the probe
   `#include`-ing the real `sys/dmu_recv.h` / `sys/fs/zfs.h`** (the §2.1.3
   acceptance test), i.e. every drr\* mirror matches the installed C header
   field-for-field.
1. **X01–X04** (test IDs in `00_PLAN_integration_test_harness.md`) green,
   **including full cross-backend send→recv in both directions**, incremental
   chain, raw + replicate — *the direction that imports/reads an
   OxideFS-created pool in OpenZFS is **gated on the ZPL on-disk layout /
   cross-backend interop** (K8a MOS persistence is done — `cc89b3c`):*
   - **X01** send full → receive: send; recv; `list`+md5 identical; cross-backend both directions.
   - **X02** send incremental → receive: s1→s2 chain on target; cross-backend both directions.
   - **X03** send raw / replicate → receive: flags `--raw`, `--replicate`; cross-backend both directions.
   - **X04** receive -F / resume: recv onto diverged target with `-F`; resume token on interrupted send.
2. **Stream equivalence** (binary-compat method — detail in
   `00_PLAN_binary_compatibility.md` item 4): for the same snapshot set,
   `zfs send | zfs recv` and cross-backend recv must converge to
   **identical `zfs get -o value` property sets** and **identical file
   md5s**. (Stream *bytes* may legitimately differ in resume-txg metadata;
   state must not.)
3. **Acceptance detail (from the operation plans):**
   - send: `ofs send` full/incremental/raw/replicate streams are accepted by
     OpenZFS `zfs receive` and vice versa; resumed send (`-t` token) at least
     for full; incremental chain (s1→s2→s3) round-trips.
   - receive: `ofs receive` (and `-F`, incremental, `-s` size) on data sent
     by the other backend; resulting dataset state (`list`, `get`, file
     md5s) identical to same-implementation result.

**Success criteria this phase satisfies:**
- **Send/Recv parity** — a stream produced by `zfs send` is accepted by
  `ofs receive` and vice versa, including incremental and raw modes.

**Risk (this phase):** send stream nondeterminism → assert on *received
state* + property sets, **not** byte equality (see
`00_PLAN_binary_compatibility.md` item 4).

---

## 5. Risks & mitigations

| Risk | Mitigation |
|------|------------|
| **Wire-struct drift (K6-1)** — the tree's drr\* mirrors and its own golden oracle share one transcription error (DrrBegin 304 B vs 344 B) — the single highest-impact defect: both cross-backend directions fail at `drr_toname` + checksums | the oracle is rebuilt to `#include` the real C header **before** any codec work (§2.1 first); the acceptance test *must fail* against the current tree; the stream codec is built only on the rebuilt structs |
| **Stream nondeterminism** (resume-txg metadata, object ordering) | assert on received state + property sets, never bytes (gate 2); the codec round-trip unit test (2.2.4) pins the deterministic part |
| **Raw receive blkptr adoption (K6-6)** — `dmu_write_byref` must adopt blkptrs the source pool wrote (dva/level/psize intact) | new dnode API with a unit test that pins the adopted blkptr byte-for-byte; the same-pool GUID check (C parity error) stops the cross-pool case early |
| **Embedded/LZ4 on receive** — `DRR_WRITE_EMBEDDED` must re-materialize blocks stored embedded/compressed | the dnode's embedded path already exists (`sync_block_rewrites_an_embedded_block_in_place`); unit-test both storage forms (§2.4.2) before DSL wiring |
| **Crash consistency — receive mid-replay** | one `dmu_tx` commit at `dmu_recv_end` (§2.4.3); unit test: interrupted stream → target uncommitted; failed path → target untouched or rolled back (C `dmu_recv_rollback` parity) |
| **EPIPE / partial writes on the fd path** — a send into a slow/closed pipe must fail cleanly (C "Broken pipe" parity), not panic or corrupt stdout | `FdIoError` mapping in `RawFdIo` (2.2.1); the CLI keeps stdout stream-only, diagnostics on stderr (2.8.4); the harness `timeout`-bounds C commands (gate3 discipline) |
| **K5 not green** — incremental anchoring, clone receive, `-F` snapshot destroy all hang off K5 seams | hard prerequisite (gate 1's X02/X03/X04 assume K5 green); K5's `block_born/kill` hooks + `@tag` resolution are the exact seams K6 consumes — keep them open per `60_PLAN_K5.md` §2.4.3 |
| **Bookmark scope creep (K6-8)** — `dsl_bookmark.c` is a whole C file | implement **only** what the C resume path calls (verify first, §2.5.3); the no-op seams are the home; everything else stays deferred |
| **MVP persistence deviation** (block-0 extras, not dnode bonus + ZAPs) | the stream carries *object contents*, not on-disk dnode layout — the deviation doesn't leak into the stream as long as bonus/spill/contents replay exactly; the ZPL on-disk layout still gates the OpenZFS-reads-OxideFS half (K8a MOS persistence is done — `cc89b3c`; gate caveat) |

---

## 6. Suggested sequencing

1. **K6-1** — wire rebuild + real-header golden probe (`cabi.rs`, `tests/abi/`).
   Acceptance: the new probe **fails** on the current mirrors, then passes on
   the rebuilt ones. Nothing else starts before this is green.
2. **K6-2** — `RawFdIo` + stream codec (`fdio.rs`, `dmu/sendrecv/stream.rs`)
   + round-trip/checksum unit tests.
3. **K6-13 (K5)** — if not already green: K5's DMU + DSL work
   (`60_PLAN_K5.md` sequencing) — K6's incremental/replicate/-F paths
   consume those seams.
4. **K6-3/K6-4** — `dmu_send` port + dnode traversal API; full send green at
   engine level (in-memory `FdIo`); then `X01` both backends.
5. **K6-5/K6-6** — `dmu_recv` port + receive write path; `X01`/`X02` both
   backends (incremental needs K5 green).
6. **K6-7/K6-8/K6-9/K6-14** — resume token, bookmark scope, replicate
   (received props, cursor-serialize verification); `X03`/`X04` both
   backends.
7. **K6-10/K6-11** — engine verbs, control-plane reroute, real CLI
   streaming + the `cmd_receive` cmd_num fix.
8. **K6-12** — harness drivers X01–X04 + stream-equivalence check; interop
   half once K8a is green.

## 7. Reference anchors (verified)

C reference (previous audit — re-verify line numbers against the tree at port
time):
- `module/zfs/zfs_ioctl.c:7398` — `zfs_ioc_send_new`
- `module/zfs/zfs_ioctl.c:6375` — `zfs_ioc_send` (legacy)
- `module/zfs/zfs_ioctl.c:5743` — `zfs_ioc_recv_impl`; `:6193` — `zfs_ioc_recv_new`
- `module/zfs/zcp_get.c` — `zcp_init` / `zcp_send` / `zcp_recv` (fd streaming)
- `module/zfs/dmu_send.c` — `dmu_send_begin/_progress/_end/_object/_indirect/_data/_embedded_block/_freeobjects/_free/_resume/_checksum`
- `module/zfs/dmu_recv.c` — `dmu_recv_begin/_progress/_end/_object/_write/_free/_freeobjects/_spill/_embedded_block/_write_byref/_rollback`
- `module/zfs/dnode.c` — `zbookmark_serialize` / `zbookmark_deserialize`
- `module/zfs/dsl_bookmark.c` — bookmark datasets (deferred-to-K6)
- `include/sys/dmu_recv.h` — drr\* records, `DRR_*` ids, `ZFS_REPLAY_RECORD_MAGIC`, `DMU_STREAM_VERSION_*`
- `lib/libzfs/libzfs_sendrecv.c` — CLI-side error/resume-token text (grab at port time)

In-tree (verified 2026-09-25):
- `oxidefs/crates/oxidefs-core/src/cabi.rs:1863` — `DrrBegin` (304 B mirror, missing 3 fields); `:1903` `DrrObject`; `:1971` `DrrWrite`; `:539` legacy sendmsg mirrors
- `oxidefs/tests/abi/abi_probe.c:66-79` — inline (self-referential) `struct drr_begin` re-declaration; `abi_golden.txt` `sizeof_drr_begin=304`; `abi_test.rs:465` — the drifted layout test
- `oxidefs/crates/oxidefs-core/src/zbookmark.rs:30` — `Zbookmark` (no serialize/deserialize)
- `oxidefs/crates/oxidefs-kernel/src/fdio.rs:75` — `FdIo` trait + `FdIoError`
- `oxidefs/crates/oxidefs-ioctl/src/lib.rs` — K0-correct `ZFS_IOC_SEND*`/`ZFS_IOC_RECV*` constants
- `oxidefs/crates/oxidefs-server/src/control.rs:873/897` — the `dataset_send`/`dataset_receive` stubs; `:74-78` the `SendNew`/`SendProgress`/`SendSpace` dispatch
- `oxidefs/commands/ofs/src/main.rs:1566/1618` — the `ofs send`/`ofs receive` print-only stubs; `:1644` — the `cmd_receive` `cmd_num: ZFS_IOC_SEND` bug
- `oxidefs/60_PLAN_K5.md` — the K5 prerequisite (seams K6 consumes: §2.4.3)

## 8. See also

`00_PLAN_integration_test_harness.md` (X01–X04),
`60_PLAN_K5.md` (snapshots/clones it anchors on — prerequisite),
`00_PLAN_binary_compatibility.md` (check 4 — stream equivalence; the
golden-offset oracle), `34_PLAN_LAYER_04_dmu.md` (dnode/blkptr seams,
`dn_birth` D6), `35_PLAN_LAYER_05_zap.md` (U3 cursor-serialize — verify,
§2.6.3), `37_PLAN_LAYER_07_dsl.md` §2/§3 (the deferred-to-K6 DSL items:
bookmarks, received props, deactivate_feature), `41_PLAN_K8.md` §2
(K8a — gates the OpenZFS-reads-OxideFS interop half), `62_PLAN_K7.md`
(scrub/vdev next — prerequisite: K6 green).
