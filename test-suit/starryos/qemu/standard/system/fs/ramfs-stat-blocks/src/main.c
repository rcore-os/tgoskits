#define _GNU_SOURCE
#include "test_framework.h"
#include <limits.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#define RAMFS_MOUNT "ramfs"
#define TMPFS_MOUNT "tmpfs"

int main(void)
{
    TEST_START("ramfs-stat-blocks");
    
    char base[PATH_MAX];
    char ramfs_dir[PATH_MAX];
    char tmpfs_dir[PATH_MAX];
    char ramfs_mount[PATH_MAX];
    char tmpfs_mount[PATH_MAX];
    char ramfs_file[PATH_MAX];
    char tmpfs_file[PATH_MAX];
    
    // Create workspace directories
    CHECK(test_workspace_path(base, sizeof(base), "ramfs-stat-blocks") == 0,
          "get test workspace path");

    CHECK(mkdir(base, 0755) == 0 || errno == EEXIST, "create test base directory");

    snprintf(ramfs_dir, sizeof(ramfs_dir), "%s/ramfs", base);
    snprintf(tmpfs_dir, sizeof(tmpfs_dir), "%s/tmpfs", base);
    snprintf(ramfs_mount, sizeof(ramfs_mount), "%s/ramfs-mount", base);
    snprintf(tmpfs_mount, sizeof(tmpfs_mount), "%s/tmpfs-mount", base);
    snprintf(ramfs_file, sizeof(ramfs_file), "%s/ramfs-file", ramfs_mount);
    snprintf(tmpfs_file, sizeof(tmpfs_file), "%s/tmpfs-file", tmpfs_mount);
    
    // Create directories
    CHECK(mkdir(ramfs_dir, 0755) == 0, "create ramfs directory");
    CHECK(mkdir(tmpfs_dir, 0755) == 0, "create tmpfs directory");
    CHECK(mkdir(ramfs_mount, 0755) == 0, "create ramfs mount point");
    CHECK(mkdir(tmpfs_mount, 0755) == 0, "create tmpfs mount point");
    
    // Mount ramfs
    CHECK(mount("ramfs", ramfs_mount, "ramfs", 0, NULL) == 0,
          "mount ramfs");
    
    // Mount tmpfs
    CHECK(mount("tmpfs", tmpfs_mount, "tmpfs", 0, NULL) == 0,
          "mount tmpfs");
    
    // Test 1: ramfs empty file -> st_blocks == 0
    int fd = open(ramfs_file, O_CREAT | O_RDWR, 0644);
    CHECK(fd >= 0, "create ramfs empty file");
    struct stat st;
    CHECK(fstat(fd, &st) == 0, "stat ramfs empty file");
    CHECK(st.st_blocks == 0, "ramfs empty file st_blocks == 0");
    CHECK(close(fd) == 0, "close ramfs empty file");
    
    // Test 2: ramfs 1 byte file -> st_blocks == 8
    fd = open(ramfs_file, O_WRONLY | O_TRUNC, 0644);
    CHECK(fd >= 0, "open ramfs 1-byte file for write");
    CHECK(write(fd, "x", 1) == 1, "write 1 byte to ramfs file");
    CHECK(close(fd) == 0, "close ramfs 1-byte file");
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs 1-byte file");
    CHECK(st.st_blocks == 8, "ramfs 1-byte file st_blocks == 8");
    
    // Verify content
    fd = open(ramfs_file, O_RDONLY);
    CHECK(fd >= 0, "open ramfs 1-byte file for read");
    char buf[2];
    CHECK(read(fd, buf, sizeof(buf)) == 1, "read 1 byte from ramfs file");
    CHECK(buf[0] == 'x', "verify ramfs 1-byte file content");
    CHECK(close(fd) == 0, "close ramfs 1-byte file for read");
    
    // Test 3: ramfs 4096 bytes file -> st_blocks == 8
    fd = open(ramfs_file, O_WRONLY | O_TRUNC, 0644);
    CHECK(fd >= 0, "open ramfs 4096-byte file for write");
    char page[4096];
    memset(page, 'a', sizeof(page));
    CHECK(write(fd, page, sizeof(page)) == sizeof(page), "write 4096 bytes to ramfs file");
    CHECK(close(fd) == 0, "close ramfs 4096-byte file");
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs 4096-byte file");
    CHECK(st.st_blocks == 8, "ramfs 4096-byte file st_blocks == 8");
    
    // Test 4: ramfs 4097 bytes file -> st_blocks == 16
    fd = open(ramfs_file, O_WRONLY | O_TRUNC, 0644);
    CHECK(fd >= 0, "open ramfs 4097-byte file for write");
    CHECK(write(fd, page, sizeof(page)) == sizeof(page), "write first 4096 bytes");
    CHECK(write(fd, "x", 1) == 1, "write 1 more byte");
    CHECK(close(fd) == 0, "close ramfs 4097-byte file");
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs 4097-byte file");
    CHECK(st.st_blocks == 16, "ramfs 4097-byte file st_blocks == 16");
    
    // Test 5: ramfs truncate back to 0 -> st_blocks == 0
    fd = open(ramfs_file, O_WRONLY);
    CHECK(fd >= 0, "open ramfs file for truncation");
    CHECK(ftruncate(fd, 0) == 0, "truncate ramfs file to 0");
    CHECK(close(fd) == 0, "close ramfs file after truncation");
    CHECK(stat(ramfs_file, &st) == 0, "stat ramfs file after truncation");
    CHECK(st.st_blocks == 0, "ramfs truncated file st_blocks == 0");
    
    // Test 6: ramfs directory -> st_blocks == 0
    char ramfs_dir_path[PATH_MAX];
    snprintf(ramfs_dir_path, sizeof(ramfs_dir_path), "%s/ramfs-dir", ramfs_mount);
    CHECK(mkdir(ramfs_dir_path, 0755) == 0, "create ramfs directory");
    CHECK(stat(ramfs_dir_path, &st) == 0, "stat ramfs directory");
    CHECK(st.st_blocks == 0, "ramfs directory st_blocks == 0");
    
    // Test 7: ramfs symlink -> st_blocks == 0
    char ramfs_symlink_path[PATH_MAX];
    snprintf(ramfs_symlink_path, sizeof(ramfs_symlink_path), "%s/ramfs-symlink", ramfs_mount);
    CHECK(symlink("/nonexistent", ramfs_symlink_path) == 0, "create ramfs symlink");
    CHECK(lstat(ramfs_symlink_path, &st) == 0, "lstat ramfs symlink");
    CHECK(st.st_blocks == 0, "ramfs symlink st_blocks == 0");
    
    // Test 8: tmpfs 4096 bytes file -> st_blocks == 0
    fd = open(tmpfs_file, O_CREAT | O_RDWR, 0644);
    CHECK(fd >= 0, "create tmpfs file");
    CHECK(write(fd, page, sizeof(page)) == sizeof(page), "write 4096 bytes to tmpfs file");
    CHECK(close(fd) == 0, "close tmpfs file");
    CHECK(stat(tmpfs_file, &st) == 0, "stat tmpfs file");
    CHECK(st.st_blocks == 0, "tmpfs file st_blocks == 0");
    
    // Cleanup
    CHECK_CLEANUP(unlink(ramfs_file) == 0, "remove ramfs file");
    CHECK_CLEANUP(unlink(ramfs_symlink_path) == 0, "remove ramfs symlink");
    CHECK_CLEANUP(rmdir(ramfs_dir_path) == 0, "remove ramfs directory");
    CHECK_CLEANUP(unlink(tmpfs_file) == 0, "remove tmpfs file");

    // Unmount
    CHECK_CLEANUP(umount(ramfs_mount) == 0, "unmount ramfs");
    CHECK_CLEANUP(umount(tmpfs_mount) == 0, "unmount tmpfs");

    // Remove directories
    CHECK_CLEANUP(rmdir(ramfs_mount) == 0, "remove ramfs mount point");
    CHECK_CLEANUP(rmdir(tmpfs_mount) == 0, "remove tmpfs mount point");
    CHECK_CLEANUP(rmdir(ramfs_dir) == 0, "remove ramfs directory");
    CHECK_CLEANUP(rmdir(tmpfs_dir) == 0, "remove tmpfs directory");
    CHECK_CLEANUP(rmdir(base) == 0, "remove test base directory");
    
    TEST_DONE();
}