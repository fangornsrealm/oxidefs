#!/usr/bin/env python3
"""Generate `crates/oxidefs-zfs/src/zap/norm_data.rs` from the OpenZFS C
reference `include/sys/u8_textprep_data.h`.

The C header holds the Unicode 5.0.0 normalization data tables (combining
classes, canonical composition, canonical/compatibility decomposition, and
simple case conversion) that `module/unicode/u8_textprep.c` walks in a
b1 → b2 → b3 → b4 → final-table pattern. We do NOT hand-transcribe the
tables; this script parses the header deterministically and emits a
byte-stable Rust file of `pub const` arrays (the `no_std`-safe form).

Only the compiled-by-default slice is taken: each C table is declared
`[U8_UNICODE_LATEST + 1][...]` with the `U8_UNICODE_320` data behind
`#if 0` / `#ifdef`, so the active slice is the initializer text after the
last `#endif`.

Usage:  python3 tests/oracle/gen_norm_data.py
Idempotent: the output is a pure function of the header; re-running on an
unchanged header produces a byte-identical file.
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent  # project root
HDR = ROOT.parent / "include" / "sys" / "u8_textprep_data.h"
OUT = ROOT / "crates" / "oxidefs-zfs" / "src" / "zap" / "norm_data.rs"

# (table name, element type, dims without the leading uv dimension).
# Dims are exactly as declared in the header (the `U8_UNICODE_LATEST + 1`
# leading dimension is dropped: the active slice is always index 0).
TABLES = [
    ("u8_common_b1_tbl", "u8", [256]),
    ("u8_combining_class_b2_tbl", "u8", [2, 256]),
    ("u8_combining_class_b3_tbl", "u8", [9, 256]),
    ("u8_combining_class_b4_tbl", "u8", [55, 256]),
    ("u8_composition_b1_tbl", "u8", [256]),
    ("u8_composition_b2_tbl", "u8", [1, 256]),
    ("u8_composition_b3_tbl", "disp", [5, 256]),
    ("u8_composition_b4_tbl", "u8", [41, 257]),
    ("u8_composition_b4_16bit_tbl", "u16", [5, 257]),
    ("u8_composition_final_tbl", "u8", [6623]),
    ("u8_decomp_b2_tbl", "u8", [2, 256]),
    ("u8_decomp_b3_tbl", "disp", [8, 256]),
    ("u8_decomp_b4_tbl", "u8", [118, 257]),
    ("u8_decomp_b4_16bit_tbl", "u16", [30, 257]),
    ("u8_decomp_final_tbl", "u8", [19370]),
    ("u8_case_common_b2_tbl", "u8", [2, 256]),
    ("u8_tolower_b3_tbl", "disp", [5, 256]),
    ("u8_tolower_b4_tbl", "u8", [36, 257]),
    ("u8_tolower_final_tbl", "u8", [2299]),
    ("u8_toupper_b3_tbl", "disp", [5, 256]),
    ("u8_toupper_b4_tbl", "u8", [39, 257]),
    ("u8_toupper_final_tbl", "u8", [2318]),
]

C_TYPES = {"u8": "uchar_t", "u16": "uint16_t", "disp": "u8_displacement_t"}
# Hex before decimal so `0x8000` is one token; braces and the `N_`/`FIL_`
# macros before the number alternatives.
TOKEN = re.compile(r"\{|\}|N_|FIL_|0[xX][0-9a-fA-F]+|\d+")
VALS = {"N_": 0xFF, "FIL_": 0xF7}
PER_LINE = 16


def strip_comments(text: str) -> str:
    """Drop C comments (initializers may carry them; their digits must not
    be tokenized as values)."""
    text = re.sub(r"/\*.*?\*/", " ", text, flags=re.S)
    text = re.sub(r"//[^\n]*", " ", text)
    return text


def to_val(t: str) -> int:
    if t in VALS:
        return VALS[t]
    if t.startswith("0x") or t.startswith("0X"):
        return int(t, 16)
    return int(t)


def initializer_block(text: str, name: str) -> str:
    """The text between the table initializer's outer braces (exclusive)."""
    m = re.search(r"static\s+const\s+[\w]+\s+" + name + r"\b", text)
    if not m:
        sys.exit(f"table {name} not found in header")
    eq = text.index("=", m.end())
    open_b = text.index("{", eq)
    depth = 0
    for i in range(open_b, len(text)):
        c = text[i]
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return text[open_b + 1 : i]
    sys.exit(f"unbalanced initializer for {name}")


def active_slice(block: str) -> str:
    """The active (Unicode 5.0.0) slice: the text after the last `#endif`."""
    end = block.rfind("#endif")
    return block[end + len("#endif") :] if end != -1 else block


def parse_values(block: str, elem: str, name: str, expected: int):
    """Parse the initializer into a flat value list.

    The initializer is a brace-nested initializer list (version slice → rows
    → displacement pairs). We parse it with a tiny recursive-descent walk and
    flatten: scalar tables yield their numbers in order; displacement tables
    yield their `(tbl_id, base)` pairs in order (the row grouping is
    irrelevant to the flattened `expected` count).
    """
    toks = TOKEN.findall(strip_comments(block))
    pos = 0

    def parse_block():
        nonlocal pos
        assert toks[pos] == "{", f"{name}: expected `{{` at token {pos}: {toks[pos]!r}"
        pos += 1
        out = []
        while True:
            t = toks[pos]
            if t == "}":
                pos += 1
                return out
            if t == ",":
                pos += 1
                continue
            if t == "{":
                out.append(parse_block())
                continue
            out.append(to_val(t))
            pos += 1

    def flatten(v, acc):
        if isinstance(v, list):
            for x in v:
                flatten(x, acc)
        else:
            acc.append(v)

    if elem == "disp":
        tree = parse_block()
        pairs = []
        for row in tree:
            for p in row:
                if not isinstance(p, list) or len(p) != 2:
                    sys.exit(f"{name}: malformed displacement pair {p!r}")
                pairs.append((p[0], p[1]))
    else:
        tree = parse_block()
        pairs = []
        flatten(tree, pairs)
    if len(pairs) != expected:
        sys.exit(f"{name}: parsed {len(pairs)} values, expected {expected}")
    return pairs


def fmt_elem(elem: str, v) -> str:
    if elem == "disp":
        return f"Displacement {{ tbl_id: {v[0]}, base: {v[1]} }}"
    if elem == "u16":
        return f"{v}u16"
    return str(v)


def fmt_row(chunk, elem: str, indent: str) -> str:
    """One innermost row, `PER_LINE` values per line; every line carries a
    trailing comma (valid Rust array syntax)."""
    lines = []
    for i in range(0, len(chunk), PER_LINE):
        lines.append(
            indent + ", ".join(fmt_elem(elem, v) for v in chunk[i : i + PER_LINE]) + ","
        )
    return "\n".join(lines)


def emit_array(name: str, elem: str, dims, values) -> str:
    """Emit a `pub const` declaration nested to `dims` (max 2 dims)."""
    if len(dims) == 1:
        width = dims[0]
        body = "\n".join(
            fmt_row(values[i : i + PER_LINE], elem, "    ") for i in range(0, len(values), PER_LINE)
        )
        return f"pub const {name}: [{rust_type(elem)}; {width}] = [\n{body}\n];\n"

    outer, inner = dims
    rows = []
    for i in range(0, len(values), inner):
        row = values[i : i + inner]
        body = "\n".join(fmt_row(row[j : j + PER_LINE], elem, "        ") for j in range(0, len(row), PER_LINE))
        rows.append(f"    [\n{body}\n    ]")
    t = rust_type(elem)
    return (
        f"pub const {name}: [[{t}; {inner}]; {outer}] = [\n"
        + ",\n".join(rows)
        + "\n];\n"
    )


def rust_type(elem: str) -> str:
    return {"u8": "u8", "u16": "u16", "disp": "Displacement"}[elem]


def main() -> None:
    text = HDR.read_text()
    body = []
    for name, elem, dims in TABLES:
        expected = 1
        for d in dims:
            expected *= d
        block = active_slice(initializer_block(text, name))
        values = parse_values(block, elem, name, expected)
        dims_doc = " x ".join(map(str, dims))
        if elem == "disp":
            body.append(f"/// `{name}[{dims_doc}]` — `u8_displacement_t` (`tbl_id`, `base`) walk table.")
        else:
            body.append(f"/// `{name}[{dims_doc}]` walk table ({rust_type(elem)}).")
        body.append(emit_array(name.upper(), elem, dims, values))
        body.append("")

    header = [
        "// SPDX-License-Identifier: MIT OR Apache-2.0",
        "//",
        "// GENERATED FILE — do not edit by hand.",
        "// Generated by `tests/oracle/gen_norm_data.py` from the OpenZFS C",
        f"// reference header `{HDR.relative_to(ROOT.parent)}`.",
        "//",
        "// The tables are the Unicode 5.0.0 normalization data (the active",
        "// `U8_UNICODE_LATEST` slice of the C header) that the C reader",
        "// `module/unicode/u8_textprep.c` walks: combining classes,",
        "// canonical composition, canonical / compatibility decomposition,",
        "// and simple case conversion. The layout mirrors the C b1 → b2 →",
        "// b3 → b4 → final-table walk exactly.",
        "",
        "/// A `u8_displacement_t` pair: the b4-table id and the final-table",
        "/// base offset (C `u8_textprep_data.h`).",
        "#[derive(Debug, Clone, Copy, PartialEq, Eq)]",
        "pub struct Displacement {",
        "    /// The b4-table id (may carry the `0x8000` 16-bit-table bit).",
        "    pub tbl_id: u16,",
        "    /// The base offset into the final table.",
        "    pub base: u16,",
        "}",
        "",
    ]

    content = "\n".join(header + body).rstrip("\n") + "\n"
    old = OUT.read_text() if OUT.exists() else None
    if old != content:
        OUT.parent.mkdir(parents=True, exist_ok=True)
        OUT.write_text(content)
        print(f"wrote {OUT} ({len(content)} bytes)")
    else:
        print(f"unchanged {OUT} ({len(content)} bytes)")


if __name__ == "__main__":
    main()
