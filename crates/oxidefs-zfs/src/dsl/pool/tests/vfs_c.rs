// SPDX-License-Identifier: MIT OR Apache-2.0
//! I3 — the nine core VFS mutations + G6 projid on oxide's **own** C-layout
//! dataset (the real creation surface: `DslPool::zpl_mount_c` over the
//! golden-skeleton data objset — SA state, root znode 34 as an SA znode,
//! legacy 264-byte bonuses for engine-written znodes), not the simplified
//! `zfsfs` fixture.

use super::*;
use common::*;

use crate::sa::{sa_hdrsize, sa_layout_num};
use crate::zfsfs::{S_IFDIR, S_IFREG, ZFS_SET_MODE, ZFS_SET_UID};

/// Mount the real-surface C dataset (`tank/data`) and hand back the pool
/// (still owning the device + the adopted superblock) and the mounted [`Zfs`].
fn mount_c_dataset(mem: Arc<Mutex<Vec<u8>>>) -> (DslPool, u64, Zfs) {
    let (mut pool, _mos_root) = new_layout_pool(mem);
    pool.create_dataset("data", TXG).expect("create tank/data");
    // The K4 sync: wire the child's data objset + re-pack the MOS dnode
    // array so the child is C-visible.
    pool.sync(TXG).expect("sync (wire the child data objset)");
    let dsobj = pool
        .datasets
        .values()
        .find(|d| d.name == "tank/data")
        .expect("tank/data")
        .dsobj;
    let zfs = pool.zpl_mount_c(dsobj, TXG).expect("zpl_mount_c");
    (pool, dsobj, zfs)
}

/// G-10: `zpl_mount_c` reads the dataset's **explicit** `compression`
/// property and registers the resolved policy on the shared ARC (C
/// `dmu_write_policy` / `os->os_compress`), so the data-plane write path
/// compresses the dataset's blocks. An explicit `lz4` registers
/// `ZioCompress::Lz4`; the Klara default (`on`) and an unset value register
/// nothing (the write path's `Off` fallback — byte-for-byte unchanged).
#[test]
pub(super) fn zpl_mount_c_registers_the_datasets_compression_policy() {
    use crate::compress::ZioCompress;
    use crate::dsl::prop::DslPropValue;

    // lz4 → Lz4 registered.
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, dsobj, _zfs) = mount_c_dataset(mem.clone());
    pool.datasets
        .get_mut(&dsobj)
        .unwrap()
        .props
        .set("compression", DslPropValue::Str("lz4".into()))
        .expect("set compression=lz4");
    let _zfs = pool.zpl_mount_c(dsobj, TXG).expect("remount with lz4");
    assert_eq!(
        pool.arc().dataset_compress(dsobj),
        Some(ZioCompress::Lz4),
        "an explicit compression=lz4 registers Lz4 on the shared ARC"
    );

    // on (the Klara default) → nothing registered (the write path's Off
    // fallback — the pre-G-10 behavior).
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, dsobj, _zfs) = mount_c_dataset(mem.clone());
    pool.datasets
        .get_mut(&dsobj)
        .unwrap()
        .props
        .set("compression", DslPropValue::Str("on".into()))
        .expect("set compression=on");
    let _zfs = pool.zpl_mount_c(dsobj, TXG).expect("remount with on");
    assert_eq!(
        pool.arc().dataset_compress(dsobj),
        None,
        "the Klara default (on) registers no policy — Off fallback"
    );
}

/// The nine mutations round-trip on the real surface: create / write / read /
/// mkdir / rename / link / truncate / setattr (legacy **and** SA-root
/// branches) / unlink / rmdir, with the C error bars.
#[test]
pub(super) fn vfs_c_mutations_round_trip_on_the_real_surface() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (_pool, _dsobj, mut zfs) = mount_c_dataset(mem);
    let root = zfs.root();
    assert_eq!(
        root, 34,
        "the golden skeleton's root znode (the master node's ROOT entry)"
    );

    // -- create: the first zoid past the in-use skeleton (36 + 1 = 37) -----
    let f1 = zfs
        .create(root, b"f1", TXG, NOW, 1000, 1000, 0o644)
        .expect("create f1");
    assert_eq!(f1, 37, "C zoids extend past the skeleton");
    assert!(matches!(
        zfs.create(root, b"f1", TXG, NOW, 0, 0, 0o644),
        Err(Error::AlreadyExists)
    ));

    // -- write / read: byte-exact, partial, sparse past EOF ----------------
    let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(zfs.write(f1, 0, &data, TXG, NOW).expect("write"), 5000);
    assert_eq!(zfs.read(f1, 0, 5000, TXG).expect("read all"), data);
    assert_eq!(
        zfs.read(f1, 100, 100, TXG).expect("read mid"),
        data[100..200]
    );
    let size = zfs
        .write(f1, 6000, b"tail", TXG, NOW)
        .expect("sparse write");
    assert_eq!(size, 6004, "a past-EOF write grows to offset + len");
    let gap = zfs.read(f1, 5990, 20, TXG).expect("read across the gap");
    assert_eq!(gap.len(), 14, "a read past the end is clipped");
    assert!(gap[..10].iter().all(|b| *b == 0), "the hole reads as zeros");
    assert_eq!(&gap[10..14], b"tail");

    // -- getattr: the C stat projection ------------------------------------
    let st = zfs.getattr(f1, TXG).expect("getattr");
    assert_eq!(st.st_ino, f1);
    assert_eq!(st.st_mode, S_IFREG | 0o644);
    assert_eq!(st.st_size, 6004);
    assert_eq!(st.st_uid, 1000);
    assert_eq!(st.st_gid, 1000);
    assert_eq!(st.st_nlink, 1);
    assert_eq!(st.st_atime, NOW);
    assert_eq!(st.st_mtime, NOW);

    // -- mkdir --------------------------------------------------------------
    let d1 = zfs
        .mkdir(root, b"d1", TXG, NOW, 1000, 1000, 0o755)
        .expect("mkdir d1");
    assert_eq!(d1, 38, "second zoid in sequence");
    assert_eq!(
        zfs.getattr(d1, TXG).expect("getattr d1").st_mode,
        S_IFDIR | 0o755
    );
    let d2 = zfs
        .mkdir(root, b"d2", TXG, NOW, 0, 0, 0o755)
        .expect("mkdir d2");
    assert_eq!(d2, 39, "third zoid in sequence");

    // -- lookup / readdir ---------------------------------------------------
    assert_eq!(zfs.lookup(root, b"f1", TXG).expect("lookup f1"), f1);
    assert_eq!(zfs.lookup(root, b"d1", TXG).expect("lookup d1"), d1);
    let entries = zfs.readdir(root, TXG).expect("readdir");
    for (name, want) in [("f1", f1), ("d1", d1), ("d2", d2)] {
        assert!(
            entries.iter().any(|(n, z)| n == name && *z == want),
            "root carries {name}"
        );
    }
    assert!(matches!(
        zfs.lookup(root, b"nope", TXG),
        Err(Error::NotFound)
    ));

    // -- rename (root → d1; the simplified-fixture suite never renamed) ----
    zfs.rename(root, b"f1", d1, b"f1m", TXG).expect("rename");
    assert_eq!(zfs.lookup(d1, b"f1m", TXG).expect("lookup renamed"), f1);
    assert!(matches!(zfs.lookup(root, b"f1", TXG), Err(Error::NotFound)));
    assert!(matches!(
        zfs.rename(d1, b"f1m", d1, b"f1m", TXG),
        Err(Error::AlreadyExists)
    ));

    // -- link ×6: six names, one object (the C dn_nlinks) ------------------
    for i in 1..=5u32 {
        let name = alloc::format!("l{i}");
        zfs.link(d1, b"f1m", root, name.as_bytes(), TXG)
            .expect("link");
    }
    assert_eq!(
        zfs.getattr(f1, TXG).expect("getattr after links").st_nlink,
        6
    );
    let l2 = zfs.lookup(root, b"l2", TXG).expect("lookup l2");
    assert_eq!(l2, f1, "a hard link names the same zoid");
    assert_eq!(
        zfs.read(l2, 0, 100, TXG).expect("read via the link"),
        &data[..100]
    );

    // -- truncate: shrink clips the read; growth re-exposes the bytes ------
    // (C does not punch holes — the blocks stay, only `zn_size` moves).
    zfs.truncate(f1, 100, TXG).expect("truncate shrink");
    assert_eq!(zfs.getattr(f1, TXG).expect("getattr").st_size, 100);
    assert_eq!(
        zfs.read(f1, 0, 100, TXG).expect("read after shrink"),
        &data[..100]
    );
    zfs.truncate(f1, 200, TXG).expect("truncate grow");
    assert_eq!(zfs.getattr(f1, TXG).expect("getattr").st_size, 200);
    assert_eq!(
        zfs.read(f1, 150, 50, TXG).expect("re-exposed bytes"),
        &data[150..200]
    );

    // -- setattr: the legacy-znode branch (the 264-byte bonus path) --------
    zfs.setattr(
        f1,
        ZFS_SET_MODE | ZFS_SET_UID,
        0o600,
        2000,
        0,
        0,
        0,
        0,
        TXG,
        NOW + 1,
    )
    .expect("setattr f1");
    let st = zfs.getattr(f1, TXG).expect("getattr");
    assert_eq!(st.st_mode, S_IFREG | 0o600, "the type bits survive a chmod");
    assert_eq!(st.st_uid, 2000);
    assert_eq!(st.st_gid, 1000, "an unmasked attr is untouched");
    assert_eq!(st.st_size, 200);

    // -- setattr: the SA branch (root znode 34 is a zfs_sa_upgrade'd SA
    //     znode — the nine record attrs rewritten through the SA engine,
    //     every other present attr preserved) -------------------------------
    let root0 = zfs.getattr(root, TXG).expect("getattr root");
    zfs.setattr(root, ZFS_SET_MODE, 0o750, 0, 0, 0, 0, 0, TXG, NOW + 1)
        .expect("setattr root");
    let root1 = zfs.getattr(root, TXG).expect("getattr root");
    assert_eq!(root1.st_mode, S_IFDIR | 0o750);
    assert_eq!(root1.st_uid, root0.st_uid, "the root's other attrs survive");
    assert_eq!(root1.st_gid, root0.st_gid);
    assert_eq!(root1.st_size, root0.st_size);
    assert_eq!(root1.st_nlink, root0.st_nlink);

    // -- the C error bars ----------------------------------------------------
    assert!(matches!(
        zfs.write(root, 0, b"x", TXG, NOW),
        Err(Error::IsADirectory)
    ));
    assert!(matches!(
        zfs.truncate(root, 0, TXG),
        Err(Error::IsADirectory)
    ));
    assert!(matches!(
        zfs.mkdir(root, b"d1", TXG, NOW, 0, 0, 0o755),
        Err(Error::AlreadyExists)
    ));
    assert!(matches!(
        zfs.unlink(root, b"d1", TXG),
        Err(Error::NotPermitted)
    ));
    assert!(matches!(zfs.rmdir(root, b"d1", TXG), Err(Error::NotEmpty)));
    assert!(matches!(
        zfs.rmdir(d1, b"f1m", TXG),
        Err(Error::NotADirectory)
    ));
    assert!(matches!(
        zfs.link(root, b"d1", root, b"dl", TXG),
        Err(Error::NotPermitted)
    ));

    // -- rmdir (empty) + unlink with surviving links -------------------------
    zfs.rmdir(root, b"d2", TXG).expect("rmdir empty d2");
    assert!(matches!(zfs.getattr(d2, TXG), Err(Error::NotFound)));
    zfs.unlink(root, b"l1", TXG).expect("unlink l1");
    assert_eq!(
        zfs.getattr(f1, TXG).expect("getattr").st_nlink,
        5,
        "an unlinked name drops the link count; the object survives"
    );
    for i in 2..=5u32 {
        let name = alloc::format!("l{i}");
        zfs.unlink(root, name.as_bytes(), TXG).expect("unlink l");
    }
    assert_eq!(zfs.getattr(f1, TXG).expect("getattr").st_nlink, 1);
    zfs.unlink(d1, b"f1m", TXG).expect("unlink the last name");
    assert!(
        matches!(zfs.getattr(f1, TXG), Err(Error::NotFound)),
        "the object is freed with its last name"
    );
    zfs.rmdir(root, b"d1", TXG).expect("rmdir d1 (now empty)");
    assert!(matches!(zfs.getattr(d1, TXG), Err(Error::NotFound)));
}

/// G6: `set_projid` on a legacy C znode upgrades it to the SA form (C
/// `sa_add_projid`'s legacy branch) — the pinned end state (280-byte bonus,
/// the new layout 3, `DMU_OT_SA` bonustype) — then an SA update, then a
/// clear; `get_projid` reads all three states back.
#[test]
pub(super) fn vfs_c_set_projid_upgrades_the_legacy_znode_to_sa() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, dsobj, mut zfs) = mount_c_dataset(mem);
    let root = zfs.root();

    // The C error bars (directories never carry a projid; no such znode).
    assert!(matches!(
        zfs.set_projid(root, 5, TXG),
        Err(Error::IsADirectory)
    ));
    assert!(matches!(zfs.set_projid(999, 5, TXG), Err(Error::NotFound)));

    let f = zfs
        .create(root, b"p", TXG, NOW, 0, 0, 0o644)
        .expect("create p");
    assert_eq!(zfs.get_projid(f, TXG).expect("unset"), 0, "0 = unset");
    zfs.set_projid(f, 0, TXG)
        .expect("clear a legacy znode (no-op)");
    assert_eq!(zfs.get_projid(f, TXG).expect("still unset"), 0);

    // Set → the legacy → SA upgrade.
    zfs.set_projid(f, 42, TXG).expect("set_projid 42 (upgrade)");
    assert_eq!(zfs.get_projid(f, TXG).expect("get 42"), 42);
    // The record is intact through the upgrade.
    let st = zfs.getattr(f, TXG).expect("getattr");
    assert_eq!(st.st_mode, S_IFREG | 0o644);
    assert_eq!(st.st_nlink, 1);

    // Hand the sb off and pin the durable on-disk shape.
    let (sb, _reg) = zfs.close();
    pool.adopt_dataset_objset_sb(dsobj, sb);
    {
        let mut os =
            Objset::open((*pool.sb).clone(), &pool.arc, dsobj, TXG, &pool.exec).expect("objset");
        let bonus = os.bonus(f, &pool.arc, TXG, &pool.exec).expect("bonus");
        assert_eq!(bonus.len(), 280, "8-byte SA header + 264 legacy + 8 projid");
        assert_eq!(sa_hdrsize(&bonus), 8, "the SA header is present");
        assert_eq!(
            sa_layout_num(&bonus) as u64,
            3,
            "the new (16-legacy + projid) layout"
        );
        assert_eq!(
            os.dnode(f).expect("dnode").phys().dn_bonustype,
            ot::SA,
            "the dnode's bonus type is flipped to DMU_OT_SA"
        );
    }

    // Remount: the SA-form record reads back; the SA-update and clear paths
    // run on the upgraded znode.
    let mut zfs = pool.zpl_mount_c(dsobj, TXG).expect("remount");
    assert_eq!(zfs.get_projid(f, TXG).expect("get 42 after remount"), 42);
    zfs.set_projid(f, 7, TXG).expect("set_projid 7 (SA update)");
    assert_eq!(zfs.get_projid(f, TXG).expect("get 7"), 7);
    zfs.set_projid(f, 0, TXG).expect("clear (sa_remove)");
    assert_eq!(zfs.get_projid(f, TXG).expect("cleared"), 0);
    // The record is still intact after the SA-form writes.
    let st = zfs.getattr(f, TXG).expect("getattr");
    assert_eq!(st.st_mode, S_IFREG | 0o644);
    assert_eq!(st.st_nlink, 1);
}

/// Durability: the mutations (create / write / mkdir / rename / link /
/// setattr on the SA root / `set_projid`) survive `Zfs::close` → sb adopt →
/// pool sync → remount — re-decoded from the durable records, the upgraded
/// znode's SA shape included.
#[test]
pub(super) fn vfs_c_mutations_are_durable_across_remount() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, dsobj, mut zfs) = mount_c_dataset(mem);
    let root = zfs.root();

    let data: Vec<u8> = (0..3000u32).map(|i| (i * 7) as u8).collect();
    let f = zfs
        .create(root, b"file", TXG, NOW, 111, 222, 0o644)
        .expect("create");
    zfs.write(f, 0, &data, TXG, NOW).expect("write");
    let d = zfs
        .mkdir(root, b"sub", TXG, NOW, 111, 222, 0o755)
        .expect("mkdir");
    zfs.rename(root, b"file", d, b"file2", TXG).expect("rename");
    zfs.link(d, b"file2", root, b"hard", TXG).expect("link");
    zfs.setattr(root, ZFS_SET_MODE, 0o750, 0, 0, 0, 0, 0, TXG, NOW + 1)
        .expect("setattr the SA root");
    zfs.set_projid(f, 42, TXG)
        .expect("set_projid (legacy → SA)");

    // The C hand-off: close the objset, adopt the sb, sync (the C-visible
    // re-pack), remount.
    let (sb, _reg) = zfs.close();
    pool.adopt_dataset_objset_sb(dsobj, sb);
    pool.sync(TXG).expect("sync (re-pack the data objset)");
    // Repack invariant (the I3 `Corrupt` regression): after the sync re-pack,
    // every C-view object in a dnode-array slot group names that group's
    // **single** packed block. A stale sibling c_view naming the orphaned
    // old block would let an ARC hit under the shared bookmark serve the old
    // block's zero slot — `Error::Corrupt` on the converged object's read.
    {
        let mut by_group: std::collections::BTreeMap<u64, std::collections::BTreeSet<u64>> =
            std::collections::BTreeMap::new();
        for ((os, obj), (bp, _)) in pool.sb.c_views.iter() {
            if *os == dsobj {
                by_group
                    .entry(obj / 32)
                    .or_default()
                    .insert(bp.blk_dva[0].offset);
            }
        }
        for (group, blocks) in &by_group {
            assert_eq!(
                blocks.len(),
                1,
                "slot group {group}: every C-view names the one re-packed block"
            );
        }
    }
    let zfs = pool.zpl_mount_c(dsobj, TXG).expect("remount");

    assert_eq!(zfs.root(), root, "the remounted root is the same zoid");
    let d2 = zfs.lookup(root, b"sub", TXG).expect("lookup sub");
    assert_eq!(d2, d);
    let f2 = zfs
        .lookup(d, b"file2", TXG)
        .expect("lookup the renamed file");
    assert_eq!(f2, f);
    assert_eq!(zfs.lookup(root, b"hard", TXG).expect("lookup the link"), f);
    assert_eq!(zfs.read(f, 0, 3000, TXG).expect("read back"), data);
    let st = zfs.getattr(f, TXG).expect("getattr");
    assert_eq!(st.st_nlink, 2, "the link count survived");
    assert_eq!(st.st_uid, 111);
    assert_eq!(st.st_gid, 222);
    assert_eq!(
        zfs.getattr(root, TXG).expect("getattr root").st_mode,
        S_IFDIR | 0o750,
        "the SA-root chmod survived"
    );
    assert_eq!(zfs.get_projid(f, TXG).expect("projid survived"), 42);
    // The upgraded znode's durable shape (the pinned end state).
    {
        let mut os =
            Objset::open((*pool.sb).clone(), &pool.arc, dsobj, TXG, &pool.exec).expect("objset");
        let bonus = os.bonus(f, &pool.arc, TXG, &pool.exec).expect("bonus");
        assert_eq!(bonus.len(), 280, "280-byte SA bonus after the remount");
        assert_eq!(
            sa_layout_num(&bonus) as u64,
            3,
            "layout 3 after the remount"
        );
    }
}
