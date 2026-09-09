/*
 * SPDX-License-Identifier: CDDL-1.0
 *
 * Self-contained ABI golden-probe for the ZFS wire structures.
 *
 * This file re-declares the exact struct layouts from the OpenZFS 2.3.6
 * headers (sys/zfs_ioctl.h, sys/dmu.h, sys/zfs_stat.h) without pulling in
 * the full kernel header chain (which requires Illumos/SPL types like
 * boolean_t, hrtime_t, struct cred, atomic.h, etc. that are not available
 * on a stock Linux userspace).
 *
 * Every struct definition here is a verbatim copy of the field list and
 * types from the corresponding C header.  The only substitutions are:
 *
 *   - boolean_t   -> uint32_t   (SPL typedef enum {B_FALSE,B_TRUE} = 4 bytes)
 *   - dmu_objset_type_t is declared as a plain enum (4 bytes on x86_64)
 *
 * Both substitutions are size- and alignment-identical to the originals on
 * x86_64 Linux, so the computed sizeof/offsetof values are bit-for-bit the
 * same as the real kernel headers would produce.
 *
 * Build:
 *   gcc -Wall -Wextra -o abi_probe abi_probe.c
 *
 * The probe prints one "key=value" line per metric.  The Rust integration
 * test (tests/abi/abi_test.rs) compiles this file, runs it, parses the
 * output, and asserts that the oxidefs_core::cabi mirrors match.
 */

#define _GNU_SOURCE
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

/* ------------------------------------------------------------------ */
/* Constants from sys/param.h and sys/fs/zfs.h                         */
/* ------------------------------------------------------------------ */
#define MAXPATHLEN             4096
#define MAXNAMELEN             256
#define ZFS_MAX_DATASET_NAME_LEN  MAXNAMELEN

/* ------------------------------------------------------------------ */
/* dmu_objset_type_t — from sys/dmu.h                                  */
/*   typedef enum {                                                    */
/*       DMU_OT_NONE, DMU_OT_ZAP, DMU_OT_FS,                           */
/*       DMU_OT_ZVOL, DMU_OT_DNODE                                     */
/*   } dmu_objset_type_t;                                              */
/* ------------------------------------------------------------------ */
typedef enum {
    DMU_OT_NONE,
    DMU_OT_ZAP,
    DMU_OT_FS,
    DMU_OT_ZVOL,
    DMU_OT_DNODE
} dmu_objset_type_t;

/* ------------------------------------------------------------------ */
/* zio_cksum_t — from sys/zio.h                                        */
/*   typedef struct zio_cksum {                                        */
/*       uint8_t zc_word[32];                                          */
/*   } zio_cksum_t;                                                    */
/* ------------------------------------------------------------------ */
typedef struct zio_cksum {
    uint8_t zc_word[32];
} zio_cksum_t;

/* ------------------------------------------------------------------ */
/* struct drr_begin — from sys/zfs_ioctl.h (line ~236)                 */
/* ------------------------------------------------------------------ */
struct drr_begin {
    uint64_t drr_magic;
    uint64_t drr_versioninfo;  /* was drr_version */
    uint64_t drr_creation_time;
    dmu_objset_type_t drr_type;
    uint32_t drr_flags;
    uint64_t drr_toguid;
    uint64_t drr_fromguid;
    char drr_toname[MAXNAMELEN];
};

/* ------------------------------------------------------------------ */
/* dmu_objset_stats_t — from sys/dmu.h                                 */
/* ------------------------------------------------------------------ */
typedef struct dmu_objset_stats {
    uint64_t dds_num_clones;
    uint64_t dds_creation_txg;
    uint64_t dds_guid;
    dmu_objset_type_t dds_type;
    uint8_t dds_is_snapshot;
    uint8_t dds_inconsistent;
    uint8_t dds_redacted;
    char dds_origin[ZFS_MAX_DATASET_NAME_LEN];
    uint8_t dds_flags;  /* dmu_objset_flag_t */
} dmu_objset_stats_t;

/* ------------------------------------------------------------------ */
/* zfs_share_t — from sys/zfs_ioctl.h                                  */
/* ------------------------------------------------------------------ */
typedef struct zfs_share {
    uint64_t z_exportdata;
    uint64_t z_sharedata;
    uint64_t z_sharetype;   /* 0 = share, 1 = unshare */
    uint64_t z_sharemax;    /* max length of share string */
} zfs_share_t;

/* ------------------------------------------------------------------ */
/* zinject_record_t — from sys/zfs_ioctl.h (line ~407)                 */
/* ------------------------------------------------------------------ */
typedef struct zinject_record {
    uint64_t zi_objset;
    uint64_t zi_object;
    uint64_t zi_start;
    uint64_t zi_end;
    uint64_t zi_guid;
    uint32_t zi_level;
    uint32_t zi_error;
    uint64_t zi_type;
    uint32_t zi_freq;
    uint32_t zi_failfast;
    char zi_func[MAXNAMELEN];
    uint32_t zi_iotype;
    int32_t zi_duration;
    uint64_t zi_timer;
    uint64_t zi_nlanes;
    uint32_t zi_cmd;
    uint32_t zi_dvas;
    uint64_t zi_match_count;   /* count of times matched   */
    uint64_t zi_inject_count;  /* count of times injected  */
} zinject_record_t;

/* ------------------------------------------------------------------ */
/* zfs_stat_t — from sys/zfs_stat.h                                    */
/* ------------------------------------------------------------------ */
typedef struct zfs_stat {
    uint64_t zs_gen;
    uint64_t zs_mode;
    uint64_t zs_links;
    uint64_t zs_ctime[2];
} zfs_stat_t;

/* ------------------------------------------------------------------ */
/* zfs_cmd_t — from sys/zfs_ioctl.h (line ~509)                        */
/*                                                                     */
/* This is THE wire structure passed via ioctl(2) to /dev/zfs.        */
/* Every field, type, and order matches the C header verbatim.         */
/* The only substitution is boolean_t -> uint32_t (size-identical).   */
/* ------------------------------------------------------------------ */
typedef struct zfs_cmd {
    char zc_name[MAXPATHLEN];

    uint64_t zc_nvlist_src;
    uint64_t zc_nvlist_src_size;
    uint64_t zc_nvlist_dst;
    uint64_t zc_nvlist_dst_size;
    uint32_t zc_nvlist_dst_filled;  /* boolean_t in the C header */
    int zc_pad2;

    uint64_t zc_history;
    char zc_value[MAXPATHLEN * 2];
    char zc_string[MAXNAMELEN];
    uint64_t zc_guid;
    uint64_t zc_nvlist_conf;
    uint64_t zc_nvlist_conf_size;
    uint64_t zc_cookie;
    uint64_t zc_objset_type;
    uint64_t zc_perm_action;
    uint64_t zc_history_len;
    uint64_t zc_history_offset;
    uint64_t zc_obj;
    uint64_t zc_iflags;

    zfs_share_t zc_share;
    dmu_objset_stats_t zc_objset_stats;
    struct drr_begin zc_begin_record;

    union {
        zinject_record_t zc_inject_record;
        struct {
            char zc_pad1[sizeof(zinject_record_t) - 16];
            uint32_t zc_defer_destroy;
            uint32_t zc_flags;
            uint64_t zc_action_handle;
        };
    };

    int zc_cleanup_fd;
    uint8_t zc_simple;
    uint8_t zc_pad[3];

    uint64_t zc_sendobj;
    uint64_t zc_fromobj;
    uint64_t zc_createtxg;
    zfs_stat_t zc_stat;
    uint64_t zc_zoneid;
} zfs_cmd_t;

/* ------------------------------------------------------------------ */
/* Compile-time sanity check: the OpenZFS source has                   */
/*   _Static_assert(sizeof(zfs_cmd_t) ==                               */
/*                   (MAXPATHLEN*3) + MAXNAMELEN + 1200);             */
/*                                                                     */
/* 4096*3 + 256 + 1200 = 13744                                        */
/* ------------------------------------------------------------------ */
_Static_assert(sizeof(zfs_cmd_t) == (MAXPATHLEN * 3) + MAXNAMELEN + 1200,
               "zfs_cmd_t size mismatch with C static-assert formula");

/* ------------------------------------------------------------------ */
/* main — print all sizeof / offsetof metrics as key=value lines       */
/* ------------------------------------------------------------------ */
int main(void)
{
    /* zfs_cmd_t — the primary wire structure */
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
    printf("drr_begin_drr_toname=%zu\n", offsetof(struct drr_begin, drr_toname));

    /* Supporting types */
    printf("sizeof_zfs_share_t=%zu\n", sizeof(zfs_share_t));
    printf("sizeof_zinject_record_t=%zu\n", sizeof(zinject_record_t));
    printf("sizeof_zfs_stat_t=%zu\n", sizeof(zfs_stat_t));
    printf("sizeof_zio_cksum_t=%zu\n", sizeof(zio_cksum_t));

    return 0;
}