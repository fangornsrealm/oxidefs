"""Shared record-envelope codec + mask for the userspace-kernel harness.

The Python twin of `oxidefs-core::cabi_fields` (the canonical request/response
record envelope pinned by 70_PLAN §4.1/§4.2).  The two implementations agree
byte-for-byte: the same little-endian field layout, the same CRC-32 (IEEE/zlib)
scope (everything before the final 4 bytes), and — critically — the same
volatile-key mask set (03_PLAN §3 / 70_PLAN §5.3) so the L1 Rust harness
(`userspace.rs::mask`) and the L2 comparator (`mask_compare.py`) share one
notion of "equal".

Used by `mask_compare.py` (Strategy A masked comparator) and `decode_resp.py`
(Strategy B decoder) — the shared envelope codec + mask for the harness.
"""
from __future__ import annotations

import struct
import zlib

# ── Envelope constants (must match oxidefs-core::cabi_fields) ────────────────
RECORD_MAGIC = 0x4F46_5352          # "OSR" + 'R' = OxideFS Record
RECORD_VERSION = 1
FLAG_XDR = 0x0001                   # flags bit0: payload is XDR (else native/JSON)

# The standard volatile-key mask set (03_PLAN §3 / 70_PLAN §5.3). MUST stay
# identical to `MASK_KEYS` in crates/oxidefs-fuse/tests/userspace.rs.
MASK_KEYS = {
    "guid",
    "uuid",
    "hstime",
    "creation_time",
    "hostid",
    "serial",
    "txg",
    "max_txg",
    "scrub_count",
    "last_scrub",
    "path",
}

# IocCmd::ALL (oxidefs-ioctl/src/lib.rs). 43 unique ioctl codes across 44
# variants; 0x5a55 is shared by VdevGetProp and VdevGetProps.
IOC_CMD_NAMES = {
    0x5A00: "PoolCreate",
    0x5A01: "PoolDestroy",
    0x5A02: "PoolImport",
    0x5A03: "PoolExport",
    0x5A04: "PoolConfigs",
    0x5A05: "PoolStats",
    0x5A06: "PoolTryImport",
    0x5A07: "PoolScan",
    0x5A08: "PoolFreeze",
    0x5A09: "PoolUpgrade",
    0x5A0A: "PoolGetHistory",
    0x5A0B: "VdevAdd",
    0x5A0C: "VdevRemove",
    0x5A0D: "VdevSetState",
    0x5A0E: "VdevAttach",
    0x5A0F: "VdevDetach",
    0x5A10: "VdevSetPath",
    0x5A11: "VdevSetFru",
    0x5A12: "ObjsetStats",
    0x5A13: "ObjsetZplProps",
    0x5A14: "DatasetListNext",
    0x5A15: "SnapshotListNext",
    0x5A16: "SetProp",
    0x5A17: "Create",
    0x5A18: "Destroy",
    0x5A19: "Rollback",
    0x5A1A: "Rename",
    0x5A1B: "Receive",
    0x5A1C: "Send",
    0x5A23: "Snapshot",
    0x5A26: "PoolSetProps",
    0x5A27: "PoolGetProps",
    0x5A2B: "InheritProp",
    0x5A37: "TmpSnapshot",
    0x5A38: "ObjToStats",
    0x5A3A: "SpaceSnaps",
    0x5A3B: "DestroySnaps",
    0x5A3E: "SendProgress",
    0x5A40: "SendNew",
    0x5A41: "SendSpace",
    0x5A42: "Clone",
    0x5A55: "VdevGetProp/VdevGetProps",
    0x5A57: "PoolScrub",
}

# A small errno symbol table (the values the L1/L2 surface actually produces).
ERRNO_NAMES = {
    0: "OK",
    2: "ENOENT",
    16: "EBUSY",
    17: "EEXIST",
    22: "EINVAL",
    38: "ENOSYS",
    70: "ELOOP",
    95: "EOPNOTSUPP",
    97: "ENOTTY",
}


class RecordError(Exception):
    """A record envelope is malformed (bad magic/version/CRC, truncation)."""


# ── Typed little-endian readers ──────────────────────────────────────────────
def _u8(buf, pos, where):
    if pos + 1 > len(buf):
        raise RecordError(f"truncated at {where}")
    return buf[pos], pos + 1


def _u16(buf, pos, where):
    if pos + 2 > len(buf):
        raise RecordError(f"truncated at {where}")
    return struct.unpack_from("<H", buf, pos)[0], pos + 2


def _u32(buf, pos, where):
    if pos + 4 > len(buf):
        raise RecordError(f"truncated at {where}")
    return struct.unpack_from("<I", buf, pos)[0], pos + 4


def _i32(buf, pos, where):
    if pos + 4 > len(buf):
        raise RecordError(f"truncated at {where}")
    return struct.unpack_from("<i", buf, pos)[0], pos + 4


def _u64(buf, pos, where):
    if pos + 8 > len(buf):
        raise RecordError(f"truncated at {where}")
    return struct.unpack_from("<Q", buf, pos)[0], pos + 8


def _header(buf, where):
    if len(buf) < 12:
        raise RecordError(f"too short for {where} header")
    magic, p = _u32(buf, 0, f"{where}.magic")
    if magic != RECORD_MAGIC:
        raise RecordError(
            f"bad magic at {where}: 0x{magic:08x} (expected 0x{RECORD_MAGIC:08x})"
        )
    version, p = _u16(buf, p, f"{where}.version")
    if version != RECORD_VERSION:
        raise RecordError(f"unsupported version at {where}: {version} (expected {RECORD_VERSION})")
    flags, p = _u16(buf, p, f"{where}.flags")
    cmd_num, p = _u32(buf, p, f"{where}.cmd_num")
    return flags, cmd_num, p


def _scalars(buf, pos, where):
    n, pos = _u32(buf, pos, f"{where}.n_scalars")
    out = []
    for i in range(n):
        fid, pos = _u16(buf, pos, f"{where}.scalar[{i}].field_id")
        val, pos = _u64(buf, pos, f"{where}.scalar[{i}].value")
        out.append((fid, val))
    return out, pos


def _finish(buf, pos, where):
    """Assert the parse consumed exactly up to the 4-byte trailing CRC, and
    that the CRC covers everything before those final 4 bytes."""
    if pos != len(buf) - 4:
        raise RecordError(
            f"malformed {where}: parsed {pos} of {len(buf) - 4} bytes "
            f"(4 reserved for the trailing CRC)"
        )
    stored, _ = _u32(buf, len(buf) - 4, f"{where}.crc")
    computed = zlib.crc32(buf[: len(buf) - 4]) & 0xFFFFFFFF
    if stored != computed:
        raise RecordError(
            f"bad CRC at {where}: stored 0x{stored:08x} != computed 0x{computed:08x}"
        )


# ── Envelope parsers ─────────────────────────────────────────────────────────
def parse_request(buf):
    flags, cmd_num, p = _header(buf, "request")
    name_len, p = _u8(buf, p, "request.name_len")
    if p + name_len > len(buf):
        raise RecordError("truncated request name")
    name = buf[p : p + name_len].decode("utf-8", "replace")
    p += name_len
    src_len, p = _u32(buf, p, "request.src_len")
    if p + src_len > len(buf):
        raise RecordError("truncated request src")
    src = bytes(buf[p : p + src_len])
    p += src_len
    scalars, p = _scalars(buf, p, "request")
    _finish(buf, p, "request")
    return {
        "kind": "request",
        "flags": flags,
        "cmd_num": cmd_num,
        "name": name,
        "src": src,
        "scalars": scalars,
    }


def parse_response(buf):
    flags, cmd_num, p = _header(buf, "response")
    errno, p = _i32(buf, p, "response.errno")
    dst_len, p = _u32(buf, p, "response.dst_len")
    if p + dst_len > len(buf):
        raise RecordError("truncated response dst")
    dst = bytes(buf[p : p + dst_len])
    p += dst_len
    scalars, p = _scalars(buf, p, "response")
    _finish(buf, p, "response")
    return {
        "kind": "response",
        "flags": flags,
        "cmd_num": cmd_num,
        "errno": errno,
        "dst": dst,
        "scalars": scalars,
    }


def parse(buf, kind):
    if kind == "request":
        return parse_request(buf)
    if kind == "response":
        return parse_response(buf)
    raise RecordError(f"unknown envelope kind: {kind!r}")


# ── Masked-comparison helpers (Strategy A / 70_PLAN §5.3) ────────────────────
def mask(v):
    """Recursively zero the volatile MASK_KEYS (twin of userspace.rs `mask`)."""
    if isinstance(v, dict):
        return {k: (None if k in MASK_KEYS else mask(x)) for k, x in v.items()}
    if isinstance(v, list):
        return [mask(x) for x in v]
    return v


def _type_of(v):
    if v is None:
        return "null"
    if isinstance(v, bool):
        return "bool"
    if isinstance(v, (int, float)):
        return "num"
    if isinstance(v, str):
        return "str"
    if isinstance(v, list):
        return "list"
    if isinstance(v, dict):
        return "dict"
    return type(v).__name__


def first_diff(a, b, path="$"):
    """Return ``(path, a_value, b_value)`` of the first structural divergence,
    or ``None`` when equal.  "First" = smallest key (sorted) / index in a
    depth-first walk, so the failure message is deterministic and points at the
    leaf that diverges (a readable one-field diff, not a raw hex delta)."""
    if _type_of(a) != _type_of(b):
        return (path, a, b)
    if isinstance(a, dict):
        for k in sorted(set(a) | set(b), key=lambda s: str(s)):
            if k not in a:
                return (f"{path}.{k}", None, b[k])
            if k not in b:
                return (f"{path}.{k}", a[k], None)
            d = first_diff(a[k], b[k], f"{path}.{k}")
            if d is not None:
                return d
        return None
    if isinstance(a, list):
        if len(a) != len(b):
            return (f"{path} (length {len(a)} vs {len(b)})", a, b)
        for i, (x, y) in enumerate(zip(a, b)):
            d = first_diff(x, y, f"{path}[{i}]")
            if d is not None:
                return d
        return None
    if a != b:
        return (path, a, b)
    return None
