/* oxfuser — FUSE mount helper for the OxideFS full driver (libfuse3).
 *
 * Lets libfuse3 do the fusermount3 setuid-helper mount (the same mechanism
 * the working `rofiles-fuse` / `minfuse` apps use on this system — this
 * fusermount3 3.18.2 build rejects both the `-s` program option and the
 * "old style" `fd=` mounting). After the mount succeeds it clears
 * O_CLOEXEC on the /dev/fuse fd (libfuse3 opens it CLOEXEC, so it would
 * otherwise be closed by the daemon's execv and the kernel FUSE connection
 * would drop) and execs the daemon (oxidefsd) with FUSE_DEVICE_FD set.
 *
 * The daemon (oxidefs-fuse `run_full`) performs the FUSE_INIT handshake and
 * the full data plane itself; it only needs the live fd, which this helper
 * hands it.
 *
 * usage: oxfuser <mountpoint> <daemon> [args...]
 * links: -lfuse3
 */
#define FUSE_USE_VERSION 318
#include <fuse3/fuse_lowlevel.h>
#include <fuse3/fuse_opt.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>

int main(int argc, char **argv) {
    if (argc < 3) { fprintf(stderr, "usage: %s <mountpoint> <daemon> [args...]\n", argv[0]); return 2; }
    const char *mnt    = argv[1];
    const char *daemon = argv[2];

    /* libfuse3 needs a non-empty argv and a non-NULL ops list. The
     * mountpoint is supplied to fuse_session_mount (below), not argv. */
    struct fuse_lowlevel_ops ops;
    memset(&ops, 0, sizeof ops);
    struct fuse_args a = { .argc = 0, .argv = NULL, .allocated = 1 };
    if (fuse_opt_add_arg(&a, "oxfuser") == -1) {
        fprintf(stderr, "oxfuser: fuse_opt_add_arg failed\n");
        return 1;
    }
    struct fuse_session *se = fuse_session_new(&a, &ops, sizeof(ops), NULL);
    if (!se) {
        fprintf(stderr, "oxfuser: fuse_session_new failed\n");
        return 1;
    }

    int rc = fuse_session_mount(se, mnt);
    if (rc != 0) {
        fprintf(stderr, "oxfuser: fuse_session_mount failed (rc=%d)\n", rc);
        fuse_session_destroy(se);
        return 1;
    }

    int fd = fuse_session_fd(se);
    if (fd < 0) {
        fprintf(stderr, "oxfuser: fuse_session_fd returned %d\n", fd);
        fuse_session_unmount(se);
        fuse_session_destroy(se);
        return 1;
    }
    /* libfuse3 opens /dev/fuse with O_CLOEXEC, so the fd would be closed on
     * the daemon's execv and the kernel's FUSE connection (bound to this
     * open-file description) would drop. Clear it so the fd survives the
     * handoff. (Verified: a fork+exec C reader reads INIT fine on this fd.) */
    if (fcntl(fd, F_SETFD, 0) != 0) {
        fprintf(stderr, "oxfuser: fcntl F_SETFD(%d) failed\n", fd);
        fuse_session_unmount(se);
        fuse_session_destroy(se);
        return 1;
    }
    fprintf(stderr, "oxfuser: mount OK mp=%s fd=%d (CLOEXEC cleared) — exec daemon\n", mnt, fd);

    char fdstr[32];
    snprintf(fdstr, sizeof fdstr, "%d", fd);
    setenv("FUSE_DEVICE_FD", fdstr, 1);
    setenv("FUSEMountpoint", mnt, 1);
    /* Hand off to the daemon. Do NOT destroy the session (that closes fd). */
    execv(daemon, &argv[2]);
    perror("execv daemon");
    return 1;
}
