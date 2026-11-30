#define _GNU_SOURCE
#include "test_framework.h"
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <stdint.h>
#include <sys/time.h>
#include <poll.h>
#include <time.h>
#include <sys/sysmacros.h>

/*
 * test-evdev-minor: 验证 /dev/input/event0 的 minor 号匹配 Linux 的
 * EVDEV_MINOR_BASE = 64。否则 libinput 的 same_syspath 检查会失败：
 * sysfs 一直按 13:64 写，设备节点却是 13:1，对不上。
 */

/* Keep the regression independent from linux-headers in the staging root. */
struct input_event {
    struct timeval time;
    uint16_t type, code;
    int32_t value;
};
struct input_id {
    uint16_t bustype, vendor, product, version;
};
#define EVIOCGID _IOR('E', 0x02, struct input_id)
#define EVIOCGRAB _IOW('E', 0x90, int)
#define EVIOCREVOKE _IOW('E', 0x91, int)
#define EVIOCSCLOCKID _IOW('E', 0xa0, int)

/* Clock selection is private to one open description and shared by dup. */
static void check_clock_selection(int fd)
{
    int alias = dup(fd);
    CHECK(alias >= 0, "duplicate the input client for clock selection");
    if (alias < 0) return;
    const int clocks[] = {CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME};
    for (size_t i = 0; i < sizeof(clocks) / sizeof(clocks[0]); ++i) {
        CHECK_RET(syscall(SYS_ioctl, alias, EVIOCSCLOCKID, &clocks[i]), 0,
                  "an evdev client accepts a supported timestamp clock");
        CHECK_RET(syscall(SYS_ioctl, fd, EVIOCSCLOCKID, &clocks[i]), 0,
                  "the same clock can be selected repeatedly through dup");
    }
    int invalid = CLOCK_PROCESS_CPUTIME_ID;
    CHECK_ERR(syscall(SYS_ioctl, fd, EVIOCSCLOCKID, &invalid), EINVAL,
              "unsupported event clocks are rejected");
    CHECK_ERR(syscall(SYS_ioctl, fd, EVIOCSCLOCKID, NULL), EFAULT,
              "clock selection checks the input pointer");
    close(alias);
}

static void check_open_clients(int first)
{
    int second = open("/dev/input/event0", O_RDONLY | O_NONBLOCK);
    int alias = dup(first);
    CHECK(second >= 0 && alias >= 0, "separate opens and dup are available");
    if (second < 0 || alias < 0) {
        if (second >= 0) close(second);
        if (alias >= 0) close(alias);
        return;
    }

    CHECK_ERR(syscall(SYS_ioctl, first, EVIOCREVOKE, 1), EINVAL,
              "invalid revoke argument leaves the client usable");
    CHECK_RET(syscall(SYS_ioctl, first, EVIOCGRAB, 1), 0,
              "one open description can grab the device");
    CHECK_ERR(syscall(SYS_ioctl, alias, EVIOCGRAB, 1), EBUSY,
              "dup shares the existing grab");
    CHECK_ERR(syscall(SYS_ioctl, second, EVIOCGRAB, 1), EBUSY,
              "another open cannot take an existing grab");
    CHECK_ERR(syscall(SYS_ioctl, second, EVIOCGRAB, 0), EINVAL,
              "only the owner can release a grab");
    CHECK_RET(syscall(SYS_ioctl, alias, EVIOCREVOKE, 0), 0,
              "revoke applies to the shared open description");

    int clock = CLOCK_MONOTONIC;
    CHECK_ERR(syscall(SYS_ioctl, alias, EVIOCSCLOCKID, &clock), ENODEV,
              "revoked clients cannot change timestamp clocks");

    struct input_event event;
    struct input_id id;
    CHECK_ERR(syscall(SYS_read, first, &event, sizeof(event)), ENODEV,
              "revoked input read reports ENODEV");
    CHECK_ERR(syscall(SYS_ioctl, alias, EVIOCGID, &id), ENODEV,
              "dup observes revocation in subsequent ioctls");
    struct pollfd fds[2] = {
        {.fd = first, .events = POLLIN},
        {.fd = second, .events = POLLIN},
    };
    struct timespec immediate = {0};
    CHECK(syscall(SYS_ppoll, fds, 2, &immediate, NULL, 8) >= 1 &&
          (fds[0].revents & (POLLERR | POLLHUP)) == (POLLERR | POLLHUP) &&
          !(fds[1].revents & (POLLERR | POLLHUP)),
          "poll reports revocation only on the revoked open");
    CHECK_RET(syscall(SYS_ioctl, second, EVIOCGID, &id), 0,
              "another open remains usable after revoke");
    CHECK_RET(syscall(SYS_ioctl, second, EVIOCGRAB, 1), 0,
              "revoke releases the old client's grab");
    close(second);
    second = open("/dev/input/event0", O_RDONLY | O_NONBLOCK);
    CHECK(second >= 0, "device remains available after client close");
    if (second >= 0) {
        CHECK_RET(syscall(SYS_ioctl, second, EVIOCGRAB, 1), 0,
                  "last close releases the open description's grab");
        CHECK_RET(syscall(SYS_ioctl, second, EVIOCGRAB, 0), 0,
                  "the current owner can release its grab");
        close(second);
    }
    close(alias);
}

int main(void)
{
    TEST_START("evdev-minor");

    struct stat st;
    int rc = stat("/dev/input/event0", &st);
    CHECK_RET(rc, 0,
              "/dev/input/event0 应存在 (QEMU config includes virtio-keyboard)");
    if (rc != 0) {
        TEST_DONE();
    }

    CHECK((st.st_mode & S_IFMT) == S_IFCHR,
          "/dev/input/event0 应是字符设备");
    CHECK(major(st.st_rdev) == 13,
          "/dev/input/event0 主设备号应为 13");
    CHECK(minor(st.st_rdev) == 64,
          "/dev/input/event0 次设备号应为 64 (EVDEV_MINOR_BASE)");

    int fd = open("/dev/input/event0", O_RDONLY | O_NONBLOCK);
    CHECK(fd >= 0, "/dev/input/event0 可用 O_RDONLY|O_NONBLOCK 打开");
    if (fd >= 0) {
        check_clock_selection(fd);
        check_open_clients(fd);
        close(fd);
    }

    TEST_DONE();
}
