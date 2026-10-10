#!/usr/bin/env python3
"""Spot-check the generated norm_data.rs tables against known Unicode facts
(a throwaway verification aid, not part of the test suite)."""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
SRC = ROOT / "crates" / "oxidefs-zfs" / "src" / "zap" / "norm_data.rs"
text = SRC.read_text()


def table(name):
    m = re.search(r"pub const " + name + r":", text)
    if not m:
        sys.exit(f"{name} not found")
    i = text.index("= [", m.end())
    start = i + 2  # the first '['
    depth = 0
    end = None
    for j in range(start, len(text)):
        if text[j] == "[":
            depth += 1
        elif text[j] == "]":
            depth -= 1
            if depth == 0:
                end = j
                break
    if end is None:
        sys.exit(f"{name}: unbalanced")
    body = text[start + 1 : end]
    if "Displacement" in body:
        pairs = re.findall(r"Displacement \{ tbl_id: (\d+), base: (\d+) \}", body)
        return [(int(a), int(b)) for a, b in pairs]
    if "u16" in body:
        return [int(v[:-3]) for v in re.findall(r"\d+u16", body)]
    return [int(v) for v in re.findall(r"\d+", body)]


COMMON_B1 = table("U8_COMMON_B1_TBL")
CC_B2 = table("U8_COMBINING_CLASS_B2_TBL")
CC_B3 = table("U8_COMBINING_CLASS_B3_TBL")
CC_B4 = table("U8_COMBINING_CLASS_B4_TBL")
DECOMP_B2 = table("U8_DECOMP_B2_TBL")
DECOMP_B3 = table("U8_DECOMP_B3_TBL")
DECOMP_B4 = table("U8_DECOMP_B4_TBL")
DECOMP_B4_16 = table("U8_DECOMP_B4_16BIT_TBL")
DECOMP_FINAL = table("U8_DECOMP_FINAL_TBL")
COMP_B1 = table("U8_COMPOSITION_B1_TBL")
COMP_B2 = table("U8_COMPOSITION_B2_TBL")
COMP_B3 = table("U8_COMPOSITION_B3_TBL")
COMP_B4 = table("U8_COMPOSITION_B4_TBL")
COMP_B4_16 = table("U8_COMPOSITION_B4_16BIT_TBL")
COMP_FINAL = table("U8_COMPOSITION_FINAL_TBL")

assert len(COMMON_B1) == 256
assert len(CC_B2) == 2 * 256 and len(CC_B3) == 9 * 256 and len(CC_B4) == 55 * 256


def ccc(b: bytes) -> int:
    if len(b) == 1:
        return 0  # C: sz == 1 → Starter
    if len(b) == 2:
        b1, b2, b3, b4 = 0, 0, b[0], b[1]
    elif len(b) == 3:
        b1, b2, b3, b4 = 0, b[0], b[1], b[2]
    else:
        b1, b2, b3, b4 = b
    x = COMMON_B1[b1]
    if x == 0xFF:
        return 0
    x = CC_B2[x * 256 + b2]
    if x == 0xFF:
        return 0
    x = CC_B3[x * 256 + b3]
    if x == 0xFF:
        return 0
    return CC_B4[x * 256 + b4]


checks = [
    (ccc(b"\xCC\x81"), 230, "ccc(U+0301)"),
    (ccc(b"\xCD\x83"), 230, "ccc(U+0343 double grave, 230 per Unicode data)"),
    (ccc(b"\xCD\x85"), 240, "ccc(U+0345 ypsilon, 240 per Unicode data)"),
    (ccc(b"\x61"), 0, "ccc('a')"),
    (ccc(b"\xE1\x84\x80"), 0, "ccc(Hangul jamo L, starter)"),
]
for got, want, what in checks:
    assert got == want, f"{what}: {got} != {want}"
    print(f"ok {what} = {got}")


def decomp(b: bytes) -> bytes:
    if len(b) == 2:
        b1, b2, b3, b4 = 0, 0, b[0], b[1]
    elif len(b) == 3:
        b1, b2, b3, b4 = 0, b[0], b[1], b[2]
    else:
        b1, b2, b3, b4 = b
    x = COMMON_B1[b1]
    if x == 0xFF:
        return b
    x = DECOMP_B2[x * 256 + b2]
    if x == 0xFF:
        return b
    tbl, base = DECOMP_B3[x * 256 + b3]
    if tbl == 0xFF:
        return b
    use16 = tbl >= 0x8000
    t = tbl - 0x8000 if use16 else tbl
    src = DECOMP_B4_16 if use16 else DECOMP_B4
    start, end = src[t * 257 + b4], src[t * 257 + b4 + 1]
    if start >= end:
        return b
    typ = DECOMP_FINAL[base + start]
    if typ == 0xF5:  # both: skip D displacement
        start += 1 + DECOMP_FINAL[base + start + 1]
    else:
        start += 1
    return bytes(DECOMP_FINAL[base + start : base + end])


got = decomp(b"\xC3\xA9")  # U+00E9 (é) → e + U+0301
assert got == b"\x65\xCC\x81", f"decomp(E9) = {got.hex()} != 65cc81"
print("ok decomp(U+00E9) = 65 cc81")
got = decomp(b"\xC3\xA1")  # U+00E1 (á) → a + U+0301
assert got == b"\x61\xCC\x81", f"decomp(E1) = {got.hex()} != 61cc81"
print("ok decomp(U+00E1) = 61 cc81")
got = decomp(b"\xC3\xA0")  # U+00E0 (à) → a + U+0300 (grave)
assert got == b"\x61\xCC\x80", f"decomp(E0) = {got.hex()} != 61cc80"
print("ok decomp(U+00E0) = 61 cc80")
got = decomp(b"\xE1\x84\x80")  # Hangul jamo: no decomposition
assert got == b"\xE1\x84\x80"
print("ok decomp(Hangul jamo L) = identity")


def find_comp(b: bytes):
    if len(b) == 1:
        b1, b2, b3, b4 = 0, 0, 0, b[0]
    elif len(b) == 2:
        b1, b2, b3, b4 = 0, 0, b[0], b[1]
    elif len(b) == 3:
        b1, b2, b3, b4 = 0, b[0], b[1], b[2]
    else:
        b1, b2, b3, b4 = b
    x = COMP_B1[b1]
    if x == 0xFF:
        return None
    x = COMP_B2[x * 256 + b2]
    if x == 0xFF:
        return None
    tbl, base = COMP_B3[x * 256 + b3]
    if tbl == 0xFF:
        return None
    use16 = tbl >= 0x8000
    t = tbl - 0x8000 if use16 else tbl
    src = COMP_B4_16 if use16 else COMP_B4
    start, end = src[t * 257 + b4], src[t * 257 + b4 + 1]
    if start >= end:
        return None
    return COMP_FINAL, base + start


def composite(entry, offset, mark: bytes) -> bytes | None:
    """Mirror the C `do_composition` per-pair match loop against `mark`."""
    p = offset
    C = entry[p]
    p += 1
    for _ in range(C):
        k = 0
        while k < len(mark):
            if entry[p] != mark[k]:
                break
            p += 1
            k += 1
        if k >= len(mark) and entry[p] == 0xF7:  # FIL_
            out = []
            while True:
                p += 1
                if entry[p] == 0xF7:
                    break
                out.append(entry[p])
            return bytes(out)
        # Mismatch: skip the rest of this mark, its F, the composite, its F.
        while entry[p] != 0xF7:
            p += 1
        p += 1
        while entry[p] != 0xF7:
            p += 1
        p += 1
    return None


# The composition entry is looked up on the *starter* alone (C
# `find_composition_start(uv, s + start[i], disp[i])`); the mark is matched
# against the entry's pairs in `do_composition`.
res = find_comp(b"\x61")  # starter 'a' + mark U+0301 → á (U+00E1)
assert res is not None, "no composition entry for 'a'"
entry, off = res
got = composite(entry, off, b"\xCC\x81")
assert got == b"\xC3\xA1", f"composite(a, 0301) = {got.hex()}"
print("ok compose(a + U+0301) = c3a1")

res = find_comp(b"\x65")  # starter 'e' + mark U+0301 → é (U+00E9)
assert res is not None, "no composition entry for 'e'"
entry, off = res
got = composite(entry, off, b"\xCC\x81")
assert got == b"\xC3\xA9", f"composite(e, 0301) = {got.hex()}"
print("ok compose(e + U+0301) = c3a9")

res = find_comp(b"\x61")  # starter 'a' + mark U+0300 → à (U+00E0)
got = composite(res[0], res[1], b"\xCC\x80")
assert got == b"\xC3\xA0", f"composite(a, 0300) = {got.hex()}"
print("ok compose(a + U+0300) = c3a0")

print("spot-checks passed")
