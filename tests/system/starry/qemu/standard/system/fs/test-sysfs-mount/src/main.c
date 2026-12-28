// SPDX-License-Identifier: GPL-2.0-only
#define _GNU_SOURCE
#include <stdio.h>
#include <dirent.h>
#include <sched.h>
#include <errno.h>
#include <fcntl.h>
#include <string.h>
#include <sys/syscall.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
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


static int write_namespace_map(const char *path, const char *value) {
    int fd = open(path, O_WRONLY);
    if (fd < 0)
        return 1;
    size_t size = strlen(value);
    int result = write(fd, value, size) != (ssize_t)size;
    if (close(fd) < 0)
        result = 1;
    return result;
}

static int map_sysfs_namespace_ids(uid_t uid, gid_t gid) {
    char map[64];
    if (write_namespace_map("/proc/self/setgroups", "deny\n"))
        return 1;
    snprintf(map, sizeof(map), "0 %lu 1\n", (unsigned long)uid);
    if (write_namespace_map("/proc/self/uid_map", map))
        return 1;
    snprintf(map, sizeof(map), "0 %lu 1\n", (unsigned long)gid);
    return write_namespace_map("/proc/self/gid_map", map);
}

static int check_loopback_view(const char *alias) {
    char path[160];
    snprintf(path, sizeof(path), "%s/class/net", alias);
    DIR *directory = opendir(path);
    if (!directory)
        return 1;
    int loopback = 0, other = 0;
    struct dirent *entry;
    errno = 0;
    while ((entry = readdir(directory)) != NULL) {
        if (strcmp(entry->d_name, ".") == 0 || strcmp(entry->d_name, "..") == 0)
            continue;
        if (strcmp(entry->d_name, "lo") == 0)
            ++loopback;
        else
            ++other;
    }
    int error = errno;
    closedir(directory);
    return error != 0 || loopback != 1 || other != 0;
}

static int sysfs_namespace_child(int original_net, const char *other_interface,
                                 const char *alias, dev_t original_device,
                                 uid_t uid, gid_t gid) {
    const char *stage = "create a network-owned mount namespace";
    if (syscall(SYS_unshare, CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWNS) < 0 ||
        map_sysfs_namespace_ids(uid, gid))
        goto fail;
    struct stat st;
    stage = "retain the original sysfs view through an open directory";
    if (fstatat(original_net, other_interface, &st, 0) < 0)
        goto fail;
    stage = "mount sysfs with its captured network view";
    if (syscall(SYS_mount, "sysfs", alias, "sysfs", MS_NOSUID | MS_NODEV | MS_NOEXEC, NULL) < 0 ||
        stat(alias, &st) < 0 || st.st_dev == original_device ||
        check_loopback_view(alias))
        goto fail;
    stage = "keep the initial view after creating a child instance";
    if (fstatat(original_net, other_interface, &st, 0) < 0 ||
        syscall(SYS_umount2, alias, 0) < 0)
        goto fail;
    close(original_net);
    stage = "retain hidden sysfs coverage in a less privileged namespace";
    if (syscall(SYS_mount, "tmpfs", "/sys/class", "tmpfs", 0, NULL) < 0)
        goto fail;
    fflush(NULL);
    pid_t observer = fork();
    if (observer < 0)
        goto fail;
    if (observer == 0) {
        if (syscall(SYS_unshare, CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWNS) < 0 ||
            map_sysfs_namespace_ids(0, 0)) {
            perror("create covered sysfs observer");
            _exit(2);
        }
        errno = 0;
        long result = syscall(SYS_mount, "sysfs", alias, "sysfs", 0, NULL);
        if (result != -1 || errno != EPERM) {
            fprintf(stderr, "FAIL: covered sysfs root admitted: result=%ld errno=%d\n",
                    result, errno);
            _exit(3);
        }
        _exit(0);
    }
    int status;
    if (waitpid(observer, &status, 0) != observer || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0)
        goto fail;
    return 0;
fail:
    fprintf(stderr, "FAIL: sysfs namespace %s: errno=%d (%s)\n", stage,
            errno, strerror(errno));
    return 1;
}

static int check_namespace_view_lifetime(void) {
    char alias[] = "/tmp/sysfs-namespace-XXXXXX";
    char other_interface[256] = {0};
    struct stat original, after;
    int original_net = -1, result = 1;
    const char *stage = "record the initial interface view";
    DIR *interfaces = opendir("/sys/class/net");
    if (!interfaces)
        goto out;
    struct dirent *entry;
    while ((entry = readdir(interfaces)) != NULL) {
        if (strcmp(entry->d_name, ".") != 0 && strcmp(entry->d_name, "..") != 0 &&
            strcmp(entry->d_name, "lo") != 0) {
            snprintf(other_interface, sizeof(other_interface), "%s", entry->d_name);
            break;
        }
    }
    closedir(interfaces);
    if (other_interface[0] == '\0' || stat("/sys", &original) < 0 ||
        (original_net = open("/sys/class/net", O_RDONLY | O_DIRECTORY)) < 0 ||
        !mkdtemp(alias))
        goto out;
    uid_t uid = getuid();
    gid_t gid = getgid();
    fflush(NULL);
    pid_t child = fork();
    if (child < 0)
        goto out;
    if (child == 0)
        _exit(sysfs_namespace_child(original_net, other_interface, alias,
                                     original.st_dev, uid, gid));
    int status;
    stage = "complete the captured sysfs observer";
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0)
        goto out;
    stage = "preserve the initial sysfs instance and interface view";
    if (stat("/sys", &after) < 0 || original.st_dev != after.st_dev ||
        fstatat(original_net, other_interface, &after, 0) < 0)
        goto out;
    result = 0;
out:
    if (original_net >= 0) close(original_net);
    rmdir(alias);
    if (result)
        fprintf(stderr, "FAIL: captured sysfs %s: errno=%d (%s)\n", stage,
                errno, strerror(errno));
    else
        puts("PASS: sysfs captures its network view and preserves covered roots");
    return result;
}

int main(void) {
    if (check_device_tree() != 0 || check_shared_mount_lifetime() != 0 ||
        check_namespace_view_lifetime() != 0)
        return 1;
    puts("SYSFS_MOUNT_PASSED");
    return 0;
}
