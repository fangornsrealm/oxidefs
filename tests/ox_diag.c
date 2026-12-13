/* ox_diag.c — diagnostic trigger for the OxideFS kernel module.
 *
 * Opens /dev/oxidefs and calls ZFS_IOC_POOL_CREATE (0x5a00) with a
 * fresh vdev file. This is the smallest path that reaches
 * convert_range (spacemap.rs:973).
 *
 * Build: gcc -o ox_diag ox_diag.c
 * Run:   sudo ./ox_diag /tmp/ox_diag_vdev
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>
#include <errno.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>

/* ZFS_IOC_* command codes (from zfs-2.4.4/include/sys/fs/zfs.h). */
#define ZFS_IOC_POOL_CREATE   0x5a00

/* The zfs_cmd_t size (from zfs-2.4.4/include/sys/zfs_ioctl.h).
 * We mmap it to avoid a 13744-byte stack frame. */
#define ZFS_CMD_T_SIZE 13744

int main(int argc, char *argv[])
{
    const char *vdev_path = (argc > 1) ? argv[1] : "/tmp/ox_diag_vdev";
    const char *pool_name = "oxdiag";

    printf("ox_diag: vdev=%s pool=%s\n", vdev_path, pool_name);

    /* Create the vdev file (a 256 MiB sparse file). */
    int vfd = open(vdev_path, O_CREAT | O_RDWR, 0600);
    if (vfd < 0) {
        perror("open vdev");
        return 1;
    }
    if (ftruncate(vfd, 256ULL * 1024 * 1024) < 0) {
        perror("ftruncate vdev");
        close(vfd);
        return 1;
    }
    close(vfd);

    /* Open /dev/oxidefs. */
    int fd = open("/dev/oxidefs", O_RDWR);
    if (fd < 0) {
        perror("open /dev/oxidefs");
        return 1;
    }

    /* Mmap the zfs_cmd_t (13744 bytes). */
    void *zc = mmap(NULL, ZFS_CMD_T_SIZE, PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (zc == MAP_FAILED) {
        perror("mmap zfs_cmd_t");
        close(fd);
        return 1;
    }
    memset(zc, 0, ZFS_CMD_T_SIZE);

    /* Set zc_name (at offset 0, MAXPATHLEN = 1024 bytes). */
    memcpy(zc, pool_name, strlen(pool_name) + 1);

    /* Set zc_nvlist_src (at offset 1024, uint64) — a pointer to the vdev spec.
     * For a single-file vdev, the nvlist is empty (the vdev path is in zc_name).
     * We set it to NULL (0) to indicate no src nvlist. */
    *(uint64_t *)((char *)zc + 1024) = 0;
    *(uint64_t *)((char *)zc + 1032) = 0;

    /* Set zc_nvlist_dst (at offset 1040, uint64) — a 256 KiB buffer. */
    void *dst = mmap(NULL, 256 * 1024, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (dst == MAP_FAILED) {
        perror("mmap dst");
        munmap(zc, ZFS_CMD_T_SIZE);
        close(fd);
        return 1;
    }
    *(uint64_t *)((char *)zc + 1040) = (uint64_t)(uintptr_t)dst;
    *(uint64_t *)((char *)zc + 1048) = 256 * 1024;

    /* Call ZFS_IOC_POOL_CREATE. */
    printf("ox_diag: calling ZFS_IOC_POOL_CREATE (0x%04x) pool=%s\n",
           ZFS_IOC_POOL_CREATE, pool_name);
    int ret = ioctl(fd, ZFS_IOC_POOL_CREATE, zc);
    if (ret < 0) {
        int e = errno;
        printf("ox_diag: POOL_CREATE failed: %s (errno %d)\n",
               strerror(e), e);
    } else {
        printf("ox_diag: POOL_CREATE ok (pool %s created)\n", pool_name);
    }

    /* Check if the box is alive (the diagnostic printed in dmesg). */
    printf("ox_diag: box is alive — no reboot\n");

    /* Cleanup. */
    munmap(dst, 256 * 1024);
    munmap(zc, ZFS_CMD_T_SIZE);
    close(fd);
    unlink(vdev_path);

    return 0;
}
