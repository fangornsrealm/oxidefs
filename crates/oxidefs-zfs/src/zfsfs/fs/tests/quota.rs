// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: quotas (user / group / objquota / dataset + the C-parity gates).

use super::common::*;
use super::*;

#[test]
pub(super) fn set_get_user_quota_roundtrip() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    // No quota table yet: get is 0 (C "none").
    assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 0);
    zfs.set_user_quota(1000, 4096, TXG).unwrap();
    assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 4096);
    // A different uid is unaffected.
    assert_eq!(zfs.get_user_quota(1001, TXG).unwrap(), 0);
    // Reset clears it back to "none".
    zfs.set_user_quota(1000, 0, TXG).unwrap();
    assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 0);
}

#[test]
pub(super) fn set_get_group_quota_roundtrip() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    assert_eq!(zfs.get_group_quota(2000, TXG).unwrap(), 0);
    zfs.set_group_quota(2000, 8192, TXG).unwrap();
    assert_eq!(zfs.get_group_quota(2000, TXG).unwrap(), 8192);
    zfs.set_group_quota(2000, 0, TXG).unwrap();
    assert_eq!(zfs.get_group_quota(2000, TXG).unwrap(), 0);
}

#[test]
pub(super) fn user_and_group_used_sum_owned_file_sizes() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    // uid 1000 owns a (4096) + b (8192); uid 5000 owns c (16384).
    // gid 2000 owns a + c; gid 3000 owns b.
    let a = zfs.create(root, b"a", TXG, 100, 1000, 2000, 0o644).unwrap();
    let b = zfs.create(root, b"b", TXG, 100, 1000, 3000, 0o644).unwrap();
    let c = zfs.create(root, b"c", TXG, 100, 5000, 2000, 0o644).unwrap();
    zfs.write(a, 0, &vec![0u8; 4096], TXG, 200).unwrap();
    zfs.write(b, 0, &vec![0u8; 8192], TXG, 200).unwrap();
    zfs.write(c, 0, &vec![0u8; 16384], TXG, 200).unwrap();
    assert_eq!(zfs.user_used(1000, TXG).unwrap(), 4096 + 8192);
    assert_eq!(zfs.user_used(5000, TXG).unwrap(), 16384);
    // An owner with no files is 0.
    assert_eq!(zfs.user_used(9999, TXG).unwrap(), 0);
    assert_eq!(zfs.group_used(2000, TXG).unwrap(), 4096 + 16384);
    assert_eq!(zfs.group_used(3000, TXG).unwrap(), 8192);
    // Setting a quota does not change the used sum (they're independent),
    // and the quota table object is not counted as a znode in `statfs`.
    zfs.set_user_quota(1000, 65536, TXG).unwrap();
    assert_eq!(zfs.user_used(1000, TXG).unwrap(), 4096 + 8192);
    assert_eq!(zfs.statfs().f_files, 3);
}

#[test]
pub(super) fn quota_survives_crash_reopen() {
    let mem = fresh_mem();
    {
        let mut zfs = make_fs(mem.clone());
        let root = ZFS_ROOT_OBJECT;
        let zoid = zfs.create(root, b"persist", TXG, 100, 0, 0, 0o644).unwrap();
        zfs.write(zoid, 0, &vec![0x5Au8; 4096], TXG, 200).unwrap();
        zfs.set_user_quota(0, 16384, TXG).unwrap();
        zfs.set_group_quota(0, 32768, TXG).unwrap();
        drop(zfs); // crash
    }
    let zfs = reopen(&mem);
    assert_eq!(zfs.get_user_quota(0, TXG).unwrap(), 16384);
    assert_eq!(zfs.get_group_quota(0, TXG).unwrap(), 32768);
    // The used sum is derivable from the durable records (uid 0 / gid 0).
    assert_eq!(zfs.user_used(0, TXG).unwrap(), 4096);
    assert_eq!(zfs.group_used(0, TXG).unwrap(), 4096);
}

// -- P1.8 quota enforcement (C `zfs_id_overblockquota` → EDQUOT) -------

#[test]
pub(super) fn write_rejected_once_user_quota_reached() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
    zfs.set_user_quota(1000, 4096, TXG).unwrap();
    // used (0) < quota: the write that reaches the quota is allowed (C
    // checks `used >= quota` before each chunk; the crossing chunk passes).
    zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
    // used (4096) >= quota (4096): the next write is rejected (EDQUOT).
    assert_eq!(
        zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
        Error::QuotaExceeded
    );
    // The rejected write changed nothing.
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
    // A different owner (uid 5000, no quota) can still write.
    let g = zfs.create(root, b"g", TXG, 100, 5000, 2000, 0o644).unwrap();
    zfs.write(g, 0, &vec![0u8; 4096], TXG, 200).unwrap();
}

#[test]
pub(super) fn write_rejected_once_group_quota_reached() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
    zfs.set_group_quota(2000, 4096, TXG).unwrap();
    zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
    assert_eq!(
        zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
        Error::QuotaExceeded
    );
}

// -- P1.8 dataset quota (C `zfs set quota=` → ENOSPC) -----------------

#[test]
pub(super) fn set_get_dataset_quota_roundtrip() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    // No quota at all: 0 (C "none").
    assert_eq!(zfs.get_dataset_quota(TXG).unwrap(), 0);
    zfs.set_dataset_quota(65536, TXG).unwrap();
    assert_eq!(zfs.get_dataset_quota(TXG).unwrap(), 65536);
    // Clearing reverts it to "none".
    zfs.set_dataset_quota(0, TXG).unwrap();
    assert_eq!(zfs.get_dataset_quota(TXG).unwrap(), 0);
}

#[test]
pub(super) fn dataset_quota_survives_crash_reopen() {
    let mem = fresh_mem();
    {
        let mut zfs = make_fs(mem.clone());
        zfs.set_dataset_quota(32768, TXG).unwrap();
        drop(zfs); // crash
    }
    let zfs = reopen(&mem);
    assert_eq!(zfs.get_dataset_quota(TXG).unwrap(), 32768);
}

#[test]
pub(super) fn write_rejected_when_dataset_quota_would_be_overshot() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"f", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.set_dataset_quota(4096, TXG).unwrap();
    // used (0) + 4096 <= 4096: the write that reaches the quota is allowed.
    zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
    // used (4096) + 1 > 4096: the overshooting write is refused (ENOSPC).
    assert_eq!(
        zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
        Error::NoSpaceLeft
    );
    // The refused write changed nothing.
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
}

#[test]
pub(super) fn past_eof_write_grows_by_size_not_byte_count() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"f", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.set_dataset_quota(4096, TXG).unwrap();
    // One byte written at offset 4096 grows the file to 4097 — past the
    // budget — so it is refused even though only 1 byte is written (the
    // increment is the size growth, not the byte count).
    assert_eq!(
        zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
        Error::NoSpaceLeft
    );
    // The same write within a larger budget is allowed.
    zfs.set_dataset_quota(8192, TXG).unwrap();
    zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap();
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4097);
}

#[test]
pub(super) fn write_refused_when_dataset_quota_spans_files() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    // Two files together exceed the 8192 budget — a *dataset* (not
    // owner) limit, so it catches b's write even though b has no owner quota.
    let a = zfs.create(root, b"a", TXG, 100, 0, 0, 0o644).unwrap();
    let b = zfs.create(root, b"b", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.set_dataset_quota(8192, TXG).unwrap();
    zfs.write(a, 0, &vec![0u8; 8192], TXG, 200).unwrap(); // used at quota
    assert_eq!(
        zfs.write(b, 0, &[0u8], TXG, 200).unwrap_err(),
        Error::NoSpaceLeft
    );
}

#[test]
pub(super) fn dataset_quota_clear_readmits_writes() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"f", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.set_dataset_quota(4096, TXG).unwrap();
    zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
    assert_eq!(
        zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap_err(),
        Error::NoSpaceLeft
    );
    // Clearing the dataset quota re-admits the write.
    zfs.set_dataset_quota(0, TXG).unwrap();
    zfs.write(zoid, 4096, &[0u8], TXG, 200).unwrap();
}

#[test]
pub(super) fn truncate_growth_refused_when_dataset_quota_would_be_overshot() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"f", TXG, 100, 0, 0, 0o644).unwrap();
    zfs.set_dataset_quota(4096, TXG).unwrap();
    zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap(); // used at quota
                                                             // A growth would overshoot the dataset budget: refused (ENOSPC).
    assert_eq!(
        zfs.truncate(zoid, 8192, TXG).unwrap_err(),
        Error::NoSpaceLeft
    );
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
    // A shrink is always allowed.
    zfs.truncate(zoid, 2048, TXG).unwrap();
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 2048);
}

#[test]
pub(super) fn write_allowed_when_quota_absent_or_cleared() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
    // No quota at all: writes of any size are allowed.
    zfs.write(zoid, 0, &vec![0u8; 8192], TXG, 200).unwrap();
    // A quota set *above* the used sum is not hit.
    zfs.set_user_quota(1000, 16384, TXG).unwrap();
    zfs.write(zoid, 8192, &vec![0u8; 4096], TXG, 200).unwrap(); // used 12288 < 16384
                                                                // Clearing the quota (0) re-admits writes past the old limit.
    zfs.set_user_quota(1000, 0, TXG).unwrap();
    zfs.write(zoid, 12288, &vec![0u8; 1024], TXG, 200).unwrap();
}

#[test]
pub(super) fn truncate_growth_rejected_when_owner_over_quota() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
    zfs.set_user_quota(1000, 4096, TXG).unwrap();
    zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap(); // used at quota
                                                             // Growth would push used past the quota: rejected (EDQUOT).
    assert_eq!(
        zfs.truncate(zoid, 8192, TXG).unwrap_err(),
        Error::QuotaExceeded
    );
    // The size is unchanged, and shrinking is always allowed.
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 4096);
    zfs.truncate(zoid, 2048, TXG).unwrap();
    assert_eq!(zfs.getattr(zoid, TXG).unwrap().st_size, 2048);
}

#[test]
pub(super) fn setattr_chown_rejected_when_new_owner_over_quota() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    // uid 5000 is at its quota (used 4096 >= limit 4096).
    let owned = zfs
        .create(root, b"owned", TXG, 100, 5000, 3000, 0o644)
        .unwrap();
    zfs.write(owned, 0, &vec![0u8; 4096], TXG, 200).unwrap();
    zfs.set_user_quota(5000, 4096, TXG).unwrap();
    // A file of an under-quota owner (uid 1000, no quota)...
    let victim = zfs
        .create(root, b"victim", TXG, 100, 1000, 3000, 0o644)
        .unwrap();
    // ...chowned to the over-quota uid is rejected (C `zfs_setattr` → EDQUOT).
    let err = zfs.setattr(victim, ZFS_SET_UID, 0, 5000, 3000, 0, 0, 0, TXG, 200);
    assert_eq!(err.unwrap_err(), Error::QuotaExceeded);
    // The owner is unchanged.
    assert_eq!(zfs.getattr(victim, TXG).unwrap().st_uid, 1000);
    // Chown to an under-quota owner is fine.
    zfs.setattr(victim, ZFS_SET_UID, 0, 100, 3000, 0, 0, 0, TXG, 200)
        .unwrap();
    assert_eq!(zfs.getattr(victim, TXG).unwrap().st_uid, 100);
}

// -- P1.7 D10 slice 4: object counters (`objused` / `objquota`) ---------

#[test]
pub(super) fn objquota_set_get_roundtrip_preserves_sibling_fields() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    // Byte limits first, so an objquota set must preserve them...
    zfs.set_user_quota(1000, 4096, TXG).unwrap();
    zfs.set_group_quota(1000, 8192, TXG).unwrap();
    zfs.set_user_objquota(1000, 3, TXG).unwrap();
    assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 4096);
    assert_eq!(zfs.get_group_quota(1000, TXG).unwrap(), 8192);
    assert_eq!(zfs.get_user_objquota(1000, TXG).unwrap(), 3);
    // ...and a group objquota for the same id coexists (no collision).
    zfs.set_group_objquota(1000, 7, TXG).unwrap();
    assert_eq!(zfs.get_group_objquota(1000, TXG).unwrap(), 7);
    assert_eq!(zfs.get_user_objquota(1000, TXG).unwrap(), 3);
    assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 4096);
    assert_eq!(zfs.get_group_quota(1000, TXG).unwrap(), 8192);
    // Clearing (0) re-reads as "none", leaving the siblings intact.
    zfs.set_user_objquota(1000, 0, TXG).unwrap();
    assert_eq!(zfs.get_user_objquota(1000, TXG).unwrap(), 0);
    assert_eq!(zfs.get_group_objquota(1000, TXG).unwrap(), 7);
    // All of it survives a crash/reopen (durable in the shared table).
    drop(zfs);
    let zfs = reopen(&mem);
    assert_eq!(zfs.get_user_quota(1000, TXG).unwrap(), 4096);
    assert_eq!(zfs.get_group_quota(1000, TXG).unwrap(), 8192);
    assert_eq!(zfs.get_user_objquota(1000, TXG).unwrap(), 0);
    assert_eq!(zfs.get_group_objquota(1000, TXG).unwrap(), 7);
}

#[test]
pub(super) fn user_and_group_objused_count_live_znodes() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    // uid 777 owns two files; gid 888 owns one of them plus a directory.
    zfs.create(root, b"a", TXG, 100, 777, 888, 0o644).unwrap();
    let b = zfs.create(root, b"b", TXG, 100, 777, 999, 0o644).unwrap();
    zfs.mkdir(root, b"d", TXG, 100, 999, 888, 0o755).unwrap();
    assert_eq!(zfs.user_objused(777, TXG).unwrap(), 2);
    assert_eq!(zfs.group_objused(888, TXG).unwrap(), 2); // a + d
    assert_eq!(zfs.user_objused(4321, TXG).unwrap(), 0);
    // A freed zoid becomes a hole and drops out of the count (C counts
    // live objects only).
    zfs.unlink(root, b"a", TXG).unwrap();
    assert_eq!(zfs.user_objused(777, TXG).unwrap(), 1);
    assert_eq!(zfs.group_objused(888, TXG).unwrap(), 1);
    // The quota table object is not a znode (never counted, uid 0 / gid 0).
    zfs.set_user_quota(777, 4096, TXG).unwrap();
    zfs.set_user_objquota(777, 5, TXG).unwrap();
    assert_eq!(zfs.user_objused(777, TXG).unwrap(), 1);
    // The bytes sum and the object count come from the same walk.
    zfs.write(b, 0, &vec![0u8; 8192], TXG, 200).unwrap();
    assert_eq!(zfs.user_used(777, TXG).unwrap(), 8192);
}

#[test]
pub(super) fn setattr_chown_rejected_when_new_owner_over_objquota() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    // uid 5000 owns two live znodes — at its object quota of 2.
    zfs.create(root, b"f1", TXG, 100, 5000, 3000, 0o644)
        .unwrap();
    zfs.create(root, b"f2", TXG, 100, 5000, 3000, 0o644)
        .unwrap();
    zfs.set_user_objquota(5000, 2, TXG).unwrap();
    // A file of an under-object-quota owner (uid 1000, no objquota)...
    let victim = zfs
        .create(root, b"victim", TXG, 100, 1000, 3000, 0o644)
        .unwrap();
    // ...chowned to the over-objquota uid is rejected (C `zfs_setattr`
    // → `zfs_id_overquota` (byte || obj) → EDQUOT).
    let err = zfs.setattr(victim, ZFS_SET_UID, 0, 5000, 3000, 0, 0, 0, TXG, 200);
    assert_eq!(err.unwrap_err(), Error::QuotaExceeded);
    assert_eq!(zfs.getattr(victim, TXG).unwrap().st_uid, 1000);
    // Chown to an under-object-quota owner is fine.
    zfs.setattr(victim, ZFS_SET_UID, 0, 100, 3000, 0, 0, 0, TXG, 200)
        .unwrap();
    assert_eq!(zfs.getattr(victim, TXG).unwrap().st_uid, 100);
}

#[test]
pub(super) fn write_and_create_not_gated_by_objquota_c_parity() {
    let mem = fresh_mem();
    let mut zfs = make_fs(mem.clone());
    let root = ZFS_ROOT_OBJECT;
    // uid 1000 already owns one live znode (f) — at its object quota of 1.
    let zoid = zfs.create(root, b"f", TXG, 100, 1000, 2000, 0o644).unwrap();
    zfs.set_user_objquota(1000, 1, TXG).unwrap();
    // C checks only byte quotas in the write loop (`zfs_id_overblockquota`)
    // and no quota kind at all in `zfs_create` / `zfs_mkdir`: writes and
    // further creates stay allowed past the object quota (documented MVP
    // parity with C, whose objquota bites only on ownership/ACL changes).
    zfs.write(zoid, 0, &vec![0u8; 4096], TXG, 200).unwrap();
    let g = zfs.create(root, b"g", TXG, 100, 1000, 2000, 0o644).unwrap();
    zfs.write(g, 0, &vec![0u8; 4096], TXG, 200).unwrap();
    assert_eq!(zfs.user_objused(1000, TXG).unwrap(), 2); // over, and fine
}
