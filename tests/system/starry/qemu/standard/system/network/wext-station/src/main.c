#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

struct request {
    char name[16];
    union {
        uint32_t mode;
        struct {
            void *pointer;
            uint16_t length, flags;
        } point;
        uint8_t bytes[16];
    } data;
};

static int check(int fd, unsigned cmd, struct request *req, int expected)
{
    errno = 0;
    long ret = syscall(SYS_ioctl, fd, cmd, req);
    if (ret == (expected ? -1 : 0) && errno == expected)
        return 0;
    fprintf(stderr, "WEXT cmd=%#x returned %ld errno=%d expected=%d\n",
            cmd, ret, errno, expected);
    return 1;
}

int main(void)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0)
        return 1;
    struct request mode = {.name = "wext-missing", .data.mode = 2};
    struct request off = {.name = "wext-missing"};
    struct request loopback = {.name = "lo"};
    uint8_t stats[32] = {0};
    struct request point = {.name = "lo", .data.point = {stats, sizeof(stats), 0}};
    /* A missing device takes precedence over a null statistics pointer.
       Existing non-wireless devices cannot supply station information. */
    if (check(fd, 0x8b01, NULL, EFAULT) ||
        check(fd, 0x8b01, &off, ENODEV) ||
        check(fd, 0x8b01, &loopback, EOPNOTSUPP) ||
        check(fd, 0x8b05, NULL, EFAULT) ||
        check(fd, 0x8b05, &off, ENODEV) ||
        check(fd, 0x8b05, &loopback, EOPNOTSUPP) ||
        check(fd, 0x8b07, NULL, EFAULT) ||
        check(fd, 0x8b07, &off, ENODEV) ||
        check(fd, 0x8b07, &loopback, EOPNOTSUPP) ||
        check(fd, 0x8b2d, NULL, EFAULT) ||
        check(fd, 0x8b2d, &off, ENODEV) ||
        check(fd, 0x8b2d, &loopback, EOPNOTSUPP) ||
        check(fd, 0x8b15, &off, ENODEV) ||
        check(fd, 0x8b21, &off, ENODEV) ||
        check(fd, 0x8b0f, &off, ENODEV) ||
        check(fd, 0x8b15, &loopback, EOPNOTSUPP) ||
        check(fd, 0x8b21, &loopback, EOPNOTSUPP) ||
        check(fd, 0x8b0f, &loopback, EFAULT) ||
        check(fd, 0x8b0f, &point, EOPNOTSUPP)) {
        close(fd);
        return 1;
    }
    /* Setters must resolve a visible device before staging changes. */
    struct request invalid = {.name = "lo", .data.point = {NULL, 1, 0}};
    int failed = check(fd, 0x8b06, &mode, ENODEV) ||
                 check(fd, 0x8b04, &mode, ENODEV) ||
                 check(fd, 0x8b34, &off, ENODEV) ||
                 check(fd, 0x8b1a, &off, ENODEV) ||
                 check(fd, 0x8b00, &off, ENODEV) ||
                 check(fd, 0x8b1a, &invalid, EOPNOTSUPP) ||
                 check(fd, 0x8b00, &loopback, EOPNOTSUPP);
    if (!failed && setuid(65534) != 0) {
        perror("setuid");
        close(fd);
        return 125;
    }
    if (!failed)
        failed = check(fd, 0x8b01, &off, ENODEV) ||
                 check(fd, 0x8b01, &loopback, EOPNOTSUPP) ||
                 check(fd, 0x8b05, &off, ENODEV) ||
                 check(fd, 0x8b05, &loopback, EOPNOTSUPP) ||
                 check(fd, 0x8b07, &off, ENODEV) ||
                 check(fd, 0x8b07, &loopback, EOPNOTSUPP) ||
                 check(fd, 0x8b2d, &off, ENODEV) ||
                 check(fd, 0x8b2d, &loopback, EOPNOTSUPP) ||
                 check(fd, 0x8b06, &mode, EPERM) ||
                 check(fd, 0x8b04, &mode, EPERM) ||
                 check(fd, 0x8b34, &off, EPERM) ||
                 check(fd, 0x8b1a, &off, EPERM) ||
                 check(fd, 0x8b00, &loopback, EPERM);
    close(fd);
    if (failed)
        return 1;
    puts("TEST PASSED");
    return 0;
}
