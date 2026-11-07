import struct, sys
img = open(sys.argv[1], "rb").read()
base = 0x4000
class R:
    def __init__(s, off): s.off = off
    def u32(s):
        v = struct.unpack_from(">I", img, s.off)[0]; s.off += 4; return v
    def u64(s):
        v = struct.unpack_from(">Q", img, s.off)[0]; s.off += 8; return v
    def by(s, n):
        v = img[s.off:s.off+n]; s.off += n; return v
    def pad4(s, n): s.off += (-n) % 4

def body(r, depth, maxdepth=8):
    r.u32()  # version
    r.u32()  # nvflag
    indent = "  " * depth
    while True:
        if r.off + 8 > len(img): break
        enc = r.u32(); dec = r.u32()
        if dec == 0:
            print(indent + f"[terminator @0x{r.off:x}]")
            break
        pair_start = r.off
        nl = r.u32(); name = r.by(nl).decode(errors="replace"); r.pad4(nl)
        dt = r.u32(); ne = r.u32()
        if dt == 9:
            sl = r.u32(); sv = r.by(sl).decode(errors="replace"); r.pad4(sl)
            print(f"{indent}{name!r} = {sv!r} [STR]")
        elif dt in (7, 8, 18):
            v = r.u64(); print(f"{indent}{name!r} = {v} (0x{v:x}) [U64]")
        elif dt in (1, 2, 3, 4, 5, 6, 21, 22, 23):
            v = r.u32(); print(f"{indent}{name!r} = {v} [U32]")
        elif dt == 19 and depth < maxdepth:
            print(f"{indent}{name!r} = <nvlist enc={enc}>")
            body(r, depth + 1, maxdepth)
        elif dt == 10:
            off_after = r.off + ne; r.pad4(ne)
            print(f"{indent}{name!r} = <data {ne}B>")
        else:
            print(f"{indent}!! {name!r} dtype={dt} nelem={ne} enc={enc} dec={dec}  -> skipping {dec}")
            r.off = pair_start + dec
            if depth == 0:
                break

r = R(base + 4)
body(r, 0)
