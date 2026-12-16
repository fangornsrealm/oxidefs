#!/usr/bin/env python3
"""lc_zilhdr.py — decode the MOS (root objset) os_zil_header on disk.

The crash under test: on `zpool import`, C enters the zil_sync ZIL-destroy
path for an objset whose os_dsl_dataset is NULL (only the MOS / object 0 has
a NULL dataset). That only happens when the on-disk os_zil_header is
non-empty (zh_log != hole or zh_flags != 0) — i.e. C sees a "replay/destroy
ZIL" on the meta-objset and then dsl_dataset_feature_is_active(NULL,...) =>
NULL deref.

This tool reads the uberblock -> root block (objset_phys_t) and prints
os_zil_header at offset 512 (right after os_meta_dnode).

Usage: lc_zilhdr.py LEG0.img
"""
import sys, struct, os
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import lc_mos as M  # noqa: E402


def main():
    img = M.Image(sys.argv[1])
    ub_off, txg = M.find_uberblock(img)
    ub = img.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    print(f"uber txg={txg}")
    print(f"rootbp lsize={rootbp['lsize']} psize={rootbp['psize']} "
          f"comp={rootbp['comp']} asize={rootbp['dva'][0][0]}")
    rootblk = M.read_block(img, rootbp)
    print(f"root block decompressed size={len(rootblk)} (objset_phys_t)")

    os_zil_header = rootblk[512:512 + 96]
    zh_claim_txg     = struct.unpack_from("<Q", os_zil_header, 0)[0]
    zh_replay_seq    = struct.unpack_from("<Q", os_zil_header, 8)[0]
    # zh_log blkptr at 16
    log_lsize = struct.unpack_from("<I", os_zil_header, 16)[0]
    log_psize = struct.unpack_from("<I", os_zil_header, 20)[0]
    log_comp  = os_zil_header[24]
    log_cksum = os_zil_header[25]
    log_typ   = os_zil_header[26]
    log_dva0  = struct.unpack_from("<QQQQ", os_zil_header, 28)
    log_bytes = os_zil_header[16:16+128]
    zh_claim_blk_seq = struct.unpack_from("<Q", os_zil_header, 144)[0]
    zh_flags         = struct.unpack_from("<Q", os_zil_header, 152)[0]
    zh_claim_lr_seq  = struct.unpack_from("<Q", os_zil_header, 160)[0]

    print("\n== os_zil_header (offset 512) ==")
    print(f"  zh_claim_txg     = {zh_claim_txg}")
    print(f"  zh_replay_seq    = {zh_replay_seq}")
    print(f"  zh_log.lsize={log_lsize} psize={log_psize} comp={log_comp} "
          f"cksum={log_cksum} typ={log_typ}")
    print(f"  zh_log.dva0      = asize={log_dva0[0]} vdev={log_dva0[1]} "
          f"off={log_dva0[2]:#x} gang={log_dva0[3]}")
    print(f"  zh_log.all-zero  = {log_bytes == bytes(128)}")
    print(f"  zh_claim_blk_seq = {zh_claim_blk_seq}")
    print(f"  zh_flags         = {zh_flags:#x}")
    print(f"  zh_claim_lr_seq  = {zh_claim_lr_seq}")

    empty = (zh_claim_txg == 0 and zh_replay_seq == 0
             and log_bytes == bytes(128)
             and zh_claim_blk_seq == 0 and zh_flags == 0
             and zh_claim_lr_seq == 0)
    print()
    if empty:
        print("  ==> os_zil_header EMPTY  (zh_log is hole, flags 0)")
        print("      C would NOT enter the ZIL-destroy path for this objset.")
    else:
        print("  ==> os_zil_header NON-EMPTY  -> C WILL enter the ZIL-destroy")
        print("      path in zil_sync. If this is the MOS (ds==NULL) that is")
        print("      exactly the NULL-deref crash (dsl_dataset_feature_is_active(NULL)).")


if __name__ == "__main__":
    main()
