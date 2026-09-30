#!/usr/bin/env python3
"""Scratch: dump the record sequence of a ZFS 2.4 send stream.

Framing (verified against C dmu_send dump_record / dmu_recv receive_read):
  [drr_type u32][drr_payloadlen u32][304 B union][payload]
  payload size per type:
    BEGIN  -> drr_payloadlen (packed nvlist)
    OBJECT -> raw_bonuslen or P2ROUNDUP(bonuslen, 8)
    WRITE  -> drr_compressed_size if flags&COMPR else logical_size
    SPILL  -> drr_compressed_size if set else drr_length
    FREE / FREEOBJECTS / END / OBJECT_RANGE / REDACT -> none
"""
import struct, sys

NAMES = ["BEGIN", "OBJECT", "FREEOBJECTS", "WRITE", "FREE", "END",
         "WRITE_BYREF", "SPILL", "WRITE_EMBEDDED", "OBJECT_RANGE", "REDACT"]
UNION = 304

def payload_size(t, hdr, data, off):
    if t == 0:  # BEGIN
        return struct.unpack_from("<I", data, off + 4)[0]
    if t == 1:  # OBJECT
        u = off + 8
        bonuslen = struct.unpack_from("<I", data, u + 20)[0]
        raw = struct.unpack_from("<I", data, u + 28)[0]
        return raw if raw else -(-bonuslen // 8) * 8
    if t == 3:  # WRITE
        u = off + 8
        flags = data[u + 41]
        logical = struct.unpack_from("<Q", data, u + 24)[0]
        comp = struct.unpack_from("<Q", data, u + 256)[0]
        return comp if (flags & 1) and comp else logical
    if t == 7:  # SPILL
        u = off + 8
        length = struct.unpack_from("<Q", data, u + 8)[0]
        comp = struct.unpack_from("<Q", data, u + 16)[0]
        return comp if comp else length
    return 0

path = sys.argv[1]
data = open(path, "rb").read()
off = 0
i = 0
while off < len(data):
    if off + 8 > len(data):
        print(f"[{i}] off={off} <truncated header: {len(data)-off} bytes>")
        break
    t = struct.unpack_from("<I", data, off)[0]
    name = NAMES[t] if t < len(NAMES) else f"TYPE{t}"
    extra = ""
    if t == 0:
        magic, vi, creation, dtype, flags = struct.unpack_from("<QQQII", data, off + 8)
        toguid, fromguid = struct.unpack_from("<QQ", data, off + 8 + 32)
        toname = data[off + 8 + 48: off + 8 + 48 + 256].split(b"\0")[0].decode()
        extra = (f" magic={magic:#x} vi={vi:#x} osettype={dtype} "
                 f"toguid={toguid} fromguid={fromguid} toname={toname!r}")
    elif t == 1:
        u = off + 8
        obj, otype, blksz = struct.unpack_from("<QII", data, u)
        extra = f" obj={obj} otype={otype} blksz={blksz}"
    elif t == 3:  # WRITE
        u = off + 8
        obj = struct.unpack_from("<Q", data, u)[0]
        oset_off, logical = struct.unpack_from("<QQ", data, u + 16)
        extra = f" obj={obj} off={oset_off} logical={logical}"
    elif t == 4:  # FREE
        u = off + 8
        obj, foff, flen = struct.unpack_from("<QQQ", data, u)
        extra = f" obj={obj} off={foff} len={flen if flen != 0xFFFFFFFFFFFFFFFF else 'END'}"
    elif t == 2:  # FREEOBJECTS
        u = off + 8
        fo, no = struct.unpack_from("<QQ", data, u)
        extra = f" firstobj={fo} numobjs={no}"
    elif t == 8:  # WRITE_EMBEDDED
        u = off + 8
        obj, eoff = struct.unpack_from("<QQ", data, u)
        elen = struct.unpack_from("<Q", data, u + 16)[0]
        extra = f" obj={obj} off={eoff} len={elen}"
    ps = payload_size(t, None, data, off)
    print(f"[{i}] off={off} {name}{extra} payload={ps}")
    off += 8 + UNION + ps
    i += 1
print(f"total={len(data)} consumed={off} leftover={len(data) - off}")
