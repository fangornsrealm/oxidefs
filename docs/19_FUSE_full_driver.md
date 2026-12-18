# 19 — FUSE full driver

## Goal

Turn `oxidefs-fuse` from an MVP (flat model: one file = one dataset, wire-format shim over a `SafePool` registry) into a **full FUSE loadable filesystem driver** that mounts a real ZPL dataset backed by the `oxidefs-zfs` engine (`Zfs` — VFS ops `lookup`/`getattr`/`setattr`/`open`/`create`/`read`/`write`/`mkdir`/`rmdir`/`unlink`/`rename`/`link`/`statfs`) through the kernel's `/dev/fuse` character device.

## What exists today (crates/oxidefs-fuse)

| file | role | problem |
|------|------|---------|
| `protocol.rs` | FUSE wire format: `InHeader`, `OutHeader`, `Message` enum, `parse`/`encode_reply` helpers, `Stat`/`Statfs`/`InitReply` C-layout structs | **Wire format is wrong.** `InHeader` is 32 bytes (missing `nodeid`, `pid` has the wrong position, no `total_extlen`). Several opcode numbers are wrong (e.g. `GETATTR` is 3 not 1, `READ` is 15 not 16, `STATFS` is 17 not 36, `CREATE` is 35 not 15, `READDIR` is 28 but the struct is missing). The `Message` enum has no `Lookup`, no `Forget`, no `Readdir`, no `BatchForget`, no `Access`, no `Destroy`, no `OpenDir`, no `ReleaseDir`. The `Stat` layout does not match `struct fuse_attr` (missing `flags` field, different field order). `SetattrIn` is missing `fh` and `lock_owner` fields (added in FUSE 7.20). `WriteIn` is missing `lock_owner`/`flags` (added in FUSE 7.20). `OpenIn` has the wrong field order (flags, open_flags vs. fh, flags, mode). `CreateIn` is missing `umask`/`open_flags`. |
| `data.rs` | Opcodes → handler shim: maps each FUSE `InMessage` to `SafePool`/`SafeDataset` operations. | **Flat model**: a FUSE "file" maps 1:1 to a `SafeDataset`; there is no per-inode object tree. `read` always returns empty. `write` only updates `stats.referenced`. No `lookup`, no `forget`, no `readdir`, no `access`, no `destroy`. This is sufficient for the wire-parity tests in `tests/userspace.rs` but is **not** a real filesystem driver. |
| `lib.rs` | Main loop: opens `/dev/fuse`, reads FUSE_INIT, enters `read → dispatch → write`. `RunOptions`, `fuse_errno`, `errno_from_result`, re-exports. | Loop structure is correct; it will work once the wire format and dispatch are fixed. The `DropGuard` in-flight tracking is fine. The freeze-and-stop hook is fine. |

### What is correct

- `lib.rs::run_with_options`: the read-dispatch-write loop, `FUSE_INIT` handshake, EOF/EPIPE handling, in-flight counter.
- `protocol.rs`: the `encode_reply` / `encode_ioctl_reply` helpers, the `InHeader`/`OutHeader` field types (though `InHeader` layout is wrong).
- `oxidefs-server::context::FuseContext`: pool registry, open-file table, `abort`, freeze-and-stop. Reusable as-is for the full driver.
- `oxidefs-zfs::Zfs`: a full ZPL VFS engine with `lookup`, `getattr`, `znode`, `readdir`, `read`, `create`, `mkdir`, `unlink`, `rmdir`, `rename`, `link`, `write`, `truncate`, `setattr`, `statfs`. All operations take an explicit `txg: Txg` and `now: u64` (seconds). This is the backing store for the full driver.
- `oxidefs-server::engine::zpl`: `Zfs::init`, `Zfs::mount`, `ZplMount`, `zpl_create`, `zpl_mount`, `zpl_mount_in_pool`. The mount infrastructure already exists; the full driver just needs to wire FUSE opcodes to these calls.
- `oxidefs-kernel::fdio`: `FdIo` trait and `RawFdIo` for `/dev/fuse` I/O.
- `oxidefs-kernel::blockio`: `FileBlockIo` for vdev-backed I/O.

## Design

### Architecture

```
 kernel  /dev/fuse
    │  FUSE messages (canonical wire format)
    ▼
 oxidefs-fuse
 ├── protocol2   ← canonical FUSE wire format (fixed InHeader, correct opcodes,
 │                  correct request/reply structs, new opcodes)
 ├── nodeid      ← inode table: nodeid → zoid mapping, lookup/forget tracking
 ├── session     ← per-mount session: owns a Zfs engine + nodeid table +
 │                  open-file table; dispatches FUSE opcodes to Zfs calls
 ├── data2       ← new dispatch: maps each FUSE opcode to Zfs VFS calls
 │                  (lookup/forget/getattr/setattr/open/create/read/write/
 │                   mkdir/rmdir/unlink/rename/link/opendir/readdir/
 │                   releasedir/fsync/flush/access/destroy/batch_forget/
 │                   lseek/fallocate/statfs)
 └── lib.rs      ← run loop (unchanged structure, now calls data2::dispatch)
```

### Key design decisions

1. **New module, not in-place rewrite.** The existing `protocol`/`data` modules are exercised by `tests/userspace.rs` (wire-parity tests) and `lib.rs` (freez-and-stop tests). Create a new `full` module (submodule of `oxidefs-fuse`) with `protocol2`, `nodeid`, `session`, `data2` — the full FUSE driver. The old modules remain for backward compatibility.

2. **Wire format from the kernel header.** All `#[repr(C)]` structs are derived from `/usr/lib/modules/*/build/include/uapi/linux/fuse.h` (7.2.4), which is the authoritative source. Every field, offset, and size is pinned to that header.

3. **Opcodes from the kernel header.** The canonical opcode values are:
   ```
   FUSE_LOOKUP=1, FUSE_FORGET=2, FUSE_GETATTR=3, FUSE_SETATTR=4,
   FUSE_READLINK=5, FUSE_SYMLINK=6, FUSE_MKNOD=8, FUSE_MKDIR=9,
   FUSE_UNLINK=10, FUSE_RMDIR=11, FUSE_RENAME=12, FUSE_LINK=13,
   FUSE_OPEN=14, FUSE_READ=15, FUSE_WRITE=16, FUSE_STATFS=17,
   FUSE_RELEASE=18, FUSE_FSYNC=20, FUSE_SETXATTR=21, FUSE_GETXATTR=22,
   FUSE_LISTXATTR=23, FUSE_REMOVEXATTR=24, FUSE_FLUSH=25, FUSE_INIT=26,
   FUSE_OPENDIR=27, FUSE_READDIR=28, FUSE_RELEASEDIR=29, FUSE_FSYNCDIR=30,
   FUSE_GETLK=31, FUSE_SETLK=32, FUSE_SETLKW=33, FUSE_ACCESS=34,
   FUSE_CREATE=35, FUSE_INTERRUPT=36, FUSE_BMAP=37, FUSE_DESTROY=38,
   FUSE_IOCTL=39, FUSE_POLL=40, FUSE_NOTIFY_REPLY=41, FUSE_BATCH_FORGET=42,
   FUSE_FALLOCATE=43, FUSE_READDIRPLUS=44, FUSE_RENAME2=45, FUSE_LSEEK=46,
   FUSE_COPY_FILE_RANGE=47, FUSE_SETUPMAPPING=48, FUSE_REMOVEMAPPING=49,
   FUSE_SYNCFS=50, FUSE_TMPFILE=51, FUSE_STATX=52, FUSE_COPY_FILE_RANGE_64=53
   ```

4. **Inode table (nodeid).** FUSE uses opaque `nodeid` values (u64) to refer to filesystem objects. The root is `nodeid 1`. Every other nodeid is allocated by the filesystem and mapped to a `zoid` (the engine's internal inode number). The `nodeid` module manages this mapping and the `FORGET` reference count (FUSE increments `nlookup` on every `LOOKUP`/`CREATE`/`MKDIR`/`MKNOD`/`SYMLINK`/`LINK` and sends `FORGET` when done; `FORGET`/`BATCH_FORGET` must be handled and may free the nodeid when the refcount hits 0).

5. **Per-mount session.** A `FuseSession` owns:
   - The `Zfs` engine (obtained from `zpl_mount` / `zpl_create`).
   - The `NodeidTable` (nodeid → zoid + refcount).
   - The `OpenFileTable` (fh → zoid + flags + pool name).
   - The `FuseContext` (pool registry, counters, abort state — from `oxidefs-server`).

   Every FUSE opcode is dispatched through the session. The session is `Send + Sync` (all mutable state behind `Mutex`).

6. **Txg and time.** The engine takes explicit `txg` and `now` arguments. The session allocates a monotonically increasing `Txg` (starting at `Txg::MINIMUM`) and uses `SystemTime::now()` for `now`. This matches the C ZFS model where the kernel supplies the transaction group.

7. **No `std::thread` in the main loop.** The `run_with_options` loop is single-threaded (one kernel write = one FUSE message, one reply). The `Zfs` engine is `!Send` (it has interior mutability), so it must be accessed from a single thread. This is consistent with FUSE: the kernel delivers requests to a single reader fd.

8. **Freeze-and-stop.** The existing `install_freeze_and_stop_hook` and `FuseContext::abort` / `abort_all_pools` remain the fatal-error path. On abort, every subsequent FUSE request returns `-EIO`.

9. **Daemon binary.** Add `oxidefsd` (or extend `ofs` with an `ofs mount` subcommand) that:
   - Resolves the engine root (`$OXF_ROOT` or `./.oxidefs`).
   - Creates or opens a pool (`opool create` / `opool import`).
   - Creates or opens a ZPL dataset (`ofs create` / `zpl_mount`).
   - Opens `/dev/fuse`, performs `FUSE_INIT`, enters the loop.
   - Calls `fusermount3 -u <mountpoint>` on exit.

10. **Error mapping.** Every `Error` from the engine maps to a negative errno via `Error::to_errno()` (existing). The reply encoder writes the errno into `OutHeader.error` (negative, as FUSE expects).

11. **What the engine does NOT support (yet).** These FUSE opcodes will return `-ENOSYS` in the full driver until the engine adds them:
    - `FUSE_READLINK` / `FUSE_SYMLINK` — no symlink support in `Zfs`.
    - `FUSE_MKNOD` — no device-special files in `Zfs`.
    - `FUSE_GETLK` / `FUSE_SETLK` / `FUSE_SETLKW` — no POSIX locks in `Zfs`.
    - `FUSE_POLL` — no polling in `Zfs`.
    - `FUSE_IOCTL` — no passthrough ioctl in `Zfs`.
    - `FUSE_SETUPMAPPING` / `FUSE_REMOVEMAPPING` — no DAX in `Zfs`.
    - `FUSE_STATX` — no `statx` in `Zfs`.
    - `FUSE_COPY_FILE_RANGE` — no copy-file-range in `Zfs`.
    - `FUSE_TMPFILE` — no O_TMPFILE in `Zfs`.
    - `FUSE_FALLOCATE` — no preallocation in `Zfs` (return 0, no-op).

### File plan

```
crates/oxidefs-fuse/
├── Cargo.toml            (add oxidefs-zfs, oxidefs-nvpair deps)
├── src/
│   ├── lib.rs            (unchanged: run loop, re-exports, RunOptions)
│   ├── protocol.rs       (unchanged: legacy MVP wire format, for backward compat)
│   ├── data.rs           (unchanged: legacy MVP dispatch, for backward compat)
│   └── full/
│       ├── mod.rs        (pub mod protocol2, nodeid, session, data2)
│       ├── protocol2.rs  (canonical FUSE wire format: InHeader, OutHeader,
│       │                   Init, InitReply, Stat, Statfs, WriteIn, ReadIn,
│       │                   OpenIn, CreateIn, MkdirIn, LinkIn, RenameIn,
│       │                   SetattrIn, GetattrIn, ReleaseIn, FsyncIn,
│       │                   GetxattrIn, SetxattrIn, IoctlIn, LseekIn,
│       │                   FallocateIn, CopyFileRangeIn,
│       │                   ForgetNode, ForgetAll, ForgetIn,
│       │                   OpenDirIn, ReaddirIn, ReleaseDirIn, FsyncDirIn,
│       │                   AccessIn, TmpfileIn,
│       │                   parse_message, encode_reply, encode_entry_out,
│       │                   encode_open_out, encode_lseek_out,
│       │                   encode_readdir, opcode constants, flag constants)
│       ├── nodeid.rs     (NodeidTable: alloc/free nodeid, lookup zoid,
│       │                   forget/batch_forget, Send+Sync)
│       ├── session.rs    (FuseSession: owns Zfs + NodeidTable + OpenFileTable
│       │                   + FuseContext; txg counter; per-opcode dispatch)
│       └── data2.rs      (dispatch: maps each FUSE opcode to Zfs VFS calls;
│                           returns DataReply { err, payload })
├── tests/
│   ├── userspace.rs      (unchanged: legacy wire-parity tests)
│   └── full_driver.rs    (new: end-to-end tests of the full driver:
│                           mount a ZPL dataset, run the FUSE loop,
│                           verify lookup/getattr/create/write/read/mkdir/
│                           rmdir/unlink/rename/link/readdir/forget/statfs)
└── (oxidefsd binary — commands/oxidefsd/)
    ├── Cargo.toml
    └── src/main.rs       (daemon: resolve root, open pool/dataset,
                           open /dev/fuse, FUSE_INIT, run loop, umount)
```

### Implementation order

1. **`full/protocol2.rs`** — all canonical FUSE structs, opcodes, flags, parse/encode.
   - `InHeader` (40 bytes: len, opcode, unique, nodeid, uid, gid, pid, total_extlen, padding)
   - `OutHeader` (16 bytes: len, error, unique)
   - All `fuse_*_in` / `fuse_*_out` structs from the kernel header.
   - `parse_message` → `InMessage2` (discriminated union over opcode).
   - `encode_reply`, `encode_entry_out`, `encode_open_out`, `encode_readdir`.
   - Unit tests: roundtrip each struct against the kernel header layout.

2. **`full/nodeid.rs`** — `NodeidTable`:
   - `alloc() -> nodeid` (starts at 2; nodeid 1 is reserved for root)
   - `insert(nodeid, zoid)` / `lookup(nodeid) -> zoid`
   - `forget(nodeid, nlookup)` — decrement refcount; free when 0
   - `batch_forget(&[ForgetNode])`
   - `Send + Sync` (all behind `Mutex`).
   - Unit tests: alloc/lookup/forget/batch_forget/refcount.

3. **`full/session.rs`** — `FuseSession`:
   - Fields: `zfs: Zfs` (via `zpl_mount`), `nodeids: NodeidTable`, `open_files: HashMap<u64, OpenFileEntry>`, `ctx: FuseContext`, `txg: Txg`, `next_fh: u64`.
   - `new(zfs, ctx) -> Self` — register root (nodeid 1 → zoid `zfs.root()`).
   - Per-opcode methods: `lookup`, `getattr`, `setattr`, `open`, `create`, `read`, `write`, `mkdir`, `rmdir`, `unlink`, `rename`, `link`, `opendir`, `readdir`, `releasedir`, `fsync`, `flush`, `access`, `destroy`, `forget`, `batch_forget`, `lseek`, `fallocate`, `statfs`.
   - Each method returns `OxideResult<Vec<u8>>` (the encoded reply payload) or `OxideResult<()>`.
   - Unit tests: drive each opcode against a fresh `Zfs` engine (vdev-backed) and verify the reply.

4. **`full/data2.rs`** — `dispatch(ctx: &FuseSession, msg: &InMessage2) -> DataReply2`:
   - Match over `msg.payload` (the opcode), call the corresponding session method.
   - Translate `OxideResult` → `DataReply2 { err, payload }`.
   - Unit tests: full `InMessage` → `DataReply` roundtrip for each opcode.

5. **`full/mod.rs`** — `pub mod protocol2; pub mod nodeid; pub mod session; pub mod data2;` + re-exports.

6. **`lib.rs`** — add `pub mod full;` and re-export `full::data2::dispatch` as the new dispatch path. Keep the old `data::dispatch` for backward compat. Add a `run_full(ctx: FuseContext, zfs: Zfs)` entry point that uses the new dispatch.

7. **`commands/oxidefsd/`** — daemon binary:
   - `main()`: parse args (`--root`, `--pool`, `--dataset`, `--mountpoint`).
   - Resolve engine root, open pool, mount dataset.
   - Open `/dev/fuse`, perform `FUSE_INIT`, enter loop.
   - On EOF/EPIPE: clean disconnect (umount).
   - `fusermount3 -u <mountpoint>` on exit (or leave to the caller).

8. **`tests/full_driver.rs`** — end-to-end integration test:
   - Create a vdev file, create a ZPL dataset, mount it.
   - Run the FUSE loop in a thread (with a fake `/dev/fuse` — a `pipe` or `socketpair` that the test writes FUSE messages to and reads replies from).
   - Verify: `LOOKUP` root → nodeid 1; `GETATTR` root → directory; `CREATE` a file → new nodeid; `WRITE` + `READ` roundtrip; `MKDIR` + `REaddir`; `UNLINK`; `RMDIR`; `RENAME`; `LINK`; `FORGET`; `BATCH_FORGET`; `STATFS`; `ACCESS`; `FLUSH`; `FSTAT`; `DESTROY`.
   - The test does not require a real `/dev/fuse` or root: it drives the loop with synthetic FUSE messages over a `pipe`, exactly as `tests/userspace.rs` drives the legacy dispatch.

### Testing strategy

- **Unit tests** (in each `full/` module): verify struct layouts, parse/encode roundtrips, nodeid table semantics, per-opcode session logic.
- **Integration test** (`tests/full_driver.rs`): drive the full dispatch loop with synthetic FUSE messages (via `pipe`), verify end-to-end correctness.
- **Existing tests** (`tests/userspace.rs`, `lib.rs` tests, `data.rs` tests): must still pass unchanged.

### Risks and mitigations

- **`Zfs` is `!Send`** (interior mutability via `&mut self` on all write ops). Mitigation: single-threaded main loop; no `Arc<Zfs>`. The session is owned by the loop thread.
- **`Zfs::read` is `&self`** but `write` is `&mut self`. Mitigation: the session holds `zfs` by value; all ops go through the session's `&mut self` methods.
- **Nodeid exhaustion.** FUSE nodeids are u64; with a 2^64 space, exhaustion is not a practical concern. The table is a `HashMap<u64, NodeidEntry>` — O(1) per op.
- **Concurrency.** FUSE delivers one message at a time to the reader fd; the main loop processes them serially. No data race.
- **Kernel version.** The kernel must be FUSE 7.20+ (for the `fh`/`lock_owner` fields in `setattr_in`/`write_in`/`read_in`). The kernel header at 7.2.4 has all fields. The `FUSE_KERNEL_VERSION` / `FUSE_KERNEL_MINOR_VERSION` constants in the INIT reply are negotiated; the daemon accepts 7.20+.

### Definition of done

1. `cargo build -p oxidefs-fuse` — compiles.
2. `cargo test -p oxidefs-fuse` — all existing tests pass (legacy + new full driver unit tests).
3. `cargo test -p oxidefs-fuse --test full_driver` — end-to-end integration test passes.
4. `cargo build -p oxidefsd` — daemon binary compiles.
5. Manual test (if root available): `oxidefsd --root /tmp/oxf --pool tank --dataset tank/data --mountpoint /mnt/oxfs` mounts a real FUSE filesystem; `ls`, `cat`, `echo > file`, `mkdir`, `rm`, `mv`, `ln`, `df` all work.
