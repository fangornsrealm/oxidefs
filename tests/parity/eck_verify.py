#!/usr/bin/env python3
import struct
LABEL=256*1024; PAD=8*1024; PHYS=112*1024
def lo(l): return l*LABEL if l<2 else (256*1024*1024)-4*LABEL+l*LABEL
def u32(b,o): return struct.unpack_from('>I',b,o)[0]
def u64(b,o): return struct.unpack_from('>Q',b,o)[0]

def walk(b, off, depth=0, maxdepth=1):
    out=[]
    pad='  '*depth
    while off+8 <= len(b):
        elen=u32(b,off)
        if elen==0:
            break
        dlen=u32(b,off+4); nlen=u32(b,off+8)
        name=b[off+12:off+12+nlen].decode('utf8','replace')
        nend=off+12+((nlen+3)&~3); typ=u32(b,nend); nelem=u32(b,nend+4); valoff=nend+8
        if typ==8 or typ==9:
            v=u64(b,valoff); desc=f'u64={v} (0x{v:x})'
        elif typ==7:
            v=u32(b,valoff); desc=f'u32={v}'
        elif typ==1:
            desc=f'bool={bool(u32(b,valoff))}'
        elif typ==12:
            sl=u32(b,valoff); s=b[valoff+4:valoff+4+sl].decode('utf8','replace'); desc=f'str="{s}"'
        elif typ in (13,):
            if depth<maxdepth:
                sub,off=walk(b, valoff, depth+1, maxdepth)
                out.append((pad+name, f'type=13 nvlist', sub))
                continue
            else:
                desc='nvlist(…)'
        elif typ in (23,):
            desc=f'nvlistarray n={nelem}'
        elif typ in (21,):
            arr=[u64(b,valoff+4+8*i) for i in range(nelem)]; desc=f'u64arr={arr}'
        else:
            desc=f'type={typ} nelem={nelem}'
        out.append((pad+name, f'type={typ}', desc))
        off+=elen
    return out, off

def dump(path, name):
    data=open(path,'rb').read()
    b=data[lo(0)+2*PAD : lo(0)+2*PAD+PHYS-40]
    print(f"\n===== {name} =====  hdr={[hex(x) for x in b[:4]]}")
    items,off=walk(b, 12, 0, 1)
    for n,t,d in items:
        print(f"  {n:20s} {t:12s} {d}")

dump('/tmp/cfresh/cfresh.img','C FRESH (cfresh)')
dump('/tmp/k8fix/pool.img','RUST (k8fix)')
