# 25.09 — Interop I01/I02 + Cross-X Live Legs

> **Goal:** flip the I01/I02 (full interop A↔B) and the cross-backend
> X01–X05 legs from SKIP to **live-green**, on a supervised C session.
> This is the spine's interop gate — the last "the two backends talk to
> each other" proof. The C-shape surface (spine#3), the A→B data plane
> (spine#1), the K5 COW (spine#2), the send/recv base (K6 ✅), and the
> **W5 C-shape send/receive driver** are all ✅ (verified — see §1); the
> gap is the **live-C byte bars** + the **cross-X legs** (the
> `run_cross` SKIP → live-run).
>
> **Retires (95_ register):** **P2.1** (I01/I02 — the register marks it
> **BLOCKED**, but every listed prerequisite is ✅ per the register's own
> 2026-12-18 verification; the row is stale — this doc retires it by
> flipping the gate), the **cross-backend X legs** (x01–x05 cross SKIP in
> `tests/parity/run.sh`), **15.02 I4**'s scoped-out live legs, and the
> **16.01 W5** residual (now ✅ — the `SpaPool::send`/`receive` are
> implemented).
>
> **Prereq:** 25_01 (free-after-promote — the destroy legs of I01/I02 are
> unsafe without it), 25_02 (raw send/recv — the X03 cross leg). The C-shape
> surface (spine#3 ✅), the A→B data plane (spine#1 ✅), the K5 COW
> (spine#2 ✅), the send/recv base (K6 ✅) are all ✅.
>
> **Date:** 2026-12-19.

---

## 1. Current status (verified — *corrected* from the 95_ 2026-12-18 register)

- **The W5 C-shape send/receive driver is ✅** (the 95_ register's
  "16.01 W5: `SpaPool` has no `send`/`receive`" is **stale**). Verified
  against code: `crates/oxidefs-server/src/spa_engine.rs:1744`
  `SpaPool::send<Io: FdIo>`, `:1874` `SpaPool::send_resume`, `:2056`
  `SpaPool::receive` — all present. The CLI `ofs send`/`ofs receive`
  route via `AnyPool` (`commands/ofs/src/send.rs:66/:109`,
  `commands/ofs/src/receive.rs:51` — `AnyPool::open`, not hardcoded to the
  standalone surface). **The 16.01 W5 gap is closed.**
- **The A→B data plane + B→A C-read + the k4 A→B write gate are ✅ green**
  (14.04 I4, 18/18, 2026-11-16). The spine#1/spine#2/spine#3 are ✅
  (15.01/15.02, `ccba733e`, 2026-11-18/19).
- **The I01/I02 harness rows self-SKIP** — `tests/parity/run.sh:267`
  (`SKIP I01 A->B (no live C: zpool/zfs missing — re-run on the supervised
  host)`), `:288` (`SKIP I02 B->A (G8 residual: HAZARD C-import leg — …
  run I02_LIVE=1 make parity interop=1 for one supervised attempt)`).
  The SKIP is **not** an engine gap — it is the **absence of a live C
  backend in the sandbox** + the **HAZARD discipline** for the B→A leg.
- **The cross-X legs SKIP** — `tests/parity/run.sh:182` ("interop legs
  self-SKIP (K9-G3) → run_x (skip-tolerant)"); the per-backend legs are
  green (the x01–x05 oxide + zfs rows), the *cross* legs (oxide→zfs,
  zfs→oxide) are the SKIP.
- **The free-after-promote gap (P1.51) is the open data-plane blocker**
  (25_01's job — the destroy legs of I01/I02 are unsafe without it; a
  post-promote destroy in the interop round-trip would free a block the
  survivor references).

> **The precise gap this doc closes:** the **live-C byte bars** for I01/I02
> (a supervised C session, `timeout`-bounded, dmesg-checked) + the
> **cross-X legs** (the `run_cross` SKIP → live-run). The *engine* is
> ready; the *evidence* is missing (the sandbox has no live C backend, and
> the B→A leg is HAZARD-gated).

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| I01 (A→B): C creates → OX imports → I/O → scrub → destroy | `lib/libzfs/libzfs_pool.c` (the `zpool import`/`zpool export`), `lib/libzfs/libzfs_dataset.c` (the `zfs create`/`zfs destroy`), `lib/libzfs/libzfs_send.c` (the `zfs send`/`zfs receive`), `lib/libzfs/libzfs_scrub.c` (the `zpool scrub`) — the C-side surface of the interop round-trip |
| I02 (B→A): OX creates → C imports → I/O → destroy | the same C surface (the C *imports* the OX pool — the `zpool import` + the `zfs` ops) |
| the cross-X legs (X01–X05) | the same C surface (the `zfs send`/`zfs receive` cross-backend) |
| the HAZARD discipline | the `14.16` Wedge discipline (the B→A leg is the HAZARD direction — a C kernel oops is a machine wedge; `--dangerous-ox2z` gated) |

> **Note:** the I01/I02 + cross-X legs are **C-side** operations (C
> creates/imports/I-Os/destroys) — the C surface is the oracle. The
> OxideFS surface (the `ofs`/`opool` CLI + the engine) is already ✅; the
> gap is the *C session* (the supervised live-C bar).

---

## 3. Scope

**In scope (the live-C bars + the cross-X legs):**

1. **I01 live bar (A→B, safe)** — C creates a pool + datasets +
   snap/clone/md5 → export → OxideFS imports → I/O round-trip → scrub →
   export → C re-imports. The `03_PLAN_integration_test_harness.md` I01
   row, live-green on a supervised C session. The **safe primary bar**
   (C creates, OX imports — a failure is a userspace failure, not a kernel
   wedge).
2. **I02 live bar (B→A, HAZARD-gated)** — OxideFS creates a pool +
   datasets → C imports → C I/O + destroy. The **HAZARD leg** (C imports
   an OX pool — a C kernel oops is a machine wedge) — `--dangerous-ox2z`
   gated, `timeout`-bounded, dmesg-checked, in a supervised session.
3. **The cross-X legs (X01–X05)** — the `run_cross` SKIP → live-run. The
   per-backend legs are already green (the x01–x05 oxide + zfs rows); the
   *cross* legs (oxide→zfs, zfs→oxide) need the W5 C-shape send/receive
   (✅, §1) + the live-C bar.
4. **The `14.16` O-matrix live-C byte bars** (L1/L2/L3) for the O-rows that
   "remain open (Wedge discipline)" — schedule them as supervised C
   sessions and record the green bars.
5. **Register closure** — update `95_` P2.1 (I01/I02) from **BLOCKED** to
   `✅ done` with the live-C evidence.

**Out of scope:**

- The **engine** (the C-shape surface, the A→B data plane, the K5 COW, the
  send/recv base, the W5 driver — all ✅, do not re-plan).
- The **free-after-promote** (25_01's job — the destroy legs of I01/I02 are
  unsafe without it; cross-ref).
- The **raw send/recv** (25_02's job — the X03 cross leg; cross-ref).

---

## 4. Steps (in order)

### Step 1 — the I01 live bar (A→B, safe)

- **What:** the supervised C session. C creates a pool + datasets +
  snap/clone/md5 → export → OxideFS imports → I/O round-trip → scrub →
  export → C re-imports. The `03` I01 row, live-green.
- **Where:** `tests/parity/` (the `i01_ab.sh` driver — the C creates → OX
  imports → I/O → scrub → export → C re-imports), `tests/parity/run.sh`
  (the `run_interop` I01 cell — the SKIP → live-run, the `03` I01 gate).
- **Prereq:** 25_01 (free-after-promote — the destroy leg is unsafe without
  it) — the I01 round-trip includes a destroy (C re-imports + destroys) —
  25_01 must be green first.
- **Tests:** the I01 live-C cell (the supervised C session, `timeout`-
  bounded, dmesg-checked; the `md5` of the I/O data is identical across the
  round-trip).

### Step 2 — the I02 live bar (B→A, HAZARD-gated)

- **What:** the HAZARD leg. OxideFS creates a pool + datasets → C imports
  → C I/O + destroy. The `03` I02 row, live-green on a supervised C
  session. **HAZARD-gated** (`--dangerous-ox2z`, `timeout`-bounded,
  dmesg-checked) — a C kernel oops is a machine wedge.
- **Where:** `tests/parity/` (the `i02_ba.sh` driver — the OX creates → C
  imports → C I/O + destroy), `tests/parity/run.sh` (the `run_interop` I02
  cell — the SKIP → live-run, the `03` I02 gate, `I02_LIVE=1` opt-in per
  the `run.sh:288` note).
- **Prereq:** 25_01 (free-after-promote) + the 15.02 I4 "G8 RESOLVED — the
  K1 kernel-module swap is NOT a prerequisite for I01/I02" (the `run.sh`
  I02 comment is the stale/misattributed prerequisite — the pure-userspace
  leg is the bar).
- **Tests:** the I02 live-C cell (the HAZARD leg, `--dangerous-ox2z`
  gated, `timeout`-bounded, dmesg-checked; the `md5` of the C I/O data is
  identical).

### Step 3 — the cross-X legs (X01–X05)

- **What:** the `run_cross` SKIP → live-run. The per-backend legs are
  already green (the x01–x05 oxide + zfs rows); the *cross* legs
  (oxide→zfs, zfs→oxide) need the W5 C-shape send/receive (✅, §1) + the
  live-C bar. The `16.01` W5 is ✅ (the `SpaPool::send`/`receive` are
  implemented) — the cross-X legs are the *evidence* (the live-C bar).
- **Where:** `tests/parity/` (the `x0[1-5]_*.sh` cross legs — the
  oxide→zfs + zfs→oxide send/receive), `tests/parity/run.sh` (the
  `run_cross` cells — the SKIP → live-run).
- **Prereq:** 25_02 (raw send/recv — the X03 cross leg) + the W5 C-shape
  send/receive (✅, §1).
- **Tests:** the X01–X05 cross legs (the oxide→zfs + zfs→oxide send/receive,
  live-green on a supervised C session).

### Step 4 — the `14.16` O-matrix live-C byte bars

- **What:** the `14.16` O-matrix L1/L2/L3 bars that "remain open (Wedge
  discipline)" (the O12–O16 live-C bars, the `14.16` STATUS note) —
  schedule them as supervised C sessions and record the green bars.
- **Where:** `tests/parity/ops/` (the `o1[2-6]_*.md` decision tables — the
  live-C byte bars), the `matrix.sh` + the `parity_capture.py`/
  `diff_pool.py` harness (the `14.16` Phase 0 substrate).
- **Tests:** the O12–O16 live-C byte bars (the supervised C session,
  `timeout`-bounded, dmesg-checked; the on-disk byte parity is recorded).

### Step 5 — register closure + no-regression

- **What:** update `95_` P2.1 (I01/I02) from **BLOCKED** to `✅ done` with
  the live-C evidence. Re-run the existing green gates (the D/S/X/P/I
  harness rows, the O-matrix L-bars, the `no_std` + `zstd` feature builds)
  — all stay green.
- **Where:** `95_MISSING_FEATURES_PRIORITY.md` (the P2.1 row), the full
  test suite.
- **Tests:** the no-regression gate (the D/S/X/P/I rows + the O-matrix
  L-bars + the `no_std`/`zstd` builds).

---

## 5. Green gate

- **Live-C bar (Wedge discipline):** the I01 (A→B, safe) + I02 (B→A,
  HAZARD-gated) + the X01–X05 cross legs — all live-green on a supervised
  C session, `timeout`-bounded, dmesg-checked. The I02 leg is
  `--dangerous-ox2z` gated (the HAZARD direction).
- **L1 (on-disk byte bar):** the O12–O16 O-matrix byte bars (the
  `14.16` Phase 1+2 substrate) — the on-disk byte parity is recorded.
- **L4 (unit pin):** the existing D/S/X/P/I harness rows + the
  `no_std`/`zstd` feature builds stay green (Step 5).
- **Register closure:** `95_` P2.1 (I01/I02) → `✅ done` (the stale
  **BLOCKED** is retired), the cross-X legs → `✅ done`.

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| a C kernel oops on the B→A leg (a machine wedge) | the HAZARD discipline — the I02 leg is `--dangerous-ox2z` gated, `timeout`-bounded, dmesg-checked, in a supervised session (Step 2); the A→B leg (I01) is the safe primary bar (Step 1). |
| the free-after-promote gap (P1.51) is live (a post-promote destroy in the interop round-trip frees a block the survivor references) | 25_01 is a **hard prereq** (the I01/I02 destroy legs are unsafe without it) — the I01/I02 steps (Steps 1–2) are gated on 25_01 being green. |
| the sandbox has no live C backend (the `run.sh:267` "no live C" note) | the I01/I02 + cross-X legs are **supervised C sessions** (the `14.16` Wedge discipline — a real OpenZFS session on a supervised host); the pure-userspace legs (the oxide + zfs per-backend rows) are the bar in the sandbox (the `03` I01/I02 gate is the supervised-host bar). |
| the 15.02 I4 "G8 residual: HAZARD C-import leg" is a stale/misattributed prerequisite | the `15.02` I4 "G8 RESOLVED" note (the K1 kernel-module swap is NOT a prerequisite — the pure-userspace leg is the bar); the `run.sh:288` I02 comment is the stale note (Step 2). |
| the cross-X legs (X01–X05) are a C-side operation (a C kernel wedge) | the HAZARD discipline (the B→A leg is `--dangerous-ox2z` gated); the A→B leg (oxide→zfs) is the safe primary bar (Step 3). |

---

## 7. Cross-references

- `15.02_spine3_zpl_layout.md` — §4 I4 status (the I01/I02 bar), the
  "G8 RESOLVED" note.
- `16.01_W5_spapool_sendrecv.md` — the W5 C-shape send/receive (✅, §1 —
  the `SpaPool::send`/`receive` are implemented).
- `03_PLAN_integration_test_harness.md` — the I01/I02 gate definitions.
- `14.16_PLAN_parity_ops_matrix.md` — the O-matrix L-bars, the Wedge
  discipline, the `--dangerous-ox2z` HAZARD protocol.
- `95_MISSING_FEATURES_PRIORITY.md` — P2.1 (the stale **BLOCKED** row,
  retired here).
- **25_01** (K5 destroy) — the free-after-promote (the I01/I02 destroy
  legs' hard prereq).
- **25_02** (send/recv) — the raw send/recv (the X03 cross leg's prereq).
- **25_03** (ZPL surface) — the ACL/xattr/fuid legs (the cross-backend
  attribute parity, the L4 pins are the prereq).
- **25_13** (out-of-scope) — the accepted-divergences (the I01/I02
  "pass-or-documented" bars).
