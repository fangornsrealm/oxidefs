/*
 * SPDX-License-Identifier: CDDL-1.0
 *
 * ABI golden-probe for the ZFS wire structures.
 *
 * This file does NOT re-declare the wire structures.  It compiles the REAL
 * OpenZFS headers (`sys/zfs_ioctl.h` and its include chain: `sys/dmu.h`,
 * `sys/zio.h`, `sys/spa_checksum.h`, `sys/ddt.h`, `sys/zfs_stat.h`, …)
 * and prints the platform `sizeof`/`offsetof` of every field as
 * `key=value` lines.  The Rust integration test (`abi_test.rs`) compiles
 * this file with the OpenZFS include directories, runs it, and asserts
 * that the `oxidefs_core::cabi` mirrors match bit-for-bit.
 *
 * Required include directories (provided by abi_test.rs at build time;
 * honours the `ABI_ZFS_INCLUDE`/`ABI_ZFS_ROOT` overrides for the tree
 * root):
 *
 *   -I <zfs_root>/lib/libspl/include
 *   -I <zfs_root>/lib/libspl/include/os/linux
 *   -I <zfs_root>/include
 *   -I <zfs_root>/include/os/linux
 *
 * Build:
 *   cc -std=c11 -Wall -Wextra -Werror <include dirs> -o abi_probe abi_probe.c
 *
 * Every metric printed here is pinned in `abi_golden.txt`, so any change
 * to the real headers (or to the platform ABI) fails the test until the
 * golden is deliberately regenerated with `ABI_GOLDEN_UPDATE=1`.
 */

#define	_GNU_SOURCE
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

#include <sys/zfs_ioctl.h>

/*
 * Offset of a field within its drr_* union variant (i.e. relative to the
 * start of `drr_u`), so the values compare directly with the Rust mirror
 * structs, which model each variant without the union wrapper.
 */
#define	OFF(variant, field)					\
	(offsetof(struct dmu_replay_record, drr_u.variant.field) -	\
	    offsetof(struct dmu_replay_record, drr_u))

/*
 * Compile-time invariants on the record framing.  If any of these fail,
 * the platform ABI has diverged from the send-stream format and nothing
 * downstream can work; failing at compile time is the right outcome.
 */
_Static_assert(sizeof(zfs_cmd_t) == (MAXPATHLEN * 3) + MAXNAMELEN + 1200,
    "zfs_cmd_t size mismatch with C static-assert formula");
_Static_assert(offsetof(struct dmu_replay_record, drr_u) == 8,
    "drr_u must sit at offset 8 (after drr_type + drr_payloadlen)");
_Static_assert(offsetof(struct dmu_replay_record, drr_u.drr_checksum.drr_pad)
    == offsetof(struct dmu_replay_record, drr_u),
    "drr_checksum must start at the union base");
_Static_assert(offsetof(struct dmu_replay_record, drr_u.drr_checksum
    .drr_checksum) == sizeof(dmu_replay_record_t) - sizeof(zio_cksum_t),
    "cumulative checksum must be the last 32 bytes of the record");

int main(void)
{
	/*
	 * zfs_cmd_t — the primary ioctl(2) wire structure.
	 */
	printf("sizeof_zfs_cmd_t=%zu\n", sizeof(zfs_cmd_t));
	printf("zfs_cmd_zc_name=%zu\n", offsetof(zfs_cmd_t, zc_name));
	printf("zfs_cmd_zc_nvlist_src=%zu\n", offsetof(zfs_cmd_t, zc_nvlist_src));
	printf("zfs_cmd_zc_nvlist_dst=%zu\n", offsetof(zfs_cmd_t, zc_nvlist_dst));
	printf("zfs_cmd_zc_cookie=%zu\n", offsetof(zfs_cmd_t, zc_cookie));
	printf("zfs_cmd_zc_obj=%zu\n", offsetof(zfs_cmd_t, zc_obj));
	printf("zfs_cmd_zc_objset_stats=%zu\n", offsetof(zfs_cmd_t, zc_objset_stats));
	printf("zfs_cmd_zc_begin_record=%zu\n", offsetof(zfs_cmd_t, zc_begin_record));
	printf("zfs_cmd_zc_sendobj=%zu\n", offsetof(zfs_cmd_t, zc_sendobj));
	printf("zfs_cmd_zc_zoneid=%zu\n", offsetof(zfs_cmd_t, zc_zoneid));

	/* dmu_objset_stats_t */
	printf("sizeof_dmu_objset_stats_t=%zu\n", sizeof(dmu_objset_stats_t));
	printf("dmu_objset_stats_dds_origin=%zu\n",
	    offsetof(dmu_objset_stats_t, dds_origin));

	/* struct drr_begin */
	printf("sizeof_drr_begin=%zu\n", sizeof(struct drr_begin));
	printf("drr_begin_drr_magic=%zu\n", offsetof(struct drr_begin, drr_magic));
	printf("drr_begin_drr_versioninfo=%zu\n",
	    offsetof(struct drr_begin, drr_versioninfo));
	printf("drr_begin_drr_creation_time=%zu\n",
	    offsetof(struct drr_begin, drr_creation_time));
	printf("drr_begin_drr_type=%zu\n", offsetof(struct drr_begin, drr_type));
	printf("drr_begin_drr_flags=%zu\n", offsetof(struct drr_begin, drr_flags));
	printf("drr_begin_drr_toguid=%zu\n",
	    offsetof(struct drr_begin, drr_toguid));
	printf("drr_begin_drr_fromguid=%zu\n",
	    offsetof(struct drr_begin, drr_fromguid));
	printf("drr_begin_drr_toname=%zu\n", offsetof(struct drr_begin, drr_toname));

	/* Supporting types used inside the records */
	printf("sizeof_zio_cksum_t=%zu\n", sizeof(zio_cksum_t));
	printf("sizeof_ddt_key_t=%zu\n", sizeof(ddt_key_t));
	printf("sizeof_dmu_objset_type_t=%zu\n", sizeof(dmu_objset_type_t));
	printf("sizeof_dmu_object_type_t=%zu\n", sizeof(dmu_object_type_t));
	printf("sizeof_zfs_share_t=%zu\n", sizeof(zfs_share_t));
	printf("sizeof_zinject_record_t=%zu\n", sizeof(zinject_record_t));
	printf("sizeof_zfs_stat_t=%zu\n", sizeof(zfs_stat_t));

	/* dmu_replay_record_t — the 312-byte record framing */
	printf("sizeof_dmu_replay_record_t=%zu\n", sizeof(dmu_replay_record_t));
	printf("dmu_replay_drr_type=%zu\n", offsetof(dmu_replay_record_t, drr_type));
	printf("dmu_replay_drr_payloadlen=%zu\n",
	    offsetof(dmu_replay_record_t, drr_payloadlen));
	printf("dmu_replay_drr_u=%zu\n", offsetof(dmu_replay_record_t, drr_u));
	printf("dmu_replay_cksum_tail=%zu\n",
	    offsetof(struct dmu_replay_record, drr_u.drr_checksum.drr_checksum));

	/* drr_end */
	printf("sizeof_drr_end=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_end));
	printf("drr_end_drr_checksum=%zu\n", OFF(drr_end, drr_checksum));
	printf("drr_end_drr_toguid=%zu\n", OFF(drr_end, drr_toguid));

	/* drr_object */
	printf("sizeof_drr_object=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_object));
	printf("drr_object_drr_object=%zu\n", OFF(drr_object, drr_object));
	printf("drr_object_drr_type=%zu\n", OFF(drr_object, drr_type));
	printf("drr_object_drr_bonustype=%zu\n", OFF(drr_object, drr_bonustype));
	printf("drr_object_drr_blksz=%zu\n", OFF(drr_object, drr_blksz));
	printf("drr_object_drr_bonuslen=%zu\n", OFF(drr_object, drr_bonuslen));
	printf("drr_object_drr_checksumtype=%zu\n",
	    OFF(drr_object, drr_checksumtype));
	printf("drr_object_drr_compress=%zu\n", OFF(drr_object, drr_compress));
	printf("drr_object_drr_dn_slots=%zu\n", OFF(drr_object, drr_dn_slots));
	printf("drr_object_drr_flags=%zu\n", OFF(drr_object, drr_flags));
	printf("drr_object_drr_raw_bonuslen=%zu\n",
	    OFF(drr_object, drr_raw_bonuslen));
	printf("drr_object_drr_toguid=%zu\n", OFF(drr_object, drr_toguid));
	printf("drr_object_drr_indblkshift=%zu\n",
	    OFF(drr_object, drr_indblkshift));
	printf("drr_object_drr_nlevels=%zu\n", OFF(drr_object, drr_nlevels));
	printf("drr_object_drr_nblkptr=%zu\n", OFF(drr_object, drr_nblkptr));
	printf("drr_object_drr_pad=%zu\n", OFF(drr_object, drr_pad));
	printf("drr_object_drr_maxblkid=%zu\n", OFF(drr_object, drr_maxblkid));

	/* drr_freeobjects */
	printf("sizeof_drr_freeobjects=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_freeobjects));
	printf("drr_freeobjects_drr_firstobj=%zu\n",
	    OFF(drr_freeobjects, drr_firstobj));
	printf("drr_freeobjects_drr_numobjs=%zu\n",
	    OFF(drr_freeobjects, drr_numobjs));
	printf("drr_freeobjects_drr_toguid=%zu\n",
	    OFF(drr_freeobjects, drr_toguid));

	/* drr_write */
	printf("sizeof_drr_write=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_write));
	printf("drr_write_drr_object=%zu\n", OFF(drr_write, drr_object));
	printf("drr_write_drr_type=%zu\n", OFF(drr_write, drr_type));
	printf("drr_write_drr_pad=%zu\n", OFF(drr_write, drr_pad));
	printf("drr_write_drr_offset=%zu\n", OFF(drr_write, drr_offset));
	printf("drr_write_drr_logical_size=%zu\n",
	    OFF(drr_write, drr_logical_size));
	printf("drr_write_drr_toguid=%zu\n", OFF(drr_write, drr_toguid));
	printf("drr_write_drr_checksumtype=%zu\n",
	    OFF(drr_write, drr_checksumtype));
	printf("drr_write_drr_flags=%zu\n", OFF(drr_write, drr_flags));
	printf("drr_write_drr_compressiontype=%zu\n",
	    OFF(drr_write, drr_compressiontype));
	printf("drr_write_drr_pad2=%zu\n", OFF(drr_write, drr_pad2));
	printf("drr_write_drr_key=%zu\n", OFF(drr_write, drr_key));
	printf("drr_write_drr_compressed_size=%zu\n",
	    OFF(drr_write, drr_compressed_size));
	printf("drr_write_drr_salt=%zu\n", OFF(drr_write, drr_salt));
	printf("drr_write_drr_iv=%zu\n", OFF(drr_write, drr_iv));
	printf("drr_write_drr_mac=%zu\n", OFF(drr_write, drr_mac));

	/* drr_free */
	printf("sizeof_drr_free=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_free));
	printf("drr_free_drr_object=%zu\n", OFF(drr_free, drr_object));
	printf("drr_free_drr_offset=%zu\n", OFF(drr_free, drr_offset));
	printf("drr_free_drr_length=%zu\n", OFF(drr_free, drr_length));
	printf("drr_free_drr_toguid=%zu\n", OFF(drr_free, drr_toguid));

	/* drr_write_byref */
	printf("sizeof_drr_write_byref=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_write_byref));
	printf("drr_write_byref_drr_object=%zu\n",
	    OFF(drr_write_byref, drr_object));
	printf("drr_write_byref_drr_offset=%zu\n", OFF(drr_write_byref, drr_offset));
	printf("drr_write_byref_drr_length=%zu\n",
	    OFF(drr_write_byref, drr_length));
	printf("drr_write_byref_drr_toguid=%zu\n",
	    OFF(drr_write_byref, drr_toguid));
	printf("drr_write_byref_drr_refguid=%zu\n",
	    OFF(drr_write_byref, drr_refguid));
	printf("drr_write_byref_drr_refobject=%zu\n",
	    OFF(drr_write_byref, drr_refobject));
	printf("drr_write_byref_drr_refoffset=%zu\n",
	    OFF(drr_write_byref, drr_refoffset));
	printf("drr_write_byref_drr_checksumtype=%zu\n",
	    OFF(drr_write_byref, drr_checksumtype));
	printf("drr_write_byref_drr_flags=%zu\n", OFF(drr_write_byref, drr_flags));
	printf("drr_write_byref_drr_pad2=%zu\n", OFF(drr_write_byref, drr_pad2));
	printf("drr_write_byref_drr_key=%zu\n", OFF(drr_write_byref, drr_key));

	/* drr_spill */
	printf("sizeof_drr_spill=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_spill));
	printf("drr_spill_drr_object=%zu\n", OFF(drr_spill, drr_object));
	printf("drr_spill_drr_length=%zu\n", OFF(drr_spill, drr_length));
	printf("drr_spill_drr_toguid=%zu\n", OFF(drr_spill, drr_toguid));
	printf("drr_spill_drr_flags=%zu\n", OFF(drr_spill, drr_flags));
	printf("drr_spill_drr_compressiontype=%zu\n",
	    OFF(drr_spill, drr_compressiontype));
	printf("drr_spill_drr_pad=%zu\n", OFF(drr_spill, drr_pad));
	printf("drr_spill_drr_compressed_size=%zu\n",
	    OFF(drr_spill, drr_compressed_size));
	printf("drr_spill_drr_salt=%zu\n", OFF(drr_spill, drr_salt));
	printf("drr_spill_drr_iv=%zu\n", OFF(drr_spill, drr_iv));
	printf("drr_spill_drr_mac=%zu\n", OFF(drr_spill, drr_mac));
	printf("drr_spill_drr_type=%zu\n", OFF(drr_spill, drr_type));

	/* drr_write_embedded */
	printf("sizeof_drr_write_embedded=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_write_embedded));
	printf("drr_write_embedded_drr_object=%zu\n",
	    OFF(drr_write_embedded, drr_object));
	printf("drr_write_embedded_drr_offset=%zu\n",
	    OFF(drr_write_embedded, drr_offset));
	printf("drr_write_embedded_drr_length=%zu\n",
	    OFF(drr_write_embedded, drr_length));
	printf("drr_write_embedded_drr_toguid=%zu\n",
	    OFF(drr_write_embedded, drr_toguid));
	printf("drr_write_embedded_drr_compression=%zu\n",
	    OFF(drr_write_embedded, drr_compression));
	printf("drr_write_embedded_drr_etype=%zu\n",
	    OFF(drr_write_embedded, drr_etype));
	printf("drr_write_embedded_drr_pad=%zu\n",
	    OFF(drr_write_embedded, drr_pad));
	printf("drr_write_embedded_drr_lsize=%zu\n",
	    OFF(drr_write_embedded, drr_lsize));
	printf("drr_write_embedded_drr_psize=%zu\n",
	    OFF(drr_write_embedded, drr_psize));

	/* drr_object_range */
	printf("sizeof_drr_object_range=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_object_range));
	printf("drr_object_range_drr_firstobj=%zu\n",
	    OFF(drr_object_range, drr_firstobj));
	printf("drr_object_range_drr_numslots=%zu\n",
	    OFF(drr_object_range, drr_numslots));
	printf("drr_object_range_drr_toguid=%zu\n",
	    OFF(drr_object_range, drr_toguid));
	printf("drr_object_range_drr_salt=%zu\n", OFF(drr_object_range, drr_salt));
	printf("drr_object_range_drr_iv=%zu\n", OFF(drr_object_range, drr_iv));
	printf("drr_object_range_drr_mac=%zu\n", OFF(drr_object_range, drr_mac));
	printf("drr_object_range_drr_flags=%zu\n",
	    OFF(drr_object_range, drr_flags));
	printf("drr_object_range_drr_pad=%zu\n",
	    OFF(drr_object_range, drr_pad));

	/* drr_redact */
	printf("sizeof_drr_redact=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_redact));
	printf("drr_redact_drr_object=%zu\n", OFF(drr_redact, drr_object));
	printf("drr_redact_drr_offset=%zu\n", OFF(drr_redact, drr_offset));
	printf("drr_redact_drr_length=%zu\n", OFF(drr_redact, drr_length));
	printf("drr_redact_drr_toguid=%zu\n", OFF(drr_redact, drr_toguid));

	/* drr_checksum (the union-tail overlay) */
	printf("sizeof_drr_checksum=%zu\n",
	    sizeof(((dmu_replay_record_t *)0)->drr_u.drr_checksum));
	printf("drr_checksum_drr_pad=%zu\n", OFF(drr_checksum, drr_pad));
	printf("drr_checksum_drr_checksum=%zu\n",
	    OFF(drr_checksum, drr_checksum));

	/* Record-type enum values (dmu_replay_record_t.drr_type) */
	printf("drr_type_begin=%d\n", DRR_BEGIN);
	printf("drr_type_object=%d\n", DRR_OBJECT);
	printf("drr_type_freeobjects=%d\n", DRR_FREEOBJECTS);
	printf("drr_type_write=%d\n", DRR_WRITE);
	printf("drr_type_free=%d\n", DRR_FREE);
	printf("drr_type_end=%d\n", DRR_END);
	printf("drr_type_write_byref=%d\n", DRR_WRITE_BYREF);
	printf("drr_type_spill=%d\n", DRR_SPILL);
	printf("drr_type_write_embedded=%d\n", DRR_WRITE_EMBEDDED);
	printf("drr_type_object_range=%d\n", DRR_OBJECT_RANGE);
	printf("drr_type_redact=%d\n", DRR_REDACT);
	printf("drr_type_numtypes=%d\n", DRR_NUMTYPES);

	/* versioninfo: header types + feature flags (drr_versioninfo) */
	printf("dmu_backup_magic=%llu\n",
	    (unsigned long long)DMU_BACKUP_MAGIC);
	printf("dmu_stream_substream=%d\n", DMU_SUBSTREAM);
	printf("dmu_stream_compoundstream=%d\n", DMU_COMPOUNDSTREAM);
	printf("dmu_feature_dedup=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_DEDUP);
	printf("dmu_feature_dedupprops=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_DEDUPPROPS);
	printf("dmu_feature_sa_spill=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_SA_SPILL);
	printf("dmu_feature_embed_data=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_EMBED_DATA);
	printf("dmu_feature_lz4=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_LZ4);
	printf("dmu_feature_large_blocks=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_LARGE_BLOCKS);
	printf("dmu_feature_resuming=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_RESUMING);
	printf("dmu_feature_redacted=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_REDACTED);
	printf("dmu_feature_compressed=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_COMPRESSED);
	printf("dmu_feature_large_dnode=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_LARGE_DNODE);
	printf("dmu_feature_raw=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_RAW);
	printf("dmu_feature_zstd=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_ZSTD);
	printf("dmu_feature_holds=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_HOLDS);
	printf("dmu_feature_switch_to_large_blocks=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_SWITCH_TO_LARGE_BLOCKS);
	printf("dmu_feature_longname=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_LONGNAME);
	printf("dmu_feature_large_microzap=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_LARGE_MICROZAP);
	printf("dmu_feature_mask=%llu\n",
	    (unsigned long long)DMU_BACKUP_FEATURE_MASK);

	/* Send-stream and per-record flags */
	printf("drr_flag_clone=%d\n", DRR_FLAG_CLONE);
	printf("drr_flag_ci_data=%d\n", DRR_FLAG_CI_DATA);
	printf("drr_flag_freerecords=%d\n", DRR_FLAG_FREERECORDS);
	printf("drr_flag_spill_block=%d\n", DRR_FLAG_SPILL_BLOCK);
	printf("drr_cksum_dedup=%d\n", DRR_CHECKSUM_DEDUP);
	printf("drr_raw_byteswap=%d\n", DRR_RAW_BYTESWAP);
	printf("drr_object_spill=%d\n", DRR_OBJECT_SPILL);
	printf("drr_spill_unmodified=%d\n", DRR_SPILL_UNMODIFIED);
	printf("zfs_send_resume_token_version=%d\n", ZFS_SEND_RESUME_TOKEN_VERSION);

	return (0);
}
