#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <unistd.h>

int main(void)
{
    TEST_START("ramfs-stat-blocks");

    char base[PATH_MAX];
    char ramfs_mount[PATH_MAX];
    char tmpfs_mount[PATH_MAX];
    char ramfs_file[PATH_MAX];
    char tmpfs_file[PATH_MAX];
    char ramfs_dir_path[PATH_MAX];
    char ramfs_symlink_path[PATH_MAX];

    int base_ready = 0;
    int ramfs_mount_dir = 0;
    int tmpfs_mount_dir = 0;
    int ramfs_mounted = 0;
    int tmpfs_mounted = 0;
    int ramfs_file_created = 0;
    int tmpfs_file_created = 0;
    int ramfs_dir_created = 0;
    int ramfs_symlink_created = 0;
    int fd = -1;

    struct stat st;
    char page[4096];
    char buf[2];

    if (test_workspace_path(base, sizeof(base), "ramfs-stat-blocks") != 0) {
        CHECK(0, "get test workspace path");
        TEST_DONE();
    }
    CHECK(1, "get test workspace path");

    if (mkdir(base, 0755) != 0) {
        CHECK(0, "create test base directory");
        TEST_DONE();
    }
    base_ready = 1;
    CHECK(1, "create test base directory");

    snprintf(ramfs_mount, sizeof(ramfs_mount), "%s/ramfs-mount", base);
    snprintf(tmpfs_mount, sizeof(tmpfs_mount), "%s/tmpfs-mount", base);
    snprintf(ramfs_file, sizeof(ramfs_file), "%s/ramfs-file", ramfs_mount);
    snprintf(tmpfs_file, sizeof(tmpfs_file), "%s/tmpfs-file", tmpfs_mount);
    snprintf(ramfs_dir_path, sizeof(ramfs_dir_path), "%s/ramfs-dir", ramfs_mount);
    snprintf(ramfs_symlink_path, sizeof(ramfs_symlink_path), "%s/ramfs-symlink", ramfs_mount);

    if (mkdir(ramfs_mount, 0755) == 0) {
        ramfs_mount_dir = 1;
    }
    CHECK(ramfs_mount_dir, "create ramfs mount point");
    if (mkdir(tmpfs_mount, 0755) == 0) {
        tmpfs_mount_dir = 1;
    }
    CHECK(tmpfs_mount_dir, "create tmpfs mount point");
    if (!ramfs_mount_dir || !tmpfs_mount_dir) {
        goto cleanup;
    }

    if (mount("ramfs", ramfs_mount, "ramfs", 0, NULL) == 0) {
        ramfs_mounted = 1;
    }
    CHECK(ramfs_mounted, "mount ramfs");
    if (!ramfs_mounted) {
        goto cleanup;
    }

    if (mount("tmpfs", tmpfs_mount, "tmpfs", 0, NULL) == 0) {
        tmpfs_mounted = 1;
    }
    CHECK(tmpfs_mounted, "mount tmpfs");
    if (!tmpfs_mounted) {
        goto cleanup;
    }

    memset(page, 'a', sizeof(page));

    /* Empty ramfs file reports no allocated blocks. */
    fd = open(ramfs_file, O_CREAT | O_RDWR, 0644);
    if (fd >= 0) {
        ramfs_file_created = 1;
    }
    CHECK(fd >= 0, "create ramfs empty file");
    if (fd < 0) {
        goto cleanup;
    }
    CHECK(fstat(fd, &st) == 0, "stat ramfs empty file");
    CHECK(st.st_blocks == 0, "ramfs empty file st_blocks == 0");
    CHECK(close(fd) == 0, "close ramfs empty file");
    fd = -1;

    /* Dense writes: one 4 KiB page per started page. */
    fd = open(ramfs_file, O_WRONLY | O_TRUNC, 0644);
    CHECK(fd >= 0, "open ramfs 1-byte file for write");
    if (fd < 0) {
        goto cleanup;
    }
    CHECK(write(fd, "x", 1) == 1, "write 1 byte to ramfs file");
    CHECK(close(fd) == 0, "close ramfs 1-byte file");
    fd = -1;
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs 1-byte file");
    CHECK(st.st_blocks == 8, "ramfs 1-byte file st_blocks == 8");

    fd = open(ramfs_file, O_RDONLY);
    CHECK(fd >= 0, "open ramfs 1-byte file for read");
    if (fd >= 0) {
        CHECK(read(fd, buf, sizeof(buf)) == 1, "read 1 byte from ramfs file");
        CHECK(buf[0] == 'x', "verify ramfs 1-byte file content");
        CHECK(close(fd) == 0, "close ramfs 1-byte file for read");
        fd = -1;
    }

    fd = open(ramfs_file, O_WRONLY | O_TRUNC, 0644);
    CHECK(fd >= 0, "open ramfs 4096-byte file for write");
    if (fd < 0) {
        goto cleanup;
    }
    CHECK(write(fd, page, sizeof(page)) == (ssize_t)sizeof(page),
          "write 4096 bytes to ramfs file");
    CHECK(close(fd) == 0, "close ramfs 4096-byte file");
    fd = -1;
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs 4096-byte file");
    CHECK(st.st_blocks == 8, "ramfs 4096-byte file st_blocks == 8");

    fd = open(ramfs_file, O_WRONLY | O_TRUNC, 0644);
    CHECK(fd >= 0, "open ramfs 4097-byte file for write");
    if (fd < 0) {
        goto cleanup;
    }
    CHECK(write(fd, page, sizeof(page)) == (ssize_t)sizeof(page),
          "write first 4096 bytes");
    CHECK(write(fd, "x", 1) == 1, "write 1 more byte");
    CHECK(close(fd) == 0, "close ramfs 4097-byte file");
    fd = -1;
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs 4097-byte file");
    CHECK(st.st_blocks == 16, "ramfs 4097-byte file st_blocks == 16");

    /* Truncating releases the backing pages; rewriting allocates them again. */
    fd = open(ramfs_file, O_WRONLY);
    CHECK(fd >= 0, "open ramfs file for truncation");
    if (fd < 0) {
        goto cleanup;
    }
    CHECK(ftruncate(fd, 0) == 0, "truncate ramfs file to 0");
    CHECK(close(fd) == 0, "close ramfs file after truncation");
    fd = -1;
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs file after truncation");
    CHECK(st.st_blocks == 0, "ramfs truncated file st_blocks == 0");

    fd = open(ramfs_file, O_WRONLY | O_TRUNC, 0644);
    CHECK(fd >= 0, "open ramfs file for rewrite");
    if (fd < 0) {
        goto cleanup;
    }
    CHECK(write(fd, "y", 1) == 1, "rewrite 1 byte to ramfs file");
    CHECK(close(fd) == 0, "close ramfs rewritten file");
    fd = -1;
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs rewritten file");
    CHECK(st.st_blocks == 8, "ramfs rewritten file st_blocks == 8");

    /* Growing past EOF without touching pages keeps blocks at zero. */
    fd = open(ramfs_file, O_WRONLY | O_TRUNC, 0644);
    CHECK(fd >= 0, "open ramfs file for sparse growth");
    if (fd < 0) {
        goto cleanup;
    }
    CHECK(ftruncate(fd, 8192) == 0, "grow sparse ramfs file to 8192 bytes");
    CHECK(close(fd) == 0, "close sparse ramfs file");
    fd = -1;
    CHECK(stat(ramfs_file, &st) == 0, "stat sparse ramfs file");
    CHECK(st.st_size == (off_t)8192, "sparse ramfs file st_size == 8192");
    CHECK(st.st_blocks == 0, "sparse-only ramfs file st_blocks == 0");

    /* A single write in the hole allocates only the touched page. */
    fd = open(ramfs_file, O_WRONLY);
    CHECK(fd >= 0, "open sparse ramfs file for hole write");
    if (fd < 0) {
        goto cleanup;
    }
    CHECK(lseek(fd, (off_t)8192, SEEK_SET) == (off_t)8192, "seek to sparse hole");
    CHECK(write(fd, "z", 1) == 1, "write 1 byte into sparse hole");
    CHECK(close(fd) == 0, "close ramfs file after hole write");
    fd = -1;
    CHECK(stat(ramfs_file, &st) == 0, "stat sparse hole ramfs file");
    CHECK(st.st_size == (off_t)8193, "sparse hole ramfs file st_size == 8193");
    CHECK(st.st_blocks == 8, "sparse hole ramfs file st_blocks == 8");

    /* Truncating below the allocated page releases it. */
    fd = open(ramfs_file, O_WRONLY);
    CHECK(fd >= 0, "open ramfs file for partial truncation");
    if (fd < 0) {
        goto cleanup;
    }
    CHECK(ftruncate(fd, 4096) == 0, "truncate ramfs file to 4096 bytes");
    CHECK(close(fd) == 0, "close ramfs file after partial truncation");
    fd = -1;
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs file after partial truncation");
    CHECK(st.st_size == (off_t)4096, "truncated ramfs file st_size == 4096");
    CHECK(st.st_blocks == 0, "truncated ramfs file releases st_blocks");

    if (mkdir(ramfs_dir_path, 0755) == 0) {
        ramfs_dir_created = 1;
    }
    CHECK(ramfs_dir_created, "create ramfs directory");
    if (ramfs_dir_created) {
        CHECK(stat(ramfs_dir_path, &st) == 0, "stat ramfs directory");
        CHECK(st.st_blocks == 0, "ramfs directory st_blocks == 0");
    }

    if (symlink("/nonexistent", ramfs_symlink_path) == 0) {
        ramfs_symlink_created = 1;
    }
    CHECK(ramfs_symlink_created, "create ramfs symlink");
    if (ramfs_symlink_created) {
        CHECK(lstat(ramfs_symlink_path, &st) == 0, "lstat ramfs symlink");
        CHECK(st.st_blocks == 0, "ramfs symlink st_blocks == 0");
    }

    fd = open(tmpfs_file, O_CREAT | O_RDWR, 0644);
    if (fd >= 0) {
        tmpfs_file_created = 1;
    }
    CHECK(fd >= 0, "create tmpfs file");
    if (fd >= 0) {
        CHECK(write(fd, page, sizeof(page)) == (ssize_t)sizeof(page),
              "write 4096 bytes to tmpfs file");
        CHECK(close(fd) == 0, "close tmpfs file");
        fd = -1;
        CHECK(stat(tmpfs_file, &st) == 0, "stat tmpfs file");
        CHECK(st.st_blocks == 0, "tmpfs file st_blocks == 0");
    }

cleanup:
    if (fd >= 0) {
        close(fd);
    }
    if (tmpfs_file_created) {
        CHECK_CLEANUP(unlink(tmpfs_file) == 0, "remove tmpfs file");
    }
    if (ramfs_symlink_created) {
        CHECK_CLEANUP(unlink(ramfs_symlink_path) == 0, "remove ramfs symlink");
    }
    if (ramfs_dir_created) {
        CHECK_CLEANUP(rmdir(ramfs_dir_path) == 0, "remove ramfs directory");
    }
    if (ramfs_file_created) {
        CHECK_CLEANUP(unlink(ramfs_file) == 0, "remove ramfs file");
    }
    if (tmpfs_mounted) {
        CHECK_CLEANUP(umount(tmpfs_mount) == 0, "unmount tmpfs");
    }
    if (ramfs_mounted) {
        CHECK_CLEANUP(umount(ramfs_mount) == 0, "unmount ramfs");
    }
    if (tmpfs_mount_dir) {
        CHECK_CLEANUP(rmdir(tmpfs_mount) == 0, "remove tmpfs mount point");
    }
    if (ramfs_mount_dir) {
        CHECK_CLEANUP(rmdir(ramfs_mount) == 0, "remove ramfs mount point");
    }
    if (base_ready) {
        CHECK_CLEANUP(rmdir(base) == 0, "remove test base directory");
    }

    TEST_DONE();
}
