//! # Defect #3 — the golden ZPL fixture blocks
//!
//! The byte-exact on-disk blocks of a **fresh C-created ZPL dataset's data
//! objset** (objset root + its 6-level meta-dnode tree + both dnode-array
//! leaves + the four body blocks), extracted from the Klaras C pool `zzz4`
//! (scratch `zpool create -R` fixture, `zfs@2.4.4`-class tooling) and
//! validated **byte-for-byte against the kernel's own LZ4 decompressor**
//! (`zzz4/tools/lz4dec`) for every block.
//!
//! ## The tree (6 levels, C's `dn_nlevels == 6`)
//!
//! ```text
//! root (objset_phys_t, 4096, meta-dnode bp0)
//! └─ L5 ── L4 ── L3 ── L2 ── L1        (128 KiB dnode-array level blocks)
//!    ├─ slot0 → leafA (16 KiB, objects  1..31)
//!    └─ slot1 → leafB (16 KiB, objects 32..63)
//!
//! leafA: obj 1  (MASTER_NODE)   → body OBJ1   (1024, micro-zap)
//! leafB: obj 32 (SA_MASTER)     → embedded (65 B payload, in the leaf)
//!       obj 33 (UNLINKED_SET)   → embedded (28 B payload, in the leaf)
//!       obj 34 (root znode)     → embedded (28 B) + 168 B znode bonus
//!       obj 35 (SA_ATTR_REG)    → body OBJ35  (1536)
//!       obj 36 (SA_LAYOUTS)     → body OBJ36_0 / OBJ36_1 (16 KiB each)
//! ```
//!
//! The master node (obj 1, a **micro-zap** — `mzap_phys_t`: a 64-byte
//! header + 15 × 64-byte `{u64 value; u32 cd; u16 pad; char name[50]}`
//! entries) pins the object numbers: `ROOT → 34`, `SA_ATTRS → 32`,
//! `DELETE_QUEUE → 33`, `VERSION → 5`.
//!
//! ## How the writer uses these (see `DslPool::write_data_objset_root_at`)
//!
//! The fixture bps point at **`zzz4`'s** offsets and were LZ4-compressed in
//! the source pool. The Rust writer re-allocates every block, **re-points
//! the child bps** (the [`L0A_OBJ1_SLOT0`]-style patch offsets below) at the
//! fresh allocations, and writes every block **plain** (`comp == 0`,
//! `asize == lsize`) — the C-legal form a `compression=off` pool uses.
//! The fletcher4 digests are recomputed over the (patched) bytes by the ARC
//! write path; the `fill` / `type` / `level` values below are C's, carried
//! verbatim.
//!
//! **Never** patch: the embedded payloads (objs 32/33/34), the zero dnodes,
//! the meta-dnode's hole slots (bp1/bp2), or any dnode accounting field —
//! those bytes are the C contract.

/// The objset root (`objset_phys_t`, 4096 bytes): the meta-dnode
/// (`dn_nlevels == 6`) + `os_type == 2` (DMU_OST_ZFS) + `os_flags == 7`.
/// The meta-dnode's slot 0 (at [`ROOT_META_SLOT0`]) must be re-pointed.
pub const ROOT: &[u8] = include_bytes!("fixtures/zpl_root.bin");
/// The level-5 block (128 KiB, 1024 slots; only slot 0 is non-hole).
/// Slot 0 is re-pointed.
pub const L5: &[u8] = include_bytes!("fixtures/zpl_l5.bin");
/// The level-4 block (128 KiB; slot 0 re-pointed).
pub const L4: &[u8] = include_bytes!("fixtures/zpl_l4.bin");
/// The level-3 block (128 KiB; slot 0 re-pointed).
pub const L3: &[u8] = include_bytes!("fixtures/zpl_l3.bin");
/// The level-2 block (128 KiB; slot 0 re-pointed).
pub const L2: &[u8] = include_bytes!("fixtures/zpl_l2.bin");
/// The level-1 block (128 KiB; slots 0/1 re-pointed).
pub const L1: &[u8] = include_bytes!("fixtures/zpl_l1.bin");
/// Leaf A (16 KiB, 32 dnodes; only obj 1 non-zero).
/// [`L0A_OBJ1_SLOT0`] is re-pointed.
pub const L0A: &[u8] = include_bytes!("fixtures/zpl_l0a.bin");
/// Leaf B (16 KiB, 32 dnodes; objs 32..36 non-zero).
/// [`L0B_OBJ35_SLOT0`] / [`L0B_OBJ36_SLOT0`] / [`L0B_OBJ36_SLOT1`] are
/// re-pointed; the embedded payloads (objs 32/33/34) are carried verbatim.
pub const L0B: &[u8] = include_bytes!("fixtures/zpl_l0b.bin");
/// Obj 1 body — the master-node micro-zap (1024 bytes). Written as-is.
pub const OBJ1: &[u8] = include_bytes!("fixtures/zpl_obj1.bin");
/// Obj 35 body — the SA attribute registry (1536 bytes). Written as-is.
pub const OBJ35: &[u8] = include_bytes!("fixtures/zpl_obj35.bin");
/// Obj 36 body, block 0 — SA attribute layouts (16 KiB). Written as-is.
pub const OBJ36_0: &[u8] = include_bytes!("fixtures/zpl_obj36_0.bin");
/// Obj 36 body, block 1 — SA attribute layouts (16 KiB). Written as-is.
pub const OBJ36_1: &[u8] = include_bytes!("fixtures/zpl_obj36_1.bin");

// ─────────────────────────────────────────────────────────────────────
// Patch offsets (bytes from the block start)
// ─────────────────────────────────────────────────────────────────────

/// A dnode is 512 bytes; its 64-byte core header precedes the blkptr/bonus
/// union. Slot `s` (bonus-less dnode) starts at `64 + 128 * s`.
const DNODE: usize = 512;
const DNODE_CORE: usize = 64;
const BP: usize = 128;

/// The meta-dnode's slot 0 in [`ROOT`] (dnode 0, slot 0).
pub const ROOT_META_SLOT0: usize = DNODE_CORE;
/// [`L0A`]: dnode 1 (obj 1) slot 0.
pub const L0A_OBJ1_SLOT0: usize = 1 * DNODE + DNODE_CORE;
/// [`L0B`]: dnode 3 (obj 35) slot 0.
pub const L0B_OBJ35_SLOT0: usize = 3 * DNODE + DNODE_CORE;
/// [`L0B`]: dnode 4 (obj 36) slot 0.
pub const L0B_OBJ36_SLOT0: usize = 4 * DNODE + DNODE_CORE;
/// [`L0B`]: dnode 4 (obj 36) slot 1.
pub const L0B_OBJ36_SLOT1: usize = 4 * DNODE + DNODE_CORE + BP;

// ─────────────────────────────────────────────────────────────────────
// C's block-pointer fields, carried verbatim onto the re-pointed bps
// ─────────────────────────────────────────────────────────────────────

/// The objset root bp's fill (C: the whole object = 6 blocks: the two
/// leaves + the five level blocks; the root itself is not counted).
pub const ROOT_FILL: u64 = 6;
/// Every level block's fill (C: six blocks beneath it: L5..L1 or the two
/// leaves + four/five levels).
pub const LEVEL_FILL: u64 = 6;
/// Leaf A's fill (one dnode → one body block).
pub const L0A_FILL: u64 = 1;
/// Leaf B's fill (C's value: the leaf's five non-zero dnodes, objs 32..36).
pub const L0B_FILL: u64 = 5;
/// Each body block's fill (a single block).
pub const BODY_FILL: u64 = 1;
