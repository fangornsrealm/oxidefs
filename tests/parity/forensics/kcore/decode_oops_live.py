#!/usr/bin/env python3
"""Decode the live C-ZFS dbuf/dnode hierarchy at the o1_ds crash site.

Crash (dbuf_write, dbuf.c):
    db = dr->dr_dbuf;  dn = dr->dr_dnode;  parent = db->db_parent;
    if (parent != dn->dn_dbuf)
        pio = parent->db_data_pending->dr_zio;   // parent->db_data_pending == NULL
Registers (from the oops): R13 = dr, R14 = db, RBX = dn.

Offsets are authoritative: `pahole -C {dnode,dmu_buf_impl,dbuf_dirty_record}
zfs.ko` on the Klaras fork, cross-checked against the dbuf.c source and the
dbuf_write disassembly (db_parent@0x30, db_level@0x68, db_blkid@0x58,
db_data_pending@0x130, dn_objset@0x40, dn_dbuf@0x50, dn_phys@0x60).

Usage:
    # auto-parse the last oops from a saved dmesg file
    sudo python3 decode_oops_live.py --dmesg /path/to/oops_raw.txt
    # or explicit registers (hex)
    sudo python3 decode_oops_live.py --dr 0x.. --db 0x.. --dn 0x..
"""
import os, sys, struct, argparse
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))              # kcore_lib.py
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))  # decode_mos.py
from kcore_lib import Kcore, u8, u16, u32, u64
import decode_mos as dm

def i32(b, o): return struct.unpack_from('<i', b, o)[0]

# ---- dmu_buf_impl_t (pahole) ------------------------------------------------
DB_OBJECT=0x00; DB_OFFSET=0x08; DB_SIZE=0x10; DB_DATA=0x18
DB_OBJSET=0x20; DB_DNODE=0x28; DB_PARENT=0x30; DB_HASH_NEXT=0x38
DB_BLKID=0x58; DB_BLKPTR=0x60; DB_LEVEL=0x68; DB_DIRTYCNT=0x6c
DB_BUF=0xa0; DB_STATE=0xd8; DB_DATA_PENDING=0x130; DB_DIRTY_RECORDS=0x138
DBUF_SIZE=0x170
DBUF_STATES={-2:'DB_MARKER',-1:'DB_SEARCH',0:'DB_UNCACHED',1:'DB_FILL',
             2:'DB_NOFILL',3:'DB_READ',4:'DB_CACHED',5:'DB_EVICTING'}

# ---- dnode_t (pahole) --------------------------------------------------------
DN_OBJSET=0x40; DN_OBJECT=0x48; DN_DBUF=0x50; DN_HANDLE=0x58; DN_PHYS=0x60
DN_TYPE=0x68; DN_BONUSLEN=0x6c
DN_NEXT_NBLKPTR=0x8d; DN_NEXT_NLEVELS=0x91   # [4]
DN_DIRTYCNT=0x1f0; DN_ZIO=0x2f8
DNODE_SIZE=0x310

# ---- dbuf_dirty_record_t (pahole) -------------------------------------------
DR_TXG=0x10; DR_ZIO=0x18; DR_DBUF=0x20; DR_DNODE=0x38; DR_PARENT=0x40
DR_ACCOUNTED=0x48; DR_BP_COPY=0x50          # 128B blkptr
DI_DR_CHILDREN=0x100                        # dt.di.dr_children list head
DR_SIZE=0x178

# ---- objset_t / dsl_dataset_t (pahole) --------------------------------------
OS_DSL_DATASET=0x0; OS_SPA=0x8
DS_OBJECT=0x148

DMU_META_OBJSET = 0
DMU_META_DNODE_OBJECT = 1

def read(k, vaddr, n):
    if vaddr == 0:
        return None
    return k.read(vaddr, n)

def decode_blkptr(k, vaddr):
    raw = read(k, vaddr, dm.BLKPTR_SIZE)
    if raw is None:
        return None
    return dm.bp_decode(raw)

def decode_dnode_phys(k, vaddr):
    """Decode the ON-DISK dnode_phys_t (Klaras layout) at vaddr.
    Reads a generous window and bounds the blkptr loop by what is mapped."""
    raw = None
    for n in (0x2000, 0x800, 0x400, 0x200, 0x100, 0x40):
        raw = read(k, vaddr, n)
        if raw is not None:
            break
    if raw is None:
        return {'error': 'unmapped'}
    c = dm.dnode_core(raw[:64])
    c['nblkptr_bps'] = []
    nblkptr = c['nblkptr']
    # blkptrs start at 0x40; bound by available bytes
    for i in range(nblkptr):
        a = 0x40 + i*dm.BLKPTR_SIZE
        if a + dm.BLKPTR_SIZE > len(raw):
            break
        bp = dm.bp_decode(raw[a:a+dm.BLKPTR_SIZE])
        c['nblkptr_bps'].append(bp)
    return c

def decode_dnode(k, vaddr, label=''):
    raw = read(k, vaddr, DNODE_SIZE)
    if raw is None:
        return {'label': label, 'error': 'unmapped'}
    d = {
        'label': label,
        'dn_objset': u64(raw, DN_OBJSET),
        'dn_object': u64(raw, DN_OBJECT),
        'dn_dbuf': u64(raw, DN_DBUF),
        'dn_handle': u64(raw, DN_HANDLE),
        'dn_phys': u64(raw, DN_PHYS),
        'dn_type': i32(raw, DN_TYPE),
        'dn_bonuslen': u16(raw, DN_BONUSLEN),
        'dn_next_nblkptr': list(raw[DN_NEXT_NBLKPTR:DN_NEXT_NBLKPTR+4]),
        'dn_next_nlevels': list(raw[DN_NEXT_NLEVELS:DN_NEXT_NLEVELS+4]),
        'dn_dirtycnt': u8(raw, DN_DIRTYCNT),
        'dn_zio': u64(raw, DN_ZIO),
    }
    d['dn_type_name'] = dm.ot_name(d['dn_type']) if d['dn_type'] >= 0 else f'?{d["dn_type"]}'
    return d

def decode_dbuf(k, vaddr, label=''):
    raw = read(k, vaddr, DBUF_SIZE)
    if raw is None:
        return {'label': label, 'error': 'unmapped'}
    st = i32(raw, DB_STATE)
    d = {
        'label': label,
        'db_object': u64(raw, DB_OBJECT),
        'db_offset': u64(raw, DB_OFFSET),
        'db_size': u64(raw, DB_SIZE),
        'db_data': u64(raw, DB_DATA),
        'db_objset': u64(raw, DB_OBJSET),
        'db_dnode': u64(raw, DB_DNODE),
        'db_parent': u64(raw, DB_PARENT),
        'db_blkid': u64(raw, DB_BLKID),
        'db_blkptr': u64(raw, DB_BLKPTR),
        'db_level': u8(raw, DB_LEVEL),
        'db_dirtycnt': u8(raw, DB_DIRTYCNT),
        'db_buf': u64(raw, DB_BUF),
        'db_state': st,
        'db_data_pending': u64(raw, DB_DATA_PENDING),
        'db_dirty_records_head': u64(raw, DB_DIRTY_RECORDS),
    }
    d['db_state_name'] = DBUF_STATES.get(st, f'?{st}')
    return d

def decode_objset(k, vaddr):
    raw = read(k, vaddr, 0x10)
    if raw is None:
        return None
    dsl = u64(raw, OS_DSL_DATASET)
    os_ = {'os_addr': vaddr, 'os_dsl_dataset': dsl, 'os_spa': u64(raw, OS_SPA)}
    if dsl == 0:
        os_['kind'] = 'MOS (meta objset)'
    else:
        os_['kind'] = 'DATASET'
        ds = read(k, dsl, 8)
        if ds is not None:
            os_['ds_object'] = u64(ds, 0)
    return os_

def fmt_bp(bp):
    if bp is None:
        return 'HOLE'
    v, a, o = bp['dvas'][0]
    return (f"lvl={bp['lvl']} lsize={bp['lsize']:#x} psize={bp['psize']:#x} "
            f"comp={bp['compname']} vdev={v} @{o:#x}")

def ptr(x): return f"0x{x:x}" if x else "NULL"

def decode_all(dr_addr, db_addr, dn_addr):
    k = Kcore()
    out = []
    P = out.append

    P("="*72)
    P(" O1 o1_ds CRASH DECODE  (dbuf_write: parent->db_data_pending == NULL)")
    P("="*72)
    P(f" dr  (R13) = {ptr(dr_addr)}")
    P(f" db  (R14) = {ptr(db_addr)}   = dr->dr_dbuf")
    P(f" dn  (RBX) = {ptr(dn_addr)}   = dr->dr_dnode")

    # --- dr ---
    dr_raw = read(k, dr_addr, DR_SIZE)
    if dr_raw:
        dr = {
            'dr_txg': u64(dr_raw, DR_TXG),
            'dr_zio': u64(dr_raw, DR_ZIO),
            'dr_dbuf': u64(dr_raw, DR_DBUF),
            'dr_dnode': u64(dr_raw, DR_DNODE),
            'dr_parent': u64(dr_raw, DR_PARENT),
            'dr_accounted': u32(dr_raw, DR_ACCOUNTED),
        }
        P("\n--- dbuf_dirty_record dr @ R13 ---")
        P(f"  dr_txg={dr['dr_txg']}  dr_zio={ptr(dr['dr_zio'])}  dr_accounted={dr['dr_accounted']}")
        P(f"  dr_dbuf={ptr(dr['dr_dbuf'])}  (== R14? {dr['dr_dbuf']==db_addr})")
        P(f"  dr_dnode={ptr(dr['dr_dnode'])}  (== RBX? {dr['dr_dnode']==dn_addr})")
        P(f"  dr_parent={ptr(dr['dr_parent'])}   dr_bp_copy:")
        dr_bp = dm.bp_decode(dr_raw[DR_BP_COPY:DR_BP_COPY+dm.BLKPTR_SIZE])
        P(f"    {fmt_bp(dr_bp)}")
        # di.dr_children (list head)
        ch = u64(dr_raw, DI_DR_CHILDREN)
        P(f"  dt.di.dr_children list_first={ptr(ch)}  "
          f"({'NON-EMPTY -> indirect' if ch else 'empty'})")
    else:
        P("\n!! could not read dr (unmapped)")

    # --- dn (the dnode of the child being synced) ---
    dn = decode_dnode(k, dn_addr, 'child dnode (dn = dr->dr_dnode)')
    P("\n--- dnode dn @ RBX (dr->dr_dnode) ---")
    dnp = {'error':'skipped'}
    if 'error' in dn:
        P(f"  !! dn @ {ptr(dn_addr)} UNMAPPED: {dn['error']}")
    else:
        P(f"  dn_objset={ptr(dn['dn_objset'])}  dn_object={dn['dn_object']}  dn_dbuf={ptr(dn['dn_dbuf'])}")
        P(f"  dn_type={dn['dn_type']} ({dn['dn_type_name']})  dn_bonuslen={dn['dn_bonuslen']}  dn_dirtycnt={dn['dn_dirtycnt']}  dn_zio={ptr(dn['dn_zio'])}")
        P(f"  dn_next_nblkptr={dn['dn_next_nblkptr']}  dn_next_nlevels={dn['dn_next_nlevels']}  "
          f"({ 'PROMOTION SCHEDULED this txg!' if any(dn['dn_next_nlevels']) else 'no pending promotion' })")
        dnp = decode_dnode_phys(k, dn.get('dn_phys',0))
    if 'error' in dnp:
        P(f"  dn_phys: {dnp['error']}")
    else:
        P(f"  dn_phys (on-disk): type={dnp['type']}({dm.ot_name(dnp['type'])}) nlevels={dnp['nlevels']} "
          f"nblkptr={dnp['nblkptr']} indblkshift={dnp['indblkshift']} bonuslen={dnp['bonuslen']} "
          f"maxblkid={dnp['maxblkid']} used={dnp['used']:#x}")
        for i,b in enumerate(dnp['nblkptr_bps']):
            P(f"    dn_phys.blkptr[{i}]: {fmt_bp(b)}")

    # --- objset of dn ---
    if dn.get('dn_objset'):
        os_ = decode_objset(k, dn['dn_objset'])
        if os_:
            P(f"\n--- objset of child dnode ---")
            P(f"  {os_['kind']}  os_spa={ptr(os_.get('os_spa'))}  "
              + (f"ds_object={os_['ds_object']}" if 'ds_object' in os_ else ''))

    # --- db (the child dbuf being synced) ---
    db = decode_dbuf(k, db_addr, 'child dbuf (db = dr->dr_dbuf)')
    P("\n--- dbuf db @ R14 (child being synced) ---")
    if 'error' in db:
        P(f"  {db['error']}")
    else:
        P(f"  db_object={db['db_object']}  db_blkid={db['db_blkid']}  db_level={db['db_level']}  "
          f"db_state={db['db_state']}({db['db_state_name']})  db_dirtycnt={db['db_dirtycnt']}")
        P(f"  db_dnode={ptr(db['db_dnode'])}  (== dn/RBX? {db['db_dnode']==dn_addr})")
        P(f"  db_objset={ptr(db['db_objset'])}  db_buf={ptr(db['db_buf'])}  db_data={ptr(db['db_data'])}  db_size={db['db_size']:#x}")
        P(f"  db_data_pending={ptr(db['db_data_pending'])}")
        b = decode_blkptr(k, db['db_blkptr'])
        P(f"  db_blkptr -> {fmt_bp(b)}")
        P(f"  db_parent={ptr(db['db_parent'])}")

    # --- parent (THE BUG: its db_data_pending is NULL) ---
    parent_addr = db.get('db_parent', 0)
    P("\n--- PARENT = db->db_parent  (the NULL-deref source) ---")
    par = decode_dbuf(k, parent_addr, 'parent dbuf')
    if 'error' in par:
        P(f"  !! parent address {ptr(parent_addr)} is UNMAPPED (freed / garbage pointer)")
    else:
        P(f"  parent dbuf @ {ptr(parent_addr)}")
        P(f"  parent.db_object={par['db_object']}  parent.db_blkid={par['db_blkid']}  "
          f"parent.db_level={par['db_level']}  parent.db_state={par['db_state']}({par['db_state_name']})")
        P(f"  parent.db_dnode={ptr(par['db_dnode'])}  (== child dn? {par['db_dnode']==dn_addr}  "
          f"(== db.db_dnode? {par['db_dnode']==db.get('db_dnode')} )")
        P(f"  parent.db_parent={ptr(par['db_parent'])}  (grandparent)")
        P(f"  parent.db_data_pending={ptr(par['db_data_pending'])}   "
          f"<== {'NULL  (THE CRASH)' if par['db_data_pending']==0 else 'non-NULL'}")
        P(f"  parent.db_dirtycnt={par['db_dirtycnt']}  parent.db_dirty_records_head={ptr(par['db_dirty_records_head'])}  "
          f"({'EMPTY dirty list -> never dirtied this txg' if par['db_dirty_records_head']==0 else 'dirty list non-empty'})")
        pb = decode_blkptr(k, par['db_blkptr'])
        P(f"  parent.db_blkptr -> {fmt_bp(pb)}")
        # parent's dnode
        if par['db_dnode']:
            pnd = decode_dnode(k, par['db_dnode'], 'parent dnode')
            P(f"  parent dnode: object={pnd['dn_object']} type={pnd['dn_type']}({pnd['dn_type_name']}) "
              f"nlevels? -> decode below; objset={ptr(pnd['dn_objset'])}")
            pdp = decode_dnode_phys(k, pnd.get('dn_phys',0))
            if 'error' not in pdp:
                P(f"    parent dn_phys: nlevels={pdp['nlevels']} nblkptr={pdp['nblkptr']} maxblkid={pdp['maxblkid']} used={pdp['used']:#x}")

    # --- consistency / diagnosis ---
    P("\n" + "="*72)
    P(" DIAGNOSIS")
    P("="*72)
    if 'error' not in db and 'error' not in par:
        same_dn = par['db_dnode'] == db['db_dnode']
        lvl_ok = par['db_level'] == db['db_level'] + 1
        P(f"  parent.db_dnode == child.db_dnode ? {same_dn}")
        P(f"  parent.db_level == child.db_level+1 ? {lvl_ok}  "
          f"(child={db['db_level']} parent={par['db_level']})")
        nlevels = dnp.get('nlevels') if 'error' not in dnp else None
        if nlevels is not None:
            P(f"  child.db_level={db['db_level']} vs dn_phys.nlevels={nlevels}  "
              f"(top level = {nlevels-1}; parent should be dn->dn_dbuf if child is top)")
            if db['db_level'] == nlevels - 1:
                P(f"  >>> child is the TOP level -> its parent SHOULD be dn->dn_dbuf "
                  f"(={ptr(dn.get('dn_dbuf'))}), but db->db_parent={ptr(parent_addr)}")
                P(f"      -> db->db_parent points to a stale/foreign dbuf: hierarchy inconsistent with disk nlevels={nlevels}")
            if db['db_level'] + 1 >= nlevels and parent_addr != dn.get('dn_dbuf'):
                P(f"  >>> child.db_level+1 >= dn_phys.nlevels but parent is not dn->dn_dbuf: "
                  f"parent pointer is NOT part of this dnode's valid tree")
        if par['db_data_pending'] == 0:
            P(f"  >>> parent->db_data_pending == NULL: parent was never dirtied this txg,")
            P(f"      yet a child (db) references it as parent -> stale parent / inconsistent dirty tree.")

    # --- save raw dumps for offline re-decode ---
    def dump(name, vaddr, n):
        if vaddr:
            d = read(k, vaddr, n)
            if d is not None:
                with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), name + '.bin'),'wb') as f:
                    f.write(d)
                return True
    dump('crash_dr', dr_addr, DR_SIZE)
    dump('crash_dn', dn_addr, DNODE_SIZE)
    dump('crash_db', db_addr, DBUF_SIZE)
    dump('crash_parent', parent_addr, DBUF_SIZE)
    if 'error' not in par and par.get('db_dnode'):
        dump('crash_parent_dn', par['db_dnode'], DNODE_SIZE)
    P(f"\n  raw struct dumps saved to forensics/crash_{{dr,dn,db,parent,parent_dn}}.bin")
    k.close()
    return "\n".join(out)

def parse_oops_regs(text):
    """Extract R13, R14, RBX, RIP, CR2 from the LAST oops block in dmesg text.
    Register lines look like:  R13: ffff... R14: ffff... R15: ffff..."""
    import re
    lines = text.splitlines()
    last_oops = -1
    for i in range(len(lines)-1, -1, -1):
        if 'Oops:' in lines[i] or 'BUG:' in lines[i] or 'kernel NULL pointer' in lines[i]:
            last_oops = i
            break
    seg_lines = lines[last_oops:] if last_oops >= 0 else lines[-80:]
    seg = '\n'.join(seg_lines)
    reg_re = re.compile(
        r'\b(RAX|RBX|RCX|RDX|RSI|RDI|RBP|RSP|R08|R09|R10|R11|R12|R13|R14|R15)\s*:\s*([0-9a-fA-F]+)')
    regs = {m.group(1): int(m.group(2), 16) for m in reg_re.finditer(seg)}
    rip = cr2 = comm = pid = None
    m = re.search(r'RIP:\s*(\S+)', seg);  rip = m.group(1) if m else None
    m = re.search(r'CR2:\s*([0-9a-fA-F]+)', seg);  cr2 = m.group(1) if m else None
    m = re.search(r'CPU:\s*\d+\s+UID:\s*\d+\s+PID:\s*(\d+)\s+Comm:\s*(\S+)', seg)
    if m:
        pid, comm = m.group(1), m.group(2)
    return {'regs': regs, 'rip': rip, 'cr2': cr2, 'comm': comm, 'pid': pid}
def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--dmesg', help='path to saved dmesg text (auto-parse last oops)')
    ap.add_argument('--dr'); ap.add_argument('--db'); ap.add_argument('--dn')
    a = ap.parse_args()
    dr_addr = db_addr = dn_addr = None
    if a.dr and a.db and a.dn:
        dr_addr, db_addr, dn_addr = int(a.dr,16), int(a.db,16), int(a.dn,16)
    elif a.dmesg:
        text = open(a.dmesg).read()
        r = parse_oops_regs(text)
        print(f"[dmesg] comm={r['comm']} pid={r['pid']} rip={r['rip']} cr2={r['cr2']}")
        dr_addr = r['regs'].get('R13'); db_addr = r['regs'].get('R14'); dn_addr = r['regs'].get('RBX')
        print(f"[dmesg] R13(dr)={ptr(dr_addr)} R14(db)={ptr(db_addr)} RBX(dn)={ptr(dn_addr)}")
        if not (dr_addr and db_addr and dn_addr):
            print("!! could not extract R13/R14/RBX from dmesg"); sys.exit(2)
    else:
        ap.print_help(); sys.exit(2)
    print(decode_all(dr_addr, db_addr, dn_addr))

if __name__ == '__main__':
    main()
