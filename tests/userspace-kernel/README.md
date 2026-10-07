# Userspace-kernel unit tests — ioctl C-ABI + nvlist wire (70_PLAN)

Root-free, byte-level tests for the in-kernel `ioctl(2)` C-ABI surface and the
nvlist wire codec that the kernel module speaks. This is the **in-process /
byte-level** layer beneath the CLI parity harness (`tests/parity/`): it pins the
*wire contract* — the exact bytes the kernel reads from / writes to a `ZfsCmd`
— deterministically, with no kernel module loaded and no root.

See `70_PLAN_userspace_kernel_unit_tests.md` for the full design (L0/L1/L2, the
two strategies, the wire format, and the green gates).

## The three layers

| Layer | Proves | Needs root? | Where |
|---|---|---|---|
| **L0** | `pack`/`unpack` round-trip; `IocCmd` codes; `ZfsCmd` size+offset const-asserts | No | existing `#[cfg(test)]` suites (`oxidefs-nvpair`, `oxidefs-core`, `oxidefs-ioctl`, `oxidefs-safe`) |
| **L1** | request → real `dispatch_control` → **typed** response (Strategy B) + **masked bytes** (Strategy A, vs golden) | No | `crates/oxidefs-fuse/tests/userspace.rs` + the goldens here |
| **L2** | **same** request → **real** kernel module → compare the response | Yes + module | `replay.sh` (opt-in, `REPLAY_KERNEL=1`, timeout-bounded) |

## Green gates

| Gate | Command | Bar |
|---|---|---|
| **G1 (L0)** | `make userspace-test` (runs L0) | `oxidefs-nvpair`/`oxidefs-core`/`oxidefs-ioctl`/`oxidefs-safe` green; `ZfsCmd` offset const-asserts pass |
| **G2 (L1)** | `cargo test -p oxidefs-fuse --test userspace` | all **44** `IocCmd` rows: registered → masked-golden + correct `errno`; the 12 unregistered arms → `EOPNOTSUPP` (NotSupported); negatives → C-parity `errno` |
| **G3 (L1 record)** | `bash tests/userspace-kernel/record.sh` (or `make userspace-test`) | complete `fixtures/` + `manifest.tsv` (44 `.req` / 44 `.resp` / 44 manifest rows), no FAIL |
| **G4 (L2 replay)** | `REPLAY_KERNEL=1 bash tests/userspace-kernel/replay.sh` | PASS or a documented SKIP/DIFF for every row; **module refcount 0 at exit** |

Run L0+L1 (no root) with `make userspace-test`; the L2 opt-in leg with
`make userspace-replay`.

## Modes (driven by env vars, not flags)

* **default** — L1 assertions only. Fully self-contained; green from a clean tree.
  The Strategy A byte-compare activates automatically once `fixtures/*.resp` exist.
* **`USERSPACE_KERNEL_RECORD=1`** — L1 additionally (re)emits the `fixtures/*.req`
  / `*.resp` goldens + `manifest.tsv`. This is what `record.sh` (G3) sets.
* **`REPLAY_KERNEL=1`** — L2 opt-in: probe a real kernel oracle, classify
  PASS/DIFF/SKIP → `summary.tsv`, assert refcount 0. Set by `replay.sh` (G4).

## Record envelope (the wire format, §4.1/§4.2)

A versioned, CRC-protected envelope so a record is self-describing and stable
across `ZfsCmd` layout changes. Canonical little-endian; CRC-32 (IEEE/zlib) over
every byte before the final 4. The MVP carries the **JSON** the handlers speak in
`src`/`dst` (`flags=0`, native); `flags` bit 0 marks an XDR payload.

```
REQUEST    magic u32 | version u16 | flags u16 | cmd_num u32
           | name_len u8 | name | src_len u32 | src
           | n_scalars u32 | (u16 field_id, u64 value)*n | crc32 u32
RESPONSE   magic u32 | version u16 | flags u16 | cmd_num u32
           | errno i32 | dst_len u32 | dst
           | n_out_scalars u32 | (u16 field_id, u64 value)*n | crc32 u32
```

`magic = 0x4F465352`, `version = 1`. The single source of truth for the layout is
`crates/oxidefs-core/src/cabi_fields.rs` (`RequestRecord` / `ResponseRecord`).

## The two strategies

* **Strategy A — masked byte-compare** (`mask_compare.py`). The authoritative
  cross-implementation check: compare two response envelopes *modulo the mask set*,
  reporting the **first divergent field** on a mismatch.
* **Strategy B — typed decode** (`decode_resp.py`). The debuggable check: decode a
  request/response envelope into a human-readable view (command name, `errno`, the
  payload as pretty JSON), so a failure points at a named field, not a byte offset.

Both share the mask set and the envelope parser (`record_common.py`, the Python twin of
`cabi_fields`).

## The mask set (volatile keys, 03_PLAN §3)

Zeroed before the Strategy A compare, identically in the Rust harness
(`userspace.rs::mask`) and `mask_compare.py`, so L1 and L2 agree on "equal":

```
guid  uuid  hstime  creation_time  hostid  serial
txg  max_txg  scrub_count  last_scrub  path
```

## Fixture layout

```
tests/userspace-kernel/
├── README.md            this file
├── record.sh            G3: emit .req/.resp + manifest.tsv, verify completeness
├── replay.sh            G4: opt-in L2 kernel-replay leg (PASS/DIFF/SKIP → summary.tsv)
├── mask_compare.py      Strategy A masked comparator (shared by L1/L2)
├── decode_resp.py       Strategy B decoder (also: `decode_resp.py errno <file>`)
├── record_common.py   shared envelope codec + mask (Python twin of cabi_fields)
├── lib.sh               harness helpers (ok/fail/skip, summary.tsv, refcount guard)
├── summary.tsv          G4 per-row classification (written by replay.sh)
└── fixtures/
    ├── NN_<command>.req / .resp    one pair per IocCmd::ALL row (58 rows)
    └── manifest.tsv                fixture  cmd  case  errno  cmd_num
```

The fixtures dir is resolved via `CARGO_MANIFEST_DIR` in the Rust harness
(`../../tests/userspace-kernel/fixtures`), so it works regardless of the CWD.

## Tools

* `mask_compare.py <a.resp> <b.resp>` — exit 0 = PASS (masked-equal), 1 = DIFF
  (prints the first divergent field), 2 = malformed envelope.
* `decode_resp.py <file.req|file.resp>` — pretty view; `--request` / `--response`
  to override the kind; `decode_resp.py errno <file.resp>` prints only the errno.

## L2 (G4) status in the MVP — why it is a documented SKIP

G4 accepts "PASS **or** an explicitly-documented SKIP/DIFF for every row, refcount
0 at exit". In the MVP the L2 leg degrades to a documented **SKIP**, for two
reasons — and `replay.sh` *measures* which one it is rather than assuming it:

1. **K1 stub oracle.** The only module here (`kernel/oxidefs-kmodule/oxidefs.ko`)
   returns `ENOSYS` (errno 38) for every handler. `replay.sh` loads it, makes a
   real `timeout`-bounded probe (`opool status --dev`), sees `ENOSYS`, and classifies
   the row as SKIP ("K1 stub: no real oracle").
2. **Wire gap.** Even with a real oracle, the MVP L1 golden carries the JSON the
   handlers speak, while the kernel speaks a packed nvlist; Strategy A byte-parity
   needs the packed-nvlist wire MVP (and a `src`-nvlist-aware `ioctl_call`), tracked
   as the follow-up.

`replay.sh` is strictly opt-in (`REPLAY_KERNEL=1`), re-execs under sudo, bounds the
kernel call with `timeout`, restores the module state on exit, and asserts the
**`oxidefs` module refcount is 0 at exit** (a leak/wedge is a real FAIL). It is not
part of the default `cargo test` / `make test` path.
