import sys
sys.path.insert(0, "tests/parity")
from nvlist_xdr import decode_nvlist, dump

def dump_label0(imgpath):
    img = open(imgpath, "rb").read()
    NV = 114648
    off = 16 * 1024  # label 0 base 0 + VDEV_PHYS_OFFSET
    nv = img[off:off+NV]
    return decode_nvlist(nv)

def show(nv):
    # print top-level + vdev_tree fields (flat, no recursion into metaslabs)
    keys = ["type","id","guid","path","dev","devid","whole_disk","top_guid",
            "metaslab_array","metaslab_shift","ashift","asize","min_alloc","is_log",
            "state","hostname","version","name","vdev_children","create_txg","txg"]
    for k in keys:
        if k in nv:
            v = nv[k]
            print(f"  {k} = {v!r}")
    ft = nv.get("features_for_read")
    if ft:
        print(f"  features_for_read = {ft}")

k2 = dump_label0(sys.argv[1])
print("=== K2 pool label 0 (top-level) ===")
show(k2)
print("=== K2 vdev_tree ===")
show(k2.get("vdev_tree", {}))
