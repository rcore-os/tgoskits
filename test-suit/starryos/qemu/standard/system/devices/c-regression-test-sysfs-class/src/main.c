#define _GNU_SOURCE
#include "test_framework.h"
#include <fcntl.h>
#include <unistd.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <limits.h>
#include <dirent.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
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


#define DEVICE_LIST_CAPACITY 16384
#define DEVICE_FAMILY_CAPACITY 256

struct device_family {
    int block;
    unsigned int major;
    char name[128];
};

struct device_list {
    char text[DEVICE_LIST_CAPACITY];
    struct device_family families[DEVICE_FAMILY_CAPACITY];
    size_t count;
};

static int read_devices(struct device_list *list)
{
    int fd = syscall(SYS_openat, AT_FDCWD, "/proc/devices", O_RDONLY, 0);
    CHECK(fd >= 0, "/proc/devices exposes registered driver families");
    if (fd < 0) return -1;
    size_t used = 0;
    ssize_t n;
    while ((n = syscall(SYS_read, fd, list->text + used,
                        sizeof(list->text) - 1 - used)) > 0) {
        used += (size_t)n;
        if (used == sizeof(list->text) - 1) break;
    }
    close(fd);
    CHECK(n == 0, "read complete device-family listing through EOF");
    if (n != 0) return -1;
    list->text[used] = '\0';
    list->count = 0;
    int section = -1;
    int sections = 0;
    const char *line = list->text;
    while (*line) {
        const char *end = strchr(line, '\n');
        if (!end) {
            CHECK(0, "device-family records end with newline");
            return -1;
        }
        size_t len = (size_t)(end - line);
        if (len == 18 && !memcmp(line, "Character devices:", len)) {
            section = 0;
            sections |= 1;
        } else if (len == 14 && !memcmp(line, "Block devices:", len)) {
            section = 1;
            sections |= 2;
        } else if (len) {
            unsigned int number;
            char name[128], tail;
            char record[160];
            if (len >= sizeof(record)) {
                CHECK(0, "device-family record fits parser bound");
                return -1;
            }
            memcpy(record, line, len);
            record[len] = '\0';
            int fields = sscanf(record, "%u %127s %c", &number, name, &tail);
            if (fields != 2 || section < 0 || list->count == DEVICE_FAMILY_CAPACITY) {
                CHECK(0, "device-family listing has valid bounded records");
                return -1;
            }
            struct device_family *family = &list->families[list->count++];
            family->block = section;
            family->major = number;
            strcpy(family->name, name);
        }
        line = end + 1;
    }
    CHECK(sections == 3, "device-family listing contains both Linux sections");
    int unique = 1;
    for (size_t i = 0; i < list->count; ++i)
        for (size_t j = 0; j < i; ++j)
            if (list->families[i].block == list->families[j].block &&
                list->families[i].major == list->families[j].major &&
                !strcmp(list->families[i].name, list->families[j].name)) unique = 0;
    CHECK(unique, "registered family records are unique, including shared majors");
    return sections == 3 && unique ? 0 : -1;
}

static int has_family(const struct device_list *list, int block,
                      unsigned int number, const char *name)
{
    for (size_t i = 0; i < list->count; ++i) {
        const struct device_family *family = &list->families[i];
        if (family->block == block && family->major == number &&
            (!name || !strcmp(family->name, name))) return 1;
    }
    return 0;
}

static void check_device_family(const struct device_list *list, const char *path,
                                const char *name)
{
    struct stat st;
    int ret = stat(path, &st);
    CHECK(ret == 0, "stat real device for registered family lookup");
    if (ret < 0) return;
    int special = S_ISCHR(st.st_mode) || S_ISBLK(st.st_mode);
    CHECK(special, "device-family source is a real special node");
    if (!special) return;
    CHECK(has_family(list, S_ISBLK(st.st_mode), major(st.st_rdev), name),
          "registered family resolves the real node device major");
}

static void check_proc_device_families(void)
{
    struct device_list before, after;
    if (read_devices(&before) < 0) return;
    struct stat st;
    CHECK(stat("/proc/devices", &st) == 0 && (st.st_mode & 0777) == 0444,
          "/proc/devices is a read-only kernel view");
    errno = 0;
    int writer = syscall(SYS_openat, AT_FDCWD, "/proc/devices", O_WRONLY, 0);
    if (writer >= 0) {
        CHECK_ERR(syscall(SYS_write, writer, "invalid", 7), EIO,
                  "device-family view rejects a privileged write with Linux EIO");
        close(writer);
    } else {
        CHECK(errno == EACCES || errno == EPERM,
              "device-family view rejects opening an unprivileged writer");
    }
    if (read_devices(&after) == 0)
        CHECK(!strcmp(before.text, after.text), "rejected write leaves registrations unchanged");
    check_device_family(&before, "/dev/null", "mem");
    check_device_family(&before, "/dev/tty", "/dev/tty");
    check_device_family(&before, "/dev/console", "/dev/console");
    check_device_family(&before, "/dev/ptmx", "/dev/ptmx");
    check_device_family(&before, "/dev/rtc0", "rtc");
    check_device_family(&before, "/dev/input/event0", "input");
    check_device_family(&before, "/dev/dri/card0", "drm");
    check_device_family(&before, "/dev/loop0", "loop");
    /* These are driver registrations even before the first private PTY exists. */
    CHECK(has_family(&before, 0, 128, "ptm") && has_family(&before, 0, 136, "pts"),
          "both Unix98 PTY driver families are registered");

    DIR *dev = opendir("/dev");
    CHECK(dev != NULL, "enumerate actual physical block nodes");
    if (dev) {
        struct dirent *entry;
        int blocks = 0;
        while ((entry = readdir(dev))) {
            char path[PATH_MAX];
            int len = snprintf(path, sizeof(path), "/dev/%s", entry->d_name);
            if (len < 0 || (size_t)len >= sizeof(path)) continue;
            if (lstat(path, &st) == 0 && S_ISBLK(st.st_mode)) {
                if (major(st.st_rdev) == 0) {
                    CHECK(!has_family(&before, 1, 0, NULL),
                          "unassigned generic block major is not advertised as registered");
                } else {
                    const char *name = NULL;
                    /* Linux registration names, not per-disk basenames. */
                    switch (major(st.st_rdev)) {
                    case 7: name = "loop"; break;
                    case 8: name = "sd"; break;
                    case 179: name = "mmc"; break;
                    case 252: name = "virtblk"; break;
                    case 259: name = "blkext"; break;
                    }
                    CHECK(has_family(&before, 1, major(st.st_rdev), name),
                          "real block device resolves its Linux registration name");
                    ++blocks;
                }
            }
        }
        closedir(dev);
        CHECK(blocks > 0, "block-family lookup exercised real block devices");
    }

    const char *mounts[] = {"/tmp/sysfs-class-pts-a", "/tmp/sysfs-class-pts-b"};
    for (size_t i = 0; i < sizeof(mounts) / sizeof(mounts[0]); ++i) {
        if (mkdir(mounts[i], 0700) != 0) {
            CHECK(0, "create private devpts mountpoint");
            continue;
        }
        int mounted = mount("none", mounts[i], "devpts", 0,
                            "newinstance,mode=0600,ptmxmode=0666");
        CHECK(mounted == 0, "mount independent devpts without new driver families");
        if (mounted == 0) {
            char path[PATH_MAX];
            snprintf(path, sizeof(path), "%s/ptmx", mounts[i]);
            int master = open(path, O_RDWR | O_NOCTTY);
            CHECK(master >= 0, "allocate PTY from private devpts");
            if (master >= 0) {
                unsigned int number;
                int ret = ioctl(master, TIOCGPTN, &number);
                CHECK(ret == 0, "obtain private slave index");
                if (ret == 0) {
                    snprintf(path, sizeof(path), "%s/%u", mounts[i], number);
                    check_device_family(&before, path, "pts");
                }
                close(master);
            }
            CHECK(umount2(mounts[i], 0) == 0, "release private devpts instance");
        }
        CHECK(rmdir(mounts[i]) == 0, "remove private devpts mountpoint");
    }
    if (read_devices(&after) == 0)
        CHECK(!strcmp(before.text, after.text),
              "private devpts creation and teardown do not grow registration");

    unsigned int unused = 4094;
    while (unused && has_family(&before, 0, unused, NULL)) --unused;
    int made = mknod("/tmp/sysfs-class-user-device", S_IFCHR | 0600, makedev(unused, 0));
    CHECK(made == 0, "create user device inode without a registered driver");
    if (made == 0) {
        if (read_devices(&after) == 0)
            CHECK(!strcmp(before.text, after.text),
                  "mknod does not invent a registered driver family");
        CHECK(unlink("/tmp/sysfs-class-user-device") == 0, "remove user device inode");
    }
}

int main(void)
{
    TEST_START("sysfs-class");
    check_proc_device_families();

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
