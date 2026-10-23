#!/usr/bin/env python3
"""Sparse /proc/kcore reader: kernel-virtual-address -> bytes.

/proc/kcore is an ELF core file mapping the kernel's virtual address space.
We parse the PT_LOAD program headers to build a vaddr->file_offset map, then
seek+read (the file is sparse / huge, so we NEVER read it whole).
Must be run as root.
"""
import struct

class KcoreError(Exception):
    pass

class Kcore:
    def __init__(self):
        self.f = open('/proc/kcore', 'rb', buffering=0)
        eh = self.f.read(64)
        if eh[:4] != b'\x7fELF':
            raise KcoreError('not an ELF file')
        if eh[4] != 2:
            raise KcoreError('not 64-bit')
        self.e_phoff     = struct.unpack_from('<Q', eh, 32)[0]
        self.e_phentsize = struct.unpack_from('<H', eh, 54)[0]
        self.e_phnum     = struct.unpack_from('<H', eh, 56)[0]
        self.loads = []
        self.f.seek(self.e_phoff)
        for _ in range(self.e_phnum):
            ph = self.f.read(self.e_phentsize)
            if len(ph) < self.e_phentsize:
                break
            p_type   = struct.unpack_from('<I', ph, 0)[0]
            if p_type != 1:  # PT_LOAD
                continue
            p_offset = struct.unpack_from('<Q', ph, 8)[0]
            p_vaddr  = struct.unpack_from('<Q', ph, 16)[0]
            p_filesz = struct.unpack_from('<Q', ph, 32)[0]
            self.loads.append((p_vaddr, p_offset, p_filesz))
        self.loads.sort(key=lambda t: t[0])

    def map(self, vaddr):
        """Return file_offset for vaddr, or None if unmapped."""
        for (pv, off, fsz) in self.loads:
            if pv <= vaddr < pv + fsz:
                return off + (vaddr - pv)
        return None

    def read(self, vaddr, length):
        """Read `length` bytes at kernel vaddr. Returns bytes, or None if the
        address (or part of the range) is unmapped / short."""
        off = self.map(vaddr)
        if off is None:
            return None
        self.f.seek(off)
        data = self.f.read(length)
        if len(data) < length:
            return None
        return data

    def close(self):
        self.f.close()

def u8(b,o):  return b[o]
def u16(b,o): return struct.unpack_from('<H', b, o)[0]
def u32(b,o): return struct.unpack_from('<I', b, o)[0]
def u64(b,o): return struct.unpack_from('<Q', b, o)[0]
