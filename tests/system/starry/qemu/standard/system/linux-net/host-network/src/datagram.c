// SPDX-License-Identifier: MIT
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <limits.h>
#include <net/if.h>
#include <poll.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "datagram:%d: %s (%s)\n", __LINE__, #expr, strerror(errno)); \
    exit(1); \
} } while (0)

static void check_mask(int fd, short expected)
{
    struct pollfd p = {.fd = fd, .events = POLLIN | POLLOUT | POLLRDHUP};
    CHECK(poll(&p, 1, 0) == 1 && p.revents == expected);
}

void check_datagram_shutdown(void)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(fd >= 0 && shutdown(fd, SHUT_RD) == -1 && errno == ENOTCONN);
    check_mask(fd, POLLIN | POLLOUT | POLLRDHUP);
    struct sockaddr_in local = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(local);
    CHECK(bind(fd, (void *)&local, len) == 0);
    check_mask(fd, POLLIN | POLLOUT | POLLRDHUP);
    CHECK(close(fd) == 0);

    fd = socket(AF_INET, SOCK_DGRAM, 0);
    int peer = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(fd >= 0 && peer >= 0 && bind(fd, (void *)&local, len) == 0);
    CHECK(getsockname(fd, (void *)&local, &len) == 0 && connect(peer, (void *)&local, len) == 0);
    CHECK(getsockname(peer, (void *)&local, &len) == 0 && connect(fd, (void *)&local, len) == 0);
    CHECK(send(peer, "A", 1, 0) == 1);
    struct pollfd p = {.fd = fd, .events = POLLIN};
    CHECK(poll(&p, 1, 2000) == 1 && p.revents == POLLIN);
    CHECK(shutdown(fd, SHUT_RD) == 0);
    check_mask(fd, POLLIN | POLLOUT | POLLRDHUP);
    char c;
    CHECK(recv(fd, &c, 1, 0) == 1 && c == 'A');
    CHECK(recv(fd, &c, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    CHECK(recv(fd, &c, 1, 0) == 0);
    CHECK(send(peer, "B", 1, 0) == 1);
    // POLLIN remains true after SHUT_RD even before delivery.
    struct timespec start, now;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &start) == 0);
    for (;;) {
        ssize_t n = recv(fd, &c, 1, MSG_DONTWAIT);
        if (n == 1) break;
        CHECK(n == -1 && errno == EAGAIN);
        CHECK(clock_gettime(CLOCK_MONOTONIC, &now) == 0 && now.tv_sec - start.tv_sec < 3);
        sched_yield();
    }
    CHECK(c == 'B');
    CHECK(shutdown(peer, SHUT_WR) == 0);
    check_mask(peer, POLLOUT);
    CHECK(send(peer, "X", 1, MSG_NOSIGNAL) == -1 && errno == EPIPE);
    CHECK(send(fd, "C", 1, 0) == 1 && recv(peer, &c, 1, 0) == 1 && c == 'C');
    CHECK(shutdown(fd, SHUT_WR) == 0);
    check_mask(fd, POLLIN | POLLOUT | POLLRDHUP | POLLHUP);
    CHECK(close(fd) == 0 && close(peer) == 0);
}

void check_loopback_mtu(void)
{
    // Very small MTUs can remove protocol routes. Isolate even a failed test.
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifreq req = {.ifr_name = "lo"};
    CHECK(fd >= 0 && ioctl(fd, SIOCGIFMTU, &req) == 0);
    int parent = req.ifr_mtu;
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        CHECK(unshare(CLONE_NEWNET) == 0);
        int ctl = socket(AF_INET, SOCK_DGRAM, 0);
        CHECK(ctl >= 0 && ioctl(ctl, SIOCGIFMTU, &req) == 0);
        int saved = req.ifr_mtu;
        CHECK(ioctl(ctl, SIOCGIFFLAGS, &req) == 0);
        req.ifr_flags |= IFF_UP;
        CHECK(ioctl(ctl, SIOCSIFFLAGS, &req) == 0);
        struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
        socklen_t len = sizeof(addr);
        int connected = socket(AF_INET, SOCK_DGRAM, 0);
        CHECK(connected >= 0 && bind(ctl, (void *)&addr, len) == 0);
        CHECK(getsockname(ctl, (void *)&addr, &len) == 0 && connect(connected, (void *)&addr, len) == 0);
        int v6 = socket(AF_INET6, SOCK_DGRAM, 0);
        struct sockaddr_in6 peer6 = {
            .sin6_family = AF_INET6, .sin6_port = addr.sin_port, .sin6_addr = IN6ADDR_LOOPBACK_INIT,
        };
        CHECK(v6 >= 0 && connect(v6, (void *)&peer6, sizeof(peer6)) == 0);
        int limit = 0;
        socklen_t size = sizeof(limit);
        CHECK(getsockopt(v6, IPPROTO_IPV6, IPV6_MTU, &limit, &size) == 0 && limit == 65536);
        req.ifr_mtu = INT_MAX;
        CHECK(ioctl(ctl, SIOCSIFMTU, &req) == 0);
        CHECK(getsockopt(connected, IPPROTO_IP, IP_MTU, &limit, &size) == 0 && limit == 65535);
        CHECK(getsockopt(v6, IPPROTO_IPV6, IPV6_MTU, &limit, &size) == 0 && limit == 65575);
        CHECK(close(v6) == 0);
        CHECK(send(connected, "z", 1, 0) == 1);
        char c;
        CHECK(recv(ctl, &c, 1, 0) == 1 && c == 'z');
        req.ifr_mtu = saved;
        CHECK(ioctl(ctl, SIOCSIFMTU, &req) == 0);
        const int values[] = {INT_MIN, -1, 0, 1, 67, 68, 65536, 65537, INT_MAX};
        for (unsigned i = 0; i < sizeof(values) / sizeof(values[0]); ++i) {
            req.ifr_mtu = values[i];
            if (values[i] < 0)
                CHECK(ioctl(ctl, SIOCSIFMTU, &req) == -1 && errno == EINVAL);
            else
                CHECK(ioctl(ctl, SIOCSIFMTU, &req) == 0);
            req.ifr_mtu = -1;
            CHECK(ioctl(ctl, SIOCGIFMTU, &req) == 0);
            CHECK(req.ifr_mtu == (values[i] < 0 ? saved : values[i]));
            if (values[i] >= 0) {
                CHECK(ioctl(ctl, SIOCGIFADDR, &req) == -1 && errno == EADDRNOTAVAIL);
                CHECK(send(connected, "x", 1, 0) == -1 && errno == ENETUNREACH);
            }
        }
        req.ifr_mtu = saved;
        CHECK(ioctl(ctl, SIOCSIFMTU, &req) == 0);
        CHECK(ioctl(ctl, SIOCGIFFLAGS, &req) == 0);
        req.ifr_flags &= ~IFF_UP;
        CHECK(ioctl(ctl, SIOCSIFFLAGS, &req) == 0);
        req.ifr_flags |= IFF_UP;
        CHECK(ioctl(ctl, SIOCSIFFLAGS, &req) == 0);
        CHECK(ioctl(ctl, SIOCGIFADDR, &req) == 0);
        CHECK(send(connected, "y", 1, 0) == 1);
        CHECK(recv(ctl, &c, 1, 0) == 1 && c == 'y');
        CHECK(close(connected) == 0 && close(ctl) == 0);
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(ioctl(fd, SIOCGIFMTU, &req) == 0 && req.ifr_mtu == parent && close(fd) == 0);
}
