"""nvstream-XDR nvlist decoder.

Decodes the XDR-encoded nvlist layout used by ZFS for the on-disk label
``vp_nvlist`` (see ``module/nvpair/nvpair.c`` ``nvs_xdr_*`` and
``module/nvpair/nvpair.h``).

Wire format (all multi-byte integers big-endian, 4-byte aligned):

    header     := u8 encoding  u8 host_endian  u8 rsvd  u8 rsvd
    nvlist     := u32 nvl_version  u32 nvl_nvflag  pair*  terminator
    pair       := u32 encode_len  u32 decode_len
                  xdr_string name  i32 type  i32 nelem  value
    terminator := u32 0  u32 0

The decoder returns a plain Python ``dict`` mapping each nvpair name to a
decoded value:

* BOOLEAN / BOOLEAN_VALUE        -> ``bool``
* scalar integers                -> ``int``
* STRING                         -> ``str``
* integer / byte arrays          -> ``list`` of ``int``
* STRING_ARRAY                   -> ``list`` of ``str``
* NVLIST                         -> ``dict``
* NVLIST_ARRAY                   -> ``list`` of ``dict``
* BYTE_ARRAY / raw bytes         -> ``bytes``
"""

from __future__ import annotations

import struct
from typing import Any, List, Tuple

# nvpair data-type codes (module/nvpair/nvpair.h).
_TYPE_UNKNOWN = 0
_TYPE_BOOLEAN = 1
_TYPE_BYTE = 2
_TYPE_INT16 = 3
_TYPE_UINT16 = 4
_TYPE_INT32 = 5
_TYPE_UINT32 = 6
_TYPE_INT64 = 7
_TYPE_UINT64 = 8
_TYPE_STRING = 9
_TYPE_BYTE_ARRAY = 10
_TYPE_INT16_ARRAY = 11
_TYPE_UINT16_ARRAY = 12
_TYPE_INT32_ARRAY = 13
_TYPE_UINT32_ARRAY = 14
_TYPE_INT64_ARRAY = 15
_TYPE_UINT64_ARRAY = 16
_TYPE_STRING_ARRAY = 17
_TYPE_HRTIME = 18
_TYPE_NVLIST = 19
_TYPE_NVLIST_ARRAY = 20
_TYPE_BOOLEAN_VALUE = 21
_TYPE_INT8 = 22
_TYPE_UINT8 = 23
_TYPE_BOOLEAN_ARRAY = 24
_TYPE_INT8_ARRAY = 25
_TYPE_UINT8_ARRAY = 26
_TYPE_DOUBLE = 27

# 64-bit-wide scalars (XDR 8-byte word); everything else is a 4-byte word.
_XDR_64BIT = {
    _TYPE_INT64,
    _TYPE_UINT64,
    _TYPE_HRTIME,
    _TYPE_DOUBLE,
}

# Scalars whose value must be read as a signed 32/64-bit word.
_SIGNED_SCALARS = {
    _TYPE_INT16,
    _TYPE_INT32,
    _TYPE_INT64,
    _TYPE_INT8,
}


class DecodeError(Exception):
    """Raised when the byte stream is not a valid nvstream-XDR nvlist."""


def _align4(n: int) -> int:
    return (n + 3) & ~3


class _Reader:
    def __init__(self, buf: bytes, off: int) -> None:
        self.buf = buf
        self.off = off

    def remaining(self) -> int:
        return len(self.buf) - self.off

    def take(self, n: int) -> bytes:
        if self.off + n > len(self.buf):
            raise DecodeError(f"truncated: need {n} at {self.off}, have {self.remaining()}")
        b = self.buf[self.off : self.off + n]
        self.off += n
        return b

    def u32(self) -> int:
        return struct.unpack(">I", self.take(4))[0]

    def i32(self) -> int:
        return struct.unpack(">i", self.take(4))[0]

    def u64(self) -> int:
        return struct.unpack(">Q", self.take(8))[0]


def _read_xdr_string(r: _Reader) -> str:
    length = r.u32()
    if length > r.remaining():
        raise DecodeError("string length exceeds buffer")
    raw = r.take(_align4(length))
    # NUL-terminated; strip trailing NUL + padding.
    end = raw.find(b"\x00")
    text = raw[: end if end >= 0 else length].decode("utf-8", "replace")
    return text


def _read_int_array(r: _Reader, type_code: int, width: int, count: int) -> List[int]:
    """Read `count` fixed-width big-endian integers (width is 4 or 8).

    In XDR every element — including 8-/16-bit integers — is stored as a
    full 32-bit (or 64-bit) word, so `width` is always 4 for the small
    integer arrays and 8 for the 64-bit arrays (matches `xdr_decode_value`).
    """
    signed = type_code in _SIGNED_SCALARS
    fmt = ("q" if width == 8 else "i") if signed else ("Q" if width == 8 else "I")
    return [struct.unpack(">" + fmt, r.take(width))[0] for _ in range(count)]


def _read_value(r: _Reader, type_code: int, nelem: int) -> Any:
    """Decode a pair value, mirroring `xdr_decode_value` (the authoritative
    layout in `oxidefs-nvpair`). `nelem` (from the pair header) is the
    element count for arrays; the on-wire count word (when present) is read
    and ignored in favour of `nelem`."""
    if type_code == _TYPE_BOOLEAN:
        return True  # no value bytes
    if type_code == _TYPE_BOOLEAN_VALUE:
        return r.u32() != 0
    if type_code == _TYPE_DOUBLE:
        return struct.unpack(">d", r.take(8))[0]
    if type_code in (_TYPE_INT64, _TYPE_UINT64, _TYPE_HRTIME):
        fmt = "q" if type_code == _TYPE_INT64 else "Q"
        return struct.unpack(">" + fmt, r.take(8))[0]
    if type_code in (
        _TYPE_BYTE,
        _TYPE_INT8,
        _TYPE_UINT8,
        _TYPE_INT16,
        _TYPE_UINT16,
        _TYPE_INT32,
        _TYPE_UINT32,
    ):
        fmt = "i" if type_code in _SIGNED_SCALARS else "I"
        return struct.unpack(">" + fmt, r.take(4))[0]
    if type_code == _TYPE_STRING:
        return _read_xdr_string(r)
    if type_code == _TYPE_BYTE_ARRAY:
        # No count word: the length is `nelem`, padded to 4 bytes.
        return r.take(_align4(nelem))
    if type_code in (
        _TYPE_BOOLEAN_ARRAY,
        _TYPE_INT8_ARRAY,
        _TYPE_UINT16_ARRAY,
        _TYPE_UINT16_ARRAY,
        _TYPE_INT32_ARRAY,
        _TYPE_UINT32_ARRAY,
    ):
        r.u32()  # on-wire count word (== nelem)
        if type_code == _TYPE_BOOLEAN_ARRAY:
            return [r.u32() != 0 for _ in range(nelem)]
        if type_code == _TYPE_INT8_ARRAY:
            out = []
            for _ in range(nelem):
                v = struct.unpack(">i", r.take(4))[0] & 0xFF
                out.append(v - 256 if v > 127 else v)
            return out
        if type_code == _TYPE_UINT8_ARRAY:
            return [struct.unpack(">I", r.take(4))[0] & 0xFF for _ in range(nelem)]
        # 16-/32-bit integer arrays: each element is a full 32-bit word.
        return _read_int_array(r, type_code, 4, nelem)
    if type_code in (_TYPE_INT64_ARRAY, _TYPE_UINT64_ARRAY):
        r.u32()  # on-wire count word (== nelem)
        return _read_int_array(r, type_code, 8, nelem)
    if type_code == _TYPE_STRING_ARRAY:
        # No count word: `nelem` self-lengthed strings.
        return [_read_xdr_string(r) for _ in range(nelem)]
    if type_code == _TYPE_NVLIST:
        return _read_nvlist_body(r)
    if type_code == _TYPE_NVLIST_ARRAY:
        return [_read_nvlist_body(r) for _ in range(nelem)]
    raise DecodeError(f"unsupported nvpair type {type_code}")


def _read_nvlist_body(r: _Reader) -> dict:
    """Decode an nvlist body: version + nvflag + pairs + terminator.

    The terminator is `encode_len == 0`; the encoder also writes a zero
    `decode_len` word, and the label region is zero-padded, so both words
    read back as 0. (Matches `xdr_decode_nvlist_body` in `oxidefs-nvpair`.)
    """
    r.u32()  # nvl_version
    r.u32()  # nvl_nvflag
    out: dict = {}
    while True:
        if r.remaining() < 8:
            raise DecodeError("truncated before pair/terminator")
        enc_len = r.u32()
        if enc_len == 0:
            # Terminator: `encode_len == 0` (+ a zero `decode_len` word).
            if r.i32() != 0:
                raise DecodeError("malformed terminator (decode_len != 0)")
            break
        pair_base = r.off  # decode_len word; encode_len word is at pair_base - 4
        if enc_len > r.remaining() + 4:
            raise DecodeError(f"pair encode_len {enc_len} exceeds buffer")
        r.i32()  # decode_len
        name = _read_xdr_string(r)
        type_code = r.i32()
        nelem = r.i32()
        value = _read_value(r, type_code, nelem)
        out[name] = value
        # Land exactly on the next pair (encode_len bytes from the
        # encode_len word), skipping any trailing value padding.
        r.off = (pair_base - 4) + enc_len
    return out


def decode_nvlist(buf: bytes) -> dict:
    """Decode a full XDR-encoded nvlist (header + body)."""
    if len(buf) < 4:
        raise DecodeError("buffer too short for header")
    # header: encoding, host_endian, reserved, reserved
    # encoding 1 == XDR (the only encoding we support for labels).
    if buf[0] != 1:
        raise DecodeError(f"unsupported nvstream encoding {buf[0]} (expected 1 = XDR)")
    r = _Reader(buf, 4)
    return _read_nvlist_body(r)


def dump(nv: dict, indent: int = 0) -> str:
    """Render an nvlist dict as indented, zdb-like text."""
    lines: List[str] = []
    pad = "    " * indent
    # deterministic order: original dict order is preserved (insertion).
    for name, value in nv.items():
        if isinstance(value, dict):
            lines.append(f"{pad}{name}:")
            lines.extend(dump(value, indent + 1).splitlines())
        elif isinstance(value, list) and all(isinstance(v, dict) for v in value):
            for i, item in enumerate(value):
                lines.append(f"{pad}{name}[{i}]:")
                lines.extend(dump(item, indent + 1).splitlines())
        else:
            lines.append(f"{pad}{name}: {value!r}")
    return "\n".join(lines)


if __name__ == "__main__":  # pragma: no cover
    import sys

    if len(sys.argv) < 2:
        print("usage: nvlist_xdr.py <file> <offset> [length]")
        raise SystemExit(2)
    path = sys.argv[1]
    offset = int(sys.argv[2], 0)
    length = int(sys.argv[3]) if len(sys.argv) > 3 else 112 * 1024
    with open(path, "rb") as fh:
        fh.seek(offset)
        data = fh.read(length)
    try:
        result = decode_nvlist(data)
    except DecodeError as e:
        print(f"decode error: {e}", file=sys.stderr)
        raise SystemExit(1)
    print(dump(result))
