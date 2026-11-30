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

int main(void)
{
    TEST_START("SyscallGuard final umount and read-only utime behavior");

    char base[PATH_MAX];
    char mountpoint[PATH_MAX];
    char mounted_file[PATH_MAX];
    snprintf(base, sizeof(base), "/tmp/syscallguard-final-mount-%ld", (long)getpid());
    int ret = snprintf(mountpoint, sizeof(mountpoint), "%s/mnt", base);
    CHECK(ret > 0 && (size_t)ret < sizeof(mountpoint), "build mountpoint path");
    ret = snprintf(mounted_file, sizeof(mounted_file), "%s/file", mountpoint);
    CHECK(ret > 0 && (size_t)ret < sizeof(mounted_file), "build mounted file path");
    mkdir(base, 0755);
    mkdir(mountpoint, 0755);

    CHECK_ERR(umount("/tmp/syscallguard-final-does-not-exist"), ENOENT,
              "umount missing path returns ENOENT");
    char too_long[PATH_MAX + 32];
    memset(too_long, 'm', sizeof(too_long) - 1);
    too_long[sizeof(too_long) - 1] = '\0';
    CHECK_ERR(umount(too_long), ENAMETOOLONG,
              "umount overlong path returns ENAMETOOLONG");

    CHECK_RET(mount("none", mountpoint, "tmpfs", 0, NULL), 0,
              "mount tmpfs fixture");
    int fd = open(mounted_file, O_CREAT | O_RDWR | O_TRUNC, 0644);
    CHECK(fd >= 0, "create file inside mounted fixture");
    if (fd >= 0) {
        CHECK_RET(ftruncate(fd, 4096), 0, "allocate one page for mapping");
        CHECK_RET(pwrite(fd, "x", 1, 0), 1, "write mapped file contents");
        void *shared = mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0);
        void *private = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
        CHECK(shared != MAP_FAILED && private != MAP_FAILED, "map the file twice");
        close(fd);
        CHECK_ERR(umount(mountpoint), EBUSY, "unfaulted mappings keep their mount busy");
        if (shared != MAP_FAILED)
            CHECK_RET(munmap(shared, 4096), 0, "release shared mapping");
        CHECK_ERR(umount(mountpoint), EBUSY, "private mapping remains busy after close");
        if (private != MAP_FAILED)
            CHECK_RET(munmap(private, 4096), 0, "release private mapping");
    }

    int pathfd = open(mounted_file, O_PATH | O_CLOEXEC);
    CHECK(pathfd >= 0, "open a path-only descriptor inside the mount");
    CHECK_ERR(umount(mountpoint), EBUSY, "path-only descriptor keeps the mount busy");
    if (pathfd >= 0)
        close(pathfd);

    int dirfd = open(mountpoint, O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    CHECK(dirfd >= 0, "open the mounted directory");
    CHECK_ERR(umount(mountpoint), EBUSY, "directory descriptor keeps the mount busy");
    if (dirfd >= 0)
        close(dirfd);

    char old_cwd[PATH_MAX];
    CHECK(getcwd(old_cwd, sizeof(old_cwd)) != NULL, "capture cwd");
    CHECK_RET(chdir(mountpoint), 0, "enter mounted filesystem");
    CHECK_ERR(umount(mountpoint), EBUSY, "umount busy cwd returns EBUSY");
    CHECK_RET(chdir(old_cwd), 0, "leave mounted filesystem");

    CHECK_RET(mount("none", mountpoint, "tmpfs", MS_REMOUNT | MS_RDONLY, NULL), 0,
              "remount fixture read-only");
    CHECK_ERR(utime(mounted_file, NULL), EROFS,
              "utime on read-only mount returns EROFS");
    CHECK_RET(umount(mountpoint), 0, "unmount read-only fixture");

    CHECK_RET(mount("none", mountpoint, "tmpfs", 0, NULL), 0, "mount lazy-detach fixture");
    fd = open(mounted_file, O_CREAT | O_EXCL | O_RDWR, 0600);
    CHECK(fd >= 0, "open file before lazy detachment");
    if (fd >= 0) {
        CHECK_RET(pwrite(fd, "x", 1, 0), 1, "write before lazy detachment");
        CHECK_RET(umount2(mountpoint, MNT_DETACH), 0, "detach with an open file");
        CHECK_ERR(access(mounted_file, F_OK), ENOENT, "detached file disappears from the tree");
        char value = 0;
        CHECK(pread(fd, &value, 1, 0) == 1 && value == 'x',
              "open file remains usable after detachment");
        close(fd);
    }

    rmdir(mountpoint);
    rmdir(base);
    TEST_DONE();
}
