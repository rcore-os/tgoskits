#define _GNU_SOURCE
#include "test_framework.h"
#include "test_control.h"
#include <dirent.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <stdint.h>
#include <string.h>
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

#define KEY_F10 68
#define EVIOCGBIT_KEY(len) _IOC(_IOC_READ, 'E', 0x21, len)

/* Enumeration order depends on the bus. Route the QMP check to a keyboard. */
static int find_keyboard(char *path, size_t size)
{
    DIR *dir = opendir("/dev/input");
    if (!dir) return -1;
    struct dirent *entry;
    int found = -1;
    while ((entry = readdir(dir))) {
        if (strncmp(entry->d_name, "event", 5)) continue;
        snprintf(path, size, "/dev/input/%s", entry->d_name);
        int fd = open(path, O_RDONLY | O_NONBLOCK);
        if (fd < 0) continue;
        unsigned char keys[KEY_F10 / 8 + 1] = {0};
        long n = syscall(SYS_ioctl, fd, EVIOCGBIT_KEY(sizeof(keys)), keys);
        CHECK(close(fd) == 0, "close keyboard probe");
        if (n == (long)sizeof(keys) && (keys[KEY_F10 / 8] & (1U << (KEY_F10 % 8)))) {
            found = 0;
            break;
        }
    }
    CHECK(closedir(dir) == 0, "close input directory");
    return found;
}

static int64_t clock_nanoseconds(int clock)
{
    struct timespec now = {0};
    CHECK_RET(syscall(SYS_clock_gettime, clock, &now), 0,
              "sample the clock used by the input client");
    return (int64_t)now.tv_sec * 1000000000 + now.tv_nsec;
}

/* A ready marker lets the host inject one real F10 press through QMP. */
static void check_event_timestamps(const char *timestamp_device)
{
    int clocks[4] = {CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME, CLOCK_MONOTONIC};
    struct pollfd clients[4];
    int64_t before[4];
    unsigned observed = 0;
    for (size_t i = 0; i < 4; ++i) {
        clients[i].fd = open(timestamp_device, O_RDONLY | O_NONBLOCK);
        clients[i].events = POLLIN;
        clients[i].revents = 0;
        CHECK(clients[i].fd >= 0, "open an independent input timestamp client");
        if (clients[i].fd >= 0)
            CHECK_RET(syscall(SYS_ioctl, clients[i].fd, EVIOCSCLOCKID, &clocks[i]), 0,
                      "select an independent input timestamp domain");
    }
    int alias = dup(clients[3].fd);
    CHECK(alias >= 0, "duplicate a timestamp client");
    clocks[3] = CLOCK_REALTIME;
    if (alias >= 0) {
        CHECK_RET(syscall(SYS_ioctl, alias, EVIOCSCLOCKID, &clocks[3]), 0,
                  "change the original client's clock through its duplicate");
        close(alias);
    }
    int invalid = CLOCK_PROCESS_CPUTIME_ID;
    CHECK_ERR(syscall(SYS_ioctl, clients[1].fd, EVIOCSCLOCKID, &invalid), EINVAL,
              "an invalid clock preserves the selected event domain");
    for (size_t i = 0; i < 4; ++i) before[i] = clock_nanoseconds(clocks[i]);
    int64_t deadline = clock_nanoseconds(CLOCK_MONOTONIC) + 20000000000LL;
    if (test_control_ready("EVDEV_CLOCK_READY\n") != 0) {
        CHECK(0, "publish the live input readiness signal");
        goto close_clients;
    }
    while (observed != 15) {
        int64_t remaining = deadline - clock_nanoseconds(CLOCK_MONOTONIC);
        if (remaining <= 0) break;
        struct timespec timeout = {.tv_sec = remaining / 1000000000,
                                   .tv_nsec = remaining % 1000000000};
        int ready = syscall(SYS_ppoll, clients, 4, &timeout, NULL, 8);
        CHECK(ready > 0, "the injected key reaches input clients before the deadline");
        if (ready <= 0) break;
        for (size_t i = 0; i < 4; ++i) {
            if (!(clients[i].revents & POLLIN)) continue;
            struct input_event events[16];
            ssize_t bytes = syscall(SYS_read, clients[i].fd, events, sizeof(events));
            CHECK(bytes > 0 && bytes % sizeof(events[0]) == 0,
                  "read complete input_event records through the syscall ABI");
            if (bytes <= 0) continue;
            int64_t after = clock_nanoseconds(clocks[i]);
            for (size_t j = 0; j < (size_t)bytes / sizeof(events[0]); ++j) {
                if (events[j].type != 1 || events[j].code != KEY_F10 || events[j].value != 1)
                    continue;
                int64_t timestamp = (int64_t)events[j].time.tv_sec * 1000000000 +
                                    events[j].time.tv_usec * 1000;
                CHECK(timestamp >= before[i] - 1000 && timestamp <= after,
                      "the actual key timestamp lies within its client's clock bounds");
                observed |= 1U << i;
            }
        }
    }
    CHECK(observed == 15, "independent opens and dup all receive the real key event");
close_clients:
    for (size_t i = 0; i < 4; ++i)
        if (clients[i].fd >= 0) close(clients[i].fd);
}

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

int main(int argc, char **argv)
{
    if (argc == 3 && strcmp(argv[1], "--clock-events-only") == 0) {
        TEST_START("evdev-clock-events");
        check_event_timestamps(argv[2]);
        TEST_DONE();
    }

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
        char keyboard[64];
        int selected = find_keyboard(keyboard, sizeof(keyboard));
        CHECK(selected == 0, "find an input device advertising F10");
        if (selected == 0) check_event_timestamps(keyboard);
        check_open_clients(fd);
        close(fd);
    }

    TEST_DONE();
}
