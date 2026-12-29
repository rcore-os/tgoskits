#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>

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
    char dir[PATH_MAX];
    char original[sizeof(dir) + sizeof("/original")];
    char alias[sizeof(dir) + sizeof("/alias")];
    char next[sizeof(dir) + sizeof("/next")];
    if (test_workspace_path(dir, sizeof(dir), "inode-limit") != 0 || mkdir(dir, 0700) != 0) {
        check(0, "create tmpfs mount target");
        return;
    }
    snprintf(original, sizeof(original), "%s/original", dir);
    snprintf(alias, sizeof(alias), "%s/alias", dir);
    snprintf(next, sizeof(next), "%s/next", dir);

    /* Own the quota tmpfs and its files; close/unlink, unmount, then rmdir on either outcome. */
    int mounted = mount("tmpfs", dir, "tmpfs", 0, "nr_inodes=3");
    check(mounted == 0, "mount tmpfs with a three-inode quota");
    if (mounted != 0)
        goto remove_directory;

    int fd = open(original, O_CREAT | O_EXCL | O_WRONLY, 0600);
    check(fd >= 0, "allocate an inode under the tmpfs quota");
    int original_exists = fd >= 0;
    int linked = 0, next_exists = 0;
    if (!original_exists)
        goto cleanup;
    CHECK_CLEANUP(close(fd) == 0, "close original inode");
    linked = link(original, alias) == 0;
    check(linked, "charge the extra hard link");
    if (!linked)
        goto cleanup;
    struct statvfs usage;
    check(statvfs(dir, &usage) == 0 && usage.f_files == 3 && usage.f_ffree == 0,
          "statvfs reports the exhausted quota");
    errno = 0;
    fd = open(next, O_CREAT | O_EXCL | O_WRONLY, 0600);
    check(fd == -1 && errno == ENOSPC, "reject an inode beyond the quota");
    next_exists = fd >= 0;
    if (next_exists) {
        CHECK_CLEANUP(close(fd) == 0, "close unexpectedly allocated inode");
        int removed = unlink(next) == 0;
        CHECK_CLEANUP(removed, "remove unexpectedly allocated inode");
        next_exists = !removed;
        if (next_exists)
            goto cleanup;
    }
    int removed = unlink(original) == 0;
    check(removed, "remove one of the hard links");
    original_exists = !removed;
    if (!removed)
        goto cleanup;
    fd = open(next, O_CREAT | O_EXCL | O_WRONLY, 0600);
    check(fd >= 0, "reuse the released inode quota with the alias alive");
    if (fd >= 0) {
        next_exists = 1;
        CHECK_CLEANUP(close(fd) == 0, "close reused inode");
    }
cleanup:
    if (next_exists)
        CHECK_CLEANUP(unlink(next) == 0, "remove quota test inode");
    if (linked)
        CHECK_CLEANUP(unlink(alias) == 0, "remove quota test alias");
    if (original_exists)
        CHECK_CLEANUP(unlink(original) == 0, "remove remaining original inode");
    CHECK_CLEANUP(umount(dir) == 0, "unmount the quota test tmpfs");
remove_directory:
    CHECK_CLEANUP(rmdir(dir) == 0, "remove the quota mountpoint");
}

int main(void)
{
    TEST_START("new-mount-api-credentials");
    check_tmpfs_inode_limit();
    if (failures != 0 || __cleanup_failure != 0) {
        fprintf(stderr, "STARRY_NEW_MOUNT_API_CREDENTIALS_FAILED: %d checks\n",
                failures);
        return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : STARRY_TEST_STATUS_FAIL;
    }

    puts("STARRY_NEW_MOUNT_API_CREDENTIALS_PASSED");
    return 0;
}
