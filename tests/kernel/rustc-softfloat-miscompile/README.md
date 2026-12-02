# OxideFS kernel: LLVM X86 soft-float `memcpy` mis-lowering (data loss)

**Status (2026-12-01) — the compiler bug is real, but the causal claim is
RETRACTED.** The analysis below stands and was re-verified on the host's
clang 22.1.8 (the same LLVM rustc 1.98.1 ships): `clang -O3 -S min_sf.ll`
still emits the even-byte-only copy. But the claim that this
mis-lowering produced this project's kernel oops is **retracted**: the
one captured oops (2026-11-30 06:00:50, in
`kernel/oxidefs-kmodule/.oxk_journal.txt`) has the backtrace
`rw_verify_area` ← `kernel_write` ← `oxidefs_vdev_truncate` ←
`create_pool`, faulting at `file + 4` with `file = 0xffffffffffffffb5`
(`ERR_PTR(-75)`) — a kernel `ERR_PTR` from `filp_open` that crossed the
C↔Rust FFI unchecked. That is a different code path (and era) from a
corrupted reply copy, and it is fixed in-tree (`backend.c`:
`oxidefs_vdev_open` maps `IS_ERR → NULL`; `oxidefs_file_valid` guards
every vdev op). **Do not debug this project's box-kills against this
tory.** The `-sse,-sse2` build flag stays as defense-in-depth against
this real (but untriggered) compiler bug.

**Status (2026-11-29): build fixed, module boots.**
Upstream bug report drafted in [`BUG_UPSTREAM_LLVM.md`](BUG_UPSTREAM_LLVM.md)
(not yet filed — needs a GitHub account).

## Symptom

With the kernel's x86_64 Rust target feature set (`+soft-float`, from the
kernel's `scripts/target.json`), any `llvm.memcpy` of **16+ bytes** compiled
at **-O1 or above** (and, in the real adapter, also at -O0) mis-lowers to a
**byte-skip copy**: for a 24-byte copy, only the **even** bytes 0,2,…,14 of
the first 16 payload bytes are stored (plus the trailing qword) — 8 of 16
bytes are **silently dropped**. No warning, no crash at the copy site.

In this project the *suspected* victim was the 24-byte
`Result<Nvlist, Error>` sret payload copy in `dispatch::handle_pool_tryimport`
(`crates/oxidefs-kmod-adapter/src/lib.rs`): a corrupted `{cap, ptr}` head
would reach `Vec<Nvpair>::drop` → `kfree(corrupt ptr)`. **Attribution
retracted (2026-12-01, see Status above):** no such oops appears in the
captured journal — the one oops on record (2026-11-30) is the
`rw_verify_area` / `ERR_PTR` one from the vdev `truncate` path.

## Minimal repro (7 lines, no Rust required)

[`min_sf.ll`](min_sf.ll) — the `"target-features"="+soft-float"` **function
attribute** is the trigger:

```llvm
define void @copy24(ptr %src, ptr %dst) "target-features"="+soft-float" {
  tail call void @llvm.memcpy.p0.p0.i64(ptr %dst, ptr %src, i64 24, i1 false)
  ret void
}
```

```console
$ clang -O3 -S min_sf.ll      # LLVM 22.1.8 (== rustc 1.98.1's LLVM)
    movzbl    14(%rdi), %eax      # 8 byte pairs, EVEN offsets only:
    movb      %al, 14(%rsi)      #   0, 2, 4, 6, 8, 10, 12, 14  ← 8 bytes lost
    ...
    movq      16(%rdi), %rax     # tail qword is fine
    movq      %rax, 16(%rsi)
```

Recorded output: `expected/disasm_24B_O3_buggy.s` (buggy),
`expected/disasm_24B_O3_fixed.s` (fixed), plus `fdiv_*.s` (FP behavior).

Run everything: `bash run.sh`.

## Evidence matrix

**Size sweep** (clang -O3, `+soft-float`, x86_64):

| memcpy size | codegen |
|---|---|
| 8 | clean (`movq`) |
| 16 | **buggy** — 8 even-byte moves, *all* 8 odd bytes lost |
| 24 | **buggy** — 8 even-byte moves + 1 `movq` (the original oops) |
| 32 / 40 / 48 | **buggy** — byte-move count scales with size/2 |

**Opt-level sweep** (24-byte minimal repro): O0 clean; **O1/O2/O3 buggy**;
with `-sse,-sse2`: **clean at every level**. In the *real* adapter (rustc
1.98.1, LLVM 22.1.8, full kernel target features) the buggy signature was
present at **both** O0 (87 functions) and O3 (16 functions) — context
(dependencies, alignment, alloca shape) extends the trigger beyond the
minimal repro.

**Toolchain sweep** (prior session, host triple, rustc): buggy on
1.97.1, 1.98.1, and nightly — **not a point regression**; the trigger is the
`"target-features"="+soft-float"` function attribute (how rustc emits the
kernel target's feature set), not `-msoft-float` (a no-op driver flag on x86)
and not the kernel target per se (reproduces on the stock host triple).

**Scanner**: [`scan.py`](scan.py) detects both bug signatures in an object
file — (a) 4+ consecutive 1-byte loads/stores to the frame pointer at
stride 2 (the byte-skip), and (b) any `movaps/movdqa/movups/movdqu` (SSE —
illegal in the kernel; this was the *second* bug, see below).

## Root cause (LLVM 22.1.8, verified in source)

1. `dispatch`'s clean `llvm.memcpy` survives all IR passes — rustc codegen
   is correct. At ISel, `SelectionDAG::getMemcpy` →
   `getMemcpyLoadsAndStores()` (`SelectionDAG.cpp:8683`) calls
   `TargetLowering::findOptimalMemOpLowering()`
   (`TargetLowering.cpp:217`), which calls
   **`X86TargetLowering::getOptimalMemOpType()`**
   (**`X86ISelLoweringCall.cpp:298`**).
2. `getOptimalMemOpType()` returns **`MVT::v16i8` for every mem-op of
   ≥ 16 bytes when `Subtarget.hasSSE2()`** — without checking
   `useSoftFloat()` (it *does* check the `noimplicitfloat` function
   attribute, but nothing in the rustc/clang surface sets that).
3. Back in `getMemcpyLoadsAndStores()` (~`SelectionDAG.cpp:8832`), each
   mem-op becomes a `getExtLoad`/`getTruncStore` pair typed `v16i8`.
4. **Under `+soft-float`, `v16i8` has no register class**: the `addRegisterClass(MVT::v16i8, …)`
   call in `X86ISelLowering.cpp:1099` is gated on
   `!Subtarget.useSoftFloat() && Subtarget.hasSSE2()`, with the FIXME
   comment *"Unfortunately, -soft-float and -no-implicit-float mean XMM
   registers cannot be used even for integer operations."*
5. The register-class-less `v16i8` load/store pair is then mis-lowered
   through the soft-float legalization path into **per-slot stores that
   write only the low byte of each 16-bit slot** → the observed
   even-offset-only byte moves. It is silent **data loss**, not a
   reordering.

The `noimplicitfloat` function attribute (which *is* honored by
`getOptimalMemOpType`) is an enum IR attribute, **not** an x86 target
feature, and **rustc never emits it** (grep of the rustc 1.98.1 source:
zero hits) — so it is unreachable from the compiler surface and is only
useful as the *upstream* fix hint (see below).

## The two previous workarounds (why neither works)

| Mode | Result |
|---|---|
| `+soft-float` (kernel default) | **byte-skip data loss** (this bug) |
| `-C target-feature=-soft-float` (old workaround) | byte-skip fixed, but SSE now legal → **`movaps`** in `handle_pool_create` at -O (illegal/misaligned in kernel → different crash); also converts f64 math to illegal SSE2 (`divsd`) — see `expected/fdiv_nosoftfloat.s` |

So the fix must (a) remove `v16i8` from the mem-op lowering **and** (b) keep
zero SSE in the module.

## The fix that works: keep `+soft-float`, disable SSE codegen

```
-C target-feature=-sse,-sse2        # added to the kernel target's +soft-float
```

**This is exactly what the Linux kernel itself does for its x86 Rust builds**
— `arch/x86/Makefile:80` (kernel 6.18.50):

```make
# Prevent GCC from generating any FP code by mistake.
KBUILD_CFLAGS    += -mno-sse -mno-mmx -mno-sse2 -mno-3dnow -mno-avx -mno-sse4a
KBUILD_RUSTFLAGS += --target=$(objtree)/scripts/target.json      # +soft-float in there
KBUILD_RUSTFLAGS += -Ctarget-feature=-sse,-sse2,-sse3,-ssse3,-sse4.1,-sse4.2,-avx,-avx2
```

So the upstream kernel's Rust closure is *always* compiled `+soft-float` with
all SSE/AVX off — which is precisely why upstream has never hit this LLVM
bug, and why the anomaly was **this** project's `build-libs.sh`, which invokes
rustc directly (bypassing `KBUILD_RUSTFLAGS`) without mirroring that rule.

Why it works: with SSE1/SSE2 off, `getOptimalMemOpType()` falls through all
vector/f32/f64 branches to **scalar `MVT::i64`** for every size ≥ 8
(`X86ISelLoweringCall.cpp:338-341`), so every 16+ byte copy lowers to
inline `movq` pairs — verified clean at 16/24/32 bytes and at O0–O3, and in
the full real-adapter closure (all 35 closure objects + 6 module objects:
0 byte-skip signatures, 0 SSE). It also kills every other SSE source (SLP,
vector stores) in one move, which the kernel requires anyway.

Safety notes (all verified, not assumed):
- **ABI unchanged**: the softfloat ABI comes from target.json's
  `rustc-abi: softfloat` (rustc's own calling-convention choice), not from
  target features. `nm -u` diff before/after: **zero symbol changes**.
- **FP math**: with `+soft-float`, f64 ops lower to soft-float libcalls
  (`__divdf3` — `expected/fdiv_softfloat.s`); the linked closure performs no
  FP math (no such undefined symbols), so nothing new is linked. The *old*
  `-soft-float` mode was the one that emitted illegal SSE2 for FP math.
- The kernel itself forbids FPU/SSE in modules; disabling SSE codegen is
  the kernel-consistent direction, not an aberration.

### Applied in this repo

- `kernel/oxidefs-kmodule/rust/build-libs.sh` — `$KFL` now carries
  `-C target-feature=-sse,-sse2` (was `-soft-float`); full root-cause
  comment above the line.
- `kernel/oxidefs-kmodule/Makefile` — the module glue's rustc invocation
  (via `RUSTFLAGS_MODULE`/`OX_ENGINE_RUSTFLAGS`) carries the same flag
  (`NO_SSE_RUSTFLAGS`).
- **Note:** rlib caches in `rust/oxlibs-<tree>/` are keyed on source mtimes,
  **not** flags — after changing these flags, delete the `oxlibs-*`
  directory to force a rebuild.

## Verification performed (2026-11-29)

1. [`check_adapter.sh`](check_adapter.sh) — real adapter, rustc 1.98.1:
   `o3_nosse` and `o0_nosse` → `CLEAN: no stride-2 byte runs, no SSE`
   (buggy baselines in the same run: o0=87, o3=16, o3_tf=33 bad functions).
2. `nm -u` diff (buggy vs fixed adapter object): no added/removed symbols.
3. Full rebuild (`make -C kernel/oxidefs-kmodule`) + scan of **all** 35
   closure rlib objects + 6 module objects: **0 bad**.
4. `tests/kernel/gate_k1.sh` (K1 green gate): insmod OK, `/dev/oxidefs`
   present, `opool status` via `/dev/zfs` OK, **58/58 `IocCmd` dispatches**
   return their M2-class errno; dmesg shows
   `oxidefs: ioctl: POOL_TRYIMPORT (0x005a06) -> errno -22` — the exact
   path that previously oopsed in `oxidefs_kfree` — with no oops/panic.

### Re-running the regression harnesses

- **Minimal (any machine):** `bash run.sh` — 7-line clang repro of the bug
  at O3 + verification that `-sse,-sse2` is clean at O0–O3. No kernel tree
  needed.
- **Real adapter (this repo):** `bash check_adapter.sh [kernel-tree]`
  (default `6.18.50-1-lts`) — compiles the actual
  `crates/oxidefs-kmod-adapter` against the kernel target with five flag
  variants (needs the `oxlibs-build-<tree>` closure, ~1 min per variant) and
  scans each `.o` with `scan.py`. **Gate:** the shipped config
  (`+soft-float, -sse,-sse2`) must be clean at both O0 and O (else exit 1).
  **Info:** the plain `+soft-float` variants show whether *this* toolchain
  still has the upstream bug (buggy → workaround required; clean →
  upstream fixed, workaround droppable), and `o3_tf` shows the old
  `-soft-float` workaround's own SSE bug. Artifacts go to a temp dir.

## Ruled out (do not re-test)

- `-slp-threshold=0`, `-C codegen-units`, `-C force-frame-pointers` — no
  effect.
- `-C target-feature=-soft-float` alone — moves the bug to SSE (`movaps`).
- `-msoft-float` (clang driver flag) — **no-op on x86**; only the function
  attribute / subtarget feature matters.
- `-mllvm -max-store-memcpy=1` — fixes 24B/32B (falls back to clean i64
  stores) but **not** 16-byte copies (one `v16i8` mem-op still fits the
  limit); insufficient by itself.
- `-enable-memcpy-dag-opt=false`, `-ldstmemcpy-glue-max=1` — only change
  chain/glue, not the mem-op type.
- `prefer-vector-width`, `noimplicitfloat` — **function attributes, not
  target features / cl::opts**; unreachable from rustc or clang CLI.

## Upstream

Drafted report: [`BUG_UPSTREAM_LLVM.md`](BUG_UPSTREAM_LLVM.md).
Suggested upstream fix: in `X86TargetLowering::getOptimalMemOpType`, gate
the `v16i8`/`v4f32` returns on `!Subtarget.useSoftFloat()` (mirroring the
`noimplicitfloat` check already at the top of the function).
