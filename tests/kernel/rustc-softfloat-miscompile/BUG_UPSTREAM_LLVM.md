# [X86][SelectionDAG] +soft-float: memcpy ≥16 bytes silently drops odd bytes of the first 16

**Component:** CodeGen / X86
**Severity:** silent data corruption (user-visible memory corruption)
**Reproduced on:** LLVM 22.1.8 (clang and the LLVM bundled with rustc 1.98.1
— byte-identical miscode); also reproduced on the LLVMs of rustc 1.97.1 and
a 2026 nightly (host triple). Not a point regression.

## Description

With the `+soft-float` target feature, any constant-sized `llvm.memcpy` of
**16 or more bytes** is mis-lowered at -O1 and above (context-dependent: in
larger real-world functions it also appears at -O0) into a sequence of
**even-offset-only 1-byte stores** for the first 16 bytes, silently dropping
the 8 odd bytes. This is silent data loss in a `memcpy` — no diagnostic.

## Minimal repro

`min_sf.ll` (x86_64-unknown-linux-gnu, LLVM 22.1.8):

```llvm
target datalayout = "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128"
target triple = "x86_64-unknown-linux-gnu"
define void @copy24(ptr %src, ptr %dst) "target-features"="+soft-float" {
  tail call void @llvm.memcpy.p0.p0.i64(ptr %dst, ptr %src, i64 24, i1 false)
  ret void
}
declare void @llvm.memcpy.p0.p0.i64(ptr, ptr, i64, i1)
```

```console
$ clang -O3 -S min_sf.ll
```

Actual (wrong — bytes 1,3,5,7,9,11,13,15 are never copied):

```asm
copy24:
    movzbl    14(%rdi), %eax
    movb      %al, 14(%rsi)
    movzbl    12(%rdi), %eax
    movb      %al, 12(%rsi)
    movzbl    10(%rdi), %eax
    movb      %al, 10(%rsi)
    movzbl    8(%rdi), %eax
    movb      %al, 8(%rsi)
    movzbl    6(%rdi), %eax
    movb      %al, 6(%rsi)
    movzbl    4(%rdi), %eax
    movb      %al, 4(%rsi)
    movzbl    (%rdi), %eax
    movzbl    2(%rdi), %ecx
    movb      %cl, 2(%rsi)
    movb      %al, (%rsi)
    movq      16(%rdi), %rax
    movq      %rax, 16(%rsi)
    retq
```

Expected (any of): eight `movq`-equivalent 2-byte-or-wider stores covering
all 16 bytes; or a scalar i64 pair + i64 tail; or a call to `memcpy`.
For reference, the same function **without** the `+soft-float` attribute
compiles to a correct 16-byte + 8-byte copy (SSE or scalar), and
`size = 8` with the attribute is correct.

Size sweep (all with `+soft-float`, -O3):

| size | result |
|---|---|
| 8 | correct |
| 16 | **wrong** — 8 even-byte moves, 8 of 16 bytes lost |
| 24 | **wrong** — 8 even-byte moves + correct qword tail |
| 32, 40, 48 | **wrong** — byte-move count scales with size/2 |

Opt sweep (24 bytes): O0 correct, **O1/O2/O3 wrong** (in real-world
multi-alloca functions the wrong lowering was also observed at O0).

## Root cause (LLVM 22.1.8)

1. `SelectionDAG::getMemcpy` → `getMemcpyLoadsAndStores()`
   (`lib/CodeGen/SelectionDAG/SelectionDAG.cpp:8683`) calls
   `TargetLowering::findOptimalMemOpLowering()`
   (`lib/CodeGen/SelectionDAG/TargetLowering.cpp:217`).
2. That calls `X86TargetLowering::getOptimalMemOpType()`
   (`lib/Target/X86/X86ISelLoweringCall.cpp:298`), which returns
   **`MVT::v16i8` for any mem-op ≥ 16 bytes when `Subtarget.hasSSE2()`** —
   without checking `Subtarget.useSoftFloat()`:

   ```cpp
   if (Subtarget.hasSSE2() && (Subtarget.getPreferVectorWidth() >= 128))
     return MVT::v16i8;
   ```

3. `getMemcpyLoadsAndStores()` then emits `getExtLoad(NVT=v16i8)` /
   `getTruncStore(VT=v16i8)` pairs for each 16-byte mem-op
   (~`SelectionDAG.cpp:8832`).
4. But under `+soft-float` the `v16i8` register class is **never added**:
   `lib/Target/X86/X86ISelLowering.cpp:1099`:

   ```cpp
   if (!Subtarget.useSoftFloat() && Subtarget.hasSSE2()) {
     addRegisterClass(MVT::v2f64, ...);
     // FIXME: Unfortunately, -soft-float and -no-implicit-float mean XMM
     // registers cannot be used even for integer operations.
     addRegisterClass(MVT::v16i8, ...);
     ...
   ```

5. The register-class-less `v16i8` load/store pair is then mis-lowered
   through the soft-float legalization path into per-slot stores that write
   only the low byte of each 16-bit slot → the even-offset-only byte stores
   observed above.

Note `getOptimalMemOpType` already special-cases the `noimplicitfloat`
function attribute (which disables the vector path), but: (a) that attribute
is not set by `+soft-float`, and (b) neither the clang driver nor rustc
expose a way to set it.

## Suggested fix

In `X86TargetLowering::getOptimalMemOpType()`
(`lib/Target/X86/X86ISelLoweringCall.cpp:298`), gate the vector mem-op
returns on soft-float being off (mirroring the existing `noimplicitfloat`
check), e.g.:

```cpp
if (Subtarget.hasSSE2() && !Subtarget.useSoftFloat() &&
    (Subtarget.getPreferVectorWidth() >= 128))
  return MVT::v16i8;
...
if (Subtarget.hasSSE1() && !Subtarget.useSoftFloat() &&
    (Subtarget.is64Bit() || Subtarget.hasX87()) &&
    (Subtarget.getPreferVectorWidth() >= 128))
  return MVT::v4f32;
```

(or reject the mem-op type via `isTypeLegal`/register-class availability).
The generic fallback (`MVT::i64` on 64-bit) is correct and is what this
produces today as a workaround.

## Workarounds

- Disable SSE codegen while keeping `+soft-float`:
  `-mattr`/target-features `+soft-float,-sse,-sse2` (verified clean at all
  sizes and opt levels; scalar i64 stores).
- IR-level: the `noimplicitfloat` function attribute on the affected
  functions (verified clean; not reachable from clang/rustc flags).
- `-mllvm -max-store-memcpy=1` fixes copies > 16 bytes only (a lone
  16-byte copy still selects `v16i8`); insufficient alone.

## Real-world impact

A 24-byte `Result<T, E>`-style sret payload copy in a Linux kernel module
compiled with rustc (kernel target `+soft-float`) loses 8 bytes of the
head; a corrupted pointer reaching `kfree` oopses the kernel. (OxideFS
`oxidefs-kmod-adapter` build, rustc 1.98.1 / LLVM 22.1.8; the repo's
`tests/kernel/rustc-softfloat-miscompile/` tracks the project-side
analysis.)

**Correction (2026-12-01):** the only kernel oops captured in that
project (2026-11-30, `rw_verify_area` ← `kernel_write` ←
`oxidefs_vdev_truncate` ← `create_pool`) was a kernel `ERR_PTR` from
`filp_open` crossing the C↔Rust FFI unchecked — **not** this
mis-lowering. The "corrupted pointer reached `kfree`" attribution is
retracted; this report stands as the compiler-level analysis only.
