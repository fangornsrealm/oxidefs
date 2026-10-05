#!/usr/bin/env python3
"""Regenerate the C-oracle golden artifacts (43-plan §6 layer 2, §9 green gate).

Compiles and runs the standalone C oracles in ``tests/oracle/`` and rewrites
the Rust golden tables + the vector files from their output:

  * ``fletcher2_golden.c``   ->  the ``FLETCHER2_VECTORS`` table in
      ``crates/oxidefs-zfs/src/chksum/golden_vectors.rs`` (the table itself,
      from its marker to its closing ``];``; the static boilerplate between
      the two tables — the f4 comment block and ``Fletcher4Vector`` struct —
      is preserved).
  * ``fletcher4_golden.c``   ->  the ``FLETCHER4_VECTORS`` table (from the
      ``FLETCHER4_VECTORS`` marker to EOF) over the *same* shared
      deterministic input (90-register §3.1).
  * ``aes_gcm_golden.c``     ->  ``tests/oracle/golden/aes{128,192,256}_gcm_512.hex``
      (one line each, ``ciphertext || mac``; the AES-192 file is byte-
      identical to the retired ``aes192_gcm_golden.c`` output — 90-register
      §3.6).
  * ``ccm_golden.c``         ->  ``tests/oracle/golden/ccm{128,192,256}_512.hex``
      (the AAD-bound vectors — written by the oracle *itself*, run from the
      repo root) and ``tests/oracle/golden/ccm{128,192,256}_noadad_512.hex``
      (the no-AAD cross-check axis, captured from the oracle's stdout).
  * ``zle_golden.c``         ->  ``tests/oracle/golden/zle.txt`` (90-register
      §3.3): the ``name/slen/clen/compressed`` lines, verbatim.
  * ``lzjb_golden.c``        ->  ``tests/oracle/golden/lzjb.txt`` (90-register
      §3.4): same shape.
  * ``gzip_golden.c``        ->  ``tests/oracle/golden/gzip.txt`` (90-register
      §3.5): same shape, plus the ``level=`` column.
  * ``hkdf_keywrap_golden.c``->  ``tests/oracle/golden/hkdf_keywrap.txt``
      (90-register §3.7): the ``hkdf=`` / ``derive=`` / ``keywrap ...``
      lines, verbatim.
  * ``eck_golden.c``         ->  ``tests/oracle/golden/eck.txt`` (90-register
      §3.8): the ``len= cksum= trailer=`` line, verbatim.

zstd is intentionally **not** regenerated here: ``tests/oracle/zstd_golden.c``
depends on the system ``libzstd`` and the ``no_std`` zstd codec (T4b/T4c) is
deferred, so it stays out of the golden gate (the ``zstd_oracle`` integration
test pins it instead).

Usage::

    make golden          # regenerate, then assert (git diff --exit-code)
    python3 tests/oracle/generate_golden.py   # regenerate only

Each C oracle self-checks against a published reference vector before
emitting anything and aborts non-zero on a mismatch, so a corrupted
compiler/openssl can never pin a bad vector. The Rust golden tables are
rewritten only from the oracles' stdout — the surrounding boilerplate
(comments, the input formula, the structs) is left untouched, so the output
is byte-identical to the committed files whenever the C reference is
unchanged.
"""

from __future__ import annotations

import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

# ── locations (relative to this file: tests/oracle/generate_golden.py) ──
ROOT = Path(__file__).resolve().parents[2]
ORACLE_DIR = ROOT / "tests" / "oracle"
GOLDEN_DIR = ORACLE_DIR / "golden"
GOLDEN_VECTORS_RS = (
    ROOT / "crates" / "oxidefs-zfs" / "src" / "chksum" / "golden_vectors.rs"
)

# The markers that start the auto-generated fletcher tables in
# golden_vectors.rs. Everything before a marker (the comment block, the
# `FLETCHER2_INPUT_LEN` const, `fletcher2_input_byte`, the structs) is static
# and left untouched. The f2 regen is bounded to `[F2_MARKER, the table-`
# closing `];`]` and the f4 regen to `[F4_MARKER, EOF)` — regenerating one
# table never disturbs the other, nor the static boilerplate (the f4 comment
# block + `Fletcher4Vector` struct) that sits between the two tables.
F2_MARKER = "pub const FLETCHER2_VECTORS: &[Fletcher2Vector] = &["
F4_MARKER = "pub const FLETCHER4_VECTORS: &[Fletcher4Vector] = &["


def die(msg: str) -> None:
    print(f"generate_golden: {msg}", file=sys.stderr)
    sys.exit(1)


def find_cc() -> str:
    for cand in ("cc", "gcc", "clang"):
        p = shutil.which(cand)
        if p:
            return p
    die("no C compiler found (tried cc, gcc, clang)")
    return ""  # unreachable


def compile_cc(cc: str, src: Path, out: Path, extra: list[str]) -> None:
    cmd = [cc, "-O2", str(src), "-o", str(out), *extra]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        die(f"compiling {src.name} failed:\n{r.stderr}")


def run_bin(path: Path, cwd: Path) -> str:
    r = subprocess.run([str(path)], capture_output=True, text=True, cwd=str(cwd))
    if r.returncode != 0:
        die(
            f"running {path.name} failed (rc={r.returncode}):\n"
            f"--- stdout ---\n{r.stdout}--- stderr ---\n{r.stderr}"
        )
    return r.stdout


def write_hex(path: Path, hexline: str) -> None:
    if len(hexline) % 2 or not re.fullmatch(r"[0-9a-f]+", hexline):
        die(f"{path.name}: invalid hex ({len(hexline)} chars)")
    path.write_text(hexline + "\n")


def write_lines(path: Path, lines: list[str]) -> None:
    path.write_text("\n".join(lines) + "\n")


# ── fletcher-2 / fletcher-4 → the FLETCHER2/FLETCHER4_VECTORS tables ─────
def parse_fletcher(stdout: str) -> list[tuple[int, str, str]]:
    pat = re.compile(r"^len=(\d+) native=([0-9a-f]{64}) byteswap=([0-9a-f]{64})\s*$")
    vecs = [
        (int(m.group(1)), m.group(2), m.group(3))
        for m in (pat.match(line.strip()) for line in stdout.splitlines())
        if m
    ]
    if not vecs:
        die("no fletcher vectors parsed from the C oracle output")
    return vecs


def fmt_digest(hexc: str) -> str:
    # 32 bytes (64 hex chars) as two lines of 16 `0xNN,` entries.
    lines = []
    for i in range(0, 64, 32):  # 32-char (16-byte) chunks
        chunk = hexc[i : i + 32]
        bytes_ = [chunk[j : j + 2] for j in range(0, 32, 2)]
        lines.append("            " + " ".join("0x" + b + "," for b in bytes_))
    return "\n".join(lines)


def table_body(struct: str, vecs: list[tuple[int, str, str]]) -> str:
    entries = []
    for ln, nat, bsw in vecs:
        entry = [
            f"    {struct} {{",
            f"        len: {ln},",
            "        native: [",
            fmt_digest(nat),
            "        ],",
            "        byteswap: [",
            fmt_digest(bsw),
            "        ],",
            "    },",
        ]
        entries.append("\n".join(entry))
    return "\n".join(entries) + "\n];\n"


def golden_vector_section() -> tuple[int, int]:
    content = GOLDEN_VECTORS_RS.read_text()
    if F2_MARKER not in content or F4_MARKER not in content:
        die(f"fletcher-2/fletcher-4 marker not found in {GOLDEN_VECTORS_RS}")
    i2, i4 = content.index(F2_MARKER), content.index(F4_MARKER)
    if i2 >= i4:
        die("fletcher-2 marker must precede the fletcher-4 marker")
    return i2, i4


def regen_fletcher2(stdout: str) -> int:
    vecs = parse_fletcher(stdout)
    i2, _ = golden_vector_section()  # sanity: both markers present, f2 first
    content = GOLDEN_VECTORS_RS.read_text()
    # Bound the rewrite to the f2 table itself: from the marker to its
    # closing `];`]` line. The region between the f2 table and the F4 marker
    # (the f4 comment block + `Fletcher4Vector` struct) is static boilerplate
    # and must survive an f2 regen. (`"\n];\n"` is 4 chars, so the preserved
    # tail starts at `end + 4` — one more and every run would eat the first
    # character of the following line.)
    end = content.index("\n];\n", i2)
    GOLDEN_VECTORS_RS.write_text(
        content[:i2] + F2_MARKER + "\n" + table_body("Fletcher2Vector", vecs) + content[end + 4 :]
    )
    return len(vecs)


def regen_fletcher4(stdout: str) -> int:
    vecs = parse_fletcher(stdout)
    _, i4 = golden_vector_section()
    content = GOLDEN_VECTORS_RS.read_text()
    GOLDEN_VECTORS_RS.write_text(
        content[:i4] + F4_MARKER + "\n" + table_body("Fletcher4Vector", vecs)
    )
    return len(vecs)


# ── AES-{128,192,256}-GCM → aes{size}_gcm_512.hex ─────────────────────────
def regen_aes_gcm(stdout: str) -> None:
    pat = re.compile(r"^cipher=aes(\d+)_gcm ct=([0-9a-f]{1024}) mac=([0-9a-f]{32})\s*$")
    got: dict[int, str] = {}
    for line in stdout.splitlines():
        m = pat.match(line.strip())
        if m:
            got[int(m.group(1))] = m.group(2) + m.group(3)
    if set(got) != {128, 192, 256}:
        die(f"aes_gcm: expected all of 128/192/256, got {sorted(got)}")
    for size, hexline in sorted(got.items()):
        write_hex(GOLDEN_DIR / f"aes{size}_gcm_512.hex", hexline)


# ── AES-CCM → ccm{size}_512.hex (oracle-written) + ccm{size}_noadad_512.hex ─
def regen_ccm(stdout: str) -> None:
    ct_pat = re.compile(r"no-AAD CT\s*:\s*([0-9a-f]+)")
    mac_pat = re.compile(r"no-AAD MAC\s*:\s*([0-9a-f]+)")
    cts = [m.group(1) for m in ct_pat.finditer(stdout)]
    macs = [m.group(1) for m in mac_pat.finditer(stdout)]
    if len(cts) != 3 or len(macs) != 3:
        die(f"ccm: expected 3 CT + 3 MAC lines, got {len(cts)} CT, {len(macs)} MAC")

    for size, ct, mac in zip((128, 192, 256), cts, macs):
        if len(ct) != 1024 or len(mac) != 32:
            die(f"ccm{size}: expected 1024 CT + 32 MAC hex, got {len(ct)}/{len(mac)}")
        # ccm{size}_512.hex is written by the oracle itself (run from ROOT);
        # here we only capture the no-AAD cross-check axis from stdout.
        write_hex(GOLDEN_DIR / f"ccm{size}_noadad_512.hex", ct + mac)


# ── compression oracles → golden/{zle,lzjb,gzip}.txt (stdout, verbatim) ───
def regen_codec(stdout: str, fname: str, want: list[str], level: bool) -> int:
    # Each oracle line is `name=<token> [level=<L>] slen=<N> (clen=<M>
    # compressed=<hex> | stored=1)`. Keep the lines verbatim (the Rust tests
    # parse them) and require exactly the canonical vector set, in order.
    lines = [ln.strip() for ln in stdout.splitlines() if ln.strip()]
    names = []
    for line in lines:
        kv = {}
        for tok in line.split():
            k, _, v = tok.partition("=")
            if not _:
                die(f"{fname}: malformed oracle token {tok!r} in {line!r}")
            kv[k] = v
        if kv.get("name") not in want or "slen" not in kv:
            die(f"{fname}: unexpected oracle line: {line!r}")
        if level and "level" not in kv:
            die(f"{fname}: missing level= in {line!r}")
        names.append(kv["name"])
    if names != want:
        die(f"{fname}: expected vectors {want}, got {names}")
    write_lines(GOLDEN_DIR / fname, lines)
    return len(lines)


# ── HKDF/key-wrapping oracle → golden/hkdf_keywrap.txt (stdout, verbatim) ─
def regen_hkdf_keywrap(stdout: str) -> None:
    lines = [ln.strip() for ln in stdout.splitlines() if ln.strip()]
    hkdf = next((l for l in lines if l.startswith("hkdf=")), None)
    derive = next((l for l in lines if l.startswith("derive=")), None)
    keywrap = next((l for l in lines if l.startswith("keywrap ")), None)
    if not (hkdf and derive and keywrap):
        die("hkdf_keywrap: expected hkdf=, derive= and keywrap lines")
    if not re.fullmatch(r"hkdf=[0-9a-f]{84}", hkdf):
        die(f"hkdf_keywrap: bad hkdf line: {hkdf[:48]}...")
    if not re.fullmatch(r"derive=[0-9a-f]{64}", derive):
        die(f"hkdf_keywrap: bad derive line: {derive[:48]}...")
    if not re.fullmatch(
        r"keywrap iv=[0-9a-f]{24} aad=[0-9a-f]{48} "
        r"pt=[0-9a-f]{192} ct=[0-9a-f]{192} mac=[0-9a-f]{32}",
        keywrap,
    ):
        die(f"hkdf_keywrap: bad keywrap line: {keywrap[:48]}...")
    write_lines(GOLDEN_DIR / "hkdf_keywrap.txt", [hkdf, derive, keywrap])


# ── ECK trailer oracle → golden/eck.txt (stdout, verbatim) ────────────────
def regen_eck(stdout: str) -> None:
    lines = [ln.strip() for ln in stdout.splitlines() if ln.strip()]
    if len(lines) != 1 or not re.fullmatch(
        r"len=512 cksum=[0-9a-f]{64} trailer=[0-9a-f]{80}", lines[0]
    ):
        die(f"eck: unexpected oracle output: {lines!r}")
    write_lines(GOLDEN_DIR / "eck.txt", lines)


def main() -> None:
    cc = find_cc()
    with tempfile.TemporaryDirectory(prefix="oxidefs_golden_") as tmp:
        tmp = Path(tmp)

        # fletcher-2 / fletcher-4 (no external deps; shared input formula)
        f2 = tmp / "fletcher2_golden"
        compile_cc(cc, ORACLE_DIR / "fletcher2_golden.c", f2, [])
        n = regen_fletcher2(run_bin(f2, ROOT))
        print(f"fletcher-2: {n} vectors -> {GOLDEN_VECTORS_RS.relative_to(ROOT)}")

        f4 = tmp / "fletcher4_golden"
        compile_cc(cc, ORACLE_DIR / "fletcher4_golden.c", f4, [])
        n = regen_fletcher4(run_bin(f4, ROOT))
        print(f"fletcher-4: {n} vectors -> {GOLDEN_VECTORS_RS.relative_to(ROOT)}")

        # AES-GCM, all three key sizes (OpenSSL EVP)
        gcm = tmp / "aes_gcm_golden"
        compile_cc(cc, ORACLE_DIR / "aes_gcm_golden.c", gcm, ["-lcrypto"])
        regen_aes_gcm(run_bin(gcm, ROOT))
        print("aes-{128,192,256}-gcm: -> tests/oracle/golden/aes{128,192,256}_gcm_512.hex")

        # AES-CCM (OpenSSL AES-ECB; writes ccm{128,192,256}_512.hex from ROOT)
        ccm = tmp / "ccm_golden"
        compile_cc(cc, ORACLE_DIR / "ccm_golden.c", ccm, ["-lcrypto"])
        regen_ccm(run_bin(ccm, ROOT))
        print(
            "aes-{128,192,256}-ccm: -> tests/oracle/golden/ccm{size}_{512,noadad_512}.hex"
        )

        # Compression oracles (zle/lzjb have no external deps; gzip needs zlib)
        zle = tmp / "zle_golden"
        compile_cc(cc, ORACLE_DIR / "zle_golden.c", zle, [])
        regen_codec(
            run_bin(zle, ROOT),
            "zle.txt",
            ["zeros_abcd", "zero_boundary", "fourk_zeroheavy"],
            level=False,
        )
        print("zle: -> tests/oracle/golden/zle.txt")

        lzjb = tmp / "lzjb_golden"
        compile_cc(cc, ORACLE_DIR / "lzjb_golden.c", lzjb, [])
        regen_codec(run_bin(lzjb, ROOT), "lzjb.txt", ["repetitive_4k", "abcabc_2k"], level=False)
        print("lzjb: -> tests/oracle/golden/lzjb.txt")

        gzip = tmp / "gzip_golden"
        compile_cc(cc, ORACLE_DIR / "gzip_golden.c", gzip, ["-lz"])
        regen_codec(run_bin(gzip, ROOT), "gzip.txt", ["hello6", "a10", "fox765"], level=True)
        print("gzip: -> tests/oracle/golden/gzip.txt")

        # Key derivation + key wrapping (OpenSSL 3.x EVP_KDF / EVP GCM)
        hk = tmp / "hkdf_keywrap_golden"
        compile_cc(cc, ORACLE_DIR / "hkdf_keywrap_golden.c", hk, ["-lcrypto"])
        regen_hkdf_keywrap(run_bin(hk, ROOT))
        print("hkdf/keywrap: -> tests/oracle/golden/hkdf_keywrap.txt")

        # ECK trailer (no external deps)
        eck = tmp / "eck_golden"
        compile_cc(cc, ORACLE_DIR / "eck_golden.c", eck, [])
        regen_eck(run_bin(eck, ROOT))
        print("eck: -> tests/oracle/golden/eck.txt")

    print("golden regeneration complete (zstd excluded — T4b/T4c deferred)")


if __name__ == "__main__":
    main()
