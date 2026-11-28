// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: volumes.

use super::common::*;
use super::*;
use crate::zvol::Volume;

#[test]
pub(super) fn set_volsize_defense_gates() {
    let mut pool = make_pool();
    let blksz: u64 = 64 * 1024;
    let dsobj = pool
        .create_volume("vol", 1 << 20, blksz, TXG)
        .expect("create volume");
    pool.create_dataset("fs", TXG).expect("create fs");
    let fsobj = pool.dataset_by_name("tank/fs").expect("fs").dsobj;
    // A filesystem is refused (the CLI carries C's `does not apply to
    // datasets of this type` wording; the engine is defense-in-depth).
    assert!(
        matches!(
            pool.set_volsize(fsobj, 1 << 20, TXG),
            Err(Error::InvalidArgument)
        ),
        "a filesystem is not a volume"
    );
    // A zero size (C `cannot be zero`).
    assert!(
        matches!(pool.set_volsize(dsobj, 0, TXG), Err(Error::InvalidArgument)),
        "a zero volsize is refused"
    );
    // A non-multiple (C `must be a multiple of volume block size`).
    assert!(
        matches!(
            pool.set_volsize(dsobj, (1 << 20) + 1, TXG),
            Err(Error::InvalidArgument)
        ),
        "a non-multiple volsize is refused"
    );
    // A missing dataset.
    assert!(
        matches!(
            pool.set_volsize(123456, 1 << 20, TXG),
            Err(Error::DatasetNotFound)
        ),
        "a missing dataset is refused"
    );
    // A no-op set (equal value) succeeds.
    pool.set_volsize(dsobj, 1 << 20, TXG)
        .expect("a no-op set succeeds");
}

#[test]
pub(super) fn set_volsize_accounts_the_delta() {
    let mut pool = make_pool();
    let blksz: u64 = 64 * 1024;
    let volsize: u64 = 1 << 20;
    let dsobj = pool
        .create_volume("vol", volsize, blksz, TXG)
        .expect("create volume");
    let avail_after_create = pool.space_available();
    assert_eq!(
        pool.dataset(dsobj).expect("vol").prop_used(),
        volsize,
        "used == volsize from birth"
    );

    // Grow: the delta is charged (C `zvol` grow's accounting half).
    let new: u64 = 3 * (1 << 20);
    pool.set_volsize(dsobj, new, TXG).expect("grow");
    let ds = pool.dataset(dsobj).expect("vol");
    assert_eq!(
        ds.props.get_integer("volsize").expect("volsize"),
        new,
        "the new volsize is persisted"
    );
    assert_eq!(ds.prop_used(), new, "the grow delta is on the own dir");
    assert!(
        pool.space_available() <= avail_after_create - (new - volsize),
        "the grow delta is charged to the pool"
    );

    // Shrink: the delta is released (C `zvol` shrink's free half).
    pool.set_volsize(dsobj, volsize, TXG).expect("shrink");
    let ds = pool.dataset(dsobj).expect("vol");
    assert_eq!(
        ds.props.get_integer("volsize").expect("volsize"),
        volsize,
        "the shrunk volsize is persisted"
    );
    assert_eq!(
        ds.prop_used(),
        volsize,
        "the shrink delta is off the own dir"
    );
    assert!(
        pool.space_available() >= avail_after_create,
        "the shrink delta is released to the pool"
    );
}

#[test]
pub(super) fn new_layout_volume_survives_a_reopen() {
    // The C-importable (NEW) dir-tree layout (G4b): the volume is created
    // with the C `zvol_create` object set and must survive a close / open
    // (the re-open restores `vol_obj` from the `volsize` / `volblocksize`
    // props records — `walk_new_dir`).
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let (mut pool, _root) = new_layout_pool(mem.clone());
    pool.sync(TXG)
        .expect("sync the B→A pool (materialize the space maps)");
    let dsobj = pool
        .create_volume("vol", 1 << 20, 64 * 1024, TXG)
        .expect("create volume");
    // One volume block of data (the data path through the MOS).
    {
        let mut mos = Objset::open(
            pool.sb().clone(),
            pool.arc(),
            MOS_OBJSET_ID,
            TXG,
            pool.exec(),
        )
        .expect("mos");
        let data = vec![0x5A; 64 * 1024];
        mos.write(dsobj + 1, 0, data, TXG, pool.arc(), pool.exec())
            .expect("write");
        // Adopt the durable superblock the write advanced (the block was
        // allocated out of the MOS copy, not this pool's).
        (*pool.sb) = *mos.close();
    }
    pool.sync(TXG)
        .expect("sync (commit the volume to the C-MOS)");
    // A C-model pool has no OxideFS superblock, so the reopen is the
    // C-root import (the production path a `zpool import` takes).
    let ms_array = pool
        .metaslab_array_obj()
        .expect("the metaslab_array object");
    let root = pool.last_mos_root().expect("the refreshed MOS root");
    let exec = DslExecutor::new(MockExecutor::with_memory(mem.clone()));
    let pool2 = DslPool::open_from_c_root(
        "tank",
        arc(),
        exec,
        TXG,
        root,
        VDEV,
        Some(ASHIFT),
        None,
        Some(ms_array),
        None,
        entropy(),
    )
    .expect("open_from_c_root");
    let ds2 = pool2
        .dataset_by_name("tank/vol")
        .expect("the volume survives a NEW-layout reopen (G4b)");
    assert_eq!(ds2.dsobj, dsobj);
    assert_eq!(
        ds2.vol_obj,
        dsobj + 1,
        "the `vol_obj` link is restored from the props records"
    );
    let vol = Volume::open(&pool2, "vol").expect("the volume opens");
    assert_eq!(vol.volsize(), 1 << 20);
    assert_eq!(vol.volblocksize(), 64 * 1024);
    // The data survives too.
    let back = vol.read(&pool2, 0, 64 * 1024, TXG).expect("read");
    assert_eq!(back, vec![0x5A; 64 * 1024]);
}

#[test]
pub(super) fn create_volume_reserves_and_links() {
    let mut pool = make_pool();
    let avail_before = pool.space_available();
    let volsize: u64 = 1 << 20;
    let volblocksize: u64 = 64 * 1024;
    let dsobj = pool
        .create_volume("vol", volsize, volblocksize, TXG)
        .expect("create volume");
    let ds = pool.dataset(dsobj).expect("volume dataset");
    assert_eq!(ds.name, "tank/vol");
    assert_eq!(ds.prop_type(), "volume");
    assert_eq!(
        ds.vol_obj,
        dsobj + 1,
        "the volume object is the next MOS object"
    );
    assert_eq!(
        ds.props.get("mountpoint").expect("mountpoint"),
        DslPropValue::Str("none".to_string())
    );
    assert_eq!(ds.props.get_integer("volsize").expect("volsize"), volsize);
    assert_eq!(
        ds.props.get_integer("volblocksize").expect("volblocksize"),
        volblocksize
    );
    // The C `dsl_dataset_diduse_space(ds, vsize)`: used == volsize
    // from birth.
    assert_eq!(ds.prop_used(), volsize);
    assert_eq!(ds.prop_refer(), volsize);
    // The whole reservation is subtracted from the available space.
    assert!(pool.space_available() <= avail_before - volsize);
}

#[test]
pub(super) fn create_volume_validates() {
    let mut pool = make_pool();
    let blksz: u64 = 64 * 1024;
    // A size that is not a multiple of the block size (C → EINVAL).
    assert!(
        matches!(
            pool.create_volume("v1", (1 << 20) + 1, blksz, TXG),
            Err(Error::InvalidArgument)
        ),
        "a non-multiple volsize is rejected"
    );
    // A non-power-of-two block size (C → EINVAL).
    assert!(
        matches!(
            pool.create_volume("v2", 1 << 20, 60 * 1024, TXG),
            Err(Error::InvalidArgument)
        ),
        "a non-power-of-two volblocksize is rejected"
    );
    // A zero size.
    assert!(
        matches!(
            pool.create_volume("v3", 0, blksz, TXG),
            Err(Error::InvalidArgument)
        ),
        "a zero volsize is rejected"
    );
    // A missing parent (C → ENOENT).
    assert!(
        matches!(
            pool.create_volume("a/b/vol", 1 << 20, blksz, TXG),
            Err(Error::DatasetNotFound)
        ),
        "a missing parent is rejected"
    );
    // A duplicate name (C → EEXIST).
    pool.create_volume("vol", 1 << 20, blksz, TXG)
        .expect("create");
    assert!(
        matches!(
            pool.create_volume("vol", 1 << 20, blksz, TXG),
            Err(Error::AlreadyExists)
        ),
        "a duplicate is rejected"
    );
    // A reservation the pool cannot hold (C → ENOSPC).
    assert!(
        matches!(
            pool.create_volume("big", 16 << 20, blksz, TXG),
            Err(Error::NoSpaceLeft)
        ),
        "an over-sized reservation is rejected"
    );
}

#[test]
pub(super) fn close_and_open_roundtrip_preserves_volume() {
    let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
    let mut pool = DslPool::create(
        "tank",
        VDEV,
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem.clone())),
        entropy(),
        TXG,
    )
    .expect("create");
    let dsobj = pool
        .create_volume("vol", 1 << 20, 64 * 1024, TXG)
        .expect("create volume");
    // One volume block of data (the data path through the MOS).
    {
        let mut mos = Objset::open(
            pool.sb().clone(),
            pool.arc(),
            MOS_OBJSET_ID,
            TXG,
            pool.exec(),
        )
        .expect("mos");
        let data = vec![0x5A; 64 * 1024];
        mos.write(dsobj + 1, 0, data, TXG, pool.arc(), pool.exec())
            .expect("write");
    }
    let _sb = pool.close();

    let pool2 = DslPool::open(
        "tank",
        arc(),
        DslExecutor::new(MockExecutor::with_memory(mem)),
        TXG,
        entropy(),
    )
    .expect("open");
    let ds2 = pool2
        .dataset_by_name("tank/vol")
        .expect("the volume survives a reopen");
    assert_eq!(ds2.dsobj, dsobj);
    assert_eq!(ds2.vol_obj, dsobj + 1, "the link survives");
    assert_eq!(ds2.prop_type(), "volume");
    assert_eq!(ds2.props.get_integer("volsize").expect("volsize"), 1 << 20);
    // The data survives too.
    let mut mos = Objset::open(
        pool2.sb().clone(),
        pool2.arc(),
        MOS_OBJSET_ID,
        TXG,
        pool2.exec(),
    )
    .expect("mos");
    let back = mos
        .read(ds2.vol_obj, 0, TXG, pool2.arc(), pool2.exec())
        .expect("read");
    assert_eq!(back, vec![0x5A; 64 * 1024]);
}

#[test]
pub(super) fn destroy_volume_frees_the_vol_obj() {
    let mut pool = make_pool();
    let used_before = pool.used_space();
    let dsobj = pool
        .create_volume("vol", 1 << 20, 64 * 1024, TXG)
        .expect("create volume");
    let volobj = dsobj + 1;
    // Four real data blocks.
    {
        let mut mos = Objset::open(
            pool.sb().clone(),
            pool.arc(),
            MOS_OBJSET_ID,
            TXG,
            pool.exec(),
        )
        .expect("mos");
        for i in 0..4u64 {
            mos.write(
                volobj,
                i,
                vec![i as u8; 64 * 1024],
                TXG,
                pool.arc(),
                pool.exec(),
            )
            .expect("write");
        }
        // Adopt the durable superblock the writes advanced (the four
        // blocks were allocated out of the MOS copy, not this pool's).
        (*pool.sb) = *mos.close();
    }
    let used_with_data = pool.used_space();
    assert!(
        used_with_data >= used_before + 4 * 64 * 1024,
        "the blocks are allocated"
    );

    pool.destroy_dataset("vol", TXG, false, false)
        .expect("destroy");
    assert!(pool.dataset_by_name("tank/vol").is_none());
    // The volume data object is gone from MOS.
    let mut mos = Objset::open(
        pool.sb().clone(),
        pool.arc(),
        MOS_OBJSET_ID,
        TXG,
        pool.exec(),
    )
    .expect("mos");
    assert!(
        matches!(
            mos.read(volobj, 0, TXG, pool.arc(), pool.exec()),
            Err(Error::NotFound)
        ),
        "the volume object is freed"
    );
    assert!(
        pool.used_space() < used_with_data,
        "the written blocks are reclaimed"
    );
}
