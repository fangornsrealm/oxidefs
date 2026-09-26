#!/usr/bin/env python3
"""Regenerate the C-oracle golden artifacts (43-plan §6 layer 2, §9 green gate).

Compiles and runs the standalone C oracles in ``tests/oracle/`` and rewrites the
Rust golden modules + the hex vector files from their output:

  * ``fletcher2_golden.c``  ->  the ``FLETCHER2_VECTORS`` table in
      ``crates/oxidefs-zfs/src/chksum/golden_vectors.rs``
      (the section after the ``pub const FLETCHER2_VECTORS`` marker, byte-for-byte).
  * ``aes192_gcm_golden.c`` ->  ``tests/oracle/golden/aes192_gcm_512.hex``
      (one line, ``ciphertext || mac``, from the oracle's stdout).
  * ``ccm_golden.c``        ->  ``tests/oracle/golden/ccm{128,192,256}_512.hex``
      (the AAD-bound vectors — written by the oracle *itself*, run from the
      repo root) and ``tests/oracle/golden/ccm{128,192,256}_noadad_512.hex``
      (the no-AAD cross-check axis, captured from the oracle's stdout).

zstd is intentionally **not** regenerated here: ``tests/oracle/zstd_golden.c``
depends on the system ``libzstd`` and the ``no_std`` zstd codec (T4b/T4c) is
deferred, so it stays out of the golden gate.

Usage::

    make golden          # regenerate, then assert (git diff --exit-code)
    python3 tests/oracle/generate_golden.py   # regenerate only

Each C oracle self-checks against a published reference vector before emitting
anything and aborts non-zero on a mismatch, so a corrupted compiler/openssl can
never pin a bad vector. The ``FLETCHER2_VECTORS`` table is rewritten only from
the oracle's stdout — the surrounding boilerplate (comment, ``FLETCHER2_INPUT_
LEN``, ``fletcher2_input_byte``, the struct) is left untouched, so the output is
byte-identical to the committed file whenever the C reference is unchanged.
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

# The marker that starts the auto-generated fletcher-2 table. Everything before
# it (the comment block, the `FLETCHER2_INPUT_LEN` const, `fletcher2_input_byte`,
# and the `Fletcher2Vector` struct) is static and left untouched.
F2_MARKER = "pub const FLETCHER2_VECTORS: &[Fletcher2Vector] = &["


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


# ── fletcher-2 → the FLETCHER2_VECTORS table ──────────────────────────────
def regen_fletcher2(stdout: str) -> int:
    pat = re.compile(r"^len=(\d+) native=([0-9a-f]{64}) byteswap=([0-9a-f]{64})\s*$")
    vecs: list[tuple[int, str, str]] = []
    for line in stdout.splitlines():
        m = pat.match(line.strip())
        if m:
            vecs.append((int(m.group(1)), m.group(2), m.group(3)))
    if not vecs:
        die("no fletcher-2 vectors parsed from the C oracle output")

    def fmt(hexc: str) -> str:
        # 32 bytes (64 hex chars) as two lines of 16 `0xNN,` entries.
        lines = []
        for i in range(0, 64, 32):  # 32-char (16-byte) chunks
            chunk = hexc[i : i + 32]
            bytes_ = [chunk[j : j + 2] for j in range(0, 32, 2)]
            lines.append("            " + " ".join("0x" + b + "," for b in bytes_))
        return "\n".join(lines)

    content = GOLDEN_VECTORS_RS.read_text()
    if F2_MARKER not in content:
        die(f"fletcher-2 marker not found in {GOLDEN_VECTORS_RS}")
    idx = content.index(F2_MARKER)
    prefix = content[:idx]

    entries = []
    for ln, nat, bsw in vecs:
        entry = [
            "    Fletcher2Vector {",
            f"        len: {ln},",
            "        native: [",
            fmt(nat),
            "        ],",
            "        byteswap: [",
            fmt(bsw),
            "        ],",
            "    },",
        ]
        entries.append("\n".join(entry))
    body = "\n".join(entries) + "\n];\n"

    GOLDEN_VECTORS_RS.write_text(prefix + F2_MARKER + "\n" + body)
    return len(vecs)


# ── AES-192-GCM → aes192_gcm_512.hex ───────────────────────────────────────
def regen_aes192_gcm(stdout: str) -> None:
    line = next(
        (ln.strip() for ln in stdout.splitlines() if ln.strip()),
        "",
    )
    line = re.sub(r"[^0-9a-f]", "", line)
    if len(line) != 1056:  # 512-byte CT + 16-byte MAC = 528 bytes = 1056 hex
        die(f"aes192_gcm: expected 1056 hex chars, got {len(line)}")
    write_hex(GOLDEN_DIR / "aes192_gcm_512.hex", line)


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


def main() -> None:
    cc = find_cc()
    with tempfile.TemporaryDirectory(prefix="oxidefs_golden_") as tmp:
        tmp = Path(tmp)

        # fletcher-2 (no external deps)
        f2 = tmp / "fletcher2_golden"
        compile_cc(cc, ORACLE_DIR / "fletcher2_golden.c", f2, [])
        n = regen_fletcher2(run_bin(f2, ROOT))
        print(f"fletcher-2: {n} vectors -> {GOLDEN_VECTORS_RS.relative_to(ROOT)}")

        # AES-192-GCM (OpenSSL EVP)
        gcm = tmp / "aes192_gcm_golden"
        compile_cc(cc, ORACLE_DIR / "aes192_gcm_golden.c", gcm, ["-lcrypto"])
        regen_aes192_gcm(run_bin(gcm, ROOT))
        print("aes-192-gcm: -> tests/oracle/golden/aes192_gcm_512.hex")

        # AES-CCM (OpenSSL AES-ECB; writes ccm{128,192,256}_512.hex from ROOT)
        ccm = tmp / "ccm_golden"
        compile_cc(cc, ORACLE_DIR / "ccm_golden.c", ccm, ["-lcrypto"])
        regen_ccm(run_bin(ccm, ROOT))
        print(
            "aes-{128,192,256}-ccm: -> tests/oracle/golden/ccm{size}_{512,noadad_512}.hex"
        )

    print("golden regeneration complete (zstd excluded — T4b/T4c deferred)")


if __name__ == "__main__":
    main()
