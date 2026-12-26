#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <sys/statvfs.h>
#include <unistd.h>

/* Linux include/linux/statfs.h; not exposed by libc's statvfs headers. */
#define STATFS_VALID 0x20

static int passed;
static int failed;

static void expect_true(int condition, const char *name)
{
    if (condition) {
        printf("PASS: %s\n", name);
        passed++;
        return;
    }
    printf("FAIL: %s: errno=%d (%s)\n", name, errno, strerror(errno));
    failed++;
}

/* The path and descriptor must observe one published root geometry, including
 * when boot preparation has expanded the underlying ext4 filesystem. */
static void verify_root_filesystem_statistics(void)
{
    struct statfs by_path, by_fd;
    int root_fd = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    expect_true(root_fd >= 0, "open root directory fd");
    if (root_fd < 0) {
        return;
    }
    long path_result = syscall(SYS_statfs, "/", &by_path);
    expect_true(path_result == 0, "statfs reports root filesystem");
    long fd_result = syscall(SYS_fstatfs, root_fd, &by_fd);
    expect_true(fd_result == 0, "fstatfs reports root filesystem");
    CHECK_CLEANUP(close(root_fd) == 0, "close root directory fd");
    if (path_result != 0 || fd_result != 0) {
        return;
    }
    expect_true(by_path.f_flags & STATFS_VALID, "root statfs sets ST_VALID");
    expect_true(by_fd.f_flags & STATFS_VALID, "root fstatfs sets ST_VALID");
    expect_true(by_path.f_type == by_fd.f_type
                && by_path.f_bsize == by_fd.f_bsize
                && by_path.f_blocks == by_fd.f_blocks,
                "root path and fd report the same geometry");
    /* Free counters are independent snapshots; another process may allocate
     * between these calls without changing the published filesystem geometry. */
    expect_true(by_path.f_bsize > 0 && by_path.f_blocks > 0
                && by_path.f_bfree <= by_path.f_blocks
                && by_path.f_bavail <= by_path.f_bfree,
                "root filesystem capacity is consistent");
    expect_true(by_fd.f_bsize > 0 && by_fd.f_blocks > 0
                && by_fd.f_bfree <= by_fd.f_blocks
                && by_fd.f_bavail <= by_fd.f_bfree,
                "root fd capacity is consistent");
    if (by_path.f_bsize <= 0 || by_path.f_blocks > UINT64_MAX / (uint64_t)by_path.f_bsize) {
        expect_true(0, "root filesystem byte size is representable");
        return;
    }
    const uint64_t capacity = (uint64_t)by_path.f_blocks * (uint64_t)by_path.f_bsize;
    printf("STARRY_ROOT_STATFS_BYTES=%llu\n", (unsigned long long)capacity);
    const char *expected = getenv("STARRY_ROOT_EXPECTED_BYTES");
    if (expected != NULL) {
        char *end;
        errno = 0;
        unsigned long long target = strtoull(expected, &end, 10);
        expect_true(errno == 0 && *expected != '\0' && *end == '\0'
                    && target > 0 && capacity == target,
                    "boot growth publishes the enlarged root capacity");
    }
}

static void verify_readonly_mount_flags(const char *path)
{
    errno = 0;
    if (mount("tmpfs", path, "tmpfs", MS_RDONLY | MS_NOSUID, NULL) != 0) {
        expect_true(0, "mount read-only tmpfs with nosuid");
        return;
    }

    struct statfs filesystem;
    const unsigned long required = STATFS_VALID | ST_RDONLY | ST_NOSUID;
    long result = syscall(SYS_statfs, path, &filesystem);
    expect_true(result == 0 && ((unsigned long)filesystem.f_flags & required) == required,
                "statfs reports ST_VALID alongside ST_RDONLY and ST_NOSUID");
    CHECK_CLEANUP(umount(path) == 0, "unmount read-only tmpfs");
}

int main(void)
{
    char directory_path[PATH_MAX];

    printf("=== bugfix-fstatvfs-directory ===\n");
    TEST_START("fstatvfs-directory");
    verify_root_filesystem_statistics();
    /* Own the mountpoint and tmpfs; unmount before removing the directory even on failure. */
    if (test_workspace_path(directory_path, sizeof(directory_path), "statvfs") != 0
        || mkdir(directory_path, 0700) != 0) {
        expect_true(0, "create tmpfs mountpoint");
    } else {
        verify_readonly_mount_flags(directory_path);
        CHECK_CLEANUP(rmdir(directory_path) == 0, "remove tmpfs mountpoint");
    }

    printf("=== Results: %d passed, %d failed ===\n", passed, failed);
    if (failed == 0 && __cleanup_failure == 0) {
        puts("STARRY_FSTATVFS_DIRECTORY_PASSED");
        puts("STARRY_GROUPED_TEST_PASSED: bugfix-fstatvfs-directory");
        return EXIT_SUCCESS;
    }
    puts("STARRY_GROUPED_TEST_FAILED: bugfix-fstatvfs-directory");
    return __cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : EXIT_FAILURE;
}
