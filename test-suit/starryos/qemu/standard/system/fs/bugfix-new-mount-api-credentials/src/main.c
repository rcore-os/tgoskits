#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <unistd.h>

static int failures;

static void check(int condition, const char *message)
{
    if (condition) {
        printf("PASS: %s\n", message);
        return;
    }

    fprintf(stderr, "FAIL: %s: errno=%d (%s)\n", message, errno,
            strerror(errno));
    failures++;
}

static void check_tmpfs_inode_limit(void)
{
    const char *dir = "/tmp/tmpfs-inode-limit";
    const char *original = "/tmp/tmpfs-inode-limit/original";
    const char *alias = "/tmp/tmpfs-inode-limit/alias";
    const char *next = "/tmp/tmpfs-inode-limit/next";
    if (mkdir(dir, 0700) != 0) {
        check(0, "create tmpfs mount target");
        return;
    }
    int mounted = mount("tmpfs", dir, "tmpfs", 0, "nr_inodes=3");
    check(mounted == 0, "mount tmpfs with a three-inode quota");
    if (mounted != 0) {
        rmdir(dir);
        return;
    }

    int fd = open(original, O_CREAT | O_EXCL | O_WRONLY, 0600);
    check(fd >= 0, "allocate an inode under the tmpfs quota");
    if (fd >= 0) {
        close(fd);
    }
    check(link(original, alias) == 0, "charge the extra hard link");
    struct statvfs usage;
    check(statvfs(dir, &usage) == 0 && usage.f_files == 3 && usage.f_ffree == 0,
          "statvfs reports the exhausted quota");
    errno = 0;
    fd = open(next, O_CREAT | O_EXCL | O_WRONLY, 0600);
    check(fd == -1 && errno == ENOSPC, "reject an inode beyond the quota");
    if (fd >= 0) {
        close(fd);
        unlink(next);
    }
    check(unlink(original) == 0, "remove one of the hard links");
    fd = open(next, O_CREAT | O_EXCL | O_WRONLY, 0600);
    check(fd >= 0, "reuse the released inode quota with the alias alive");
    if (fd >= 0) {
        close(fd);
    }
    check(unlink(alias) == 0 && unlink(next) == 0, "remove tmpfs quota test files");
    check(umount(dir) == 0 && rmdir(dir) == 0, "unmount the quota test tmpfs");
}

int main(void)
{
    check_tmpfs_inode_limit();
    if (failures != 0) {
        fprintf(stderr, "STARRY_NEW_MOUNT_API_CREDENTIALS_FAILED: %d checks\n",
                failures);
        return 1;
    }

    puts("STARRY_NEW_MOUNT_API_CREDENTIALS_PASSED");
    return 0;
}
