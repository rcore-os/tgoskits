// SPDX-License-Identifier: GPL-2.0-only
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/xattr.h>
#include <unistd.h>

#include "image.h"

#define LOOP_SET_FD 0x4C00
#define LOOP_CLR_FD 0x4C01
#define SQUASHFS_MAGIC 0x73717368

/* A 32-byte buffer fits exactly one of the fixture's directory records. */
static int check_directory(int fd)
{
    static const char *names[] = {".", "..", "hardlink", "sub", "symlink"};
    struct dirent entry;
    off_t resume = 0;
    for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); ++i) {
        long length = syscall(SYS_getdents64, fd, &entry, 32);
        if (length <= 0 || length != entry.d_reclen || strcmp(entry.d_name, names[i]) != 0)
            return 20;
        if (i == 2)
            resume = entry.d_off;
    }
    if (syscall(SYS_getdents64, fd, &entry, 32) != 0 ||
        lseek(fd, resume, SEEK_SET) != resume ||
        syscall(SYS_getdents64, fd, &entry, 32) <= 0 || strcmp(entry.d_name, "sub") != 0)
        return 21;
    return 0;
}

static int verify(const char *mountpoint, int source_readonly, int loopfd)
{
    struct statfs stats;
    char path[128];
    struct stat file, hardlink;
    char attr[8];
    unsigned char bytes[160];

    if (statfs(mountpoint, &stats) != 0 || stats.f_type != SQUASHFS_MAGIC)
        return 1;
    int dirfd = open(mountpoint, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (dirfd < 0)
        return 22;
    int result = check_directory(dirfd);
    close(dirfd);
    if (result != 0)
        return result;
    snprintf(path, sizeof(path), "%s/sub/data", mountpoint);
    if (stat(path, &file) != 0 || file.st_size != 5000 || file.st_nlink != 2 ||
        getxattr(path, "user.marker", attr, sizeof(attr)) != 6 ||
        memcmp(attr, "starry", 6) != 0)
        return 2;
    snprintf(path, sizeof(path), "%s/hardlink", mountpoint);
    if (stat(path, &hardlink) != 0 || hardlink.st_ino != file.st_ino)
        return 3;
    snprintf(path, sizeof(path), "%s/symlink", mountpoint);
    if (readlink(path, attr, sizeof(attr)) != 8 || memcmp(attr, "sub/data", 8) != 0)
        return 4;
    int filefd = open(path, O_RDONLY | O_CLOEXEC);
    if (filefd < 0)
        return 5;
    ssize_t size = pread(filefd, bytes, sizeof(bytes), 4040);
    close(filefd);
    if (size != (ssize_t)sizeof(bytes))
        return 6;
    for (size_t i = 0; i < sizeof(bytes); ++i)
        if (bytes[i] != (4040 + i) % 19 + 'A')
            return 7;

    int readonly = source_readonly ? 0 : 1;
    if (syscall(SYS_ioctl, loopfd, BLKROSET, &readonly) != 0)
        return 14;
    if (!source_readonly) {
        errno = 0;
        if (syscall(SYS_mount, NULL, mountpoint, NULL, MS_REMOUNT, NULL) != -1 ||
            errno != EACCES)
            return 15;
        if (statfs(mountpoint, &stats) != 0 || (stats.f_flags & ST_RDONLY) == 0)
            return 16;
        readonly = 0;
        if (syscall(SYS_ioctl, loopfd, BLKROSET, &readonly) != 0)
            return 17;
    }

    errno = 0;
    long remount = syscall(SYS_mount, NULL, mountpoint, NULL, MS_REMOUNT, NULL);
    if (source_readonly ? (remount != -1 || errno != EACCES) : remount != 0)
        return 12;
    if (statfs(mountpoint, &stats) != 0 || (stats.f_flags & ST_RDONLY) == 0)
        return 13;

    snprintf(path, sizeof(path), "%s/new-file", mountpoint);
    int writefd = open(path, O_WRONLY | O_CREAT | O_CLOEXEC, 0600);
    if (writefd >= 0) {
        close(writefd);
        return 8;
    }
    return errno == EROFS ? 0 : 9;
}

static int check_image(const unsigned char *image, size_t size, int source_readonly)
{
    const char *loop = "/dev/loop15";
    char backing_path[] = "/tmp/squashfs-image-XXXXXX";
    char mountpoint[] = "/tmp/squashfs-mount-XXXXXX";
    int backing = mkstemp(backing_path);
    int loopfd = -1, readonly_backing = -1;
    int result = 1;

    if (backing < 0)
        goto out;
    /* The embedded fixture omits the producer's zero-filled block padding. */
    off_t padded_size = (off_t)((size + 4095) / 4096 * 4096);
    if (write(backing, image, size) != (ssize_t)size ||
        ftruncate(backing, padded_size) != 0 || !mkdtemp(mountpoint))
        goto out;
    readonly_backing = open(backing_path, O_RDONLY | O_CLOEXEC);
    if (readonly_backing < 0)
        goto remove_mountpoint;
    loopfd = open(loop, O_RDWR | O_CLOEXEC);
    if (loopfd < 0 || ioctl(loopfd, LOOP_SET_FD, source_readonly ? readonly_backing : backing) != 0)
        goto remove_mountpoint;
    if (source_readonly) {
        errno = 0;
        long rejected = syscall(SYS_mount, loop, mountpoint, "squashfs", 0, NULL);
        if (rejected != -1 || errno != EACCES) {
            if (rejected == 0)
                umount(mountpoint);
            result = 18;
            goto clear_loop;
        }
        struct statfs unchanged;
        if (statfs(mountpoint, &unchanged) != 0 || unchanged.f_type == SQUASHFS_MAGIC) {
            result = 19;
            goto clear_loop;
        }
    }
    unsigned long flags = source_readonly ? MS_RDONLY : 0;
    if (syscall(SYS_mount, loop, mountpoint, "squashfs", flags, NULL) == 0) {
        result = verify(mountpoint, source_readonly, loopfd);
        if (umount(mountpoint) != 0)
            result = 10;
    }
clear_loop:
    if (ioctl(loopfd, LOOP_CLR_FD, 0) != 0)
        result = 11;
remove_mountpoint:
    rmdir(mountpoint);
out:
    if (loopfd >= 0)
        close(loopfd);
    if (readonly_backing >= 0)
        close(readonly_backing);
    if (backing >= 0)
        close(backing);
    unlink(backing_path);
    if (result != 0) {
        fprintf(stderr, "FAIL: SquashFS loop verification step %d, errno=%d\n", result, errno);
        return 1;
    }
    return 0;
}

int main(void)
{
    if (check_image(xz_image, sizeof(xz_image), 1) != 0 ||
        check_image(lzo_image, sizeof(lzo_image), 0) != 0 ||
        check_image(xz_options_image, sizeof(xz_options_image), 1) != 0)
        return 1;
    puts("PASS: SquashFS loop reads XZ and LZO data, metadata, links, xattrs, and fragments");
    return 0;
}
