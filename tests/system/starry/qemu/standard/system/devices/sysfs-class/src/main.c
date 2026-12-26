#define _GNU_SOURCE
#include <test_framework.h>
#include <mntent.h>
#include <fcntl.h>
#include <dirent.h>
#include <unistd.h>
#include <stdlib.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <limits.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/uio.h>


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
    int read_error = errno;
    CHECK_CLEANUP(close(fd) == 0, "close sysfs attribute descriptor");
    if (n < 0) {
        errno = read_error;
        return -1;
    }
    buf[n] = '\0';
    return 0;
}

static int cgroup_mount_count(void)
{
    FILE *mounts = fopen("/proc/mounts", "r");
    if (!mounts)
        return -1;
    int count = 0;
    struct mntent *entry;
    while ((entry = getmntent(mounts)) != NULL) {
        if (strcmp(entry->mnt_dir, "/sys/fs/cgroup") == 0)
            ++count;
    }
    if (ferror(mounts))
        count = -1;
    int read_error = errno;
    CHECK_CLEANUP(fclose(mounts) == 0, "close /proc/mounts after cgroup mount readback");
    if (count < 0)
        errno = read_error;
    return count;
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

static void check_proc_sequence_writes(const char *path)
{
    int writer = syscall(SYS_openat, AT_FDCWD, path, O_WRONLY, 0);
    if (writer < 0) {
        CHECK(errno == EACCES || errno == EPERM, "proc sequence denies unprivileged open");
        return;
    }

    char data[] = "invalid";
    struct iovec iov = { .iov_base = data, .iov_len = sizeof(data) - 1 };
    CHECK_ERR(syscall(SYS_write, writer, data, iov.iov_len), EIO,
              "proc sequence rejects write without a write callback");
    CHECK_ERR(syscall(SYS_writev, writer, &iov, 1), EIO,
              "proc sequence rejects vectored writes");
    CHECK_ERR(syscall(SYS_pwrite64, writer, data, iov.iov_len, 1L), EIO,
              "proc sequence rejects positioned writes");
    CHECK_ERR(syscall(SYS_pwritev, writer, &iov, 1, 1L, 0L), EIO,
              "proc sequence rejects positioned vectored writes");
    CHECK_ERR(syscall(SYS_pwritev2, writer, &iov, 1, 1L, 0L, 0), EIO,
              "proc sequence rejects positioned vectored writes with zero flags");
    CHECK(lseek(writer, 0, SEEK_CUR) == 0, "rejected writes preserve file position");
    CHECK_CLEANUP(close(writer) == 0, "close proc sequence writer");
}

static void check_proc_device_families(void)
{
    struct device_list before, after;
    if (read_devices(&before) < 0) return;
    struct stat st;
    CHECK(stat("/proc/devices", &st) == 0 && (st.st_mode & 0777) == 0444,
          "/proc/devices is a read-only kernel view");
    check_proc_sequence_writes("/proc/devices");
    check_proc_sequence_writes("/proc/kallsyms");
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

int main(int argc, char **argv)
{
    TEST_START("sysfs-class");
    check_block_tree(argc > 2 && !strcmp(argv[2], "--require-partitions"));
    if (argc > 1 && !strcmp(argv[1], "--block-only")) {
        TEST_DONE();
    }

    check_proc_device_families();
    /* /sys/class/drm 必须是目录（subsystem 容器） */
    struct stat st;
    int status;
    status = stat("/sys/class/drm", &st);
    CHECK(status == 0, "/sys/class/drm 应可 stat");
    if (status != 0)
        goto done;
    CHECK(S_ISDIR(st.st_mode), "/sys/class/drm 应是目录");

    DIR *classes = opendir("/sys/class");
    CHECK(classes != NULL, "enumerate the sysfs class directory");
    if (classes) {
        struct dirent *entry;
        int drm_seen = 0;
        while ((entry = readdir(classes)) != NULL) {
            if (!strcmp(entry->d_name, "drm")) {
                drm_seen = 1;
                CHECK(entry->d_ino == st.st_ino, "readdir and stat use the same DRM inode");
            }
        }
        CHECK(drm_seen, "DRM subsystem is enumerated");
        CHECK_CLEANUP(closedir(classes) == 0, "close /sys/class enumeration");
    }

    /* card0 必须存在并且是软链 (libudev 的 realpath 要求) */
    status = lstat("/sys/class/drm/card0", &st);
    CHECK(status == 0, "/sys/class/drm/card0 应可 lstat");
    if (status != 0)
        goto done;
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
    status = stat("/sys/class/drm/card0/dev", &st);
    CHECK(status == 0, "card0/dev 应可读 (libudev udev_device_new_from_devnum)");
    if (status != 0)
        goto done;
    CHECK((st.st_mode & 0777) == 0444, "dev attribute is read-only");
    char buf[256];
    status = read_file("/sys/class/drm/card0/dev", buf, sizeof(buf));
    CHECK(status == 0, "card0/dev 内容可读");
    if (status != 0)
        goto done;
    CHECK(strstr(buf, "226:0") != NULL,
          "card0/dev 内容应是 226:0 (DRM_MAJOR=226)");

    status = read_file("/sys/class/drm/card0/uevent", buf, sizeof(buf));
    CHECK(status == 0, "card0/uevent 内容可读");
    if (status != 0)
        goto done;
    CHECK(strstr(buf, "MAJOR=226") != NULL,
          "card0/uevent 应含 MAJOR=226");
    CHECK(strstr(buf, "DEVNAME=") != NULL,
          "card0/uevent 应含 DEVNAME=");

    /* /sys/dev/char/<maj>:<min> 必须存在且解析到设备目录 -- libinput
     * 的 evdev_device_have_same_syspath 把 fstat().st_rdev 反查靠它 */
    status = lstat("/sys/dev/char/226:0", &st);
    CHECK(status == 0, "/sys/dev/char/226:0 应存在");
    if (status != 0)
        goto done;
    CHECK(S_ISLNK(st.st_mode),
          "/sys/dev/char/226:0 应是软链");

    /* /sys/class/graphics/fb0 同样应是软链 */
    status = lstat("/sys/class/graphics/fb0", &st);
    CHECK(status == 0, "/sys/class/graphics/fb0 应可 lstat");
    if (status != 0)
        goto done;
    CHECK(S_ISLNK(st.st_mode),
          "/sys/class/graphics/fb0 应是软链");

    /* /sys/fs/cgroup 必须由 sysfs 自身提供 —— sysfs 盖在 /sys 上后
     * rootfs 里的同名目录不可见，systemd 在这里挂 cgroup 层级 */
    status = stat("/sys/fs", &st);
    CHECK(status == 0, "/sys/fs 应可 stat");
    if (status != 0)
        goto done;
    CHECK(S_ISDIR(st.st_mode), "/sys/fs 应是目录");
    status = stat("/sys/fs/cgroup", &st);
    CHECK(status == 0, "/sys/fs/cgroup 应可 stat");
    if (status != 0)
        goto done;
    CHECK(S_ISDIR(st.st_mode), "/sys/fs/cgroup 应是目录");

    int original = cgroup_mount_count();
    CHECK(original >= 0, "read the original /sys/fs/cgroup mount count");
    if (original < 0 || __cleanup_failure)
        goto done;
    int mounted = mount("none", "/sys/fs/cgroup", "tmpfs", 0, NULL) == 0;
    CHECK(mounted, "tmpfs 应能挂载到 /sys/fs/cgroup");
    if (mounted) {
        CHECK_CLEANUP(umount2("/sys/fs/cgroup", 0) == 0, "unmount owned /sys/fs/cgroup tmpfs");
        errno = 0;
        CHECK_CLEANUP(cgroup_mount_count() == original, "verify original /sys/fs/cgroup mount count");
    }

done:
    TEST_DONE();
}
