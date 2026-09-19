#define _GNU_SOURCE
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <errno.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/ioctl.h>

/* ZFS_IOC_OBJSET_STATS (include/sys/fs/zfs.h:1637) */
#define MY_IOC_OBJSET_STATS 0x5a12u

/* Offsets (abi_golden.txt: zfs_cmd_zc_objset_stats=12704).
 * dmu_objset_stats_t: dds_num_clones@0, dds_creation_txg@8, dds_guid@16,
 * dds_type@24, dds_is_snapshot@32, dds_inconsistent@33, dds_redacted@34.
 */
#define ZC_SIZE       16384u
#define ZC_NAME       0u
#define ZC_OST        12704u
#define OST_TYPE      24u
#define OST_SNAP      32u
#define OST_INC       33u

static void probe(const char *name) {
    int fd = open("/dev/zfs", O_RDWR);
    if (fd < 0) { perror("open /dev/zfs"); return; }
    unsigned char zc[ZC_SIZE];
    memset(zc, 0, sizeof(zc));
    snprintf((char *)zc + ZC_NAME, 512, "%s", name);
    if (ioctl(fd, MY_IOC_OBJSET_STATS, zc) != 0) {
        printf("%-28s ioctl err: %s\n", name, strerror(errno));
        close(fd);
        return;
    }
    uint64_t dds_type;
    memcpy(&dds_type, zc + ZC_OST + OST_TYPE, sizeof(dds_type));
    printf("%-28s dds_type=%llu snap=%d inc=%d\n",
           name,
           (unsigned long long)dds_type,
           zc[ZC_OST + OST_SNAP],
           zc[ZC_OST + OST_INC]);
    close(fd);
}

int main(void) {
    probe("tank");
    probe("tank/$ORIGIN");
    probe("tank/$ORIGIN/$ORIGIN");
    return 0;
}
