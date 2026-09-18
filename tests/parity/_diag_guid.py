#!/usr/bin/env python3
"""One-off diagnostic: dump a vdev's config nvlist guid/type/state fields raw.

Usage: _diag_guid.py FILE
Decodes label 0's config nvlist and prints the guid fields, vdev type,
path, and pool state so a C pool and a Rust pool can be compared for
guid *relationships* (which gate-2's mask set hides).
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import nvlist_xdr  # noqa: E402

LABEL_SIZE = 256 * 1024
CONFIG_OFFSET = 16 * 1024
CONFIG_SIZE = 112 * 1024


def main(path):
    data = open(path, "rb").read()
    off = CONFIG_OFFSET  # label 0 is at offset 0
    cfg = nvlist_xdr.decode_nvlist(data[off : off + CONFIG_SIZE])
    print(f"== {path} (size {len(data)}) ==")
    top = {k: cfg.get(k) for k in ("name", "state", "version", "hostname",
                                   "pool_guid", "top_guid", "guid", "txg",
                                   "vdev_children")}
    for k, v in top.items():
        print(f"  {k} = {v!r}")
    vt = cfg.get("vdev_tree", {})
    vkeys = ("type", "id", "guid", "top_guid", "path", "state", "create_txg",
             "metaslab_array", "asize", "ashift", "metaslab_shift",
             "vdev_children")
    print("  vdev_tree:")
    for k in vkeys:
        if k in vt:
            print(f"    {k} = {vt[k]!r}")
    # guid relationships
    pg, tg, vg = cfg.get("pool_guid"), cfg.get("top_guid"), vt.get("guid")
    print(f"  REL: pool_guid==top_guid? {pg == tg} | pool_guid==vdev.guid? {pg == vg} | top_guid==vdev.guid? {tg == vg}")


if __name__ == "__main__":
    main(sys.argv[1])
