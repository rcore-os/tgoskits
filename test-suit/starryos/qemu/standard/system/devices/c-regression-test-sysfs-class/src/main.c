#define _GNU_SOURCE
#include "test_framework.h"
#include <fcntl.h>
#include <unistd.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <limits.h>
#include <dirent.h>
#include <stdio.h>
#include <string.h>
#include <sys/sysmacros.h>

#ifndef PATH_MAX
#define PATH_MAX 4096
#endif

/*
 * test-sysfs-class: 验证 /sys/class/<subsystem>/<name> 的形状对得上
 * libudev 的 realpath()+dirname() 走法。重点：class 下面的条目必须是
 * 软链，且解析到 /sys/devices/virtual/<subsystem>/<name>。
 */

static int read_file(const char *path, char *buf, size_t cap)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0) return -1;
    buf[n] = '\0';
    return 0;
}

static int block_number(const char *directory, const char *attribute,
                        unsigned long long *value)
{
    char path[PATH_MAX], text[128], tail;
    snprintf(path, sizeof(path), "%s/%s", directory, attribute);
    if (read_file(path, text, sizeof(text)) != 0) return -1;
    return sscanf(text, "%llu %c", value, &tail) == 1 ? 0 : -1;
}

static void check_block_node(const char *name, const struct stat *node,
                             unsigned *partitions)
{
    char class_path[512], number_path[512], actual[PATH_MAX];
    snprintf(class_path, sizeof(class_path), "/sys/class/block/%s", name);
    snprintf(number_path, sizeof(number_path), "/sys/dev/block/%u:%u",
             major(node->st_rdev), minor(node->st_rdev));
    struct stat link, class_stat, number_stat;
    CHECK(lstat(class_path, &link) == 0 && S_ISLNK(link.st_mode),
          "block class entry is a symbolic link");
    CHECK(lstat(number_path, &link) == 0 && S_ISLNK(link.st_mode),
          "block device-number entry is a symbolic link");
    int have_class = stat(class_path, &class_stat) == 0;
    int have_number = stat(number_path, &number_stat) == 0;
    CHECK(have_class && have_number &&
          class_stat.st_dev == number_stat.st_dev &&
          class_stat.st_ino == number_stat.st_ino,
          "class and device-number links resolve to the same block object");
    int resolved = realpath(class_path, actual) != NULL;
    CHECK(resolved && strncmp(actual, "/sys/devices/", 13) == 0,
          "block class resolves into the devices tree");
    if (!resolved || !have_class) return;

    char path[PATH_MAX], text[1024], expected[NAME_MAX + 32];
    snprintf(path, sizeof(path), "%s/dev", class_path);
    snprintf(expected, sizeof(expected), "%u:%u\n",
             major(node->st_rdev), minor(node->st_rdev));
    CHECK(read_file(path, text, sizeof(text)) == 0 && !strcmp(text, expected),
          "sysfs block device number matches the real device node");
    snprintf(path, sizeof(path), "%s/uevent", class_path);
    int have_uevent = read_file(path, text, sizeof(text)) == 0;
    CHECK(have_uevent, "block uevent is readable");
    if (!have_uevent) return;
    snprintf(expected, sizeof(expected), "MAJOR=%u\n", major(node->st_rdev));
    CHECK(strstr(text, expected) != NULL, "block uevent publishes its major");
    snprintf(expected, sizeof(expected), "MINOR=%u\n", minor(node->st_rdev));
    CHECK(strstr(text, expected) != NULL, "block uevent publishes its minor");
    snprintf(expected, sizeof(expected), "DEVNAME=%s\n", name);
    CHECK(strstr(text, expected) != NULL, "block uevent identifies the device node");

    unsigned long long size = 0, part = 0, start = 0;
    CHECK(block_number(class_path, "size", &size) == 0 && size > 0,
          "block size is a positive number of 512-byte sectors");
    int is_partition = block_number(class_path, "partition", &part) == 0;
    char disk[NAME_MAX + 1];
    snprintf(disk, sizeof(disk), "%s", name);
    char *suffix = strrchr(disk, 'p');
    int named_partition = suffix != NULL && suffix[1] >= '0' && suffix[1] <= '9';
    char *number = named_partition ? suffix + 1 : NULL;
    if (!strncmp(name, "vd", 2) || !strncmp(name, "sd", 2)) {
        suffix = disk + strlen(disk);
        while (suffix > disk && suffix[-1] >= '0' && suffix[-1] <= '9') --suffix;
        named_partition = *suffix != '\0';
        number = suffix;
    }
    CHECK(is_partition == named_partition,
          "every physical partition node has partition metadata");
    if (named_partition) {
        CHECK(part > 0 && part == strtoull(number, NULL, 10),
              "partition number matches the device node");
        *suffix = '\0';
        ++*partitions;
        CHECK(block_number(class_path, "start", &start) == 0 && start > 0,
              "partition start is a positive 512-byte sector offset");
        snprintf(expected, sizeof(expected), "PARTN=%llu\n", part);
        CHECK(strstr(text, expected) != NULL &&
              strstr(text, "DEVTYPE=partition\n") != NULL,
              "partition uevent preserves its type and number");
        char parent[PATH_MAX];
        unsigned long long disk_size = 0;
        snprintf(parent, sizeof(parent), "/sys/class/block/%s", disk);
        CHECK(block_number(parent, "size", &disk_size) == 0 &&
              start <= disk_size && size <= disk_size - start,
              "partition extent fits within its parent disk");
        snprintf(path, sizeof(path), "/sys/block/%s/%s", disk, name);
    } else {
        CHECK(strstr(text, "DEVTYPE=disk\n") != NULL,
              "whole-disk uevent preserves its device type");
        snprintf(path, sizeof(path), "/sys/block/%s", name);
        CHECK(lstat(path, &link) == 0 && S_ISLNK(link.st_mode),
              "whole disks are linked from sys/block");
    }
    struct stat block_stat, device_stat;
    CHECK(stat(path, &block_stat) == 0 && stat(actual, &device_stat) == 0 &&
          block_stat.st_dev == class_stat.st_dev &&
          block_stat.st_ino == class_stat.st_ino &&
          device_stat.st_dev == class_stat.st_dev &&
          device_stat.st_ino == class_stat.st_ino,
          "block, class, device-number and devices views share one object");
}

/* Include the Linux control's VirtIO disks and the suite's NVMe storage. */
static void check_block_tree(int require_partitions)
{
    DIR *directory = opendir("/dev");
    CHECK(directory != NULL, "enumerate the real block device nodes");
    if (!directory) return;
    unsigned devices = 0, partitions = 0;
    struct dirent *entry;
    while ((entry = readdir(directory)) != NULL) {
        if (strncmp(entry->d_name, "nvme", 4) &&
            strncmp(entry->d_name, "vd", 2) &&
            strncmp(entry->d_name, "sd", 2) &&
            strncmp(entry->d_name, "mmcblk", 6)) continue;
        char path[PATH_MAX];
        struct stat node;
        snprintf(path, sizeof(path), "/dev/%s", entry->d_name);
        if (stat(path, &node) != 0 || !S_ISBLK(node.st_mode)) continue;
        ++devices;
        check_block_node(entry->d_name, &node, &partitions);
    }
    closedir(directory);
    CHECK(devices > 0, "the fixture provides physical block devices to verify");
    if (require_partitions)
        CHECK(partitions > 0, "the partitioned fixture exercises partition metadata");
    printf("BLOCK_SYSFS_OBSERVED: devices=%u partitions=%u\n", devices, partitions);
}

int main(int argc, char **argv)
{
    TEST_START("sysfs-class");
    check_block_tree(argc > 2 && !strcmp(argv[2], "--require-partitions"));
    if (argc > 1 && !strcmp(argv[1], "--block-only")) {
        TEST_DONE();
    }

    /* /sys/class/drm 必须是目录（subsystem 容器） */
    struct stat st;
    CHECK_RET(stat("/sys/class/drm", &st), 0, "/sys/class/drm 应可 stat");
    CHECK(S_ISDIR(st.st_mode), "/sys/class/drm 应是目录");

    /* card0 必须存在并且是软链 (libudev 的 realpath 要求) */
    CHECK_RET(lstat("/sys/class/drm/card0", &st), 0,
              "/sys/class/drm/card0 应可 lstat");
    CHECK(S_ISLNK(st.st_mode),
          "/sys/class/drm/card0 应是软链 (libudev realpath 依赖)");

    /* readlink 目标应指向 ../../devices/virtual/drm/card0 */
    char link_target[PATH_MAX];
    ssize_t n = readlink("/sys/class/drm/card0", link_target,
                         sizeof(link_target) - 1);
    CHECK(n > 0, "readlink /sys/class/drm/card0");
    if (n > 0) {
        link_target[n] = '\0';
        CHECK(strstr(link_target, "devices/virtual/drm/card0") != NULL,
              "card0 软链应指向 devices/virtual/drm/card0");
    }

    /* 解析后的真实目录里的 dev / uevent 必须可读 */
    CHECK_RET(stat("/sys/class/drm/card0/dev", &st), 0,
              "card0/dev 应可读 (libudev udev_device_new_from_devnum)");
    char buf[256];
    CHECK_RET(read_file("/sys/class/drm/card0/dev", buf, sizeof(buf)), 0,
              "card0/dev 内容可读");
    CHECK(strstr(buf, "226:0") != NULL,
          "card0/dev 内容应是 226:0 (DRM_MAJOR=226)");

    CHECK_RET(read_file("/sys/class/drm/card0/uevent", buf, sizeof(buf)), 0,
              "card0/uevent 内容可读");
    CHECK(strstr(buf, "MAJOR=226") != NULL,
          "card0/uevent 应含 MAJOR=226");
    CHECK(strstr(buf, "DEVNAME=") != NULL,
          "card0/uevent 应含 DEVNAME=");
    CHECK(strstr(buf, "DEVTYPE=drm_minor\n") != NULL,
          "card0 reports the DRM minor device type");
    CHECK_RET(read_file("/sys/class/drm/renderD128/uevent", buf, sizeof(buf)), 0,
              "renderD128/uevent is readable");
    CHECK(strstr(buf, "DEVTYPE=drm_minor\n") != NULL,
          "renderD128 reports the DRM minor device type");

    /* /sys/dev/char/<maj>:<min> 必须存在且解析到设备目录 -- libinput
     * 的 evdev_device_have_same_syspath 把 fstat().st_rdev 反查靠它 */
    CHECK_RET(lstat("/sys/dev/char/226:0", &st), 0,
              "/sys/dev/char/226:0 应存在");
    CHECK(S_ISLNK(st.st_mode),
          "/sys/dev/char/226:0 应是软链");

    /* /sys/class/graphics/fb0 同样应是软链 */
    CHECK_RET(lstat("/sys/class/graphics/fb0", &st), 0,
              "/sys/class/graphics/fb0 应可 lstat");
    CHECK(S_ISLNK(st.st_mode),
          "/sys/class/graphics/fb0 应是软链");

    /* /sys/fs/cgroup 必须由 sysfs 自身提供 —— sysfs 盖在 /sys 上后
     * rootfs 里的同名目录不可见，systemd 在这里挂 cgroup 层级 */
    CHECK_RET(stat("/sys/fs", &st), 0, "/sys/fs 应可 stat");
    CHECK(S_ISDIR(st.st_mode), "/sys/fs 应是目录");
    CHECK_RET(stat("/sys/fs/cgroup", &st), 0, "/sys/fs/cgroup 应可 stat");
    CHECK(S_ISDIR(st.st_mode), "/sys/fs/cgroup 应是目录");

    CHECK_RET(mount("none", "/sys/fs/cgroup", "tmpfs", 0, NULL), 0,
              "tmpfs 应能挂载到 /sys/fs/cgroup");
    CHECK_RET(umount2("/sys/fs/cgroup", 0), 0,
              "应能卸载 /sys/fs/cgroup 上的 tmpfs");

    TEST_DONE();
}
