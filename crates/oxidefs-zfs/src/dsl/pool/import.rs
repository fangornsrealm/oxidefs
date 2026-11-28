// SPDX-License-Identifier: MIT OR Apache-2.0
//! Opening OX-created pools (the new-layout walk).

use super::*;
use alloc::boxed::Box;

/// The valid C `metaslab_shift` range: `zfs_vdev_min_ms_shift` ..
/// `zfs_vdev_max_ms_shift` (16 .. 34 — see [`metaslab_shift_for`]).
pub(super) const MS_SHIFT_MIN: u64 = 16;

pub(super) const MS_SHIFT_MAX: u64 = 34;

/// The space-map unit shift (`vdev_ashift`) for a C pool. C writes `smp_alloc`
/// in **bytes** but the on-disk entries in units of `2^ashift` — exactly one
/// shift in `[9, 16]` satisfies `smp_alloc == alloc_units << ashift` for every
/// map with allocated space, so the on-disk data pins it. The label hint breaks
/// an all-free pool's ambiguity; C's default (`SPA_MINBLOCKSHIFT`) is the
/// fallback (the file/disk auto-ashift both default to it).
pub(super) fn resolve_ashift(hint: Option<u64>, maps: &[&(SpaceMapPhys, Vec<u8>)]) -> u64 {
    const DEFAULT: u64 = ASHIFT_MIN;
    let hinted = hint.filter(|h| (*h).ge(&ASHIFT_MIN) && (*h).le(&ASHIFT_MAX));
    let mut matching: Vec<u64> = Vec::new();
    'candidate: for shift in ASHIFT_MIN..=ASHIFT_MAX {
        for (phys, body) in maps {
            if phys.smp_alloc == 0 {
                continue; // all-free: carries no unit-size information
            }
            let len = core::cmp::min(phys.smp_length as usize, body.len());
            if len % 8 != 0 {
                continue; // undecodable: skip this map's evidence
            }
            let alloc_units: u64 = decode_entries(&body[..len])
                .into_iter()
                .filter_map(|de| match de {
                    DecodedEntry::Data(e) if e.typ == MapType::Alloc => Some(e.run),
                    _ => None,
                })
                .sum();
            if alloc_units.checked_mul(1u64 << shift) != Some(phys.smp_alloc) {
                continue 'candidate;
            }
        }
        matching.push(shift);
    }
    match matching.len() {
        1 => matching[0],
        0 => hinted.unwrap_or(DEFAULT),
        _ => hinted
            .filter(|h| matching.contains(h))
            .unwrap_or(matching[0]),
    }
}

/// Reconstruct a pool from the OLD name-ZAP layout (the K2 MVP): full name →
/// dsobj, each dataset from its block 0 (the combined header).
///
/// Kept as its own stack frame (the C `dsl_pool_open` helpers are separate
/// functions): inlined into `open_impl` its ~5 K of inlined Zap / Objset /
/// dataset temporaries pushed that frame past the 16 KiB kernel task stack
/// (M3 blocker).
#[inline(never)]
pub(super) fn open_old_layout(
    mut sb: Box<DmuSuperblock>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    name: &str,
) -> OxideResult<(BTreeMap<u64, Box<DslDataset>>, u64)> {
    let io = ZapIo::new(txg, arc, exec);
    // The name map (C `dp_names`): full name → dsobj.
    let mut zap = Zap::open(*sb, MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)?;
    let mut cursor = zap.cursor_init(&io)?;
    let mut entries: Vec<(String, u64)> = Vec::new();
    while let Some(attr) = cursor.next() {
        if attr.name == b"free_bpobj" {
            continue;
        }
        let dsname = core::str::from_utf8(&attr.name).map_err(|_| Error::Corrupt)?;
        entries.push((dsname.to_string(), attr.value));
    }
    sb = zap.close();
    entries.sort_unstable(); // the cursor yields HCD order; normalize by name

    // Every dataset, from its block 0 (C `dsl_dataset_hold_obj`'s restore).
    let mut datasets = BTreeMap::new();
    let mut mos = Objset::open(*sb, arc, MOS_OBJSET_ID, txg, exec)?;
    for (dsname, dsobj) in entries {
        let block = mos.read(dsobj, 0, txg, arc, exec)?;
        datasets.insert(dsobj, DslDataset::from_block(dsobj, dsname, &block)?);
    }
    let _ = mos.close();

    let root_dsobj = datasets
        .values()
        .find(|d| d.name == name)
        .map(|d| d.dsobj)
        .ok_or(Error::PoolNotFound)?;
    Ok((datasets, root_dsobj))
}

/// Fold one C props-ZAP entry into [`DslProps`] (the C
/// `dsl_prop_get_ds_impl` ZAP layout): the local `<name>` record, the
/// received `<name>$recvd` record, the explicit-inherit marker
/// `<name>$inherit` (C stores a throwaway 0 value — `zap_update(…, 8, 1,
/// &dummy)`), the `$hasrecvd` sentinel, and the user properties (a C pool
/// may carry entries for properties the MVP registry does not know — C
/// gates on its own 81-property table, not this one).
pub(super) fn c_props_zap_entry(props: &mut DslProps, name: &str, value: &[u8]) -> OxideResult<()> {
    if name == HAS_RECVD {
        props.set_hasrecvd();
        return Ok(());
    }
    if name.strip_suffix(INHERIT_SUFFIX).is_some() {
        props.insert_record(name, DslPropValue::Int(0), DslPropSource::Inherited);
        return Ok(());
    }
    if name.strip_suffix(IUV_SUFFIX).is_some() {
        // C `dsl_prop_set_iuv`'s fallback slot (old-ZFS compatibility): the
        // base entry carries the readable value (for C's two specials,
        // the default — the MVP's `Str` model has no index table to decode
        // the parked value, a documented divergence). Skip the phantom
        // record so it does not pollute the map.
        return Ok(());
    }
    let (base, source) = match name.strip_suffix(RECVD_SUFFIX) {
        Some(base) => (base, DslPropSource::Received),
        None => (name, DslPropSource::Local),
    };
    let value = c_props_zap_value(base, value)?;
    props.insert_record(name, value, source);
    Ok(())
}

/// Decode a C **index-kind** dataset prop's props-ZAP record (Klara 2.4.4's
/// `zfs_prop_init` registers these via `zprop_register_index`,
/// `module/zcommon/zfs_prop.c:412-573`) to the name C's
/// `zprop_index_to_string` produces (the first table entry with a matching
/// value wins, `zprop_common.c:351-358`). Their records are the u64 **index**
/// into the prop's `zprop_index_t` table, not a C string (observed on a live
/// pool: `zfs create -o compression=off` stores index 2 =
/// `ZIO_COMPRESS_OFF`; C's `zfs get` maps 2 back to `off`).
///
/// `None` when the prop is not index-kind in C or the index is outside its
/// table — the caller keeps the raw-bytes fallback, which the P3.1 gate
/// refuses as unmodeled (never decode to a modeled name a C pool never
/// meant).
///
/// The values are transcribed from Klara 2.4.4 (the C parity target):
/// the tables `zfs_prop.c:84-410`; `zio.h:95-123` (`ZIO_CHECKSUM_*`,
/// `ZIO_CHECKSUM_VERIFY` = 1 << 8) and `zio.h:170` (`ZIO_COMPLEVEL_ZSTD(
/// level)` = `ZIO_COMPRESS_ZSTD | (level << SPA_COMPRESSBITS)`,
/// `SPA_COMPRESSBITS` 7, `spa.h:102`); `zio_compress.h:42-121` (the
/// `zio_compress` and `zio_zstd_levels` enums); `fs/zfs.h:484-580`
/// (`ZFS_CANMOUNT_*` / `ZFS_LOGBIAS_*` / `ZFS_CACHE_*` / `ZFS_SYNC_*` /
/// `ZFS_XATTR_*` / `ZFS_DNSIZE_*` / `ZFS_REDUNDANT_METADATA_*` /
/// `ZFS_VOLMODE_*` / `ZFS_DIRECT_*` / `ZFS_KEYFORMAT_*` /
/// `ZFS_PREFETCH_*`) and `fs/zfs.h:1966-1975` (`ZIO_CRYPT_*`);
/// `zfs_ioctl.h:60-74` (`ZFS_SNAPDIR_*` / `ZFS_SNAPDEV_*` / `ZFS_ACLTYPE_*`)
/// and `zfs_ioctl.h:494-496` (`ZFS_CASE_*`); `zfs_acl.h:198-203`
/// (`ZFS_ACL_*`); `u8_textprep.h:56-70` (`U8_TEXTPREP_*`) and
/// `fs/zfs.h:692` (`ZPL_VERSION` = 5).
pub(super) fn c_index_prop_name(prop: &str, index: u64) -> Option<&'static str> {
    /// `ZIO_COMPLEVEL_ZSTD(level)` = `16 | (level << 7)` (`zio.h:170`).
    const fn zstd_level(level: u64) -> u64 {
        16 | (level << 7)
    }
    // C's `boolean_table` { off: 0, on: 1 } (`zfs_prop.c:318`).
    const BOOL: &[(u64, &str)] = &[(0, "off"), (1, "on")];
    // C's `checksum_table` (`zfs_prop.c:84`) over `ZIO_CHECKSUM_*`.
    const CHECKSUM: &[(u64, &str)] = &[
        (1, "on"),
        (2, "off"),
        (6, "fletcher2"),
        (7, "fletcher4"),
        (8, "sha256"),
        (10, "noparity"),
        (11, "sha512"),
        (12, "skein"),
        (13, "edonr"),
        (14, "blake3"),
    ];
    // C's `dedup_table` (`zfs_prop.c:98`): `ZIO_CHECKSUM_*` values, the
    // `*,verify` names or-ed with `ZIO_CHECKSUM_VERIFY` (256).
    const DEDUP: &[(u64, &str)] = &[
        (1, "on"),
        (2, "off"),
        (257, "verify"),
        (8, "sha256"),
        (264, "sha256,verify"),
        (11, "sha512"),
        (267, "sha512,verify"),
        (12, "skein"),
        (268, "skein,verify"),
        (269, "edonr,verify"),
        (14, "blake3"),
        (270, "blake3,verify"),
    ];
    // C's `compress_table` (`zfs_prop.c:119`) over `zio_compress`
    // (`zio_compress.h:42`); the `zstd*` rows are `ZIO_COMPLEVEL_ZSTD`
    // (the zstd-level `zio_zstd_levels` enum: 1-19, 103-123).
    const COMPRESS: &[(u64, &str)] = &[
        (1, "on"),
        (2, "off"),
        (3, "lzjb"),
        (5, "gzip-1"),
        (6, "gzip-2"),
        (7, "gzip-3"),
        (8, "gzip-4"),
        (9, "gzip-5"),
        (10, "gzip"),
        (11, "gzip-7"),
        (12, "gzip-8"),
        (13, "gzip-9"),
        (14, "zle"),
        (15, "lz4"),
        (16, "zstd"),
        (zstd_level(1), "zstd-1"),
        (zstd_level(2), "zstd-2"),
        (zstd_level(3), "zstd-3"),
        (zstd_level(4), "zstd-4"),
        (zstd_level(5), "zstd-5"),
        (zstd_level(6), "zstd-6"),
        (zstd_level(7), "zstd-7"),
        (zstd_level(8), "zstd-8"),
        (zstd_level(9), "zstd-9"),
        (zstd_level(10), "zstd-10"),
        (zstd_level(11), "zstd-11"),
        (zstd_level(12), "zstd-12"),
        (zstd_level(13), "zstd-13"),
        (zstd_level(14), "zstd-14"),
        (zstd_level(15), "zstd-15"),
        (zstd_level(16), "zstd-16"),
        (zstd_level(17), "zstd-17"),
        (zstd_level(18), "zstd-18"),
        (zstd_level(19), "zstd-19"),
        // `zstd-fast` is `ZIO_COMPLEVEL_ZSTD(ZIO_ZSTD_LEVEL_FAST_1)` (the
        // `FAST_DEFAULT`) and `zstd-fast-1` carries the same value — the
        // first table entry wins. `FAST_2`…`FAST_1000` are 104…123.
        (zstd_level(103), "zstd-fast"),
        (zstd_level(104), "zstd-fast-2"),
        (zstd_level(105), "zstd-fast-3"),
        (zstd_level(106), "zstd-fast-4"),
        (zstd_level(107), "zstd-fast-5"),
        (zstd_level(108), "zstd-fast-6"),
        (zstd_level(109), "zstd-fast-7"),
        (zstd_level(110), "zstd-fast-8"),
        (zstd_level(111), "zstd-fast-9"),
        (zstd_level(112), "zstd-fast-10"),
        (zstd_level(113), "zstd-fast-20"),
        (zstd_level(114), "zstd-fast-30"),
        (zstd_level(115), "zstd-fast-40"),
        (zstd_level(116), "zstd-fast-50"),
        (zstd_level(117), "zstd-fast-60"),
        (zstd_level(118), "zstd-fast-70"),
        (zstd_level(119), "zstd-fast-80"),
        (zstd_level(120), "zstd-fast-90"),
        (zstd_level(121), "zstd-fast-100"),
        (zstd_level(122), "zstd-fast-500"),
        (zstd_level(123), "zstd-fast-1000"),
    ];
    // C's `crypto_table` (`zfs_prop.c:219`) over `ZIO_CRYPT_*`.
    const CRYPTO: &[(u64, &str)] = &[
        (1, "on"),
        (2, "off"),
        (3, "aes-128-ccm"),
        (4, "aes-192-ccm"),
        (5, "aes-256-ccm"),
        (6, "aes-128-gcm"),
        (7, "aes-192-gcm"),
        (8, "aes-256-gcm"),
    ];
    // C's `sync_table` (`zfs_prop.c:358`) over `ZFS_SYNC_*`.
    const SYNC: &[(u64, &str)] = &[(0, "standard"), (1, "always"), (2, "disabled")];
    // C's `snapdir_table` / `snapdev_table` (`zfs_prop.c:239-250`).
    const SNAPDIR: &[(u64, &str)] = &[(0, "hidden"), (1, "visible"), (2, "disabled")];
    const SNAPDEV: &[(u64, &str)] = &[(0, "hidden"), (1, "visible")];
    // C's `acl_mode_table` / `acl_inherit_table` (`zfs_prop.c:252-278`)
    // over `ZFS_ACL_*` (`zfs_acl.h:198-203`); `secure` is a deprecated
    // alias of `restricted` (the first entry wins).
    const ACLMODE: &[(u64, &str)] = &[
        (0, "discard"),
        (2, "groupmask"),
        (3, "passthrough"),
        (4, "restricted"),
    ];
    const ACLINHERIT: &[(u64, &str)] = &[
        (0, "discard"),
        (1, "noallow"),
        (4, "restricted"),
        (3, "passthrough"),
        (5, "passthrough-x"),
    ];
    // C's `acltype_table` (`zfs_prop.c:260-268`); `disabled` / `noacl` /
    // `posixacl` are deprecated aliases (first entry wins).
    const ACLTYPE: &[(u64, &str)] = &[(0, "off"), (1, "posix"), (2, "nfsv4")];
    // C's `case_table` (`zfs_prop.c:280-285`) over `ZFS_CASE_*`.
    const CASE: &[(u64, &str)] = &[(0, "sensitive"), (1, "insensitive"), (2, "mixed")];
    // C's `canmount_table` (`zfs_prop.c:337-342`) over `ZFS_CANMOUNT_*`.
    const CANMOUNT: &[(u64, &str)] = &[(0, "off"), (1, "on"), (2, "noauto")];
    // C's `xattr_table` (`zfs_prop.c:365-371`); `on` is a deprecated
    // alias of `sa` (first entry wins).
    const XATTR: &[(u64, &str)] = &[(0, "off"), (2, "sa"), (1, "dir")];
    // C's `cache_table` (`zfs_prop.c:344-349`) over `ZFS_CACHE_*`.
    const CACHE: &[(u64, &str)] = &[(0, "none"), (1, "metadata"), (2, "all")];
    // C's `logbias_table` (`zfs_prop.c:331-335`) over `ZFS_LOGBIAS_*`.
    const LOGBIAS: &[(u64, &str)] = &[(0, "latency"), (1, "throughput")];
    // C's `dnsize_table` (`zfs_prop.c:373-382`) over `ZFS_DNSIZE_*`.
    const DNSIZE: &[(u64, &str)] = &[
        (0, "legacy"),
        (1, "auto"),
        (1024, "1k"),
        (2048, "2k"),
        (4096, "4k"),
        (8192, "8k"),
        (16384, "16k"),
    ];
    // C's `redundant_metadata_table` (`zfs_prop.c:384-390`).
    const REDUNDANT: &[(u64, &str)] = &[(0, "all"), (1, "most"), (2, "some"), (3, "none")];
    // C's `volmode_table` (`zfs_prop.c:392-400`); `geom` is a deprecated
    // alias of `full` (first entry wins).
    const VOLMODE: &[(u64, &str)] = &[(0, "default"), (1, "full"), (2, "dev"), (3, "none")];
    // C's `prefetch_table` (`zfs_prop.c:351`) over `ZFS_PREFETCH_*`
    // (`fs/zfs.h:578`).
    const PREFETCH: &[(u64, &str)] = &[(0, "none"), (1, "metadata"), (2, "all")];
    // C's `direct_table` (`zfs_prop.c:401`) over `ZFS_DIRECT_*`
    // (`fs/zfs.h:551`).
    const DIRECT: &[(u64, &str)] = &[(0, "disabled"), (1, "standard"), (2, "always")];
    // C's `keyformat_table` (`zfs_prop.c:227`) over `ZFS_KEYFORMAT_*`
    // (`fs/zfs.h:563`).
    const KEYFORMAT: &[(u64, &str)] = &[(0, "none"), (1, "raw"), (2, "hex"), (3, "passphrase")];
    // C's `normalize_table` (`zfs_prop.c:299`) over `U8_TEXTPREP_*`
    // (`u8_textprep.h:56-70`): NFD 0x10, NFKD 0x20, NFC 0x50, NFKC 0x60.
    const NORMALIZE: &[(u64, &str)] = &[
        (0, "none"),
        (16, "formD"),
        (96, "formKC"),
        (80, "formC"),
        (32, "formKD"),
    ];
    // C's `version_table` (`zfs_prop.c:308`): `1`…`5`, `current` =
    // `ZPL_VERSION` = 5 (`fs/zfs.h:692`; first entry wins over `5`).
    const VERSION: &[(u64, &str)] = &[(1, "1"), (2, "2"), (3, "3"), (4, "4"), (5, "5")];

    match prop {
        "atime" | "devices" | "exec" | "nbmand" | "overlay" | "readonly" | "relatime"
        | "setuid" | "vscan" | "zoned" => c_index_lookup(BOOL, index),
        "checksum" => c_index_lookup(CHECKSUM, index),
        "dedup" => c_index_lookup(DEDUP, index),
        "compression" => c_index_lookup(COMPRESS, index),
        "encryption" => c_index_lookup(CRYPTO, index),
        "sync" => c_index_lookup(SYNC, index),
        "snapdir" => c_index_lookup(SNAPDIR, index),
        "snapdev" => c_index_lookup(SNAPDEV, index),
        "aclmode" => c_index_lookup(ACLMODE, index),
        "aclinherit" => c_index_lookup(ACLINHERIT, index),
        "acltype" => c_index_lookup(ACLTYPE, index),
        "casesensitivity" => c_index_lookup(CASE, index),
        "canmount" => c_index_lookup(CANMOUNT, index),
        "xattr" => c_index_lookup(XATTR, index),
        "primarycache" | "secondarycache" => c_index_lookup(CACHE, index),
        "logbias" => c_index_lookup(LOGBIAS, index),
        "dnodesize" => c_index_lookup(DNSIZE, index),
        "redundant_metadata" => c_index_lookup(REDUNDANT, index),
        "volmode" => c_index_lookup(VOLMODE, index),
        "prefetch" => c_index_lookup(PREFETCH, index),
        "direct" => c_index_lookup(DIRECT, index),
        "keyformat" => c_index_lookup(KEYFORMAT, index),
        "normalization" => c_index_lookup(NORMALIZE, index),
        "version" => c_index_lookup(VERSION, index),
        "utf8only" => c_index_lookup(BOOL, index),
        // Not index-kind in C (`mountpoint`, `sharenfs`, `origin`,
        // `keylocation`, `keydata`, …) or outside OX's registry — the
        // caller keeps its raw-bytes / `Int` fallback.
        _ => None,
    }
}

/// The first `table` entry with a matching value — C's
/// `zprop_index_to_string` returns the first table entry it matches
/// (`zprop_common.c:351-358`), so a deprecated alias (e.g. `xattr`'s `on` =
/// `sa` = 2) resolves to the earlier canonical name.
fn c_index_lookup<'a>(table: &'a [(u64, &'a str)], index: u64) -> Option<&'a str> {
    table.iter().find(|(v, _)| *v == index).map(|(_, n)| *n)
}

/// A C props-ZAP value for property `base`: C's index-kind dataset props
/// carry the u64 index of their `zprop_index_t` table — decoded to the
/// table name ([`c_index_prop_name`]); a registry integer property keeps
/// its 8-byte little-endian value, and so does an unknown 8-byte value
/// (C's index-kind props outside OX's registry are stored as 8-byte
/// integers); everything else is the raw byte string, with C's
/// NUL terminator (C's string `zap_update` is `intsz=1, numints=strlen+1`)\
/// stripped — it is not part of the value (C reads it as a C string).
pub(super) fn c_props_zap_value(base: &str, value: &[u8]) -> OxideResult<DslPropValue> {
    if value.len() == 8 {
        let b: [u8; 8] = value.try_into().map_err(|_| Error::Corrupt)?;
        if let Some(name) = c_index_prop_name(base, u64::from_le_bytes(b)) {
            return Ok(DslPropValue::Str(name.to_string()));
        }
    }
    let is_int = match prop_desc(base) {
        Some(d) if d.kind == DslPropKind::Int => true,
        None => value.len() == 8,
        _ => false,
    };
    if is_int {
        let b: [u8; 8] = value.try_into().map_err(|_| Error::Corrupt)?;
        return Ok(DslPropValue::Int(u64::from_le_bytes(b)));
    }
    let s = String::from_utf8(value.to_vec()).map_err(|_| Error::Corrupt)?;
    // C's NUL terminator is not part of the value (C reads it as a C string);
    // our own writes carry it too (the same `intsz=1, numints=strlen+1` shape).
    let trimmed = s.strip_suffix('\0').unwrap_or(s.as_str());
    Ok(DslPropValue::Str(trimmed.to_string()))
}

/// Load a dataset's C props ZAP into [`DslProps`] (the C
/// `dsl_dataset_hold_obj` property restore: the head's
/// `dd->dd_props_zapobj`, a snapshot's `ds->ds_props_obj`). A `0` object
/// id is an empty map (C: no props ZAP → every property at its default).
pub(super) fn load_dataset_props_zap(
    sb: Box<DmuSuperblock>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    zapobj: u64,
) -> OxideResult<(Box<DmuSuperblock>, DslProps)> {
    let mut props = DslProps::new();
    if zapobj == 0 {
        return Ok((sb, props));
    }
    let io = ZapIo::new(txg, arc, exec);
    let mut zap = Zap::open(*sb, MOS_OBJSET_ID, zapobj, &io)?;
    let mut cursor = zap.cursor_init(&io)?;
    while let Some(attr) = cursor.next() {
        let name = core::str::from_utf8(&attr.name).map_err(|_| Error::Corrupt)?;
        c_props_zap_entry(&mut props, name, &attr.value_bytes)?;
    }
    let sb = zap.close();
    Ok((sb, props))
}

/// Load a dataset's userref-link ZAP into `tag → hold time (seconds)` (the
/// C `dsl_dataset_user_get_holds` import: `ds_userrefs_obj` is `tag →`
/// userref dnode id; the **time** lives in the entry dnode's 128-byte
/// `dsl_userref_phys_t` bonus — C `dsl_userhold.c` reads it back that way).
/// A `0` object id is an empty map (C: no userrefs ZAP → no holds).
pub(super) fn load_dataset_userholds(
    mut sb: Box<DmuSuperblock>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    zapobj: u64,
) -> OxideResult<(Box<DmuSuperblock>, BTreeMap<String, u64>)> {
    let mut holds = BTreeMap::new();
    if zapobj == 0 {
        return Ok((sb, holds));
    }
    let io = ZapIo::new(txg, arc, exec);
    let entries = {
        let mut zap = Zap::open(*sb.clone(), MOS_OBJSET_ID, zapobj, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    for (tag, userref) in entries {
        let tag = core::str::from_utf8(&tag).map_err(|_| Error::Corrupt)?;
        let time = {
            let mut mos = Objset::open(*sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
            let bonus = mos.bonus(userref, arc, txg, exec)?;
            sb = mos.close();
            if bonus.len() < 8 {
                return Err(Error::Corrupt);
            }
            let b: [u8; 8] = bonus[..8].try_into().map_err(|_| Error::Corrupt)?;
            u64::from_le_bytes(b)
        };
        holds.insert(tag.to_string(), time);
    }
    Ok((sb, holds))
}

/// Reconstruct a pool from the NEW C-importable dir-tree layout (K2a Step 2):
/// the root dataset (from the root dir's head), the `$ORIGIN` head + origin
/// snap (from the root's `prev_snap` chain), and every user dataset (walked
/// from the root dir's child map, names `{pool}/{...}`).
///
/// Kept as its own stack frame (see [`open_old_layout`]): inlined into
/// `open_impl` its inlined Zap / Objset / dataset-record temporaries pushed
/// that frame past the 16 KiB kernel task stack (M3 blocker).
#[inline(never)]
pub(super) fn open_new_layout(
    sb: Box<DmuSuperblock>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    name: &str,
) -> OxideResult<(BTreeMap<u64, Box<DslDataset>>, u64)> {
    let io = ZapIo::new(txg, arc, exec);

    let mut datasets = BTreeMap::new();

    // The pool dir + root dataset and the `$ORIGIN` head + origin snap
    // (each in its own frame — M3 stack budget: the 480-byte `DslDataset`s
    // and the bonus records must not sit in this function's frame on the
    // kernel's 16 KiB task stack).
    let (mut sb, root_ds, root_childmap) =
        open_new_root_dataset(sb, name, &mut datasets, arc, exec, txg).map_err(|e| {
            crate::p07ab!("P07AB_OINL root dataset open failed: {e:?}");
            e
        })?;
    sb = open_new_origin_datasets(sb, root_childmap, &mut datasets, arc, exec, txg).map_err(
        |e| {
            crate::p07ab!("P07AB_OINL $ORIGIN datasets open failed: {e:?}");
            e
        },
    )?;

    // The root head's user snapshots (C `zfs list -t all` lists them right
    // after the head): a snapshot has no dir-tree entry (it is not in
    // `dd_child_dir_zapobj`), only the head's `ds_snapnames_zapobj` names it.
    sb = materialize_snaps(sb, root_ds, &name, &mut datasets, arc, exec, txg)?;

    // Walk the root dir's child map for the user datasets (the `$MOS` /
    // `$ORIGIN` / `$FREE` specials are skipped — the head/snap are above).
    let children = {
        let mut zap = Zap::open(*sb.clone(), MOS_OBJSET_ID, root_childmap, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    for (seg, child_dir) in children {
        if seg == b"$MOS" || seg == b"$ORIGIN" || seg == b"$FREE" {
            continue;
        }
        let seg = core::str::from_utf8(&seg).map_err(|_| Error::Corrupt)?;
        sb = walk_new_dir(
            sb,
            child_dir,
            &format!("{name}/{seg}"),
            &mut datasets,
            arc,
            exec,
            txg,
        )
        .map_err(|e| {
            crate::p07ab!("P07AB_OINL walk_new_dir({seg:?}, dir={child_dir}) failed: {e:?}");
            e
        })?;
    }

    // Restore each dataset's resumable-receive state (a paused `receive -s`
    // — the NEW layout's counterpart of the OLD layout's block-0 extras):
    // the pool dir's `resume_token_<dsobj>` key (C-invisible), written by
    // `write_dataset` and diffed by `DslPool::sync`. Absent → no state.
    // Restored before the pool-open sweep, so a kept partial's resume state
    // exempts it from `destroy_inconsistent` (C
    // `dsl_dataset_has_resume_receive_state`).
    {
        let mut dir = Zap::open(*sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL pool dir open (resume restore) failed: {e:?}");
            e
        })?;
        for (dsobj, ds) in datasets.iter_mut() {
            let key = format!("resume_token_{dsobj}");
            match dir.lookup_bytes(key.as_bytes(), &io) {
                Ok(bytes) => {
                    let enc = String::from_utf8(bytes).map_err(|_| Error::Corrupt)?;
                    ds.resume_state = Some(ResumeToken::decode(&enc).map_err(|_| Error::Corrupt)?);
                }
                Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        let _sb = dir.close(); // read-only pass; the open's `sb` is the caller's
    }

    // Restore each dataset's user holds (C `dsl_dataset_hold_obj` loading
    // the `ds_userrefs_obj` ZAP — `tag → userref dnode id`, the hold time
    // read from the entry dnode's bonus). `0` object id → no holds.
    for ds in datasets.values_mut() {
        let zapobj = ds.ds.ds_userrefs_obj;
        if zapobj == 0 {
            continue;
        }
        let dsobj = ds.dsobj;
        let (loaded_sb, holds) =
            load_dataset_userholds(sb, arc, exec, txg, zapobj).map_err(|e| {
                crate::p07ab!("P07AB_OINL load userholds (dsobj={dsobj}) failed: {e:?}");
                e
            })?;
        sb = loaded_sb;
        ds.userholds = holds;
    }

    Ok((datasets, root_ds))
}

/// Open the pool dir's root dataset (the NEW layout): the pool dir's
/// `root_dataset` key → the root dir → the root head's ds record + props,
/// inserted into `datasets` under its own dsobj.
///
/// Returns `(sb, root_ds, root_childmap)` — the superblock, the root's
/// dsobj, and the root dir's `dd_child_dir_zapobj` (the child map the
/// caller walks for the user datasets).
///
/// Own stack frame (M3 blocker): the 480-byte `DslDataset` and the two
/// bonus records must not sit in `open_new_layout`'s frame on the kernel's
/// 16 KiB task stack.
#[inline(never)]
fn open_new_root_dataset(
    mut sb: Box<DmuSuperblock>,
    name: &str,
    datasets: &mut BTreeMap<u64, Box<DslDataset>>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
) -> OxideResult<(Box<DmuSuperblock>, u64, u64)> {
    let io = ZapIo::new(txg, arc, exec);

    // The pool dir (MOS object 1): `root_dataset` → the root dir.
    let root_dir = {
        let mut zap = Zap::open(*sb.clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)?;
        let rd = zap.lookup(b"root_dataset", &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL root_dataset lookup failed: {e:?}");
            e
        })?;
        sb = zap.close();
        rd
    };

    // The root dataset (one open→read→close pass over the MOS — the C
    // `dsl_dataset_hold_obj` restore, here over the dnode bonuses).
    let (root_ds, root_dir_phys, root_ds_phys, root_childmap) = {
        let mut mos = Objset::open(*sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        let root_dir_phys = read_dir_bonus(&mut mos, root_dir, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_OINL read_dir_bonus(root_dir={root_dir}) failed: {e:?}");
            e
        })?;
        let root_ds = root_dir_phys.dd_head_dataset_obj;
        let root_childmap = root_dir_phys.dd_child_dir_zapobj;
        let root_ds_phys = read_ds_bonus(&mut mos, root_ds, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_OINL read_ds_bonus(root_ds={root_ds}) failed: {e:?}");
            e
        })?;
        sb = mos.close();
        (root_ds, root_dir_phys, root_ds_phys, root_childmap)
    };

    // The root dataset (name = the pool name). Its props come from the
    // dir's props ZAP (C `dsl_prop_get_ds` for a head dataset — the
    // pool's zpool properties live in the same ZAP, C
    // `dsl_pool_get_prop` → `dp_root_dir`'s props).
    let props_zapobj = root_dir_phys.dd_props_zapobj;
    let mut root = DslDataset::new(root_ds, name.to_string(), 0, txg, root_ds_phys.ds_guid);
    root.ds = root_ds_phys;
    root.dd = root_dir_phys;
    let (loaded_sb, props) =
        load_dataset_props_zap(sb, arc, exec, txg, props_zapobj).map_err(|e| {
            crate::p07ab!("P07AB_OINL load props (root) failed: {e:?}");
            e
        })?;
    root.props = props;
    datasets.insert(root_ds, root);

    Ok((loaded_sb, root_ds, root_childmap))
}

/// Open the `$ORIGIN` dir's head + origin snap (the NEW layout) and insert
/// both into `datasets`.
///
/// C (dsl_pool.c:288): the pool's `$ORIGIN` dir is a child of the pool dir
/// (keyed `$ORIGIN` in the root's `dd_child_dir_zapobj`); the `$ORIGIN`
/// head is that dir's `dd_head_dataset_obj`, and the head's
/// `ds_prev_snap_obj` is the origin snap (C `dp_origin_snap`). Deriving
/// these from the root's *own* snapshot chain (the old way) is wrong: the
/// root's first snapshot is a real user snapshot, and where a pool's origin
/// dsobj equals its root's the lookup collides (the `$ORIGIN` head insert
/// overwrites the root, dropping it from the map). Reading the `$ORIGIN`
/// dir is C-faithful.
///
/// Own stack frame (M3 blocker): the two 480-byte `DslDataset`s and the
/// three bonus records must not sit in `open_new_layout`'s frame on the
/// kernel's 16 KiB task stack.
#[inline(never)]
fn open_new_origin_datasets(
    mut sb: Box<DmuSuperblock>,
    root_childmap: u64,
    datasets: &mut BTreeMap<u64, Box<DslDataset>>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
) -> OxideResult<Box<DmuSuperblock>> {
    let io = ZapIo::new(txg, arc, exec);

    let origin_dir = {
        let mut zap = Zap::open(*sb.clone(), MOS_OBJSET_ID, root_childmap, &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL root_childmap open failed: {e:?}");
            e
        })?;
        let d = zap.lookup(b"$ORIGIN", &io).map_err(|e| {
            crate::p07ab!("P07AB_OINL $ORIGIN lookup failed: {e:?}");
            e
        })?;
        sb = zap.close();
        d
    };

    let mut mos = Objset::open(*sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
    let origin_dir_phys = read_dir_bonus(&mut mos, origin_dir, arc, txg, exec)?;
    let origin_head = origin_dir_phys.dd_head_dataset_obj;
    let origin_head_phys = read_ds_bonus(&mut mos, origin_head, arc, txg, exec)?;
    let origin_snap = origin_head_phys.ds_prev_snap_obj;
    let origin_snap_phys = read_ds_bonus(&mut mos, origin_snap, arc, txg, exec)?;
    sb = mos.close();

    // The `$ORIGIN` head + origin snap (the two specials sharing the
    // `$ORIGIN` dir; pool-prefix-free names, C `dp_map` convention).
    // Their props: the head's from the `$ORIGIN` dir's props ZAP, the
    // snap's from its `ds_props_obj` (C: snapshot props live in the
    // dataset record, not the dir's).
    let (loaded_sb, head_props) =
        load_dataset_props_zap(sb, arc, exec, txg, origin_dir_phys.dd_props_zapobj)?;
    let (loaded_sb, snap_props) =
        load_dataset_props_zap(loaded_sb, arc, exec, txg, origin_snap_phys.ds_props_obj)?;
    sb = loaded_sb;

    let mut head = DslDataset::new(
        origin_head,
        "$ORIGIN".to_string(),
        0,
        txg,
        origin_head_phys.ds_guid,
    );
    head.ds = origin_head_phys;
    head.dd = origin_dir_phys.clone();
    head.props = head_props;
    datasets.insert(origin_head, head);

    let mut snap = DslDataset::new(
        origin_snap,
        "$ORIGIN@$ORIGIN".to_string(),
        0,
        txg,
        origin_snap_phys.ds_guid,
    );
    snap.ds = origin_snap_phys;
    snap.dd = origin_dir_phys;
    snap.props = snap_props;
    datasets.insert(origin_snap, snap);

    Ok(sb)
}

/// Walk the NEW-layout dataset tree rooted at `dir_obj`, naming the root
/// dataset `{full_name}` and every descendant `{full_name}/{...}`.
///
/// Iterative worklist (M3 blocker): the old per-level recursion stacked one
/// 2.6 KiB frame per dataset-nesting depth — a pool with nested datasets
/// overflowed the kernel's 16 KiB task stack. The pending dirs now live on
/// the heap, and each dir is still processed before any of its children
/// (and `datasets` is key-ordered), so the map contents are identical to
/// the old depth-first walk.
pub(super) fn walk_new_dir(
    mut sb: Box<DmuSuperblock>,
    dir_obj: u64,
    full_name: &str,
    datasets: &mut BTreeMap<u64, Box<DslDataset>>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
) -> OxideResult<Box<DmuSuperblock>> {
    let mut worklist: Vec<(u64, String)> = Vec::new();
    worklist.push((dir_obj, full_name.to_string()));
    while let Some((dir, name)) = worklist.pop() {
        sb = walk_one_dir(sb, dir, &name, datasets, arc, exec, txg, &mut worklist)?;
    }
    Ok(sb)
}

/// One dir's share of [`walk_new_dir`] (the NEW-layout open): the head
/// dataset + props + snapshots, then its children pushed onto `worklist`
/// (the iterative replacement for the recursion).
///
/// Own stack frame (M3 blocker): the 480-byte `DslDataset` and the bonus
/// records must not sit in the driver's frame on the kernel's 16 KiB task
/// stack.
#[inline(never)]
fn walk_one_dir(
    mut sb: Box<DmuSuperblock>,
    dir_obj: u64,
    full_name: &str,
    datasets: &mut BTreeMap<u64, Box<DslDataset>>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    worklist: &mut Vec<(u64, String)>,
) -> OxideResult<Box<DmuSuperblock>> {
    let io = ZapIo::new(txg, arc, exec);
    // The dir's head (dataset) + both records + the child map (one
    // open→read→close pass over the MOS).
    let (head, ds_phys, dir_phys, childmap) = {
        let mut mos = Objset::open(*sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        let dir_phys = read_dir_bonus(&mut mos, dir_obj, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_WND read_dir_bonus(dir={dir_obj}, {full_name}) failed: {e:?}");
            e
        })?;
        let head = dir_phys.dd_head_dataset_obj;
        let childmap = dir_phys.dd_child_dir_zapobj;
        let ds_phys = read_ds_bonus(&mut mos, head, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_WND read_ds_bonus(head={head}, {full_name}) failed: {e:?}");
            e
        })?;
        sb = mos.close();
        (head, ds_phys, dir_phys, childmap)
    };
    let props_zapobj = dir_phys.dd_props_zapobj;
    let mut ds = DslDataset::new(head, full_name.to_string(), 0, txg, ds_phys.ds_guid);
    ds.ds = ds_phys;
    ds.dd = dir_phys;
    // The head's props (C `dsl_dataset_hold_obj` loading the props ZAP —
    // the `mountpoint` / `refquota` / `refreservation` records a C pool
    // carries; the empty-ZAP case stays at every default).
    let (loaded_sb, props) =
        load_dataset_props_zap(sb, arc, exec, txg, props_zapobj).map_err(|e| {
            crate::p07ab!("P07AB_WND load props ({full_name}) failed: {e:?}");
            e
        })?;
    sb = loaded_sb;
    // A volume (C `zvol` dataset): its marker is the `volsize` /
    // `volblocksize` props records (the C `zfs_get_dataset_type` proxy —
    // `zfs_prop_get_int(ds, ZFS_PROP_VOLSIZE) != 0`), and the volume data
    // object is the C two-object layout (allocated immediately after the
    // dataset object — `create_volume_new`). Restore the in-memory `vol_obj`
    // link from that invariant (use the **record** presence, not
    // `props.get`, which falls back to the registry default of 0).
    if props.record("volsize").is_some() && props.record("volblocksize").is_some() {
        ds.vol_obj = head + 1;
    }
    ds.props = props;
    datasets.insert(head, ds);

    // The head's snapshots (C `dsl_dataset_snapmap`): named in the head's
    // `ds_snapnames_zapobj`, listed by C `zfs list -t all` right after the
    // head (a snapshot has no dir-tree entry of its own).
    sb = materialize_snaps(sb, head, full_name, datasets, arc, exec, txg)?;

    // Recurse into the child map (every child is a user dataset here) —
    // iteratively: the children join the worklist instead of recursing
    // (M3 blocker: one 2.6 KiB frame per nesting depth overflowed the
    // kernel's 16 KiB task stack).
    let children = {
        let mut zap = Zap::open(*sb.clone(), MOS_OBJSET_ID, childmap, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    for (seg, child_dir) in children {
        let seg = core::str::from_utf8(&seg).map_err(|_| Error::Corrupt)?;
        worklist.push((child_dir, format!("{full_name}/{seg}")));
    }
    Ok(sb)
}

/// Materialize one head's snapshots (C `dsl_dataset_snapmap`): read the
/// head's `ds_snapnames_zapobj` ZAP (`tag → snapshot dsobj`), read each
/// snapshot's ds + dir bonus records, and insert the map entry as
/// `{head_name}@{tag}` (the `DslPool::snapshot` convention). The head's
/// `snapnames` (`dsl_dataset_snap_lookup`) is filled from the same ZAP.
pub(super) fn materialize_snaps(
    mut sb: Box<DmuSuperblock>,
    head_dsobj: u64,
    head_name: &str,
    datasets: &mut BTreeMap<u64, Box<DslDataset>>,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
) -> OxideResult<Box<DmuSuperblock>> {
    let snapmap_obj = datasets
        .get(&head_dsobj)
        .map(|d| d.ds.ds_snapnames_zapobj)
        .unwrap_or(0);
    if snapmap_obj == 0 {
        return Ok(sb);
    }
    let io = ZapIo::new(txg, arc, exec);
    let snaps = {
        let mut zap = Zap::open(*sb.clone(), MOS_OBJSET_ID, snapmap_obj, &io)?;
        let mut cursor = zap.cursor_init(&io)?;
        let mut entries: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cursor.next() {
            entries.push((attr.name, attr.value));
        }
        sb = zap.close();
        entries
    };
    if snaps.is_empty() {
        return Ok(sb);
    }
    let mut new_snaps: Vec<(String, u64, Box<DslDataset>)> = Vec::new();
    {
        let mut mos = Objset::open(*sb.clone(), arc, MOS_OBJSET_ID, txg, exec)?;
        for (tag, snap_obj) in snaps {
            let tag = core::str::from_utf8(&tag).map_err(|_| Error::Corrupt)?;
            let snap_phys = read_ds_bonus(&mut mos, snap_obj, arc, txg, exec).map_err(|e| {
                crate::p07ab!(
                    "P07AB_MATSNAPS read_ds_bonus(snap={snap_obj}, {head_name}@{tag}) failed: {e:?}"
                );
                e
            })?;
            let snap_dir =
                read_dir_bonus(&mut mos, snap_phys.ds_dir_obj, arc, txg, exec).map_err(|e| {
                    crate::p07ab!(
                        "P07AB_MATSNAPS read_dir_bonus(dir={:?}, {head_name}@{tag}) failed: {e:?}",
                        snap_phys.ds_dir_obj
                    );
                    e
                })?;
            let mut snap = DslDataset::new(
                snap_obj,
                format!("{head_name}@{tag}"),
                0,
                txg,
                snap_phys.ds_guid,
            );
            snap.ds = snap_phys;
            snap.dd = snap_dir;
            new_snaps.push((tag.to_string(), snap_obj, snap));
        }
        sb = mos.close();
    }
    if let Some(head) = datasets.get_mut(&head_dsobj) {
        for (tag, snap_obj, _) in &new_snaps {
            head.snapnames.insert(tag.clone(), *snap_obj);
        }
    }
    for (_tag, snap_obj, mut snap) in new_snaps {
        // The snap's own props (C: snapshots carry theirs in `ds_props_obj`,
        // not the head's dir props ZAP).
        let (loaded_sb, props) = load_dataset_props_zap(sb, arc, exec, txg, snap.ds.ds_props_obj)
            .map_err(|e| {
            crate::p07ab!("P07AB_MATSNAPS load props ({head_name}) failed: {e:?}");
            e
        })?;
        sb = loaded_sb;
        snap.props = props;
        datasets.insert(snap_obj, snap);
    }
    Ok(sb)
}

/// Read a dir's `dsl_dir_phys_t` bonus (the 256-byte record) from the MOS.
///
/// Returns a heap box: the record is a 256 B value, and the open-path call
/// sites (`open_new_layout` / `walk_new_dir` / `materialize_snaps`) all pass
/// it straight into `DslDataset::dd` — a by-value return gave every call
/// site a 256 B stack temporary. `#[inline(never)]` keeps the inlined
/// `Objset::bonus` dnode-read body (and the 256 B pre-box temp) in this
/// frame instead of spreading it across the callers (the 16 KiB kernel
/// stack budget, M3 blocker).
#[inline(never)]
pub(super) fn read_dir_bonus(
    mos: &mut Objset,
    dir_obj: u64,
    arc: &ArcCache,
    txg: Txg,
    exec: &DslExecutor,
) -> OxideResult<Box<DslDirPhys>> {
    let bonus = match mos.bonus(dir_obj, arc, txg, exec) {
        Ok(b) => b,
        Err(e) => {
            return Err(e);
        }
    };
    if bonus.len() != DSL_DIR_PHYS_SIZE {
        return Err(Error::Corrupt);
    }
    Ok(Box::new(DslDirPhys::from_bytes(&bonus)))
}

/// Read a dataset's `dsl_dataset_phys_t` bonus (the 320-byte record) from the MOS.
///
/// Returns a heap box (see [`read_dir_bonus`]).
/// `#[inline(never)]`: the inlined `Objset::bonus` body + the 336B
/// `DslDatasetPhys` pre-box temp stay in this frame, not in the callers'
/// (kernel 16 KiB task stack, M3).
#[inline(never)]
pub(super) fn read_ds_bonus(
    mos: &mut Objset,
    ds_obj: u64,
    arc: &ArcCache,
    txg: Txg,
    exec: &DslExecutor,
) -> OxideResult<Box<DslDatasetPhys>> {
    let bonus = match mos.bonus(ds_obj, arc, txg, exec) {
        Ok(b) => b,
        Err(e) => {
            return Err(e);
        }
    };
    if bonus.len() != DSL_DATASET_PHYS_SIZE {
        return Err(Error::Corrupt);
    }
    Ok(Box::new(DslDatasetPhys::from_bytes(&bonus)))
}

// ─────────────────────────────────────────────────────────────────
// Tests (the PLAN §6 green gate)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    fn le(v: u64) -> [u8; 8] {
        v.to_le_bytes()
    }

    #[test]
    fn index_decode_matches_c_tables() {
        // `compression` (the gate-relevant one; live proof: C stored `off`
        // as index 2, `zfs get` reads it back as `off`).
        assert_eq!(c_index_prop_name("compression", 1), Some("on"));
        assert_eq!(c_index_prop_name("compression", 2), Some("off"));
        assert_eq!(c_index_prop_name("compression", 3), Some("lzjb"));
        assert_eq!(c_index_prop_name("compression", 5), Some("gzip-1"));
        // C's `compress_table` lists `"gzip"` before `"gzip-6"` for the same
        // value (10) — first entry wins.
        assert_eq!(c_index_prop_name("compression", 10), Some("gzip"));
        assert_eq!(c_index_prop_name("compression", 13), Some("gzip-9"));
        assert_eq!(c_index_prop_name("compression", 14), Some("zle"));
        assert_eq!(c_index_prop_name("compression", 15), Some("lz4"));
        assert_eq!(c_index_prop_name("compression", 16), Some("zstd"));
        assert_eq!(
            c_index_prop_name("compression", 16 | (1 << 7)),
            Some("zstd-1")
        );
        assert_eq!(
            c_index_prop_name("compression", 16 | (19 << 7)),
            Some("zstd-19")
        );
        // zstd fast levels: `FAST_1` = 103 carries both `zstd-fast` (the
        // `FAST_DEFAULT`) and `zstd-fast-1`; `FAST_2`…`FAST_1000` are
        // 104…123 (`zio_zstd_levels`).
        assert_eq!(
            c_index_prop_name("compression", 16 | (103 << 7)),
            Some("zstd-fast")
        );
        assert_eq!(
            c_index_prop_name("compression", 16 | (104 << 7)),
            Some("zstd-fast-2")
        );
        assert_eq!(
            c_index_prop_name("compression", 16 | (112 << 7)),
            Some("zstd-fast-10")
        );
        assert_eq!(
            c_index_prop_name("compression", 16 | (113 << 7)),
            Some("zstd-fast-20")
        );
        assert_eq!(
            c_index_prop_name("compression", 16 | (121 << 7)),
            Some("zstd-fast-100")
        );
        assert_eq!(
            c_index_prop_name("compression", 16 | (122 << 7)),
            Some("zstd-fast-500")
        );
        assert_eq!(
            c_index_prop_name("compression", 16 | (123 << 7)),
            Some("zstd-fast-1000")
        );
        // 124 is outside C's table (`FAST_MAX` = 123); so is `FAST` itself (102).
        assert_eq!(c_index_prop_name("compression", 16 | (124 << 7)), None);
        assert_eq!(c_index_prop_name("compression", 16 | (102 << 7)), None);
        assert_eq!(c_index_prop_name("compression", 999), None);

        // The other gate-relevant index props.
        assert_eq!(c_index_prop_name("dedup", 2), Some("off"));
        assert_eq!(c_index_prop_name("dedup", 257), Some("verify"));
        assert_eq!(c_index_prop_name("dedup", 8 | 256), Some("sha256,verify"));
        assert_eq!(c_index_prop_name("encryption", 2), Some("off"));
        assert_eq!(c_index_prop_name("encryption", 8), Some("aes-256-gcm"));
        assert_eq!(c_index_prop_name("checksum", 7), Some("fletcher4"));
        assert_eq!(c_index_prop_name("checksum", 10), Some("noparity"));

        // Boolean family + first-wins aliases.
        assert_eq!(c_index_prop_name("atime", 0), Some("off"));
        assert_eq!(c_index_prop_name("atime", 1), Some("on"));
        assert_eq!(c_index_prop_name("xattr", 2), Some("sa"));
        assert_eq!(c_index_prop_name("xattr", 1), Some("dir"));
        assert_eq!(c_index_prop_name("volmode", 1), Some("full"));

        // The rest of C's index-kind set.
        assert_eq!(c_index_prop_name("sync", 0), Some("standard"));
        assert_eq!(c_index_prop_name("snapdir", 2), Some("disabled"));
        assert_eq!(c_index_prop_name("aclmode", 4), Some("restricted"));
        assert_eq!(c_index_prop_name("aclinherit", 5), Some("passthrough-x"));
        assert_eq!(c_index_prop_name("acltype", 2), Some("nfsv4"));
        assert_eq!(c_index_prop_name("casesensitivity", 2), Some("mixed"));
        assert_eq!(c_index_prop_name("canmount", 2), Some("noauto"));
        assert_eq!(c_index_prop_name("primarycache", 2), Some("all"));
        assert_eq!(c_index_prop_name("logbias", 1), Some("throughput"));
        assert_eq!(c_index_prop_name("dnodesize", 4096), Some("4k"));
        assert_eq!(c_index_prop_name("redundant_metadata", 3), Some("none"));
        assert_eq!(c_index_prop_name("prefetch", 1), Some("metadata"));
        assert_eq!(c_index_prop_name("direct", 1), Some("standard"));
        assert_eq!(c_index_prop_name("keyformat", 3), Some("passphrase"));
        assert_eq!(c_index_prop_name("normalization", 80), Some("formC"));
        assert_eq!(c_index_prop_name("normalization", 96), Some("formKC"));
        assert_eq!(c_index_prop_name("version", 5), Some("5"));
        assert_eq!(c_index_prop_name("utf8only", 0), Some("off"));

        // Not index-kind in C, or outside OX's registry.
        assert_eq!(c_index_prop_name("mountpoint", 2), None);
        assert_eq!(c_index_prop_name("sharenfs", 0), None);
    }

    #[test]
    fn value_decode_uses_the_index_then_the_registry_kind() {
        // C's index-kind record → the table name (the X01-B defect site).
        assert_eq!(
            c_props_zap_value("compression", &le(2)).unwrap(),
            DslPropValue::Str("off".into())
        );
        assert_eq!(
            c_props_zap_value("compression", &le(15)).unwrap(),
            DslPropValue::Str("lz4".into())
        );
        // A registry integer property keeps its u64 value.
        assert_eq!(
            c_props_zap_value("recordsize", &le(131072)).unwrap(),
            DslPropValue::Int(131072)
        );
        // An unknown property's 8-byte record → `Int` (C's index-kind props
        // outside OX's registry are stored that way too).
        assert_eq!(
            c_props_zap_value("some_user_prop", &le(7)).unwrap(),
            DslPropValue::Int(7)
        );
        // C's NUL-terminated string records stay C strings.
        let mut v = b"legacy".to_vec();
        v.push(0);
        assert_eq!(
            c_props_zap_value("mountpoint", &v).unwrap(),
            DslPropValue::Str("legacy".into())
        );
    }
}
