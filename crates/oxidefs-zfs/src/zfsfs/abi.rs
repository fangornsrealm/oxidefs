//! # Layer 8 (ZPL) — the on-disk records, byte-for-byte
//!
//! The fixed on-disk records the ZPL dataset stores over the DMU object
//! space (PLAN §1 row 8). Unlike the ZIL / ZAP / DSL records, these are the
//! MVP's **custom** ZPL layout (documented deviation from the C `znode_phys_t`
//! bonus layout, which has no bonus write path in this engine) — so they are
//! pinned here by golden-offset / round-trip / byteswap-involution tests in
//! the [`crate::dsl::abi`] style, and treated as the source of truth.
//!
//! ## The object map (per dataset objset)
//!
//! | object | role |
//! |---|---|
//! | [`ZFS_ZNODE_OBJECT`] (1) | the znode table: block `zoid` = one [`ZnodeRecord`] |
//! | [`ZFS_ROOT_OBJECT`] (2)  | the root directory (a ZAP; `zoid` == 2) |
//! | [`ZFS_HEADER_OBJECT`] (3) | block 0 = the [`ZfsHeader`] (`ZilHeader` + scalars) |
//! | [`ZFS_FUID_OBJECT`] (4)  | the fuid table: block `foid` = one [`Fuid`] |
//! | `zoid ≥ 5`               | a regular file's data blocks, or a directory's ZAP |
//!
//! Zoids are object ids (C `zfs_object_t`), handed out by a persistent
//! `next_zoid` counter in the [`ZfsHeader`] (not `dmu_objset_next_object`).

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::Txg;

use crate::dmu::phys::ZilHeader;

// ─────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────

/// `S_IFMT` — the file-type mask (C `<sys/stat.h>`).
pub const S_IFMT: u64 = 0o170_000;
/// `S_IFREG` — a regular file (C `<sys/stat.h>`).
pub const S_IFREG: u64 = 0o100_000;
/// `S_IFDIR` — a directory (C `<sys/stat.h>`).
pub const S_IFDIR: u64 = 0o040_000;

/// The znode table object (block `zoid` = one znode record).
pub const ZFS_ZNODE_OBJECT: u64 = 1;
/// The root directory object (a ZAP; `zoid` == 2).
pub const ZFS_ROOT_OBJECT: u64 = 2;
/// The dataset header object (block 0 = the [`ZfsHeader`]).
pub const ZFS_HEADER_OBJECT: u64 = 3;
/// The fuid table object (block `foid` = one [`Fuid`]).
pub const ZFS_FUID_OBJECT: u64 = 4;
/// The first zoid handed out to new objects (1..=4 are reserved).
pub const ZFS_FIRST_ZOID: u64 = 5;
/// The dataset's data block size (bytes; the DMU objset blocksize).
pub const ZFS_DATASET_BLOCKSIZE: u64 = 4096;
/// The ZAP hash salt for this dataset's name tables (non-zero, C `zfs_zap_salt`).
pub const ZFS_ZAP_SALT: u64 = 1;
/// The MVP header magic (custom, not C-parity — the C `znode` bonus has no
/// write path here, so the header object is an OxideFS extension).
pub const ZFS_HEADER_MAGIC: u64 = 0x005A_4653_5F48_4452;

/// The ZPL `settime` mask bits (a subset of the C `zattr_t` `za_mask`; the MVP
/// honors these and ignores the rest).
pub const ZFS_SET_MODE: u64 = 1 << 0;
pub const ZFS_SET_UID: u64 = 1 << 1;
pub const ZFS_SET_GID: u64 = 1 << 2;
pub const ZFS_SET_SIZE: u64 = 1 << 3;
pub const ZFS_SET_ATIME: u64 = 1 << 4;
pub const ZFS_SET_MTIME: u64 = 1 << 5;

/// The block-aligned unit every DMU block in this dataset is (see
/// [`ZFS_DATASET_BLOCKSIZE`]).
#[must_use]
pub const fn blocksize() -> u64 {
    ZFS_DATASET_BLOCKSIZE
}

// ─────────────────────────────────────────────────────────────────────
// POD byte-copy helpers (local; the crate does not share them across layers)
// ─────────────────────────────────────────────────────────────────────

fn pod_from_bytes<T>(bytes: &[u8]) -> T {
    assert!(bytes.len() >= core::mem::size_of::<T>());
    // SAFETY: `T` is a `#[repr(C)]` plain-old-data struct (integer fields and
    // POD sub-structs only, no niche / padding invariants), so an unaligned
    // read of exactly its size is well-defined — the same pattern as
    // `DnodePhys::from_bytes` / `zil::abi::pod_from_bytes`.
    unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const T) }
}

fn pod_to_bytes<T>(t: &T) -> Vec<u8> {
    let n = core::mem::size_of::<T>();
    let mut out = vec![0u8; n];
    // SAFETY: `t` is a live `T`; the copy is within both objects' bounds and
    // `T` is POD.
    unsafe {
        core::ptr::copy_nonoverlapping(t as *const T as *const u8, out.as_mut_ptr(), n);
    }
    out
}

// ─────────────────────────────────────────────────────────────────────
// Fuid — the C `zfs_fuid_t` (16 bytes: 8 u16 slots)
// ─────────────────────────────────────────────────────────────────────

/// The C `zfs_fuid_t` (16 bytes). The MVP stores the object id in slot 0
/// (`foid`); the remaining slots are reserved (the C per-filesystem uid/gid
/// translation table is a documented deferral).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Fuid {
    /// `fuid_val[8]` — the 8 u16 slots.
    pub val: [u16; 8],
}

impl Fuid {
    /// `sizeof(zfs_fuid_t)` in bytes.
    pub const SIZE: usize = 16;

    /// A zeroed fuid.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self { val: [0; 8] }
    }

    /// The fuid for a dataset object id (MVP: `val[0]` == `foid`).
    #[must_use]
    pub fn from_foid(foid: u64) -> Self {
        let mut f = Self::zeroed();
        f.val[0] = foid as u16;
        f
    }

    /// Serialize to its exact on-disk bytes (16).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        pod_to_bytes(self)
    }

    /// Reconstruct from ≥ 16 on-disk bytes.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    /// Byte-swap the words (an involution).
    pub fn byteswap(&mut self) {
        for w in self.val.iter_mut() {
            *w = w.swap_bytes();
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZnodePhys — the znode timestamps + fuid (80 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The fixed timestamp / identity portion of a znode (80 bytes). Mirrors the
/// C `znode_phys_t` time fields (`zn_atime`/`zn_mtime`/`zn_ctime`/`zn_crtime`)
/// plus the znode's [`Fuid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ZnodePhys {
    /// `zn_fuid` — the znode's fuid (C `zn_fuid`).
    pub zn_fuid: Fuid,
    /// `zn_atime` — access time (seconds).
    pub zn_atime: u64,
    /// `zn_mtime` — modification time (seconds).
    pub zn_mtime: u64,
    /// `zn_ctime` — metadata-change time (seconds).
    pub zn_ctime: u64,
    /// `zn_crtime` — creation time (seconds).
    pub zn_crtime: u64,
    /// `zn_pad[4]` — reserved.
    pub zn_pad: [u64; 4],
}

impl ZnodePhys {
    /// `sizeof` in bytes (16 + 4·8 + 4·8).
    pub const SIZE: usize = 80;

    /// A zeroed znode-phys (a hole).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            zn_fuid: Fuid::zeroed(),
            zn_atime: 0,
            zn_mtime: 0,
            zn_ctime: 0,
            zn_crtime: 0,
            zn_pad: [0; 4],
        }
    }

    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    /// Byte-swap the multi-byte fields (an involution).
    pub fn byteswap(&mut self) {
        self.zn_fuid.byteswap();
        self.zn_atime = self.zn_atime.swap_bytes();
        self.zn_mtime = self.zn_mtime.swap_bytes();
        self.zn_ctime = self.zn_ctime.swap_bytes();
        self.zn_crtime = self.zn_crtime.swap_bytes();
        for w in self.zn_pad.iter_mut() {
            *w = w.swap_bytes();
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZnodeRecord — the full znode (128 bytes), object 1 block `zoid`
// ─────────────────────────────────────────────────────────────────────

/// The znode record for one object (128 bytes): the [`ZnodePhys`] portion plus
/// the size / mode / uid / gid / projid / flags. Stored at object
/// [`ZFS_ZNODE_OBJECT`], block `zoid`, zero-padded to the block size on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ZnodeRecord {
    /// `zn_phys` — the timestamp / identity portion.
    pub phys: ZnodePhys,
    /// `zn_size` — the file size (bytes; 0 for a directory).
    pub zn_size: u64,
    /// `zn_mode` — the file mode (the `S_IF*` type bits + permissions).
    pub zn_mode: u64,
    /// `zn_uid` — the owner uid (local; the MVP maps 1:1 with the fuid).
    pub zn_uid: u64,
    /// `zn_gid` — the owner gid.
    pub zn_gid: u64,
    /// `zn_projid` — the project id (`0` = unset). The per-znode id C carries
    /// in the dynamic `SA_ZPL_PROJID` SA attr (`security.zfs.projectid`,
    /// `sa.c:sa_add_projid`); here it's a zfsfs-native record field, since
    /// zfsfs znodes are table records (no dnode bonus / `z_is_sa` upgrade).
    pub zn_projid: u64,
    /// `zn_flags` — znode flags; the low bits hold the hard-link count
    /// (`nlinks − 1`), so a fresh record reports exactly one link.
    pub zn_flags: u32,
    /// `zn_pad` — reserved.
    pub zn_pad: u32,
}

impl ZnodeRecord {
    /// `sizeof` in bytes (80 + 6·8 + 4 + 4).
    pub const SIZE: usize = 128;

    /// The `zn_flags` bits holding the hard-link count (`nlinks − 1`, so a
    /// fresh record with `zn_flags == 0` reports one link — C `dn_nlinks`).
    pub const NLINKS_BITS: u32 = 0x0000_FFFF;

    /// A zeroed record (a hole — `zn_mode == 0`).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            phys: ZnodePhys::zeroed(),
            zn_size: 0,
            zn_mode: 0,
            zn_uid: 0,
            zn_gid: 0,
            zn_projid: 0,
            zn_flags: 0,
            zn_pad: 0,
        }
    }

    /// Whether this record is a real znode (vs. a hole block).
    #[must_use]
    pub const fn is_present(&self) -> bool {
        self.zn_mode != 0
    }

    /// The file-type bits (`S_IFREG` / `S_IFDIR` / …).
    #[must_use]
    pub const fn ftype(&self) -> u64 {
        self.zn_mode & S_IFMT
    }

    /// The project id (`0` = unset; C `SA_ZPL_PROJID`).
    #[must_use]
    pub const fn projid(&self) -> u64 {
        self.zn_projid
    }

    /// Whether a project id is set (C: non-zero, the `ZFS_PROJID` flag).
    #[must_use]
    pub const fn is_projid_set(&self) -> bool {
        self.zn_projid != 0
    }

    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    /// The hard-link count (C `dn_nlinks`), 1 + the [`zn_flags`](Self::zn_flags)
    /// bits: a fresh record reports one link, and it saturates at 65536.
    #[must_use]
    pub const fn link_count(&self) -> u32 {
        1 + (self.zn_flags & Self::NLINKS_BITS)
    }

    /// Whether this holds the object's last reference (an `unlink` of this
    /// name must free the data blocks and the record).
    #[must_use]
    pub const fn is_last_link(&self) -> bool {
        (self.zn_flags & Self::NLINKS_BITS) == 0
    }

    /// Record a new hard link (`nlinks += 1`, saturating at 65536).
    pub fn bump_link(&mut self) {
        if (self.zn_flags & Self::NLINKS_BITS) < Self::NLINKS_BITS {
            self.zn_flags += 1;
        }
    }

    /// Drop one hard link (`nlinks -= 1`, saturating at 1).
    pub fn drop_link(&mut self) {
        if (self.zn_flags & Self::NLINKS_BITS) > 0 {
            self.zn_flags -= 1;
        }
    }

    /// Byte-swap the multi-byte fields (an involution).
    pub fn byteswap(&mut self) {
        self.phys.byteswap();
        self.zn_size = self.zn_size.swap_bytes();
        self.zn_mode = self.zn_mode.swap_bytes();
        self.zn_uid = self.zn_uid.swap_bytes();
        self.zn_gid = self.zn_gid.swap_bytes();
        self.zn_projid = self.zn_projid.swap_bytes();
        self.zn_flags = self.zn_flags.swap_bytes();
        self.zn_pad = self.zn_pad.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZfsHeader — the dataset header (256 bytes), object 3 block 0
// ─────────────────────────────────────────────────────────────────────

/// The dataset header (256 bytes): the [`ZilHeader`] (192 bytes, byte-for-byte
/// the C `zil_header_t`) followed by the dataset's scalar state. Stored at
/// object [`ZFS_HEADER_OBJECT`], block 0, zero-padded to the block size.
///
/// The [`ZilHeader`] is the first field so a reader can treat bytes
/// `[0..192]` as the log header (the `zh_*` fields), matching the C layout
/// where `zil_header_t` leads the objset's on-disk log state.
///
/// `next_txg` (K5 I0-A) is the dataset's own **advancing txg counter** for
/// the standalone zfsfs data plane: every data-plane mutation (a `write`) and
/// every snapshot consumes the next slot (assign current, then +1), and the
/// slot is stamped as the written block's birth (`bp.birth_word[1]`) and the
/// snapshot's `ds_creation_txg`. That is what makes the COW birth gate
/// (`block.birth <= snap.ds_creation_txg → shared`) non-degenerate: the
/// caller-supplied `txg` (pinned at `Txg::MINIMUM` on the standalone path)
/// is no longer the source of truth for block birth. A C-layout dataset has
/// no header object, so this counter is unused there (its blocks are birthed
/// by the SPA `TxgManager`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ZfsHeader {
    /// `zh` — the ZIL header (192 bytes, the C `zil_header_t`).
    pub zh: ZilHeader,
    /// `magic` — [`ZFS_HEADER_MAGIC`] (validates the header object).
    pub magic: u64,
    /// `next_fuid` — the next fuid id to hand out (the C `zfs_fuid` counter).
    pub next_fuid: u64,
    /// `guid` — the dataset GUID (the C `zfs_id_t` / `dsobj` fsid).
    pub guid: u64,
    /// `root_zoid` — the root directory's zoid (== [`ZFS_ROOT_OBJECT`]).
    pub root_zoid: u64,
    /// `next_zoid` — the next zoid to hand out (≥ [`ZFS_FIRST_ZOID`]).
    pub next_zoid: u64,
    /// `flags` — dataset flags (0 in the MVP).
    pub flags: u64,
    /// `quota_obj` — the per-owner quota table's object id (`0` = no table).
    /// C stores user/group quotas in `userquota`/`groupquota` ZAP objects;
    /// the MVP keeps them in a single per-owner table object (block `uid`/`gid`).
    pub quota_obj: u64,
    /// `next_txg` — the dataset's next txg slot to hand out (K5 I0-A): the
    /// standalone data plane's own advancing counter (the COW birth gate's
    /// source of truth). Starts at [`Txg::MINIMUM`]; a pre-existing header
    /// (written before this field existed) reads `0` here and the consumer
    /// self-heals to `Txg::MINIMUM` on first use.
    pub next_txg: u64,
}

impl ZfsHeader {
    /// `sizeof` in bytes (192 + 8·8).
    pub const SIZE: usize = 256;

    /// A fresh header (zeroed ZIL header, the fixed scalars).
    #[must_use]
    pub fn new(guid: u64, next_zoid: u64) -> Self {
        Self {
            zh: ZilHeader::zeroed(),
            magic: ZFS_HEADER_MAGIC,
            next_fuid: 1,
            guid,
            root_zoid: ZFS_ROOT_OBJECT,
            next_zoid,
            flags: 0,
            quota_obj: 0,
            next_txg: Txg::MINIMUM.to_u64(),
        }
    }

    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    /// Byte-swap the multi-byte fields (an involution).
    pub fn byteswap(&mut self) {
        self.zh.byteswap();
        self.magic = self.magic.swap_bytes();
        self.next_fuid = self.next_fuid.swap_bytes();
        self.guid = self.guid.swap_bytes();
        self.root_zoid = self.root_zoid.swap_bytes();
        self.next_zoid = self.next_zoid.swap_bytes();
        self.flags = self.flags.swap_bytes();
        self.quota_obj = self.quota_obj.swap_bytes();
        self.next_txg = self.next_txg.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// QuotaRecord — one per-owner quota entry (a block of `quota_obj`)
// ─────────────────────────────────────────────────────────────────────

/// A per-id quota entry: the user quota for uid `N` and the group quota for
/// gid `N` (byte limits, `0` = no quota, C "none"), and the object quotas
/// (`userobjquota@N` / `groupobjquota@N`, live-znode counts, `0` = "none"),
/// all stored at block `N` of the dataset's [`ZfsHeader::quota_obj`] table
/// object.
///
/// C keeps `userquota`, `groupquota`, `userobjquota` and `groupobjquota` in
/// *separate* ZAP objects; the MVP shares one table object and puts all four
/// limits for a shared id `N` in one block — distinct fields, so e.g.
/// `userquota@N` and `groupquota@N` never collide (they are different owners
/// that happen to share a number).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct QuotaRecord {
    /// `user_limit` — the `userquota@N` limit in bytes (`0` = "none").
    pub user_limit: u64,
    /// `group_limit` — the `groupquota@N` limit in bytes (`0` = "none").
    pub group_limit: u64,
    /// `user_objquota` — the `userobjquota@N` limit in live-znode count
    /// (`0` = "none").
    pub user_objquota: u64,
    /// `group_objquota` — the `groupobjquota@N` limit in live-znode count
    /// (`0` = "none").
    pub group_objquota: u64,
}

impl QuotaRecord {
    /// `sizeof` in bytes (4·8).
    pub const SIZE: usize = 32;

    /// A record with the given user/group byte and object limits.
    #[must_use]
    pub const fn new(
        user_limit: u64,
        group_limit: u64,
        user_objquota: u64,
        group_objquota: u64,
    ) -> Self {
        Self {
            user_limit,
            group_limit,
            user_objquota,
            group_objquota,
        }
    }

    /// A zeroed record (a hole).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            user_limit: 0,
            group_limit: 0,
            user_objquota: 0,
            group_objquota: 0,
        }
    }

    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        pod_to_bytes(self)
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        pod_from_bytes::<Self>(bytes)
    }

    /// Byte-swap the multi-byte fields (an involution).
    pub fn byteswap(&mut self) {
        self.user_limit = self.user_limit.swap_bytes();
        self.group_limit = self.group_limit.swap_bytes();
        self.user_objquota = self.user_objquota.swap_bytes();
        self.group_objquota = self.group_objquota.swap_bytes();
    }
}

// ─────────────────────────────────────────────────────────────────────
// Zstat / ZstatFs — the in-memory stat results (not on disk)
// ─────────────────────────────────────────────────────────────────────

/// The result of a `stat` (C `stat_t` / `znode` projection).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Zstat {
    /// `st_ino` — the zoid (the file-system inode number).
    pub st_ino: u64,
    /// `st_mode` — the file mode (`S_IF*` type + permissions).
    pub st_mode: u64,
    /// `st_size` — the size in bytes.
    pub st_size: u64,
    /// `st_uid` — the owner uid.
    pub st_uid: u64,
    /// `st_gid` — the owner gid.
    pub st_gid: u64,
    /// `st_atime` — access time (seconds).
    pub st_atime: u64,
    /// `st_mtime` — modification time (seconds).
    pub st_mtime: u64,
    /// `st_ctime` — metadata-change time (seconds).
    pub st_ctime: u64,
    /// `st_crtime` — creation time (seconds).
    pub st_crtime: u64,
    /// `st_nlink` — the link count (1 for a file, ≥ 2 for a directory).
    pub st_nlink: u64,
}

/// The result of a `statfs` (C `statfs_t` / `zfs_statfs` projection).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ZstatFs {
    /// `f_blocks` — the total number of blocks in the pool.
    pub f_blocks: u64,
    /// `f_bfree` — the number of free blocks.
    pub f_bfree: u64,
    /// `f_bavail` — the free blocks available to an unprivileged user.
    pub f_bavail: u64,
    /// `f_files` — the total number of files (objects) in the dataset.
    pub f_files: u64,
    /// `f_ffree` — the free inodes (objects).
    pub f_ffree: u64,
    /// `f_bsize` — the fundamental file-system block size (bytes).
    pub f_bsize: u64,
    /// `f_namemax` — the maximum filename length (bytes).
    pub f_namemax: u64,
}

// ─────────────────────────────────────────────────────────────────────
// Layout asserts (the in-crate golden-offset gate)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    /// The C reference field offsets (from the C headers / `abi_probe.c`).
    fn offset_of<T, F>(t: &T, f: &F) -> usize
    where
        T: Sized,
        F: Sized,
    {
        (f as *const F as usize) - (t as *const T as usize)
    }

    #[test]
    fn fuid_is_16_bytes() {
        assert_eq!(core::mem::size_of::<Fuid>(), 16);
    }

    #[test]
    fn fuid_roundtrip_and_byteswap_involution() {
        let f = Fuid::from_foid(0x1234_5678);
        let bytes = f.to_bytes();
        assert_eq!(bytes.len(), 16);
        assert_eq!(Fuid::from_bytes(&bytes), f);
        let mut g = f;
        g.byteswap();
        g.byteswap();
        assert_eq!(g, f);
    }

    #[test]
    fn znode_phys_is_80_bytes() {
        assert_eq!(core::mem::size_of::<ZnodePhys>(), 80);
    }

    #[test]
    fn znode_phys_field_offsets() {
        let p = ZnodePhys::zeroed();
        assert_eq!(offset_of(&p, &p.zn_fuid), 0);
        assert_eq!(offset_of(&p, &p.zn_atime), 16);
        assert_eq!(offset_of(&p, &p.zn_mtime), 24);
        assert_eq!(offset_of(&p, &p.zn_ctime), 32);
        assert_eq!(offset_of(&p, &p.zn_crtime), 40);
        assert_eq!(offset_of(&p, &p.zn_pad), 48);
    }

    #[test]
    fn znode_record_is_128_bytes() {
        assert_eq!(core::mem::size_of::<ZnodeRecord>(), 128);
    }

    #[test]
    fn znode_record_field_offsets() {
        let r = ZnodeRecord::zeroed();
        assert_eq!(offset_of(&r, &r.phys), 0);
        assert_eq!(offset_of(&r, &r.zn_size), 80);
        assert_eq!(offset_of(&r, &r.zn_mode), 88);
        assert_eq!(offset_of(&r, &r.zn_uid), 96);
        assert_eq!(offset_of(&r, &r.zn_gid), 104);
        assert_eq!(offset_of(&r, &r.zn_projid), 112);
        assert_eq!(offset_of(&r, &r.zn_flags), 120);
        assert_eq!(offset_of(&r, &r.zn_pad), 124);
    }

    #[test]
    fn znode_record_roundtrip_and_byteswap_involution() {
        let mut r = ZnodeRecord::zeroed();
        r.phys.zn_atime = 111;
        r.phys.zn_mtime = 222;
        r.phys.zn_ctime = 333;
        r.phys.zn_crtime = 444;
        r.phys.zn_fuid = Fuid::from_foid(7);
        r.zn_size = 4096;
        r.zn_mode = S_IFREG | 0o644;
        r.zn_uid = 1000;
        r.zn_gid = 2000;
        r.zn_projid = 7;
        r.zn_flags = 5;
        let bytes = r.to_bytes();
        assert_eq!(bytes.len(), 128);
        assert_eq!(ZnodeRecord::from_bytes(&bytes), r);
        let mut g = r;
        g.byteswap();
        g.byteswap();
        assert_eq!(g, r);
    }

    #[test]
    fn znode_link_count_bumps_and_drops() {
        let mut r = ZnodeRecord::zeroed();
        assert_eq!(r.link_count(), 1);
        assert!(r.is_last_link());
        r.bump_link();
        r.bump_link();
        assert_eq!(r.link_count(), 3);
        assert!(!r.is_last_link());
        r.drop_link();
        assert_eq!(r.link_count(), 2);
        r.drop_link();
        assert_eq!(r.link_count(), 1);
        assert!(r.is_last_link());
        // Saturates at one link: dropping further is a no-op.
        r.drop_link();
        assert_eq!(r.link_count(), 1);
        // Saturates at 65536 links.
        r.zn_flags = ZnodeRecord::NLINKS_BITS;
        assert_eq!(r.link_count(), 1 << 16);
        r.bump_link();
        assert_eq!(r.link_count(), 1 << 16);
    }

    #[test]
    fn zfs_header_is_256_bytes() {
        assert_eq!(core::mem::size_of::<ZfsHeader>(), 256);
    }

    #[test]
    fn zfs_header_field_offsets() {
        let h = ZfsHeader::new(0xabc, 5);
        assert_eq!(offset_of(&h, &h.zh), 0);
        assert_eq!(offset_of(&h, &h.magic), 192);
        assert_eq!(offset_of(&h, &h.next_fuid), 200);
        assert_eq!(offset_of(&h, &h.guid), 208);
        assert_eq!(offset_of(&h, &h.root_zoid), 216);
        assert_eq!(offset_of(&h, &h.next_zoid), 224);
        assert_eq!(offset_of(&h, &h.flags), 232);
        assert_eq!(offset_of(&h, &h.quota_obj), 240);
        assert_eq!(offset_of(&h, &h.next_txg), 248);
    }

    #[test]
    fn zfs_header_roundtrip_and_byteswap_involution() {
        let mut h = ZfsHeader::new(0xdead_beef, 57);
        h.zh.zh_replay_seq = 99;
        h.quota_obj = 7777;
        h.next_txg = 41;
        h.zh.set_log(crate::io::blkptr::BlkPtr::from_raw({
            let mut raw = crate::io::blkptr::BlkPtrRaw::ZERO;
            raw.blk_dva[0].word1 = 0x4000 >> crate::io::blkptr::SPA_MINBLOCKSHIFT;
            raw
        }));
        let bytes = h.to_bytes();
        assert_eq!(bytes.len(), 256);
        assert_eq!(ZfsHeader::from_bytes(&bytes), h);
        let mut g = h;
        g.byteswap();
        g.byteswap();
        assert_eq!(g, h);
    }

    #[test]
    fn quota_record_is_32_bytes() {
        assert_eq!(core::mem::size_of::<QuotaRecord>(), 32);
    }

    #[test]
    fn quota_record_field_offsets() {
        let q = QuotaRecord::new(0, 0, 0, 0);
        assert_eq!(offset_of(&q, &q.user_limit), 0);
        assert_eq!(offset_of(&q, &q.group_limit), 8);
        assert_eq!(offset_of(&q, &q.user_objquota), 16);
        assert_eq!(offset_of(&q, &q.group_objquota), 24);
    }

    #[test]
    fn quota_record_roundtrip_and_byteswap_involution() {
        let mut q = QuotaRecord::new(4096, 8192, 3, 7);
        let bytes = q.to_bytes();
        assert_eq!(bytes.len(), 32);
        assert_eq!(QuotaRecord::from_bytes(&bytes), q);
        q.byteswap();
        q.byteswap();
        assert_eq!(q, QuotaRecord::new(4096, 8192, 3, 7));
    }

    #[test]
    fn sif_constants_match_c() {
        assert_eq!(S_IFMT, 0o170_000);
        assert_eq!(S_IFREG, 0o100_000);
        assert_eq!(S_IFDIR, 0o040_000);
    }
}
