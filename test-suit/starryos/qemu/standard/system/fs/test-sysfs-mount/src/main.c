// SPDX-License-Identifier: GPL-2.0-only
#define _GNU_SOURCE
#include <stdio.h>
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/syscall.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/vfs.h>
#include <unistd.h>

#define SYSFS_MAGIC 0x62656572UL

static int check_device_tree(void) {
    char directory[] = "/tmp/mount-sysfs.XXXXXX";
    if (mkdtemp(directory) == NULL) {
        perror("create sysfs test mountpoint");
        return 1;
    }
    if (mount("sysfs", directory, "sysfs", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0) {
        perror("mount sysfs");
        rmdir(directory);
        return 1;
    }

    struct statfs info;
    int success = 0;
    if (statfs(directory, &info) != 0) {
        perror("statfs sysfs");
    } else if ((unsigned long)info.f_type != SYSFS_MAGIC) {
        fprintf(stderr, "mount sysfs returned filesystem magic %lx\n", (unsigned long)info.f_type);
    } else {
        char class[sizeof(directory) + sizeof("/class")];
        snprintf(class, sizeof(class), "%s/class", directory);
        struct stat st;
        if (stat(class, &st) == 0 && S_ISDIR(st.st_mode)) {
            success = 1;
        } else {
            fputs("sysfs class directory is missing\n", stderr);
        }
    }
    if (umount(directory) != 0 || rmdir(directory) != 0) {
        perror("remove sysfs test mountpoint");
        return 1;
    }
    return !success;
}

static int check_shared_mount_lifetime(void)
{
    char alias[] = "/tmp/sysfs-alias-XXXXXX";
    struct stat original, extra, nested_before, nested_after;
    struct statfs fs_original, fs_extra;
    int alias_mounted = 0, nested_mounted = 0, result = 1;
    const char *stage = "prepare nested mount";
    const char *nested = "/sys/fs/cgroup";
    const char *marker = "/sys/fs/cgroup/starry-mount-marker";
    if (!mkdtemp(alias) ||
        syscall(SYS_mount, "tmpfs", nested, "tmpfs", 0, NULL) != 0)
        goto out;
    nested_mounted = 1;
    stage = "write nested marker";
    int fd = open(marker, O_CREAT | O_WRONLY, 0600);
    if (fd < 0)
        goto out;
    ssize_t written = write(fd, "live", 4);
    close(fd);
    if (written != 4 || stat(nested, &nested_before) != 0 ||
        syscall(SYS_mount, "sysfs", alias, "sysfs", 0, NULL) != 0)
        goto out;
    alias_mounted = 1;
    stage = "compare shared device/fsid";
    char devices[160];
    snprintf(devices, sizeof(devices), "%s/devices", alias);
    if (stat(devices, &extra) != 0 || !S_ISDIR(extra.st_mode) ||
        stat("/sys", &original) != 0 || stat(alias, &extra) != 0 ||
        original.st_dev != extra.st_dev || statfs("/sys", &fs_original) != 0 ||
        statfs(alias, &fs_extra) != 0 || fs_extra.f_type != 0x62656572 ||
        memcmp(&fs_original.f_fsid, &fs_extra.f_fsid, sizeof(fs_extra.f_fsid)) != 0)
        goto out;
    stage = "unmount sysfs alias";
    if (syscall(SYS_umount2, alias, 0) != 0)
        goto out;
    alias_mounted = 0;
    stage = "retain nested mount after alias unmount";
    if (stat(nested, &nested_after) != 0 || nested_before.st_dev != nested_after.st_dev)
        goto out;
    stage = "read preserved marker";
    fd = open(marker, O_RDONLY);
    if (fd < 0)
        goto out;
    char bytes[5] = {0};
    ssize_t count = read(fd, bytes, sizeof(bytes));
    close(fd);
    result = count == 4 && memcmp(bytes, "live", 4) == 0 ? 0 : 1;
out:
    if (result)
        fprintf(stderr, "FAIL: sysfs %s errno=%d\n", stage, errno);
    if (alias_mounted && syscall(SYS_umount2, alias, 0) != 0)
        result = 1;
    if (nested_mounted) {
        unlink(marker);
        if (syscall(SYS_umount2, nested, 0) != 0)
            result = 1;
    }
    rmdir(alias);
    if (!result)
        puts("PASS: sysfs shares device/fsid and preserves nested mounts after alias unmount");
    return result;
}

int main(void) {
    if (check_device_tree() != 0 || check_shared_mount_lifetime() != 0)
        return 1;
    puts("SYSFS_MOUNT_PASSED");
    return 0;
}
