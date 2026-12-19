//! DRAID types: the fixed permutation-map table, the xoroshiro128++ PRNG,
//! permutation generation, and the group/geometry translation (C
//! `vdev_draid.c` / `vdev_draid_rand.c` / `include/sys/vdev_draid.h`).
//!
//! # Parity is position-based (the port's load-bearing invariant)
//!
//! C draid sets `rr->rr_firstdatacol = vdc->vdc_nparity` and `rr->rr_cols =
//! groupwidth` and then calls the **standard** `vdev_raidz_generate_parity_row`
//! / `vdev_raidz_reconstruct` (vdev_draid.c:1035, :1853). The parity
//! coefficients are therefore a function of the *position* in the group (the
//! window index), not of the disk the permutation maps it to. This module
//! only owns the **layout** (which physical leg each window lands on and at
//! which offset) and the group geometry; the byte-exact parity math is the
//! shared [`crate::vdev::raidz_math`] `RaidzRow` + generate/reconstruct,
//! applied per group.
//!
//! # Bit-exactness
//!
//! The 254-entry map table (`draid_maps`, children 2..=255) is transcribed
//! **verbatim** from `zfs-2.4.4/module/zfs/vdev_draid.c:171-426` (the "hard
//! coded and must never be changed" table). `generate_perms` ports
//! `vdev_draid_generate_perms` (C :476) — a seeded Fisher-Yates shuffle of
//! the identity row, validated against each map's stored fletcher-4
//! `dm_checksum` — so a generated pool's permutation is byte-identical to C's
//! and a C-built draid pool maps to the same physical bytes.

use alloc::vec;
use alloc::vec::Vec;

/// The dRAID map seed (C `VDEV_DRAID_SEED`).
pub const VDEV_DRAID_SEED: u64 = 0xd7a1d5eed;
/// Max permutation maps (C `VDEV_DRAID_MAX_MAPS`).
pub const VDEV_DRAID_MAX_MAPS: usize = 254;
/// Row height in bytes (C `VDEV_DRAID_ROWHEIGHT` = `1 << SPA_MAXBLOCKSHIFT`
/// = `1 << 24` = 16 MiB).
///
/// Klaras 2.4.5 binary (`vdev_draid_min_asize` disassembly, `zfs.ko`):
/// `add $0xffffff` / `and $0xffffffffff000000` → ROWHEIGHT = 0x1000000 = 16 MiB.
///
/// The value is critical for data-plane geometry: the draid asize→psize
/// physical mapping (row stride, `vdev_draid_logical_to_physical`,
/// `vdev_draid_map_alloc_row`) uses ROWHEIGHT. If OX and C use different
/// ROWHEIGHT values, the same DVA offset maps to different physical leg
/// locations, and C reads garbage on import → MOS ZIL NULL-deref (kernel oops).
///
/// `VDEV_DRAID_ROWHEIGHT = 1 << SPA_MAXBLOCKSHIFT = 1 << 24 = 16 MiB`
/// (upstream OpenZFS 2.4.5, Klaras 2.4.5 binary).
pub const VDEV_DRAID_ROWHEIGHT: u64 = 1 << 24; // 16 MiB

/// Reflow scratch reserve (C `VDEV_DRAID_REFLOW_RESERVE` = `2 * ROWHEIGHT`).
///
/// Klaras 2.4.5 binary (`vdev_draid_min_asize` disassembly, `zfs.ko`):
/// `add $0x2000000` → REFLOW_RESERVE = 0x2000000 = 32 MiB.
///
/// Upstream OpenZFS: `VDEV_DRAID_REFLOW_RESERVE = 2 * VDEV_DRAID_ROWHEIGHT
/// = 2 * 16 MiB = 32 MiB`. Klaras matches upstream.
pub const VDEV_DRAID_REFLOW_RESERVE: u64 = 32 * 1024 * 1024; // 32 MiB
/// Min/max parity columns (C `VDEV_DRAID_MAXPARITY` / zfs.h).
pub const VDEV_DRAID_MAXPARITY: usize = 3;
/// Min/max permutation columns (C `VDEV_DRAID_MIN/MAX_CHILDREN`).
pub const VDEV_DRAID_MIN_CHILDREN: usize = 2;
pub const VDEV_DRAID_MAX_CHILDREN: usize = 255;

/// One fixed permutation map (C `draid_map_t`).
#[derive(Clone, Copy, Debug)]
pub struct DraidMap {
    /// Permutation columns (== # of dRAID children), `2..=255`.
    pub dm_children: u64,
    /// Permutation rows (256 for small child counts, 512 for larger).
    pub dm_nperms: u64,
    /// The map seed (fed to [`generate_perms`]).
    pub dm_seed: u64,
    /// fletcher-4 of the generated permutation array (C `dm_checksum`).
    pub dm_checksum: u64,
}

/// The fixed dRAID permutation-map table, children 2..=255 — transcribed
/// verbatim from `zfs-2.4.4/module/zfs/vdev_draid.c` (`draid_maps`).
pub const DRAID_MAPS: [DraidMap; VDEV_DRAID_MAX_MAPS] = [
	DraidMap { dm_children: 2, dm_nperms: 256, dm_seed: 0x89ef3dabbcc7de37, dm_checksum: 0x433d433d },
	DraidMap { dm_children: 3, dm_nperms: 256, dm_seed: 0x89a57f3de98121b4, dm_checksum: 0xbcd8b7b5 },
	DraidMap { dm_children: 4, dm_nperms: 256, dm_seed: 0xc9ea9ec82340c885, dm_checksum: 0x1819d7c69 },
	DraidMap { dm_children: 5, dm_nperms: 256, dm_seed: 0xf46733b7f4d47dfd, dm_checksum: 0x2a1648d74 },
	DraidMap { dm_children: 6, dm_nperms: 256, dm_seed: 0x88c3c62d8585b362, dm_checksum: 0x3d3b0c2c4 },
	DraidMap { dm_children: 7, dm_nperms: 256, dm_seed: 0x3a65d809b4d1b9d5, dm_checksum: 0x55c4183ee },
	DraidMap { dm_children: 8, dm_nperms: 256, dm_seed: 0xe98930e3c5d2e90a, dm_checksum: 0x6edfb0329 },
	DraidMap { dm_children: 9, dm_nperms: 256, dm_seed: 0x5a5430036b982ccb, dm_checksum: 0x8ceaf6934 },
	DraidMap { dm_children: 10, dm_nperms: 256, dm_seed: 0x92bf389e9eadac74, dm_checksum: 0xb26668c09 },
	DraidMap { dm_children: 11, dm_nperms: 256, dm_seed: 0x74ccebf1dcf3ae80, dm_checksum: 0xdd691358c },
	DraidMap { dm_children: 12, dm_nperms: 256, dm_seed: 0x8847e41a1a9f5671, dm_checksum: 0x10a0c63c8e },
	DraidMap { dm_children: 13, dm_nperms: 256, dm_seed: 0x7481b56debf0e637, dm_checksum: 0x1424121fe4 },
	DraidMap { dm_children: 14, dm_nperms: 256, dm_seed: 0x559b8c44065f8967, dm_checksum: 0x16ab2ff079 },
	DraidMap { dm_children: 15, dm_nperms: 256, dm_seed: 0x34c49545a2ee7f01, dm_checksum: 0x1a6028efd6 },
	DraidMap { dm_children: 16, dm_nperms: 256, dm_seed: 0xb85f4fa81a7698f7, dm_checksum: 0x1e95ff5e66 },
	DraidMap { dm_children: 17, dm_nperms: 256, dm_seed: 0x6353e47b7e47aba0, dm_checksum: 0x21a81fa0fe },
	DraidMap { dm_children: 18, dm_nperms: 256, dm_seed: 0xaa549746b1cbb81c, dm_checksum: 0x26f02494c9 },
	DraidMap { dm_children: 19, dm_nperms: 256, dm_seed: 0x892e343f2f31d690, dm_checksum: 0x29eb392835 },
	DraidMap { dm_children: 20, dm_nperms: 256, dm_seed: 0x76914824db98cc3f, dm_checksum: 0x3004f31a7c },
	DraidMap { dm_children: 21, dm_nperms: 256, dm_seed: 0x4b3cbabf9cfb1d0f, dm_checksum: 0x36363a2408 },
	DraidMap { dm_children: 22, dm_nperms: 256, dm_seed: 0xf45c77abb4f035d4, dm_checksum: 0x38dd0f3e84 },
	DraidMap { dm_children: 23, dm_nperms: 256, dm_seed: 0x5e18bd7f3fd4baf4, dm_checksum: 0x3f0660391f },
	DraidMap { dm_children: 24, dm_nperms: 256, dm_seed: 0xa7b3a4d285d6503b, dm_checksum: 0x443dfc9ff6 },
	DraidMap { dm_children: 25, dm_nperms: 256, dm_seed: 0x56ac7dd967521f5a, dm_checksum: 0x4b03a87eb7 },
	DraidMap { dm_children: 26, dm_nperms: 256, dm_seed: 0x3a42dfda4eb880f7, dm_checksum: 0x522c719bba },
	DraidMap { dm_children: 27, dm_nperms: 256, dm_seed: 0xd200d2fc6b54bf60, dm_checksum: 0x5760b4fdf5 },
	DraidMap { dm_children: 28, dm_nperms: 256, dm_seed: 0xc52605bbd486c546, dm_checksum: 0x5e00d8f74c },
	DraidMap { dm_children: 29, dm_nperms: 256, dm_seed: 0xc761779e63cd762f, dm_checksum: 0x67be3cd85c },
	DraidMap { dm_children: 30, dm_nperms: 256, dm_seed: 0xca577b1e07f85ca5, dm_checksum: 0x6f5517f3e4 },
	DraidMap { dm_children: 31, dm_nperms: 256, dm_seed: 0xfd50a593c518b3d4, dm_checksum: 0x7370e7778f },
	DraidMap { dm_children: 32, dm_nperms: 512, dm_seed: 0xc6c87ba5b042650b, dm_checksum: 0xf7eb08a156 },
	DraidMap { dm_children: 33, dm_nperms: 512, dm_seed: 0xc3880d0c9d458304, dm_checksum: 0x10734b5d160 },
	DraidMap { dm_children: 34, dm_nperms: 512, dm_seed: 0xe920927e4d8b2c97, dm_checksum: 0x118c1edbce0 },
	DraidMap { dm_children: 35, dm_nperms: 512, dm_seed: 0x8da7fcda87bde316, dm_checksum: 0x12a3e9f9110 },
	DraidMap { dm_children: 36, dm_nperms: 512, dm_seed: 0xcf09937491514a29, dm_checksum: 0x13bd6a24bef },
	DraidMap { dm_children: 37, dm_nperms: 512, dm_seed: 0x9b5abbf345cbd7cc, dm_checksum: 0x14b9d90fac3 },
	DraidMap { dm_children: 38, dm_nperms: 512, dm_seed: 0x506312a44668d6a9, dm_checksum: 0x15e1b5f6148 },
	DraidMap { dm_children: 39, dm_nperms: 512, dm_seed: 0x71659ede62b4755f, dm_checksum: 0x173ef029bcd },
	DraidMap { dm_children: 40, dm_nperms: 512, dm_seed: 0xa7fde73fb74cf2d7, dm_checksum: 0x1866fb72748 },
	DraidMap { dm_children: 41, dm_nperms: 512, dm_seed: 0x19e8b461a1dea1d3, dm_checksum: 0x1a046f76b23 },
	DraidMap { dm_children: 42, dm_nperms: 512, dm_seed: 0x31c9b868cc3e976, dm_checksum: 0x1afa64c49d3 },
	DraidMap { dm_children: 43, dm_nperms: 512, dm_seed: 0xbaa5125faa781854, dm_checksum: 0x1c76789e278 },
	DraidMap { dm_children: 44, dm_nperms: 512, dm_seed: 0x4ed55052550d721b, dm_checksum: 0x1d800ccd8eb },
	DraidMap { dm_children: 45, dm_nperms: 512, dm_seed: 0xfd63ddbdff90677, dm_checksum: 0x1f08ad59ed2 },
	DraidMap { dm_children: 46, dm_nperms: 512, dm_seed: 0x36d66546de7fdd6f, dm_checksum: 0x2016f09574b },
	DraidMap { dm_children: 47, dm_nperms: 512, dm_seed: 0x99f997e7eafb69d7, dm_checksum: 0x21e42e47cb6 },
	DraidMap { dm_children: 48, dm_nperms: 512, dm_seed: 0xbecd9c2571312c5d, dm_checksum: 0x2320fe2872b },
	DraidMap { dm_children: 49, dm_nperms: 512, dm_seed: 0xd97371329e488a32, dm_checksum: 0x24cd73f2ca7 },
	DraidMap { dm_children: 50, dm_nperms: 512, dm_seed: 0x30e9b136670749ee, dm_checksum: 0x2681c83b0e0 },
	DraidMap { dm_children: 51, dm_nperms: 512, dm_seed: 0x11ad6bc8f47aaeb4, dm_checksum: 0x27e9261b5d5 },
	DraidMap { dm_children: 52, dm_nperms: 512, dm_seed: 0x68e445300af432c1, dm_checksum: 0x29aa0eb7dbf },
	DraidMap { dm_children: 53, dm_nperms: 512, dm_seed: 0x910fb561657ea98c, dm_checksum: 0x2b3dca04853 },
	DraidMap { dm_children: 54, dm_nperms: 512, dm_seed: 0xd619693d8ce5e7a5, dm_checksum: 0x2cc280e9c97 },
	DraidMap { dm_children: 55, dm_nperms: 512, dm_seed: 0x24e281f564dbb60a, dm_checksum: 0x2e9fa842713 },
	DraidMap { dm_children: 56, dm_nperms: 512, dm_seed: 0x947a7d3bdaab44c5, dm_checksum: 0x3046680f72e },
	DraidMap { dm_children: 57, dm_nperms: 512, dm_seed: 0x2d44fec9c093e0de, dm_checksum: 0x324198ba810 },
	DraidMap { dm_children: 58, dm_nperms: 512, dm_seed: 0x87743c272d29bb4c, dm_checksum: 0x33ec48c9ac9 },
	DraidMap { dm_children: 59, dm_nperms: 512, dm_seed: 0x96aa3b6f67f5d923, dm_checksum: 0x34faead902c },
	DraidMap { dm_children: 60, dm_nperms: 512, dm_seed: 0x94a4f1faf520b0d3, dm_checksum: 0x37d713ab005 },
	DraidMap { dm_children: 61, dm_nperms: 512, dm_seed: 0xb13ed3a272f711a2, dm_checksum: 0x397368f3cbd },
	DraidMap { dm_children: 62, dm_nperms: 512, dm_seed: 0x3b1b11805fa4a64a, dm_checksum: 0x3b8a5e2840c },
	DraidMap { dm_children: 63, dm_nperms: 512, dm_seed: 0x4c74caad9172ba71, dm_checksum: 0x3d4be280290 },
	DraidMap { dm_children: 64, dm_nperms: 512, dm_seed: 0x35ff643923dd29e, dm_checksum: 0x3fad6c355e1 },
	DraidMap { dm_children: 65, dm_nperms: 512, dm_seed: 0x768e9171b11abd3c, dm_checksum: 0x40eb07fed20 },
	DraidMap { dm_children: 66, dm_nperms: 512, dm_seed: 0x75880e6f78a13ddd, dm_checksum: 0x4433d6acf14 },
	DraidMap { dm_children: 67, dm_nperms: 512, dm_seed: 0x910b9714f698a877, dm_checksum: 0x451ea65d5db },
	DraidMap { dm_children: 68, dm_nperms: 512, dm_seed: 0x87f5db6f9fdcf5c7, dm_checksum: 0x4732169e3f7 },
	DraidMap { dm_children: 69, dm_nperms: 512, dm_seed: 0x836d4968fbaa3706, dm_checksum: 0x4954068a380 },
	DraidMap { dm_children: 70, dm_nperms: 512, dm_seed: 0xc567d73a036421ab, dm_checksum: 0x4bd7cb7bd3d },
	DraidMap { dm_children: 71, dm_nperms: 512, dm_seed: 0x619df40f240b8fed, dm_checksum: 0x4e376c2e972 },
	DraidMap { dm_children: 72, dm_nperms: 512, dm_seed: 0x42763a680d5bed8e, dm_checksum: 0x5084275c680 },
	DraidMap { dm_children: 73, dm_nperms: 512, dm_seed: 0x5866f064b3230431, dm_checksum: 0x52906f2c9ab },
	DraidMap { dm_children: 74, dm_nperms: 512, dm_seed: 0x9fa08548b1621a44, dm_checksum: 0x54708019247 },
	DraidMap { dm_children: 75, dm_nperms: 512, dm_seed: 0xb6053078ce0fc303, dm_checksum: 0x572cc5c72b0 },
	DraidMap { dm_children: 76, dm_nperms: 512, dm_seed: 0x4a7aad7bf3890923, dm_checksum: 0x58e987bc8e9 },
	DraidMap { dm_children: 77, dm_nperms: 512, dm_seed: 0xe165613fd75b5a53, dm_checksum: 0x5c20473a211 },
	DraidMap { dm_children: 78, dm_nperms: 512, dm_seed: 0x3ff154ac878163a6, dm_checksum: 0x5d659194bf3 },
	DraidMap { dm_children: 79, dm_nperms: 512, dm_seed: 0x24b93ade0aa8a532, dm_checksum: 0x60a201c4f8e },
	DraidMap { dm_children: 80, dm_nperms: 512, dm_seed: 0xc18e2d14cd9bb554, dm_checksum: 0x62c55cfe48c },
	DraidMap { dm_children: 81, dm_nperms: 512, dm_seed: 0x98cc78302feb58b6, dm_checksum: 0x66656a07194 },
	DraidMap { dm_children: 82, dm_nperms: 512, dm_seed: 0xc6c5fd5a2abc0543, dm_checksum: 0x67cff94fbf8 },
	DraidMap { dm_children: 83, dm_nperms: 512, dm_seed: 0xa7962f514acbba21, dm_checksum: 0x6ab7b5afa2e },
	DraidMap { dm_children: 84, dm_nperms: 512, dm_seed: 0xba02545069ddc6dc, dm_checksum: 0x6d19861364f },
	DraidMap { dm_children: 85, dm_nperms: 512, dm_seed: 0x447c73192c35073e, dm_checksum: 0x6fce315ce35 },
	DraidMap { dm_children: 86, dm_nperms: 512, dm_seed: 0x48beef9e2d42b0c2, dm_checksum: 0x720a8e38b6b },
	DraidMap { dm_children: 87, dm_nperms: 512, dm_seed: 0x4874cf98541a35e0, dm_checksum: 0x758382a2273 },
	DraidMap { dm_children: 88, dm_nperms: 512, dm_seed: 0xad4cf8333a31127a, dm_checksum: 0x781e1651b1b },
	DraidMap { dm_children: 89, dm_nperms: 512, dm_seed: 0x47ae4859d57888c1, dm_checksum: 0x7b27edbe5bc },
	DraidMap { dm_children: 90, dm_nperms: 512, dm_seed: 0x6f7723cfe5d1891, dm_checksum: 0x7dc2a96d8eb },
	DraidMap { dm_children: 91, dm_nperms: 512, dm_seed: 0xd4e44218d660576d, dm_checksum: 0x80ac46f02d5 },
	DraidMap { dm_children: 92, dm_nperms: 512, dm_seed: 0x7066702b0d5be1f2, dm_checksum: 0x832c96d154e },
	DraidMap { dm_children: 93, dm_nperms: 512, dm_seed: 0x11209b4f9e11fb9, dm_checksum: 0x85eefda104c },
	DraidMap { dm_children: 94, dm_nperms: 512, dm_seed: 0x47ffba30a0b35708, dm_checksum: 0x899badc32dc },
	DraidMap { dm_children: 95, dm_nperms: 512, dm_seed: 0x1a95a6ac4538aaa8, dm_checksum: 0x8b6b69a42b2 },
	DraidMap { dm_children: 96, dm_nperms: 512, dm_seed: 0xbda2b239bb2008eb, dm_checksum: 0x8f22d2de38a },
	DraidMap { dm_children: 97, dm_nperms: 512, dm_seed: 0x7ffa0bea90355c6c, dm_checksum: 0x92e5b23b816 },
	DraidMap { dm_children: 98, dm_nperms: 512, dm_seed: 0x1d56ba34be426795, dm_checksum: 0x94f482e5d1b },
	DraidMap { dm_children: 99, dm_nperms: 512, dm_seed: 0xaa89d45c502e93d, dm_checksum: 0x977d94a98ce },
	DraidMap { dm_children: 100, dm_nperms: 512, dm_seed: 0x54369449f6857774, dm_checksum: 0x9c06c9b34cc },
	DraidMap { dm_children: 101, dm_nperms: 512, dm_seed: 0xf7d4dd8445b46765, dm_checksum: 0x9e5dc542259 },
	DraidMap { dm_children: 102, dm_nperms: 512, dm_seed: 0xfa8866312f169469, dm_checksum: 0xa16b54eae93 },
	DraidMap { dm_children: 103, dm_nperms: 512, dm_seed: 0xd8a5aea08aef3ff9, dm_checksum: 0xa381d2cbfe7 },
	DraidMap { dm_children: 104, dm_nperms: 512, dm_seed: 0x66bcd2c3d5f9ef0e, dm_checksum: 0xa8191817be7 },
	DraidMap { dm_children: 105, dm_nperms: 512, dm_seed: 0x3fb13a47a012ec81, dm_checksum: 0xab562b9a254 },
	DraidMap { dm_children: 106, dm_nperms: 512, dm_seed: 0x43100f01c9e5e3ca, dm_checksum: 0xaeee84c185f },
	DraidMap { dm_children: 107, dm_nperms: 512, dm_seed: 0xca09c50ccee2d054, dm_checksum: 0xb1c359c047d },
	DraidMap { dm_children: 108, dm_nperms: 512, dm_seed: 0xd7176732ac503f9b, dm_checksum: 0xb578bc52a73 },
	DraidMap { dm_children: 109, dm_nperms: 512, dm_seed: 0xed206e51f8d9422d, dm_checksum: 0xb8083e0d960 },
	DraidMap { dm_children: 110, dm_nperms: 512, dm_seed: 0x17ead5dc6ba0dcd6, dm_checksum: 0xbcfb1a32ca8 },
	DraidMap { dm_children: 111, dm_nperms: 512, dm_seed: 0x5f1dc21e38a969eb, dm_checksum: 0xc0171becdd6 },
	DraidMap { dm_children: 112, dm_nperms: 512, dm_seed: 0xddaa973de33ec528, dm_checksum: 0xc3edaba4b95 },
	DraidMap { dm_children: 113, dm_nperms: 512, dm_seed: 0x2a5eccd7735a3630, dm_checksum: 0xc630664e7df },
	DraidMap { dm_children: 114, dm_nperms: 512, dm_seed: 0xafcccee5c0b71446, dm_checksum: 0xcb65392f6e4 },
	DraidMap { dm_children: 115, dm_nperms: 512, dm_seed: 0x8fa30c5e7b147e27, dm_checksum: 0xcd4db391e55 },
	DraidMap { dm_children: 116, dm_nperms: 512, dm_seed: 0x5afe0711fdfafd82, dm_checksum: 0xd08cb4ec35d },
	DraidMap { dm_children: 117, dm_nperms: 512, dm_seed: 0x533a6090238afd4c, dm_checksum: 0xd336f115d1b },
	DraidMap { dm_children: 118, dm_nperms: 512, dm_seed: 0x90cf11b595e39a84, dm_checksum: 0xd8e041c2048 },
	DraidMap { dm_children: 119, dm_nperms: 512, dm_seed: 0xd61a3b809444009, dm_checksum: 0xdcb798afe35 },
	DraidMap { dm_children: 120, dm_nperms: 512, dm_seed: 0x7f34da0f54b0d114, dm_checksum: 0xdf3922664e1 },
	DraidMap { dm_children: 121, dm_nperms: 512, dm_seed: 0xa52258d5b72f6551, dm_checksum: 0xe4d37a9872d },
	DraidMap { dm_children: 122, dm_nperms: 512, dm_seed: 0xc1de54d7672878db, dm_checksum: 0xe6583a94cf6 },
	DraidMap { dm_children: 123, dm_nperms: 512, dm_seed: 0x1d03354316a414ab, dm_checksum: 0xebffc50308d },
	DraidMap { dm_children: 124, dm_nperms: 512, dm_seed: 0xcebdcc377665412c, dm_checksum: 0xedee1997cea },
	DraidMap { dm_children: 125, dm_nperms: 512, dm_seed: 0x4ddd4c04b1a12344, dm_checksum: 0xf21d64b373f },
	DraidMap { dm_children: 126, dm_nperms: 512, dm_seed: 0x64fc8f94e3973658, dm_checksum: 0xf8f87a8896b },
	DraidMap { dm_children: 127, dm_nperms: 512, dm_seed: 0x68765f78034a334e, dm_checksum: 0xfb8fe62197e },
	DraidMap { dm_children: 128, dm_nperms: 512, dm_seed: 0xaf36b871a303e816, dm_checksum: 0xfec6f3afb1e },
	DraidMap { dm_children: 129, dm_nperms: 512, dm_seed: 0x2a4cbf73866c3a28, dm_checksum: 0x1027febfe4e5 },
	DraidMap { dm_children: 130, dm_nperms: 512, dm_seed: 0x9cb128aacdcd3b2f, dm_checksum: 0x106aa8ac569d },
	DraidMap { dm_children: 131, dm_nperms: 512, dm_seed: 0x5511d41c55869124, dm_checksum: 0x10bbd755ddf1 },
	DraidMap { dm_children: 132, dm_nperms: 512, dm_seed: 0x42f92461937f284a, dm_checksum: 0x10fb8bceb3b5 },
	DraidMap { dm_children: 133, dm_nperms: 512, dm_seed: 0xe2d89a1cf6f1f287, dm_checksum: 0x114cf5331e34 },
	DraidMap { dm_children: 134, dm_nperms: 512, dm_seed: 0xdc631a038956200e, dm_checksum: 0x116428d2adc5 },
	DraidMap { dm_children: 135, dm_nperms: 512, dm_seed: 0xb2e5ac222cd236be, dm_checksum: 0x11ca88e4d4d2 },
	DraidMap { dm_children: 136, dm_nperms: 512, dm_seed: 0xbc7d8236655d88e7, dm_checksum: 0x11e39cb94e66 },
	DraidMap { dm_children: 137, dm_nperms: 512, dm_seed: 0x73e02d88d2d8e75, dm_checksum: 0x123136c7933c },
	DraidMap { dm_children: 138, dm_nperms: 512, dm_seed: 0x3ddb9c3873166be0, dm_checksum: 0x1280e4ec6d52 },
	DraidMap { dm_children: 139, dm_nperms: 512, dm_seed: 0x7d3b1a845420e1b5, dm_checksum: 0x12c2e7cd6a44 },
	DraidMap { dm_children: 140, dm_nperms: 512, dm_seed: 0x60102308aa7b2a6c, dm_checksum: 0x12fc490e6c7d },
	DraidMap { dm_children: 141, dm_nperms: 512, dm_seed: 0xdb22bb2f9eb894aa, dm_checksum: 0x1343f5a85a1a },
	DraidMap { dm_children: 142, dm_nperms: 512, dm_seed: 0xd853f879a13b1606, dm_checksum: 0x13bb7d5f9048 },
	DraidMap { dm_children: 143, dm_nperms: 512, dm_seed: 0x1620a03f804b1d, dm_checksum: 0x13e74cc794fd },
	DraidMap { dm_children: 144, dm_nperms: 512, dm_seed: 0xfdb52dda76fbf667, dm_checksum: 0x1442d2f22480 },
	DraidMap { dm_children: 145, dm_nperms: 512, dm_seed: 0xa9160110f66e24ff, dm_checksum: 0x144b899f9dbb },
	DraidMap { dm_children: 146, dm_nperms: 512, dm_seed: 0x77306a30379ae03b, dm_checksum: 0x14cb98eb1f81 },
	DraidMap { dm_children: 147, dm_nperms: 512, dm_seed: 0x14f5985d2752319d, dm_checksum: 0x14feab821fc9 },
	DraidMap { dm_children: 148, dm_nperms: 512, dm_seed: 0xa4b8ff11de7863f8, dm_checksum: 0x154a0e60b9c9 },
	DraidMap { dm_children: 149, dm_nperms: 512, dm_seed: 0x44b345426455c1b3, dm_checksum: 0x15999c3c569c },
	DraidMap { dm_children: 150, dm_nperms: 512, dm_seed: 0x272677826049b46c, dm_checksum: 0x15c9697f4b92 },
	DraidMap { dm_children: 151, dm_nperms: 512, dm_seed: 0x2f9216e2cd74fe40, dm_checksum: 0x162b1f7bbd39 },
	DraidMap { dm_children: 152, dm_nperms: 512, dm_seed: 0x706ae3e763ad8771, dm_checksum: 0x1661371c55e1 },
	DraidMap { dm_children: 153, dm_nperms: 512, dm_seed: 0xf7fd345307c2480e, dm_checksum: 0x16e251f28b6a },
	DraidMap { dm_children: 154, dm_nperms: 512, dm_seed: 0x6e94e3d26b3139eb, dm_checksum: 0x16f2429bb8c6 },
	DraidMap { dm_children: 155, dm_nperms: 512, dm_seed: 0x5458bbfbb781fcba, dm_checksum: 0x173efdeca1b9 },
	DraidMap { dm_children: 156, dm_nperms: 512, dm_seed: 0xa80e2afeccd93b33, dm_checksum: 0x17bfdcb78adc },
	DraidMap { dm_children: 157, dm_nperms: 512, dm_seed: 0x1e4ccbb22796cf9d, dm_checksum: 0x1826fdcc39c9 },
	DraidMap { dm_children: 158, dm_nperms: 512, dm_seed: 0x8fba4b676aaa3663, dm_checksum: 0x1841a1379480 },
	DraidMap { dm_children: 159, dm_nperms: 512, dm_seed: 0xf82b843814b315fa, dm_checksum: 0x18886e19b8a3 },
	DraidMap { dm_children: 160, dm_nperms: 512, dm_seed: 0x7f21e920ecf753a3, dm_checksum: 0x191812ca0ea7 },
	DraidMap { dm_children: 161, dm_nperms: 512, dm_seed: 0x48bb8ea2c4caa620, dm_checksum: 0x192f310faccf },
	DraidMap { dm_children: 162, dm_nperms: 512, dm_seed: 0x5cdb652b4952c91b, dm_checksum: 0x199e1d7437c7 },
	DraidMap { dm_children: 163, dm_nperms: 512, dm_seed: 0x6ac1ba6f78c06cd4, dm_checksum: 0x19cd11f82c70 },
	DraidMap { dm_children: 164, dm_nperms: 512, dm_seed: 0x9faf5f9ca2669a56, dm_checksum: 0x1a18d5431f6a },
	DraidMap { dm_children: 165, dm_nperms: 512, dm_seed: 0xaa57e9383eb01194, dm_checksum: 0x1a9e7d253d85 },
	DraidMap { dm_children: 166, dm_nperms: 512, dm_seed: 0x896967bf495c34d2, dm_checksum: 0x1afb8319b9fc },
	DraidMap { dm_children: 167, dm_nperms: 512, dm_seed: 0xdfad5f05de225f1b, dm_checksum: 0x1b3a59c3093b },
	DraidMap { dm_children: 168, dm_nperms: 512, dm_seed: 0xfd299a99f9f2abdd, dm_checksum: 0x1bb6f1a10799 },
	DraidMap { dm_children: 169, dm_nperms: 512, dm_seed: 0xdda239e798fe9fd4, dm_checksum: 0x1bfae0c9692d },
	DraidMap { dm_children: 170, dm_nperms: 512, dm_seed: 0x5fca670414a32c3e, dm_checksum: 0x1c22129dbcff },
	DraidMap { dm_children: 171, dm_nperms: 512, dm_seed: 0x1bb8934314b087de, dm_checksum: 0x1c955db36cd0 },
	DraidMap { dm_children: 172, dm_nperms: 512, dm_seed: 0xd96394b4b082200d, dm_checksum: 0x1cfc8619b7e6 },
	DraidMap { dm_children: 173, dm_nperms: 512, dm_seed: 0xb612a7735b1c8cbc, dm_checksum: 0x1d303acdd585 },
	DraidMap { dm_children: 174, dm_nperms: 512, dm_seed: 0x28e7430fe5875fe1, dm_checksum: 0x1d7ed5b3697d },
	DraidMap { dm_children: 175, dm_nperms: 512, dm_seed: 0x5038e89efdd981b9, dm_checksum: 0x1dc40ec35c59 },
	DraidMap { dm_children: 176, dm_nperms: 512, dm_seed: 0x75fd78f1d14db7c, dm_checksum: 0x1e31c83b4a2b },
	DraidMap { dm_children: 177, dm_nperms: 512, dm_seed: 0xc50fafdb5021be15, dm_checksum: 0x1e7cdac82fbc },
	DraidMap { dm_children: 178, dm_nperms: 512, dm_seed: 0xe6dc7572ce7b91c7, dm_checksum: 0x1edd8bb454fc },
	DraidMap { dm_children: 179, dm_nperms: 512, dm_seed: 0x21f7843e7beda537, dm_checksum: 0x1f3a8e019d6c },
	DraidMap { dm_children: 180, dm_nperms: 512, dm_seed: 0xc83385e20b43ec82, dm_checksum: 0x1f70735ec137 },
	DraidMap { dm_children: 181, dm_nperms: 512, dm_seed: 0xca818217dddb21fd, dm_checksum: 0x201ca44c5a3c },
	DraidMap { dm_children: 182, dm_nperms: 512, dm_seed: 0xe6035defea48f933, dm_checksum: 0x2038e3346658 },
	DraidMap { dm_children: 183, dm_nperms: 512, dm_seed: 0x47262a4f953dac5a, dm_checksum: 0x20c2e554314e },
	DraidMap { dm_children: 184, dm_nperms: 512, dm_seed: 0xe24c7246260873ea, dm_checksum: 0x21197e618d64 },
	DraidMap { dm_children: 185, dm_nperms: 512, dm_seed: 0xeef6b57c9b58e9e1, dm_checksum: 0x217ea48ecddc },
	DraidMap { dm_children: 186, dm_nperms: 512, dm_seed: 0x2becd3346e386142, dm_checksum: 0x21c496d4a5f9 },
	DraidMap { dm_children: 187, dm_nperms: 512, dm_seed: 0x63c6207bdf3b40a3, dm_checksum: 0x220e0f2eec0c },
	DraidMap { dm_children: 188, dm_nperms: 512, dm_seed: 0x3056ce8989767d4b, dm_checksum: 0x228eb76cd137 },
	DraidMap { dm_children: 189, dm_nperms: 512, dm_seed: 0x91af61c307cee780, dm_checksum: 0x22e17e2ea501 },
	DraidMap { dm_children: 190, dm_nperms: 512, dm_seed: 0xda359da225f6d54f, dm_checksum: 0x2358a2debc19 },
	DraidMap { dm_children: 191, dm_nperms: 512, dm_seed: 0xa5f7a2a55607ba0, dm_checksum: 0x238a79dac18c },
	DraidMap { dm_children: 192, dm_nperms: 512, dm_seed: 0x27bb75bf5224638a, dm_checksum: 0x2403a58e2351 },
	DraidMap { dm_children: 193, dm_nperms: 512, dm_seed: 0x1ebfdb94630f5d0f, dm_checksum: 0x2492a10cb339 },
	DraidMap { dm_children: 194, dm_nperms: 512, dm_seed: 0x6eae5e51d9c5f6fb, dm_checksum: 0x24ce4bf98715 },
	DraidMap { dm_children: 195, dm_nperms: 512, dm_seed: 0x8d903b4daedc2e0, dm_checksum: 0x250d1e15886c },
	DraidMap { dm_children: 196, dm_nperms: 512, dm_seed: 0xc722a2f7fa7cd686, dm_checksum: 0x258a99ed0c9e },
	DraidMap { dm_children: 197, dm_nperms: 512, dm_seed: 0x8f71faf0e54e361d, dm_checksum: 0x25dee11976f5 },
	DraidMap { dm_children: 198, dm_nperms: 512, dm_seed: 0x87f64695c91a54e7, dm_checksum: 0x264e00a43da0 },
	DraidMap { dm_children: 199, dm_nperms: 512, dm_seed: 0xc719cbac2c336b92, dm_checksum: 0x26d327277ac1 },
	DraidMap { dm_children: 200, dm_nperms: 512, dm_seed: 0xe7e647afaf771ade, dm_checksum: 0x27523a5c44bf },
	DraidMap { dm_children: 201, dm_nperms: 512, dm_seed: 0x12d4b5c38ce8c946, dm_checksum: 0x273898432545 },
	DraidMap { dm_children: 202, dm_nperms: 512, dm_seed: 0xf2e0cd4067bdc94a, dm_checksum: 0x27e47bb2c935 },
	DraidMap { dm_children: 203, dm_nperms: 512, dm_seed: 0x21b79f14d6d947d3, dm_checksum: 0x281e64977f0d },
	DraidMap { dm_children: 204, dm_nperms: 512, dm_seed: 0x515093f952f18cd6, dm_checksum: 0x289691a473fd },
	DraidMap { dm_children: 205, dm_nperms: 512, dm_seed: 0xd47b160a1b1022c8, dm_checksum: 0x2903e8b52411 },
	DraidMap { dm_children: 206, dm_nperms: 512, dm_seed: 0xc02fc96684715a16, dm_checksum: 0x297515608601 },
	DraidMap { dm_children: 207, dm_nperms: 512, dm_seed: 0xef51e68efba72ed0, dm_checksum: 0x29ef73604804 },
	DraidMap { dm_children: 208, dm_nperms: 512, dm_seed: 0x9e3be6e5448b4f33, dm_checksum: 0x2a2846ed074b },
	DraidMap { dm_children: 209, dm_nperms: 512, dm_seed: 0x81d446c6d5fec063, dm_checksum: 0x2a92ca693455 },
	DraidMap { dm_children: 210, dm_nperms: 512, dm_seed: 0xff215de8224e57d5, dm_checksum: 0x2b2271fe3729 },
	DraidMap { dm_children: 211, dm_nperms: 512, dm_seed: 0xe2524d9ba8f69796, dm_checksum: 0x2b64b99c3ba2 },
	DraidMap { dm_children: 212, dm_nperms: 512, dm_seed: 0xf6b28e26097b7e4b, dm_checksum: 0x2bd768b6e068 },
	DraidMap { dm_children: 213, dm_nperms: 512, dm_seed: 0x893a487f30ce1644, dm_checksum: 0x2c67f722b4b2 },
	DraidMap { dm_children: 214, dm_nperms: 512, dm_seed: 0x386566c3fc9871df, dm_checksum: 0x2cc1cf8b4037 },
	DraidMap { dm_children: 215, dm_nperms: 512, dm_seed: 0x1e0ed78edf1f558a, dm_checksum: 0x2d3948d36c7f },
	DraidMap { dm_children: 216, dm_nperms: 512, dm_seed: 0xe3bc20c31e61f113, dm_checksum: 0x2d6d6b12e025 },
	DraidMap { dm_children: 217, dm_nperms: 512, dm_seed: 0xd6c3ad2e23021882, dm_checksum: 0x2deff7572241 },
	DraidMap { dm_children: 218, dm_nperms: 512, dm_seed: 0xb4a9f95cf0f69c5a, dm_checksum: 0x2e67d537aa36 },
	DraidMap { dm_children: 219, dm_nperms: 512, dm_seed: 0x6e98ed6f6c38e82f, dm_checksum: 0x2e9720626789 },
	DraidMap { dm_children: 220, dm_nperms: 512, dm_seed: 0x2e01edba33fddac7, dm_checksum: 0x2f407c6b0198 },
	DraidMap { dm_children: 221, dm_nperms: 512, dm_seed: 0x559d02e1f5f57ccc, dm_checksum: 0x2fb6a5ab4f24 },
	DraidMap { dm_children: 222, dm_nperms: 512, dm_seed: 0xac18f5a916adcd8e, dm_checksum: 0x304ae1c5c57e },
	DraidMap { dm_children: 223, dm_nperms: 512, dm_seed: 0x15789fbaddb86f4b, dm_checksum: 0x306f6e019c78 },
	DraidMap { dm_children: 224, dm_nperms: 512, dm_seed: 0xf4a9c36d5bc4c408, dm_checksum: 0x30da40434213 },
	DraidMap { dm_children: 225, dm_nperms: 512, dm_seed: 0xf640f90fd2727f44, dm_checksum: 0x3189ed37b90c },
	DraidMap { dm_children: 226, dm_nperms: 512, dm_seed: 0xb5313d390d61884a, dm_checksum: 0x31e152616b37 },
	DraidMap { dm_children: 227, dm_nperms: 512, dm_seed: 0x4bae6b3ce9160939, dm_checksum: 0x321f40aeac42 },
	DraidMap { dm_children: 228, dm_nperms: 512, dm_seed: 0x838c34480f1a66a1, dm_checksum: 0x32f389c0f78e },
	DraidMap { dm_children: 229, dm_nperms: 512, dm_seed: 0xb1c4a52c8e3d6060, dm_checksum: 0x330062a40284 },
	DraidMap { dm_children: 230, dm_nperms: 512, dm_seed: 0xe0f1110c6d0ed822, dm_checksum: 0x338be435644f },
	DraidMap { dm_children: 231, dm_nperms: 512, dm_seed: 0x9f1a8ccdcea68d4b, dm_checksum: 0x34045a4e97e1 },
	DraidMap { dm_children: 232, dm_nperms: 512, dm_seed: 0x3261ed62223f3099, dm_checksum: 0x34702cfc401c },
	DraidMap { dm_children: 233, dm_nperms: 512, dm_seed: 0xf2191e2311022d65, dm_checksum: 0x3509dd19c9fc },
	DraidMap { dm_children: 234, dm_nperms: 512, dm_seed: 0xf102a395c2033abc, dm_checksum: 0x35654dc96fae },
	DraidMap { dm_children: 235, dm_nperms: 512, dm_seed: 0x11fe378f027906b6, dm_checksum: 0x35b5193b0264 },
	DraidMap { dm_children: 236, dm_nperms: 512, dm_seed: 0xf777f2c026b337aa, dm_checksum: 0x36704f5d9297 },
	DraidMap { dm_children: 237, dm_nperms: 512, dm_seed: 0x1b04e9c2ee143f32, dm_checksum: 0x36dfbb7af218 },
	DraidMap { dm_children: 238, dm_nperms: 512, dm_seed: 0x2fcec95266f9352c, dm_checksum: 0x3785c8df24a9 },
	DraidMap { dm_children: 239, dm_nperms: 512, dm_seed: 0xfe2b0e47e427dd85, dm_checksum: 0x37cbdf5da729 },
	DraidMap { dm_children: 240, dm_nperms: 512, dm_seed: 0x72b49bf2225f6c6d, dm_checksum: 0x382227c15855 },
	DraidMap { dm_children: 241, dm_nperms: 512, dm_seed: 0x50486b43df7df9c7, dm_checksum: 0x389b88be6453 },
	DraidMap { dm_children: 242, dm_nperms: 512, dm_seed: 0x5192a3e53181c8ab, dm_checksum: 0x38ddf3d67263 },
	DraidMap { dm_children: 243, dm_nperms: 512, dm_seed: 0xe9f5d8365296fd5e, dm_checksum: 0x399f1c6c9e9c },
	DraidMap { dm_children: 244, dm_nperms: 512, dm_seed: 0xc740263f0301efa8, dm_checksum: 0x3a147146512d },
	DraidMap { dm_children: 245, dm_nperms: 512, dm_seed: 0x23cd0f2b5671e67d, dm_checksum: 0x3ab10bcc0d9d },
	DraidMap { dm_children: 246, dm_nperms: 512, dm_seed: 0x2ccc7e5cd41390, dm_checksum: 0x3ad6cd14a6c0 },
	DraidMap { dm_children: 247, dm_nperms: 512, dm_seed: 0x9aafb3c02544b31b, dm_checksum: 0x3b8cb8779fb0 },
	DraidMap { dm_children: 248, dm_nperms: 512, dm_seed: 0x72ba07a78b121999, dm_checksum: 0x3c24142a5a3f },
	DraidMap { dm_children: 249, dm_nperms: 512, dm_seed: 0x3d784aa58edfc7b4, dm_checksum: 0x3cd084817d99 },
	DraidMap { dm_children: 250, dm_nperms: 512, dm_seed: 0xaab750424d8004af, dm_checksum: 0x3d506a8e098e },
	DraidMap { dm_children: 251, dm_nperms: 512, dm_seed: 0x84403fcf8e6b5ca2, dm_checksum: 0x3d4c54c2aec4 },
	DraidMap { dm_children: 252, dm_nperms: 512, dm_seed: 0x71eb7455ec98e207, dm_checksum: 0x3e655715cf2c },
	DraidMap { dm_children: 253, dm_nperms: 512, dm_seed: 0xd752b4f19301595b, dm_checksum: 0x3ecd7b2ca5ac },
	DraidMap { dm_children: 254, dm_nperms: 512, dm_seed: 0xc4674129750499de, dm_checksum: 0x3e99e86d3e95 },
	DraidMap { dm_children: 255, dm_nperms: 512, dm_seed: 0x9772baff5cd12ef5, dm_checksum: 0x3f895c019841 },
];

/// The xoroshiro128++ step (C `vdev_draid_rand`, `vdev_draid_rand.c:29`).
/// `s` is a 2-element u64 state; returns one u64 and advances the state.
fn draid_rand(s: &mut [u64; 2]) -> u64 {
    let s0 = s[0];
    let mut s1 = s[1];
    let result = (s0.wrapping_add(s1).rotate_left(17)).wrapping_add(s0);
    s1 ^= s0;
    s[0] = s0.rotate_left(49) ^ s1 ^ (s1 << 21);
    s[1] = s1.rotate_left(28);
    result
}

/// A dRAID configuration (C `vdev_draid_config_t`), fully derived.
#[derive(Clone, Debug)]
pub struct DraidConfig {
    pub ndata: u64,
    pub nparity: u64,
    pub nspares: u64,
    pub children: u64,
    pub ngroups: u64,
    /// The permutation array, `children * nperms` bytes (row-major).
    pub perms: Vec<u8>,
    pub nperms: u64,
    pub groupwidth: u64, // ndata + nparity
    pub ndisks: u64,     // children - nspares
    pub groupsz: u64,    // groupwidth * ROWHEIGHT
    pub devslicesz: u64, // (groupsz * ngroups) / ndisks
}

/// Generate the permutation array for a map and validate it against the map's
/// fletcher-4 checksum (C `vdev_draid_generate_perms` :476 + `verify_perms`
/// :432). Returns `None` if the checksum does not match (a corrupted/unknown
/// map) — the caller maps that to `EINVAL`.
pub fn generate_perms(map: &DraidMap) -> Option<Vec<u8>> {
    let children = map.dm_children as usize;
    let nperms = map.dm_nperms as usize;
    if children < VDEV_DRAID_MIN_CHILDREN
        || children > VDEV_DRAID_MAX_CHILDREN
        || map.dm_seed == 0
        || nperms == 0
        || map.dm_checksum == 0
    {
        return None;
    }
    let rowsz = children;
    let mut perms = vec![0u8; rowsz * nperms];
    // The known-pattern initial row (C: identity).
    let mut prev: Vec<u8> = (0..children).map(|i| i as u8).collect();
    let mut seed = [VDEV_DRAID_SEED, map.dm_seed];
    for i in 0..nperms {
        let cur = &mut perms[i * children..(i + 1) * children];
        cur.copy_from_slice(&prev);
        // Fisher-Yates, high to low (C `vdev_draid_generate_perms` :518).
        for j in (1..children).rev() {
            let k = (draid_rand(&mut seed) % (j as u64 + 1)) as usize;
            let val = cur[j];
            cur[j] = cur[k];
            cur[k] = val;
        }
        prev = cur.to_vec();
    }
    if let Some(ck) = fletcher4_word0(&perms) {
        if ck != map.dm_checksum {
            return None;
        }
    }
    Some(perms)
}

/// Look up the fixed map for a child count (C `vdev_draid_lookup_map` :545).
#[must_use]
pub fn lookup_map(children: u64) -> Option<&'static DraidMap> {
    DRAID_MAPS.iter().find(|m| m.dm_children == children)
}

/// Build a validated dRAID config from the four user keys + a generated map
/// (C `vdev_draid_init` :2224). `children` is the total child count (data +
/// parity + spares). Returns `None` on any C `EINVAL` gate.
#[must_use]
pub fn build_config(ndata: u64, nparity: u64, nspares: u64, ngroups: u64, children: u64) -> Option<DraidConfig> {
    if nparity == 0 || nparity > VDEV_DRAID_MAXPARITY as u64 {
        return None;
    }
    if children == 0 || children > VDEV_DRAID_MAX_CHILDREN as u64 {
        return None;
    }
    if nspares > 100 || nspares > children.saturating_sub(ndata.saturating_add(nparity)) {
        return None;
    }
    if ngroups == 0 || ngroups > VDEV_DRAID_MAX_CHILDREN as u64 {
        return None;
    }
    if children < ndata.saturating_add(nparity).saturating_add(nspares) {
        return None;
    }
    let map = lookup_map(children)?;
    let perms = generate_perms(map)?;
    let groupwidth = ndata + nparity;
    let ndisks = children - nspares;
    let groupsz = groupwidth * VDEV_DRAID_ROWHEIGHT;
    let devslicesz = groupsz.checked_mul(ngroups)?.checked_div(ndisks)?;
    // C asserts: groupwidth in [2, ndisks], devslicesz % ROWHEIGHT == 0,
    // (groupwidth * ngroups) % ndisks == 0.
    if groupwidth < 2 || groupwidth > ndisks {
        return None;
    }
    if devslicesz % VDEV_DRAID_ROWHEIGHT != 0 {
        return None;
    }
    if (groupwidth * ngroups) % ndisks != 0 {
        return None;
    }
    Some(DraidConfig {
        ndata,
        nparity,
        nspares,
        children,
        ngroups,
        perms,
        nperms: map.dm_nperms,
        groupwidth,
        ndisks,
        groupsz,
        devslicesz,
    })
}

impl DraidConfig {
    /// Build a draid config from a [`super::Vdev`]'s draid keys
    /// (`ndata` / `nparity` / `nspares` / `ngroups` + the child count).
    /// `None` when the keys do not pass C `vdev_draid_init`'s gates
    /// (the vdev is not yet a valid draid top — e.g. before import sets
    /// the keys, or a corrupt label).
    #[must_use]
    pub fn from_vdev(vdev: &super::Vdev) -> Option<DraidConfig> {
        build_config(
            vdev.ndata as u64,
            vdev.nparity as u64,
            vdev.nspares as u64,
            vdev.ngroups as u64,
            vdev.children.len() as u64,
        )
    }

    /// The `asize` (bytes) for a `psize` (bytes) data block (C
    /// `vdev_draid_psize_to_asize` :583): the data sectors rounded up to a
    /// full group width. C formula: `rows = (psize - 1) / (ndata << ashift) + 1;
    /// asize = rows * groupwidth << ashift`.
    #[must_use]
    pub fn psize_to_asize(&self, psize: u64, ashift: u64) -> u64 {
        if psize == 0 {
            return 0;
        }
        let rows = ((psize - 1) / (self.ndata << ashift)) + 1;
        (rows * self.groupwidth) << ashift
    }

    /// The data capacity (bytes) for an asize (bytes) (C
    /// `vdev_draid_asize_to_psize` :604).
    #[must_use]
    pub fn asize_to_psize(&self, asize: u64) -> u64 {
        (asize / self.groupwidth) * self.ndata
    }

    /// The group number for a logical offset (C `vdev_draid_offset_to_group`
    /// :618).
    #[must_use]
    pub fn offset_to_group(&self, offset: u64) -> u64 {
        offset / self.groupsz
    }

    /// The logical offset of a group's start (C `vdev_draid_group_to_offset`
    /// :631).
    #[must_use]
    pub fn group_to_offset(&self, group: u64) -> u64 {
        group * self.groupsz
    }

    /// The (permutation row `base`, `iter`) for a permutation index (C
    /// `vdev_draid_get_perm` :561).
    fn get_perm(&self, pindex: u64) -> (&[u8], u64) {
        let ncols = self.children;
        let poff = pindex % (self.nperms * ncols);
        let base = poff / ncols;
        let iter = poff % ncols;
        (
            &self.perms[(base as usize) * ncols as usize..(base as usize + 1) * ncols as usize],
            iter,
        )
    }

    /// The permuted physical disk for window index `index` at (base, iter)
    /// (C `vdev_draid_permute_id` :572).
    fn permute_id(&self, base: &[u8], iter: u64, index: u64) -> u64 {
        (base[index as usize] as u64 + iter) % self.children
    }

    /// The physical offset (bytes) of a logical offset on the *first* group
    /// leg, plus the permutation id and group-start window (C
    /// `vdev_draid_logical_to_physical` :1176).
    fn logical_to_physical(
        &self,
        logical_offset: u64,
        ashift: u64,
    ) -> (u64, u64, u64) {
        let b_offset = logical_offset >> ashift;
        let rowheight_sectors = VDEV_DRAID_ROWHEIGHT >> ashift;
        let groupwidth = self.groupwidth;
        let ngroups = self.ngroups;
        let ndisks = self.ndisks;

        let group = logical_offset / self.groupsz;
        let groupstart = (group * groupwidth) % ndisks;

        let b_offset = b_offset % (rowheight_sectors * groupwidth);
        let perm = group / ngroups;
        let row = perm * ((groupwidth * ngroups) / ndisks)
            + ((group % ngroups) * groupwidth) / ndisks;
        let physical_offset = ((rowheight_sectors * row) + (b_offset / groupwidth)) << ashift;
        (physical_offset, perm, groupstart)
    }

    /// The psize capacity of one group in bytes (ndata * ROWHEIGHT).
    ///
    /// This is the maximum psize a single row may carry: a row at the group
    /// start of size `cap` fills exactly `rowsz` (asize), which equals
    /// `groupsz` for full groups — the C `map_alloc` invariant
    /// `ASSERT3U(io_offset == group_to_offset(...))` at each row boundary.
    #[must_use]
    pub fn cap(&self) -> u64 {
        self.ndata * VDEV_DRAID_ROWHEIGHT
    }

    /// Resolve the physical spare-capacity leg for the redundancy group at
    /// `logical_offset` (C `vdev_draid_spare_get_child` +
    /// `vdev_draid_spare_io_start`: a dRAID top's `nspares` are
    /// spare-capacity legs — the permutation's tail positions `ndisks..
    /// children-1`, each mapping to one physical leg via the permutation).
    ///
    /// For a group at `logical_offset`, the `groupwidth` data/parity windows
    /// map to `groupwidth` of the physical legs (the permutation positions
    /// `0..groupwidth-1`, wrapped by `ndisks`); the remaining `nspares` legs
    /// are the spare capacity (the permutation tail, positions
    /// `ndisks..children-1`). C `vdev_draid_spare_get_child` (vdev_draid.c:2436)
    /// resolves spare slot `spare_id` (0-indexed, 0..nspares) to physical leg
    /// `permute_id(base, iter, (children - 1) - spare_id)` — the tail of the
    /// permutation, so slot 0 is `children - 1`, slot 1 is `children - 2`,
    /// etc. This returns the physical leg for the given spare slot (C
    /// `vdev_draid_spare_io_start` WRITE path: `vdev_draid_spare_get_child` →
    /// `zio_vdev_child_io` at the same row offset). `None` when `nspares == 0`
    /// (no spare capacity).
    #[must_use]
    pub fn spare_leg(&self, logical_offset: u64) -> Option<u64> {
        if self.nspares == 0 {
            return None;
        }
        let group = self.offset_to_group(logical_offset);
        let (base, iter) = self.get_perm(group / self.ngroups);
        Some(self.permute_id(base, iter, self.children - 1))
    }

    /// The physical offset on the spare leg for the group at
    /// `logical_offset` (C `vdev_draid_spare_io_start` WRITE: the spare leg
    /// mirrors the data/parity legs, so a repaired column sits at the same
    /// row offset — `row << ashift`).
    #[must_use]
    pub fn spare_offset(&self, logical_offset: u64, ashift: u64) -> Option<u64> {
        let (physical_offset, _, _) = self.logical_to_physical(logical_offset, ashift);
        Some(physical_offset)
    }

    /// Split one I/O into one or two group rows (C `vdev_draid_map_alloc`
    /// :1107). `io_offset` is in the draid **asize** space (the C ZIO's
    /// `io_offset`, groupwidth-aligned per `vdev_draid_get_astart`);
    /// `io_psize` is the **data** size (C `zio->io_size`, the psize
    /// space — the parity is *not* included; the allocator's asize
    /// reservation already accounts for it).
    ///
    /// A row never crosses a group boundary (C `IMPLY(abd_offset != 0,
    /// group_to_offset(group) == io_offset)` for the second row). Each row
    /// is the C `raidz_row_t` layout for one group: `ncols = groupwidth`,
    /// `firstdatacol = nparity`, `cols[i]` the physical (devidx, offset,
    /// size) for window `i`.
    #[must_use]
    pub fn map_alloc(
        &self,
        io_offset: u64,
        io_psize: u64,
        ashift: u32,
    ) -> Option<Vec<DraidRow>> {
        let ashift = ashift as u64;
        if io_psize == 0 {
            return Some(Vec::new());
        }
        let io_asize = self.psize_to_asize(io_psize, ashift);
        let group = self.offset_to_group(io_offset);
        let start_offset = self.group_to_offset(group + 1);
        let cap = self.cap();
        if cap == 0 {
            return None;
        }
        // Row 1: the whole I/O, or limited to the group remainder. C
        // `vdev_draid_map_alloc_row` (vdev_draid.c:994) sets
        // `io_size = asize_to_psize(start_offset - io_offset)` when the
        // block extends past the group boundary — and its `IMPLY`
        // invariant (`:1004`) guarantees that case only arises when
        // `asize % groupwidth == 0`, in which the group remainder's psize
        // is strictly less than `io_psize` (the block continues into the
        // next group). The bound `min(·, io_psize)` makes that invariant
        // explicit in Rust (C's `io_size = min(…)`: a block that *fits*
        // in the group remainder is a single row at the original offset,
        // not a split) — and is what keeps the two-row split's
        // `io_psize - row1_size` (below) from underflowing when the
        // caller's offset is not groupwidth-aligned (the C allocator never
        // issues one; an unaligned sub-block that fits in the group
        // degrades to a single row, which round-trips because the read
        // uses the same mapping).
        let mut row1_size = io_psize;
        if io_offset + io_asize > start_offset {
            row1_size = self.asize_to_psize(start_offset - io_offset).min(io_psize);
        }
        if row1_size == 0 || row1_size > cap {
            return None;
        }
        let row1 = self.map_alloc_row(io_offset, row1_size, ashift)?;
        if row1_size == io_psize {
            return Some(vec![row1]);
        }
        // Row 2 (C: the second row starts at the next group boundary and
        // consumes the rest in one shot — `VERIFY3U(size == abd_size)`).
        // `saturating_sub` (not `-`): the `no_std` kernel path must never
        // panic on an underflow; the `min(·, io_psize)` above already keeps
        // `row1_size ≤ io_psize` for a well-formed split, and this makes
        // the invariant load-bearing-safe if a future caller regresses it
        // (a `rest == 0` is rejected by `map_alloc_row`'s `bc >= groupwidth`
        // guard → `None`).
        let rest = io_psize.saturating_sub(row1_size);
        if rest == 0 {
            return None;
        }
        let next_offset = start_offset;
        let row2 = self.map_alloc_row(next_offset, rest, ashift)?;
        Some(vec![row1, row2])
    }

    /// One group row (C `vdev_draid_map_alloc_row` :961).
    ///
    /// `io_offset` is in the draid **asize** space (the C ZIO's
    /// `io_offset`, groupwidth-aligned per `vdev_draid_get_astart`);
    /// `io_psize` is the **data** size (C `zio->io_size`, the psize
    /// space — the parity is *not* included; the C allocator's asize
    /// reservation already accounts for it).
    ///
    /// The C column-size rule (vdev_draid.c:1055-1063): the total
    /// **asize** of the row is `tot = io_psize + nparity * (q +
    /// (r != 0))` sectors, where `q = io_psize_sectors / ndata` and
    /// `r = io_psize_sectors % ndata`. The first `bc = (r == 0 ? 0 :
    /// r + nparity)` columns are "big" (`(q+1) << ashift`), the rest are
    /// `q << ashift`, and `q == 0 && i >= bc` yields an empty column.
    fn map_alloc_row(&self, io_offset: u64, io_psize: u64, ashift: u64) -> Option<DraidRow> {
        let groupwidth = self.groupwidth;
        let ndata = self.ndata;
        let nparity = self.nparity;
        let ndisks = self.ndisks;
        let psize_sectors = io_psize >> ashift;
        let q = psize_sectors / ndata;
        let r = psize_sectors - q * ndata;
        let bc = if r == 0 { 0 } else { r + nparity };
        if bc >= groupwidth {
            return None;
        }
        let (mut physical_offset, perm, groupstart) =
            self.logical_to_physical(io_offset, ashift);
        let wrap = if groupstart + groupwidth > ndisks {
            ndisks - groupstart
        } else {
            groupwidth
        };
        let (base, iter) = self.get_perm(perm);
        let mut cols = Vec::with_capacity(groupwidth as usize);
        for i in 0..groupwidth {
            let c = (groupstart + i) % ndisks;
            if i == wrap {
                physical_offset = physical_offset.saturating_add(VDEV_DRAID_ROWHEIGHT);
            }
            let devidx = self.permute_id(base, iter, c);
            let size = if q == 0 && i >= bc {
                0
            } else if i < bc {
                (q + 1) << ashift
            } else {
                q << ashift
            };
            cols.push(DraidCol {
                devidx,
                offset: physical_offset,
                size,
            });
        }
        let colsize = cols.iter().map(|c| c.size).max().unwrap_or(0);
        Some(DraidRow {
            cols,
            ncols: groupwidth,
            nparity,
            colsize,
        })
    }
}

/// One column of a dRAID group row (C `raidz_col_t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DraidCol {
    /// The physical leg index (0..children).
    pub devidx: u64,
    /// The leg-relative offset (bytes; the label skip is added separately).
    pub offset: u64,
    /// The column size (bytes); `0` for a skipped (empty) column.
    pub size: u64,
}

/// One dRAID group row: `ncols` columns in window order (parity windows
/// `0..nparity`, data windows `nparity..ncols`). The parity math over this
/// row is the shared `RaidzRow` / generate / reconstruct (position-based).
#[derive(Clone, Debug)]
pub struct DraidRow {
    pub cols: Vec<DraidCol>,
    /// The group width (== `ncols`).
    pub ncols: u64,
    /// The parity column count (== `firstdatacol`).
    pub nparity: u64,
    /// The uniform column height (bytes; the parity column size).
    pub colsize: u64,
}

/// A fletcher-4 digest's first u64 word (little-endian) — the `zc_word[0]`
/// the C `verify_perms` compares. `None` if the word extraction is unavailable.
fn fletcher4_word0(data: &[u8]) -> Option<u64> {
    Some(crate::chksum::fletcher4_compute(data).as_words()[0])
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn map_table_children_are_contiguous() {
        assert_eq!(DRAID_MAPS.len(), 254);
        for (i, m) in DRAID_MAPS.iter().enumerate() {
            assert_eq!(m.dm_children, (i as u64) + 2, "map {i}");
            assert_eq!(m.dm_children, lookup_map(m.dm_children).unwrap().dm_children);
        }
        assert!(lookup_map(1).is_none());
        assert!(lookup_map(256).is_none());
    }

    /// The whole table self-verifies: each map's generated permutation passes
    /// its own stored fletcher-4 checksum (the strongest bit-exactness oracle
    /// without a C binary — the C `verify_perms` would reject a mismatched
    /// seed/perm, so a correct PRNG + shuffle is proven for all 254 maps).
    #[test]
    fn every_map_generates_a_valid_permutation() {
        for m in DRAID_MAPS.iter() {
            let perms = generate_perms(m).unwrap_or_else(|| {
                panic!(
                    "map children={} seed={:#x} failed to generate/verify",
                    m.dm_children, m.dm_seed
                )
            });
            assert_eq!(perms.len(), (m.dm_children * m.dm_nperms) as usize);
            // Each row is a permutation of 0..children-1.
            let children = m.dm_children as usize;
            for i in 0..m.dm_nperms as usize {
                let row = &perms[i * children..(i + 1) * children];
                let mut seen = vec![false; children];
                for &v in row {
                    assert!((v as usize) < children);
                    seen[v as usize] = true;
                }
                assert!(seen.iter().all(|&s| s), "row {i} is a permutation");
            }
        }
    }

    /// A concrete oracle for a small map (5 children, seed 0xf46733b7f4d47dfd):
    /// the generated permutation's fletcher-4 first word must equal the stored
    /// checksum 0x2a1648d74.
    #[test]
    fn map_5_checksum_matches_oracle() {
        let m = lookup_map(5).unwrap();
        assert_eq!(m.dm_seed, 0xf46733b7f4d47dfd);
        assert_eq!(m.dm_checksum, 0x2a1648d74);
        let perms = generate_perms(m).unwrap();
        assert_eq!(fletcher4_word0(&perms), Some(0x2a1648d74));
    }

    fn cfg() -> DraidConfig {
        // The MVP default: 4 data + 1 parity = 5 children, 0 spares, 1 group.
        build_config(4, 1, 0, 1, 5).expect("5-child draid1 config builds")
    }

    #[test]
    fn config_derived_constants() {
        let c = cfg();
        assert_eq!(c.groupwidth, 5);
        assert_eq!(c.ndisks, 5);
        assert_eq!(c.groupsz, 5 * VDEV_DRAID_ROWHEIGHT);
        assert_eq!(c.ngroups, 1);
        assert_eq!(c.devslicesz, c.groupsz / 5);
        assert_eq!(c.devslicesz, VDEV_DRAID_ROWHEIGHT);
    }

    #[test]
    fn geometry_round_trips() {
        let c = cfg();
        let ashift = 12u64;
        // One full group of data = ndata * rowheight = 4 * 65536 = 262144.
        // C psize_to_asize: rows = (262144-1)/(4<<12)+1 = 16; asize = 16*5<<12 = 327680.
        let psize = 4 * VDEV_DRAID_ROWHEIGHT;
        let asize = c.psize_to_asize(psize, ashift);
        assert_eq!(asize, 5 * VDEV_DRAID_ROWHEIGHT, "full group asize");
        assert_eq!(c.asize_to_psize(asize), psize, "round trip");
    }

    #[test]
    fn map_alloc_full_group_layout() {
        let c = cfg();
        let psize = 4 * VDEV_DRAID_ROWHEIGHT; // 262144 bytes of data
        let rows = c.map_alloc(0, psize, 12).unwrap();
        assert_eq!(rows.len(), 1, "one row for a full group");
        let row = &rows[0];
        assert_eq!(row.ncols, 5);
        assert_eq!(row.nparity, 1);
        // 5 full columns, each rowheight tall (q = 16, r = 0, bc = 0).
        assert_eq!(row.cols.len(), 5);
        for col in &row.cols {
            assert_eq!(col.size, VDEV_DRAID_ROWHEIGHT);
        }
        // Windows map to distinct legs (a permutation of 0..4).
        let mut legs: Vec<u64> = row.cols.iter().map(|c| c.devidx).collect();
        legs.sort_unstable();
        assert_eq!(legs, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn map_alloc_small_write() {
        let c = cfg();
        // A 4096-byte data write: 1 sector / 4 data columns → q = 0, r = 1,
        // bc = r + nparity = 2: windows 0..2 are big (4096 B), 2..5 empty.
        // Data windows (nparity..ncols = 1..5) sum = 4096 (only window 1).
        let rows = c.map_alloc(0, 4096, 12).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        let data_total: u64 = row.cols.iter().skip(row.nparity as usize).map(|col| col.size).sum();
        assert_eq!(data_total, 4096, "data windows hold the write");
        assert_eq!(row.cols[0].size, 4096, "parity window is big");
        assert_eq!(row.cols[1].size, 4096, "first data window is big");
        assert_eq!(row.cols[2].size, 0, "skipped data window is empty");
    }

    #[test]
    fn map_alloc_8k_write() {
        let c = cfg();
        // 8192-byte write: 2 sectors / 4 data columns → q = 0, r = 2,
        // bc = r + nparity = 3: windows 0..3 are 4096 B (q+1 sectors = 1
        // sector * 4KiB = 4096), windows 3..5 are 0. Data windows sum = 4096
        // (only window 1).
        let rows = c.map_alloc(0, 8192, 12).unwrap();
        let row = &rows[0];
        assert_eq!(row.cols[0].size, 4096);
        assert_eq!(row.cols[1].size, 4096);
        assert_eq!(row.cols[2].size, 4096);
        assert_eq!(row.cols[3].size, 0);
        assert_eq!(row.cols[4].size, 0);
    }

    #[test]
    fn bad_configs_rejected() {
        assert!(build_config(4, 0, 0, 1, 5).is_none(), "nparity 0");
        assert!(build_config(4, 4, 0, 1, 8).is_none(), "nparity > 3");
        assert!(build_config(1, 1, 0, 1, 5).is_none(), "children < ndata+nparity");
        assert!(build_config(4, 1, 0, 0, 5).is_none(), "ngroups 0");
        assert!(
            build_config(4, 1, 1, 1, 5).is_none(),
            "nspares > children-(ndata+nparity)"
        );
        assert!(
            build_config(4, 1, 3, 1, 5).is_none(),
            "nspares > children-(ndata+nparity)"
        );
    }

    /// The two-row-split underflow regression. Before the fix, an unaligned
    /// sub-block near a group boundary underflowed on `io_psize - row1_size`
    /// (the group remainder's psize, 1636 B, exceeded the 512 B block → a
    /// `no_std` kernel oops). The C allocator never issues such an offset
    /// (`vdev_draid_get_astart` aligns to `groupwidth << ashift`), but the
    /// `no_std` kernel path must still not panic on a raw I/O. The fix
    /// bounds `row1_size` to `io_psize` (C's `min(…)`), so the split never
    /// underflows and the sub-block degrades to a single row (it fits in
    /// the group — the read uses the same mapping, so it round-trips).
    #[test]
    fn map_alloc_does_not_underflow_on_unaligned_group_edge() {
        let c = cfg(); // 4 data + 1 parity = 5 children
        // The exact (offset, psize) that overflowed before the fix. A direct
        // call — a panic here is a test failure (the `no_std` bar), not a
        // swallowed `None`.
        let res = c.map_alloc(325632, 512, 9);
        assert!(
            res.is_some(),
            "the unaligned sub-block must map (degrade to one row), not panic"
        );
        // A dense sweep across both group boundaries (aligned AND unaligned
        // offsets): no (offset, psize) combo may panic. (C only issues the
        // aligned ones; the unaligned ones are the `no_std` robustness bar.)
        for off in 0..(c.groupsz * 2) {
            for psize in [512u64, 1024, 2048, 4096, 65536] {
                let _ = c.map_alloc(off, psize, 9);
            }
        }
    }

}
