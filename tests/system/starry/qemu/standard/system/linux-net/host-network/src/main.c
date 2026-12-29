// SPDX-License-Identifier: MIT
// Cross-subsystem contracts that need a real kernel and an isolated netns.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <poll.h>
#include <sched.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "%s:%d: %s (%s)\n", __FILE__, __LINE__, #expr, strerror(errno)); \
    exit(1); \
} } while (0)

static void ready(int fd)
{
    struct pollfd p = {.fd = fd, .events = POLLIN};
    CHECK(poll(&p, 1, 2000) == 1 && (p.revents & POLLIN));
}

static void close_fd(int fd)
{
    if (close(fd)) {
        perror("close");
        exit(125);
    }
}

static void stream(int family)
{
    int listener = socket(family, SOCK_STREAM, 0);
    int client = socket(family, SOCK_STREAM, 0);
    struct sockaddr_in v4 = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    struct sockaddr_in6 v6 = {.sin6_family = AF_INET6, .sin6_addr = IN6ADDR_LOOPBACK_INIT};
    struct sockaddr *addr = family == AF_INET ? (void *)&v4 : (void *)&v6;
    socklen_t len = family == AF_INET ? sizeof(v4) : sizeof(v6);
    CHECK(listener >= 0 && client >= 0);
    CHECK(bind(listener, addr, len) == 0 && listen(listener, 4) == 0);
    CHECK(getsockname(listener, addr, &len) == 0);
    CHECK(connect(client, addr, len) == 0);
    ready(listener);
    int server = accept(listener, NULL, NULL);
    CHECK(server >= 0);
    CHECK(send(client, "abc", 3, 0) == 3);
    CHECK(shutdown(client, SHUT_WR) == 0);
    ready(server);
    char data[8] = {0};
    CHECK(recv(server, data, sizeof(data), MSG_PEEK) == 3 && !memcmp(data, "abc", 3));
    CHECK(read(server, data, sizeof(data)) == 3 && !memcmp(data, "abc", 3));
    ready(server);
    CHECK(read(server, data, 1) == 0);
    CHECK(write(server, "z", 1) == 1);
    ready(client);
    CHECK(read(client, data, 1) == 1 && data[0] == 'z');
    close_fd(server);
    close_fd(client);
    close_fd(listener);
}

static void local_credentials(void)
{
    int pair[2], enabled = 1;
    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, pair) == 0);
    CHECK(setsockopt(pair[1], SOL_SOCKET, SO_PASSCRED, &enabled, sizeof(enabled)) == 0);
    int file = open("/dev/null", O_RDONLY);
    CHECK(file >= 0);
    char ch = 'u';
    struct iovec io = {&ch, 1};
    union { struct cmsghdr align; unsigned char bytes[CMSG_SPACE(sizeof(int)) + CMSG_SPACE(sizeof(struct ucred))]; } control = {0};
    struct msghdr msg = {.msg_iov = &io, .msg_iovlen = 1, .msg_control = control.bytes,
                         .msg_controllen = CMSG_SPACE(sizeof(int))};
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    c->cmsg_level = SOL_SOCKET;
    c->cmsg_type = SCM_RIGHTS;
    c->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(c), &file, sizeof(file));
    CHECK(sendmsg(pair[0], &msg, 0) == 1);
    close_fd(file);
    msg.msg_controllen = sizeof(control.bytes);
    CHECK(recvmsg(pair[1], &msg, MSG_CMSG_CLOEXEC) == 1 && !(msg.msg_flags & MSG_CTRUNC));
    int received = -1, cred = 0;
    CHECK(msg.msg_controllen <= sizeof(control.bytes));
    for (size_t off = 0; off < msg.msg_controllen;) {
        size_t left = msg.msg_controllen - off;
        CHECK(left >= CMSG_LEN(0));
        c = (struct cmsghdr *)(control.bytes + off);
        CHECK(c->cmsg_len >= CMSG_LEN(0) && c->cmsg_len <= left);
        CHECK(c->cmsg_level == SOL_SOCKET);
        if (c->cmsg_type == SCM_RIGHTS) {
            CHECK(received == -1 && c->cmsg_len == CMSG_LEN(sizeof(received)));
            memcpy(&received, CMSG_DATA(c), sizeof(received));
        } else if (c->cmsg_type == SCM_CREDENTIALS) {
            struct ucred u;
            CHECK(!cred && c->cmsg_len == CMSG_LEN(sizeof(u)));
            memcpy(&u, CMSG_DATA(c), sizeof(u));
            CHECK(u.pid == getpid() && u.uid == getuid() && u.gid == getgid());
            cred = 1;
        } else {
            CHECK(0);
        }
        off += CMSG_SPACE(c->cmsg_len - CMSG_LEN(0));
    }
    CHECK(cred && received >= 0 && fcntl(received, F_GETFD) == FD_CLOEXEC);
    CHECK(read(received, &ch, 1) == 0);
    close_fd(received);
    close_fd(pair[0]);
    close_fd(pair[1]);
}

#ifndef SO_NETNS_COOKIE
#define SO_NETNS_COOKIE 71
#endif

static uint64_t net_cookie(int fd)
{
    uint64_t id = 0;
    socklen_t len = sizeof(id);
    CHECK(getsockopt(fd, SOL_SOCKET, SO_NETNS_COOKIE, &id, &len) == 0);
    CHECK(len == sizeof(id) && id != 0);
    return id;
}

int main(void)
{
    alarm(20);
    local_credentials();
    int orig = open("/proc/self/ns/net", O_RDONLY);
    CHECK(orig >= 0);
    int old = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(addr);
    CHECK(old >= 0 && bind(old, (void *)&addr, len) == 0);
    CHECK(getsockname(old, (void *)&addr, &len) == 0);
    uint64_t original = net_cookie(old);
    struct sockaddr_un name = {.sun_family = AF_UNIX};
    int n = snprintf(name.sun_path + 1, sizeof(name.sun_path) - 1, "net-%d", getpid());
    CHECK(n > 0 && (size_t)n < sizeof(name.sun_path) - 1);
    socklen_t namelen = offsetof(struct sockaddr_un, sun_path) + 1 + n;
    int first = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(first >= 0 && bind(first, (void *)&name, namelen) == 0);
    CHECK(unshare(CLONE_NEWNET) == 0);
    int second = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(second >= 0 && net_cookie(first) == original && net_cookie(second) != original);
    CHECK(sendto(second, "x", 1, 0, (void *)&name, namelen) == -1 && errno == ECONNREFUSED);
    CHECK(bind(second, (void *)&name, namelen) == 0);
    close_fd(first);
    CHECK(sendto(second, "y", 1, 0, (void *)&name, namelen) == 1);
    char byte;
    CHECK(recv(second, &byte, 1, MSG_DONTWAIT) == 1 && byte == 'y');
    close_fd(second);
    int server = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    int client = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(server >= 0 && client >= 0);
    struct ifreq lo = {.ifr_name = "lo"};
    CHECK(ioctl(server, SIOCGIFFLAGS, &lo) == 0 && !(lo.ifr_flags & IFF_UP));
    lo.ifr_flags |= IFF_UP;
    CHECK(ioctl(server, SIOCSIFFLAGS, &lo) == 0);
    CHECK(bind(server, (void *)&addr, sizeof(addr)) == 0);
    CHECK(connect(client, (void *)&addr, sizeof(addr)) == 0);
    CHECK(send(client, "abcd", 4, 0) == 4);
    ready(server);
    char buf[8] = {0};
    CHECK(recv(server, buf, 2, MSG_PEEK | MSG_TRUNC) == 4 && !memcmp(buf, "ab", 2));
    CHECK(recv(old, buf, sizeof(buf), 0) == -1 && errno == EAGAIN);
    stream(AF_INET);
    stream(AF_INET6);
    CHECK(setns(orig, CLONE_NEWNET) == 0);
    CHECK(net_cookie(old) == original && net_cookie(server) != original);
    CHECK(recv(server, buf, sizeof(buf), 0) == 4 && !memcmp(buf, "abcd", 4));
    CHECK(send(client, "", 0, 0) == 0);
    ready(server);
    CHECK(recv(server, buf, sizeof(buf), 0) == 0);
    close_fd(server);
    close_fd(client);
    close_fd(old);
    close_fd(orig);
    return 0;
}
