# 25.00 — Roadmap to Full OpenZFS Functional Parity

> **Goal:** take OxideFS from its current post-MVP state to **full functional
> parity with OpenZFS 2.4.x**. The in-tree Klaras fork at `zfs-2.4.4/` is the
> **executable spec** (the `14.16` strategy): for every operation, C's code path
> is the oracle, on-disk byte parity is the green bar, and only then is a C
> session allowed to touch an OxideFS pool — as a supervised, timeout-bounded,
> crash-safe acceptance gate (the **Wedge discipline**).
>
> **Basis:** this series consolidates every row of
> `95_MISSING_FEATURES_PRIORITY.md` that is *not* already `✅ done` (re-verified
> 2026-12-18), plus the deferred / partial / `ENOSYS` / out-of-MVP items in the
> `12.xx` layer plans and the `13–23` K-phase plans, into a logical, ordered
> plan series (`25_01` … `25_13`).
>
> **Date:** 2026-12-19.
>
> **Reading order = execution order** along the spine; the recruitable tracks
> may run in parallel once their listed prerequisites are green.

---

## 1. What "done" looks like (the parity contract)

Full functional parity, per this series, means all of:

1. **On-disk byte parity** for every operation we support — an OxideFS pool is
   importable, mountable, readable, scrub-able, and destroy-able by stock
   OpenZFS 2.4.x, and vice versa (the I01/I02 + O1–O16 green bars).
2. **Surface parity** — every `zpool`/`zfs` verb and property that OpenZFS
   exposes either (a) works with C-exact behavior + text, or (b) is refused
   with the **C-exact errno + message** (the `25_10` sweep). No silent no-ops,
   no divergent error text.
3. **Data-plane parity** — every storage feature (snapshots, clones,
   dedup, SLOG, L2ARC, special vdevs, DRAID, encryption, …) is either
   implemented or deliberately parity-refused. No partial half-states that
   C would mis-read.
4. **Kernel-module parity** — the in-kernel control/data surface (the Phase-4
   kmod) drives the real engine over real `Spa`, with C-exact errnos, verified
   on live 6.18 + 7.x kernels.
5. **No regressions** — the existing K0–K9 + layer green gates (D/S/X/P/I
   harness rows, the O-matrix L-bars, the `no_std` + `zstd` feature builds)
   stay green after every step.

---

## 2. The 25_ series (master table)

| Doc | Name | Retires (95_ register rows) | Prereq | Track |
|-----|------|------------------------------|--------|-------|
| **25_00** | Roadmap (this) | — (the index) | — | spine |
| **25_01** | K5 destroy/async + free-after-promote | **P1.22, P1.28, P1.51** | spine#2 (K5 COW, ✅) | **spine** |
| **25_02** | raw/replicate/redact send-recv + bookmarks | **P1.34, P1.36, P3.21, P4.17** | K6 (✅), 25_01 | spine |
| **25_03** | ZPL surface: ACL, xattr, fuid, reflink | **P2.34, P2.35, P2.38, P2.39** | sa (✅), ZAP (✅) | parallel |
| **25_04** | pool plane: V-D6 metaslab classes, special-top routing, SLOG storage, L2ARC path | **P3.1, P3.2, P3.3, P3.13 (special half)** | metaslab (✅), ARC (✅) | parallel |
| **25_05** | DDT / dedup persistence + DDT scrub phase | **P3.6, P3.7** | ZAP (✅), 25_04 (special) | parallel |
| **25_06** | kmod E2–E5: ZPL/ZVOL data plane, 12 ioc codes, E5 matrix | **P2.13, P2.14, P2.15, P2.16, P2.17** | E0/E1 (✅) | **spine** |
| **25_07** | kmod tunables: sysfs, engine threading, spl, /proc | **P2.19, P2.21, P4.4** | P2.18/P2.20 (✅) | parallel |
| **25_08** | ZVOL block device + zvol ZIL + `zvol_log_clone_range` | **P2.41, P2.42, P3.19** | ZVOL core (✅) | parallel |
| **25_09** | interop I01/I02 + cross-X live legs (W5) | **P2.1** (stale-BLOCKED), 15.02 I4 legs, 16.01 W5 | 25_01 (free-after-promote), 25_02 | **spine** |
| **25_10** | K8b hardening: errno sweep, status field-parity, README, CI, fuzz | **P2.2, P2.3, P2.4, P2.5, P2.6** | K0–K9 (✅) | parallel |
| **25_11** | CLI/engine: checkpoint, history, upgrade, trim/initialize/condense/prefetch/ddtprune, iostat, events, flags, ZAP U*, fs/ss limits | **P2.25, P2.26, P2.27, P3.5, P3.16, P3.18** | K7 (✅) | parallel |
| **25_12** | ARC + DMU perf: 2Q, dirty write-back, dmu_zfetch, ZIL async, ZIL bp-tree/kstats | **P3.8, P3.9, P3.11, P1.17, P3.20** | ARC (✅) | parallel |
| **25_13** | **out-of-scope + accepted-divergences register** (parity contract) | the P4 rows + accepted-class residuals + the **encryption** feature home | all (it closes the register) | spine (last) |

> **Encryption** (95_ 🆕, P2 security-critical, "absent from every plan") is
> promoted to its own plan **`25_14_ENCRYPTION.md`** — it is a first-class
> security feature (the `encryption`/`keyformat`/`keylocation` properties,
> `zfs key` command, per-block apply/verify, `zpool create -O encryption`,
> import/export `-l`, encrypted clone/snap/recv), not a divergence. Its
> primitives (AES-128/192/256-GCM/CCM, HKDF/HMAC key derive + wrap) are
> already done, and the salt plumbing (P1.15, ✅ 2026-12-18) is done, so it
> layers cleanly on the 25_02 (raw send) + 25_03 (SA) substrate. See §4.

---

## 3. Dependency DAG

```mermaid
flowchart TD
    S2["(✅) spine#2 K5 COW / clone / promote data plane"]
    S3["(✅) spine#3 ZPL layout / C-shape surface"]
    K6["(✅) K6 send/recv base + resume X04"]

    D01["25_01 K5 destroy-async + free-after-promote<br/>(P1.22/P1.28/P1.51)"]
    D02["25_02 raw/replicate/redact + bookmarks<br/>(P1.34/P1.36/P3.21/P4.17)"]
    D09["25_09 I01/I02 + cross-X live legs (W5)<br/>(P2.1)"]
    D06["25_06 kmod E2–E5 (P2.13–P2.17)"]

    S2 --> D01
    K6 --> D02
    D01 --> D02
    D02 --> D09
    D01 --> D09
    D09 --> D06

    PAR["recruitable parallel tracks (disjoint write-scope)"]
    P03["25_03 ZPL ACL/xattr/fuid/reflink"]
    P04["25_04 pool plane: special/SLOG/L2ARC"]
    P05["25_05 DDT/dedup persistence"]
    P07["25_07 kmod tunables"]
    P08["25_08 ZVOL block device + zvol ZIL"]
    P10["25_10 K8b hardening"]
    P11["25_11 CLI/engine completion"]
    P12["25_12 ARC/DMU perf"]

    PAR -.-> P03
    PAR -.-> P04
    PAR -.-> P05
    PAR -.-> P07
    PAR -.-> P08
    PAR -.-> P10
    PAR -.-> P11
    PAR -.-> P12

    P04 --> P05
    P04 --> P11
    P08 --> P11
    P05 --> P11
    P10 --> D13
    D09 --> D13
    D13["25_13 out-of-scope + divergences register<br/>(closes the 95_ register)"]

    ENC["25_14 ENCRYPTION (first-class security feature)"]
    P03 --> ENC
    D02 --> ENC
    ENC --> D13
```

**Spine (one owner, in order):** `25_01 → 25_02 → 25_09 → 25_06 → 25_13`.
The spine exists because each item gates the next's correctness: free-after-
promote (25_01) must be right before I01/I02 destroy legs (25_09) can be
green; the C-shape send/recv (25_02/25_09) must be right before the kmod can
drive it (25_06); and the divergences register (25_13) can only be written
once every other plan has landed its "accepted" decisions.

**Recruitable tracks** (disjoint write-scope, start as soon as their prereq is
green): 25_03 (ZPL), 25_04 (pool plane), 25_05 (DDT — after 25_04), 25_07
(tunables), 25_08 (ZVOL), 25_10 (hardening), 25_11 (CLI — after 25_04/05/08),
25_12 (ARC/DMU perf), and **25_14 (encryption — after 25_03 + 25_02)**.

---

## 4. Conventions (every plan in this series follows them)

Each `25_NN` doc has the same skeleton:

- `# 25.NN — <name>` + a blockquote preamble (goal, the 95_ rows it retires,
  prerequisites, date 2026-12-19).
- `## 1. Current status (verified)` — file:line evidence from the OxideFS tree
  (verified by grep, not from doc memory).
- `## 2. OpenZFS reference` — C `file:line` from `zfs-2.4.4/` (the executable
  spec); each citation verified against that tree.
- `## 3. Scope` — in-scope bullets; out-of-scope with the **C-exact refusal
  text** where parity-refusal is the chosen behavior.
- `## 4. Steps` — numbered, ordered; each names what to build, the real Rust
  files to touch, and the tests to add.
- `## 5. Green gate` — acceptance tests + parity-harness rows, in `14.16`
  Wedge-discipline language: **L1** on-disk byte bar, **L4** unit pin,
  **supervised live-C** (or **live-kernel** for 25_06/25_07) bar.
- `## 6. Risks & mitigations`.
- `## 7. Cross-references` (other 25_ docs + the source plan docs).

**Green-bar / Wedge discipline (from `14.16`):** a "green bar" is the concrete
acceptance evidence for a step. Bars are tiered — **L1** (on-disk byte
identity vs a C golden), **L4** (the Rust unit/integration pin), and a
**supervised live-C** bar (a real OpenZFS session, `timeout`-bounded,
dmesg-checked). The **B→A (oxide→C) direction is the HAZARD direction** (a C
kernel oops is a machine wedge) and stays **off by default**, gated behind
`--dangerous-ox2z`, run only in a supervised session. A step is "done" only
when its L1+L4 bars pass and its live-C bar is either green or explicitly
"pass-or-documented" per the wedge policy.

**What is NOT planned (see 25_13):** the P4 out-of-scope rows (indirect/DMR
vdev, channel programs, FreeBSD port, in-kernel POSIX VFS, script-execution
CLI flags, …) and the accepted-class residuals from the O-matrix (allocation
class, the root `ds_referenced_bytes ≈ 2^64` note, the `dn_type` 196-vs-16
mix, …). Each is a *parity contract* row in `25_13`, not a work item — but a
few (the in-kernel VFS, `zfs receive -s`, `vdev_trim`/`vdev_initialize`) are
**deliberately re-scoped into** 25_06 / 25_02 / 25_11 respectively because the
goal is now full parity, not MVP. `25_13` records each such override with its
justification.
