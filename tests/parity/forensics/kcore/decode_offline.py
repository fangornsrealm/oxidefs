#!/usr/bin/env python3
"""Offline decoder for the o1_ds crash: reads the raw crash_*.bin dumps that
decode_oops_live.py captured LIVE at the oops (owned by root, Oct 20 06:26)
and reproduces the diagnosis WITHOUT /proc/kcore.

Why this exists: /proc/kcore only held those kernel addresses during the
wedged post-oops window, before the mandatory reboot. After reboot the live
kcore is gone, so the .bin dumps are the ONLY durable record. This script
decodes them any time, with no kernel, no root, no risk of re-wedging the
module. It uses the same pahole-derived offsets as decode_oops_live.py.

Dump sizes (== the struct sizes, confirming the capture is intact):
    crash_dr.bin            376  == DR_SIZE   (0x178)
    crash_dn.bin            784  == DNODE_SIZE(0x310)
    crash_db.bin            368  == DBUF_SIZE (0x170)   child dbuf
    crash_parent.bin        368  == DBUF_SIZE (0x170)   parent dbuf
    crash_parent_dn.bin     784  == DNODE_SIZE(0x310)   parent dnode

Usage:
    python3 decode_offline.py [dir]     # default: this script's directory
"""
import sys, os, struct
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.join(HERE, ".."))  # decode_mos.py (tests/parity/forensics)

# Offsets + state names imported from the (already-validated) live decoder so
# the two can never drift apart. Importing decode_oops_live is safe: it does
# NOT instantiate Kcore at module load (only inside decode_all()).
from decode_oops_live import (
    DBUF_STATES, DBUF_SIZE, DNODE_SIZE, DR_SIZE,
    DR_TXG, DR_ZIO, DR_DBUF, DR_DNODE, DR_PARENT, DR_ACCOUNTED, DR_BP_COPY,
    DI_DR_CHILDREN,
    DN_OBJSET, DN_OBJECT, DN_DBUF, DN_PHYS, DN_TYPE, DN_BONUSLEN,
    DN_NEXT_NBLKPTR, DN_NEXT_NLEVELS, DN_DIRTYCNT, DN_ZIO,
    DB_OBJECT, DB_OFFSET, DB_SIZE, DB_DATA, DB_OBJSET, DB_DNODE, DB_PARENT,
    DB_BLKID, DB_BLKPTR, DB_LEVEL, DB_DIRTYCNT, DB_BUF, DB_STATE,
    DB_DATA_PENDING, DB_DIRTY_RECORDS,
)
import decode_mos as dm
from kcore_lib import u8, u16, u32, u64

def i32(b, o): return struct.unpack_from('<i', b, o)[0]
def ptr(x):  return f"0x{x:x}" if x else "NULL"

def load(d, name, size):
    p = os.path.join(d, f'{name}.bin')
    if not os.path.exists(p):
        return None
    b = open(p, 'rb').read()
    if len(b) < size:
        print(f"  !! {name}.bin is {len(b)} bytes, expected >= {size}")
    return b

def fmt_bp(bp):
    if bp is None:
        return 'HOLE'
    v, a, o = bp['dvas'][0]
    return (f"lvl={bp['lvl']} lsize={bp['lsize']:#x} psize={bp['psize']:#x} "
            f"comp={bp['compname']} vdev={v} @{o:#x}")

def decode_dr(b, P):
    P("\n--- dbuf_dirty_record dr (R13) ---")
    P(f"  dr_txg={u64(b,DR_TXG)}  dr_zio={ptr(u64(b,DR_ZIO))}  "
      f"dr_accounted={u32(b,DR_ACCOUNTED)}")
    dbuf  = u64(b, DR_DBUF)
    dnode = u64(b, DR_DNODE)
    ppar  = u64(b, DR_PARENT)
    P(f"  dr_dbuf={ptr(dbuf)}   dr_dnode={ptr(dnode)}   dr_parent={ptr(ppar)}")
    dr_bp = dm.bp_decode(b[DR_BP_COPY:DR_BP_COPY + dm.BLKPTR_SIZE])
    P(f"  dr_bp_copy (child on-disk blkptr): {fmt_bp(dr_bp)}")
    ch = u64(b, DI_DR_CHILDREN)
    P(f"  dt.di.dr_children list_first={ptr(ch)}  "
      f"({'NON-EMPTY -> dr is an indirect (has children)' if ch else 'empty (leaf dr)'})")
    return dbuf, dnode

def decode_dnode(b, P, label):
    P(f"\n--- dnode ({label}) ---")
    typ = i32(b, DN_TYPE)
    P(f"  dn_objset={ptr(u64(b,DN_OBJSET))}  dn_object={u64(b,DN_OBJECT)}  "
      f"dn_dbuf={ptr(u64(b,DN_DBUF))}  dn_phys={ptr(u64(b,DN_PHYS))} [ptr; not in dump]")
    P(f"  dn_type={typ} ({dm.ot_name(typ)})  dn_bonuslen={u16(b,DN_BONUSLEN)}  "
      f"dn_dirtycnt={u8(b,DN_DIRTYCNT)}  dn_zio={ptr(u64(b,DN_ZIO))}")
    nnbp  = list(b[DN_NEXT_NBLKPTR:DN_NEXT_NBLKPTR+4])
    nnlvl = list(b[DN_NEXT_NLEVELS:DN_NEXT_NLEVELS+4])
    P(f"  dn_next_nblkptr={nnbp}  dn_next_nlevels={nnlvl}  "
      f"({ 'PROMOTION SCHEDULED this txg (dn_next_nlevels set!)' if any(nnlvl) else 'no pending promotion' })")

def decode_dbuf(b, P, label, is_parent=False):
    P(f"\n--- dbuf ({label}) ---")
    st = i32(b, DB_STATE)
    P(f"  db_object={u64(b,DB_OBJECT)}  db_blkid={u64(b,DB_BLKID)}  "
      f"db_level={u8(b,DB_LEVEL)}  db_state={st} ({DBUF_STATES.get(st,'?')})  "
      f"db_dirtycnt={u8(b,DB_DIRTYCNT)}")
    P(f"  db_dnode={ptr(u64(b,DB_DNODE))}  db_objset={ptr(u64(b,DB_OBJSET))}  "
      f"db_buf={ptr(u64(b,DB_BUF))}  db_data={ptr(u64(b,DB_DATA))}  "
      f"db_size={u64(b,DB_SIZE):#x}")
    bp_ptr = u64(b, DB_BLKPTR)
    P(f"  db_blkptr (PTR)={ptr(bp_ptr)}   "
      f"[dbuf->db_blkptr is a *pointer*; its 128B target was not dumped offline, so the blkptr content is unavailable here (the live decoder followed it). Do NOT treat any in-struct bytes at 0x60 as a blkptr.]")
    P(f"  db_parent={ptr(u64(b,DB_PARENT))}")
    dpend = u64(b, DB_DATA_PENDING)
    drec  = u64(b, DB_DIRTY_RECORDS)
    P(f"  db_data_pending={ptr(dpend)}   "
      f"<== {'NULL  (THE CRASH: parent never dirtied this txg)' if (is_parent and dpend==0) else ('' )}")
    P(f"  db_dirty_records_head={ptr(drec)}  "
      f"({'EMPTY -> never dirtied this txg' if drec==0 else 'dirty list non-empty'})")
    return u64(b, DB_DNODE), u8(b, DB_LEVEL), u64(b, DB_PARENT), dpend, drec

def main():
    d = sys.argv[1] if len(sys.argv) > 1 else HERE
    bdr   = load(d, 'crash_dr',        DR_SIZE)
    bdn   = load(d, 'crash_dn',        DNODE_SIZE)
    bdb   = load(d, 'crash_db',        DBUF_SIZE)
    bpar  = load(d, 'crash_parent',    DBUF_SIZE)
    bpdn  = load(d, 'crash_parent_dn', DNODE_SIZE)

    out = []
    P = out.append
    P("=" * 74)
    P(" O1 o1_ds CRASH DECODE — OFFLINE (from captured crash_*.bin dumps)")
    P(" dbuf_write, dbuf.c:5411:  pio = parent->db_data_pending->dr_zio;  (NULL)")
    P("=" * 74)

    if not (bdb and bpar):
        P("\n!! fatal: crash_db.bin / crash_parent.bin missing — cannot decode")
        print("\n".join(out)); sys.exit(2)

    # child + parent identities
    db_dnode, db_level, db_parent, db_dpend, db_drec = decode_dbuf(bdb, P, 'CHILD db = dr->dr_dbuf (R14)')
    par_dnode, par_level, par_parent, par_dpend, par_drec = decode_dbuf(bpar, P, 'PARENT = db->db_parent  (the NULL-deref source)', is_parent=True)

    if bdn:
        decode_dnode(bdn, P, 'CHILD dnode = dr->dr_dnode (RBX)')
    if bpdn:
        decode_dnode(bpdn, P, "PARENT dnode = parent->db_dnode")
    if bdr:
        dr_dbuf, dr_dnode = decode_dr(bdr, P)

    # ---- diagnosis ----
    P("\n" + "=" * 74)
    P(" DIAGNOSIS")
    P("=" * 74)
    P(f"  child:  obj={u64(bdb,DB_OBJECT)} blkid={u64(bdb,DB_BLKID)} level={db_level}  db_dnode={ptr(db_dnode)}  db_parent={ptr(db_parent)}")
    P(f"  parent: obj={u64(bpar,DB_OBJECT)} blkid={u64(bpar,DB_BLKID)} level={par_level}  db_dnode={ptr(par_dnode)}  db_data_pending={ptr(par_dpend)}")
    same_dn = db_dnode == par_dnode
    lvl_ok  = (par_level == db_level + 1)
    P(f"  parent.db_dnode == child.db_dnode ? {same_dn}   (a parent in the SAME dnode tree must match)")
    P(f"  parent.db_level == child.db_level+1 ? {lvl_ok}  (child={db_level} parent={par_level})")
    if par_dpend == 0:
        P(f"  >>> CONFIRMED: parent->db_data_pending == NULL.")
        P(f"      parent was NEVER dirtied this txg (dirty_records_head={ptr(par_drec)}),")
        P(f"      yet the child (obj={u64(bdb,DB_OBJECT)} blkid={u64(bdb,DB_BLKID)} level={db_level}) references it as its")
        P(f"      parent -> the in-memory dirty hierarchy is inconsistent with the OX-imported on-disk state.")
    else:
        P(f"  parent->db_data_pending is NON-NULL ({ptr(par_dpend)}) — re-examine the fault path.")
    if same_dn and lvl_ok:
        P(f"  parent (obj={u64(bpar,DB_OBJECT)} blkid={u64(bpar,DB_BLKID)} level={par_level}) is the interior node of the")
        P(f"  same dnode; its data block was synced as a child of a parent that C never dirtied —")
        P(f"  i.e. C walked a dbuf parent pointer that does not correspond to a dirtied interior this txg.")
    print("\n".join(out))
    print(f"\n(decoded offline from {d}; live kcore is no longer available post-reboot)")

if __name__ == '__main__':
    main()
