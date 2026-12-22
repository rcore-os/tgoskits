#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <utime.h>
#include <unistd.h>

static void expect_busy(const char *mountpoint, int *mounted, const char *message)
{
    errno = 0;
    int result = umount(mountpoint);
    CHECK(result == -1 && errno == EBUSY, message);
    if (result == 0)
        *mounted = 0;
}

int main(void)
{
    TEST_START("SyscallGuard final umount and read-only utime behavior");

    char mountpoint[PATH_MAX], missing[PATH_MAX];
    char mounted_file[sizeof(mountpoint) + sizeof("/file")];
    if (test_workspace_path(mountpoint, sizeof(mountpoint), "mnt") != 0 ||
        test_workspace_path(missing, sizeof(missing), "missing") != 0 ||
        mkdir(mountpoint, 0755) != 0) {
        CHECK(0, "create private mountpoint");
        goto done;
    }
    snprintf(mounted_file, sizeof(mounted_file), "%s/file", mountpoint);
    int mounted = 0;

    CHECK_ERR(umount(missing), ENOENT, "umount missing path returns ENOENT");
    char too_long[PATH_MAX + 32];
    memset(too_long, 'm', sizeof(too_long) - 1);
    too_long[sizeof(too_long) - 1] = '\0';
    CHECK_ERR(umount(too_long), ENAMETOOLONG,
              "umount overlong path returns ENAMETOOLONG");

    mounted = mount("none", mountpoint, "tmpfs", 0, NULL) == 0;
    CHECK(mounted, "mount tmpfs fixture");
    if (!mounted)
        goto cleanup;
    int fd = open(mounted_file, O_CREAT | O_RDWR | O_TRUNC, 0644);
    CHECK(fd >= 0, "create file inside mounted fixture");
    if (fd < 0)
        goto cleanup;

    CHECK_RET(ftruncate(fd, 4096), 0, "allocate one page for mapping");
    CHECK_RET(pwrite(fd, "x", 1, 0), 1, "write mapped file contents");
    void *private = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
    void *shared = mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0);
    CHECK(shared != MAP_FAILED && private != MAP_FAILED, "map the file twice");
    CHECK_RET(close(fd), 0, "close mapped file, leaving only the mappings");
    expect_busy(mountpoint, &mounted, "unfaulted mappings keep their mount busy");
    if (shared != MAP_FAILED)
        CHECK_RET(munmap(shared, 4096), 0, "release shared mapping");
    expect_busy(mountpoint, &mounted, "private mapping remains busy after close");
    if (private != MAP_FAILED)
        CHECK_RET(munmap(private, 4096), 0, "release private mapping");
    if (!mounted)
        goto cleanup;

    int pathfd = open(mounted_file, O_PATH | O_CLOEXEC);
    CHECK(pathfd >= 0, "open a path-only descriptor inside the mount");
    expect_busy(mountpoint, &mounted, "path-only descriptor keeps the mount busy");
    if (pathfd >= 0)
        CHECK_RET(close(pathfd), 0, "close path-only descriptor");
    if (!mounted)
        goto cleanup;

    int dirfd = open(mountpoint, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    CHECK(dirfd >= 0, "open the mounted directory");
    expect_busy(mountpoint, &mounted, "directory descriptor keeps the mount busy");
    if (dirfd >= 0)
        CHECK_RET(close(dirfd), 0, "close mounted directory descriptor");
    if (!mounted)
        goto cleanup;

    int old_cwd = open(".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    CHECK(old_cwd >= 0, "capture cwd");
    if (old_cwd < 0)
        goto cleanup;
    int entered = chdir(mountpoint) == 0;
    CHECK(entered, "enter mounted filesystem");
    if (entered)
        expect_busy(mountpoint, &mounted, "umount busy cwd returns EBUSY");
    int restored = !entered || fchdir(old_cwd) == 0;
    CHECK(restored, "leave mounted filesystem");
    CHECK_RET(close(old_cwd), 0, "close saved cwd");
    if (!mounted || !restored || !entered)
        goto cleanup;

    CHECK_RET(mount("none", mountpoint, "tmpfs", MS_REMOUNT | MS_RDONLY, NULL), 0,
              "remount fixture read-only");
    CHECK_ERR(utime(mounted_file, NULL), EROFS,
              "utime on read-only mount returns EROFS");
    int unmounted = umount(mountpoint) == 0;
    CHECK(unmounted, "unmount read-only fixture");
    if (!unmounted)
        goto cleanup;

    mounted = mount("none", mountpoint, "tmpfs", 0, NULL) == 0;
    CHECK(mounted, "mount lazy-detach fixture");
    if (!mounted)
        goto cleanup;
    fd = open(mounted_file, O_CREAT | O_EXCL | O_RDWR, 0600);
    CHECK(fd >= 0, "open file before lazy detachment");
    if (fd >= 0) {
        CHECK_RET(pwrite(fd, "x", 1, 0), 1, "write before lazy detachment");
        int detached = umount2(mountpoint, MNT_DETACH) == 0;
        CHECK(detached, "detach with an open file");
        mounted = !detached;
        CHECK_ERR(access(mounted_file, F_OK), ENOENT, "detached file disappears from the tree");
        char value = 0;
        CHECK(pread(fd, &value, 1, 0) == 1 && value == 'x',
              "open file remains usable after detachment");
        CHECK_RET(close(fd), 0, "close lazy-detach fixture file");
    }

cleanup:
    /* Own the cwd reference, descriptors, mappings and tmpfs; release them before rmdir on failure too. */
    if (mounted)
        CHECK_RET(umount(mountpoint), 0, "release remaining tmpfs fixture");
    CHECK_RET(rmdir(mountpoint), 0, "remove private mountpoint");
done:
    TEST_DONE();
}
