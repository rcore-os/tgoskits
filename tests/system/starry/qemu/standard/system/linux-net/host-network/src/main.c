// SPDX-License-Identifier: MIT
// Cross-subsystem contracts that need a real kernel and an isolated netns.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <time.h>
#include <linux/errqueue.h>
#include <net/if.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sched.h>
#include <linux/sched.h>
#include <signal.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>
#include "../../include/cmsg_next.h"

void test_snmp(void);
void check_pipe_splice(void);
void test_linger(void);
void check_net_tracing(void);
void check_datagram_shutdown(void);
void check_loopback_mtu(void);

_Static_assert(sizeof(struct sock_extended_err) == 16, "unexpected IP_RECVERR layout");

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

static int int_option(int fd, int level, int option)
{
    int value = -1;
    socklen_t len = sizeof(value);
    CHECK(getsockopt(fd, level, option, &value, &len) == 0 && len == sizeof(value));
    return value;
}

static int quickack(int fd)
{
    return int_option(fd, IPPROTO_TCP, TCP_QUICKACK);
}

static void set_stream_options(int fd, int family, int enabled, int tos)
{
    struct timeval timeout = {.tv_sec = tos};
    struct linger linger = {.l_onoff = enabled, .l_linger = 1};
    CHECK(setsockopt(fd, SOL_SOCKET, SO_LINGER, &linger, sizeof(linger)) == 0);
    CHECK(setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) == 0);
    CHECK(setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)) == 0);
    CHECK(setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &enabled, sizeof(enabled)) == 0);
    CHECK(setsockopt(fd, IPPROTO_TCP, TCP_KEEPIDLE, &tos, sizeof(tos)) == 0);
    CHECK(setsockopt(fd, SOL_SOCKET, SO_TIMESTAMP, &enabled, sizeof(enabled)) == 0);
    if (family == AF_INET) {
        CHECK(setsockopt(fd, IPPROTO_IP, IP_PKTINFO, &enabled, sizeof(enabled)) == 0);
        CHECK(setsockopt(fd, IPPROTO_IP, IP_RECVTTL, &enabled, sizeof(enabled)) == 0);
        CHECK(setsockopt(fd, IPPROTO_IP, IP_RECVTOS, &enabled, sizeof(enabled)) == 0);
        CHECK(setsockopt(fd, IPPROTO_IP, IP_TTL, &tos, sizeof(tos)) == 0);
        CHECK(setsockopt(fd, IPPROTO_IP, IP_TOS, &tos, sizeof(tos)) == 0);
    } else {
        CHECK(setsockopt(fd, IPPROTO_IPV6, IPV6_RECVPKTINFO, &enabled, sizeof(enabled)) == 0);
        CHECK(setsockopt(fd, IPPROTO_IPV6, IPV6_RECVHOPLIMIT, &enabled, sizeof(enabled)) == 0);
        CHECK(setsockopt(fd, IPPROTO_IPV6, IPV6_RECVTCLASS, &enabled, sizeof(enabled)) == 0);
        CHECK(setsockopt(fd, IPPROTO_IPV6, IPV6_TCLASS, &tos, sizeof(tos)) == 0);
    }
}

static void check_stream_options(int fd, int family, int enabled, int tos)
{
    struct linger linger;
    socklen_t len = sizeof(linger);
    CHECK(getsockopt(fd, SOL_SOCKET, SO_LINGER, &linger, &len) == 0 && len == sizeof(linger));
    CHECK(linger.l_onoff == enabled && linger.l_linger == 1);
    const int timeout_opts[] = {SO_RCVTIMEO, SO_SNDTIMEO};
    for (size_t i = 0; i < 2; ++i) {
        struct timeval timeout;
        len = sizeof(timeout);
        CHECK(getsockopt(fd, SOL_SOCKET, timeout_opts[i], &timeout, &len) == 0);
        CHECK(len == sizeof(timeout) && timeout.tv_sec == tos && timeout.tv_usec == 0);
    }
    CHECK(int_option(fd, SOL_SOCKET, SO_REUSEADDR) == enabled);
    CHECK(int_option(fd, IPPROTO_TCP, TCP_KEEPIDLE) == tos);
    CHECK(int_option(fd, SOL_SOCKET, SO_KEEPALIVE) == 0);
    CHECK(int_option(fd, SOL_SOCKET, SO_TIMESTAMP) == enabled);
    if (family == AF_INET) {
        CHECK(int_option(fd, IPPROTO_IP, IP_PKTINFO) == enabled);
        CHECK(int_option(fd, IPPROTO_IP, IP_RECVTTL) == enabled);
        CHECK(int_option(fd, IPPROTO_IP, IP_RECVTOS) == enabled);
        CHECK(int_option(fd, IPPROTO_IP, IP_TTL) == tos);
        CHECK(int_option(fd, IPPROTO_IP, IP_TOS) == tos);
    } else {
        CHECK(int_option(fd, IPPROTO_IPV6, IPV6_RECVPKTINFO) == enabled);
        CHECK(int_option(fd, IPPROTO_IPV6, IPV6_RECVHOPLIMIT) == enabled);
        CHECK(int_option(fd, IPPROTO_IPV6, IPV6_RECVTCLASS) == enabled);
        CHECK(int_option(fd, IPPROTO_IPV6, IPV6_TCLASS) == tos);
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
    int mode = 0;
    CHECK(quickack(client) == 1);
    CHECK(setsockopt(client, IPPROTO_TCP, TCP_QUICKACK, &mode, sizeof(mode)) == 0);
    CHECK(quickack(client) == 0);
    CHECK(bind(listener, addr, len) == 0 && listen(listener, 4) == 0);
    CHECK(getsockname(listener, addr, &len) == 0);
    set_stream_options(listener, family, 1, 40);
    check_stream_options(listener, family, 1, 40);
    CHECK(connect(client, addr, len) == 0);
    CHECK(quickack(client) == 1);
    mode = 1;
    CHECK(setsockopt(client, IPPROTO_TCP, TCP_QUICKACK, &mode, sizeof(mode)) == 0);
    ready(listener);
    // The first child is already queued. Only future handshakes see the change.
    set_stream_options(listener, family, 0, 44);
    int server = accept(listener, NULL, NULL);
    CHECK(server >= 0);
    check_stream_options(server, family, 1, 40);
    check_stream_options(listener, family, 0, 44);
    int next = socket(family, SOCK_STREAM, 0);
    CHECK(next >= 0 && connect(next, addr, len) == 0);
    ready(listener);
    int child = accept4(listener, NULL, NULL, SOCK_CLOEXEC);
    CHECK(child >= 0);
    check_stream_options(child, family, 0, 44);
    set_stream_options(server, family, 0, 48);
    set_stream_options(child, family, 1, 52);
    check_stream_options(server, family, 0, 48);
    check_stream_options(child, family, 1, 52);
    check_stream_options(listener, family, 0, 44);
    close_fd(child);
    close_fd(next);
    mode = 2;
    CHECK(setsockopt(server, IPPROTO_TCP, TCP_QUICKACK, &mode, sizeof(mode)) == 0);
    CHECK(quickack(server) == 1);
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

// Issue every open before draining the shared accept queue. The peer port,
// not completion order, identifies each connection across listener replicas.
static void concurrent_streams(void)
{
    enum { FLOWS = 16 };
    int clients[FLOWS], servers[FLOWS];
    in_port_t ports[FLOWS];
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(addr);
    int listener = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    int ep = epoll_create1(0);
    struct epoll_event ev = {.events = EPOLLIN, .data.fd = listener};
    CHECK(listener >= 0 && ep >= 0);
    CHECK(bind(listener, (void *)&addr, len) == 0);
    CHECK(getsockname(listener, (void *)&addr, &len) == 0);
    CHECK(listen(listener, 1) == 0 && listen(listener, FLOWS) == 0);
    struct sockaddr_in remote;
    socklen_t remote_len = sizeof(remote);
    CHECK(getpeername(listener, (void *)&remote, &remote_len) == -1 && errno == ENOTCONN);
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, listener, &ev) == 0);
    for (int i = 0; i < FLOWS; i++) {
        struct sockaddr_in local;
        socklen_t size = sizeof(local);
        servers[i] = -1;
        clients[i] = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
        CHECK(clients[i] >= 0);
        int rc = connect(clients[i], (void *)&addr, len);
        CHECK(rc == 0 || (rc == -1 && errno == EINPROGRESS));
        CHECK(getsockname(clients[i], (void *)&local, &size) == 0);
        ports[i] = local.sin_port;
    }
    for (int i = 0; i < FLOWS; i++) {
        struct sockaddr_in peer;
        socklen_t size = sizeof(peer);
        CHECK(epoll_wait(ep, &ev, 1, 2000) == 1);
        CHECK(ev.data.fd == listener && (ev.events & EPOLLIN));
        // Some libc wrappers retry EINVAL with accept(), consuming a connection.
        if (i == 0)
            CHECK(syscall(SYS_accept4, listener, NULL, NULL, SOCK_DGRAM) == -1 && errno == EINVAL);
        int fd = accept4(listener, (void *)&peer, &size, SOCK_CLOEXEC | SOCK_NONBLOCK);
        CHECK(fd >= 0 && size == sizeof(peer));
        int flags = fcntl(fd, F_GETFL);
        CHECK(flags >= 0 && (flags & O_NONBLOCK) && fcntl(fd, F_GETFD) == FD_CLOEXEC);
        remote_len = sizeof(remote);
        CHECK(getpeername(fd, (void *)&remote, &remote_len) == 0);
        CHECK(remote_len == size && remote.sin_family == AF_INET && remote.sin_port == peer.sin_port);
        CHECK(remote.sin_addr.s_addr == peer.sin_addr.s_addr);
        int index = 0;
        while (index < FLOWS && ports[index] != peer.sin_port)
            index++;
        CHECK(index < FLOWS && servers[index] == -1);
        servers[index] = fd;
    }
    CHECK(epoll_wait(ep, &ev, 1, 0) == 0);
    CHECK(accept(listener, NULL, NULL) == -1 && errno == EAGAIN);
    close_fd(ep);
    close_fd(listener);

    // Accepted children survive their listener. Half-close all clients
    // before reading any replies to keep every connection live together.
    for (int i = 0; i < FLOWS; i++) {
        uint8_t byte = i;
        CHECK(write(clients[i], &byte, 1) == 1);
        CHECK(shutdown(clients[i], SHUT_WR) == 0);
    }
    for (int i = FLOWS - 1; i >= 0; i--) {
        uint8_t byte;
        ready(servers[i]);
        CHECK(read(servers[i], &byte, 1) == 1 && byte == i);
        ready(servers[i]);
        CHECK(read(servers[i], &byte, 1) == 0);
        byte = i + FLOWS;
        CHECK(write(servers[i], &byte, 1) == 1);
        close_fd(servers[i]);
    }
    for (int i = 0; i < FLOWS; i++) {
        uint8_t byte;
        ready(clients[i]);
        CHECK(read(clients[i], &byte, 1) == 1 && byte == i + FLOWS);
        ready(clients[i]);
        CHECK(read(clients[i], &byte, 1) == 0);
        close_fd(clients[i]);
    }
}

// Each connected socket sharing the same local port must receive only
// its own peer's datagrams. Closing one must leave the other binding live.
static void connected_datagrams(void)
{
    int receivers[2], senders[2], enabled = 1;
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(addr);
    for (int i = 0; i < 2; i++) {
        receivers[i] = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
        senders[i] = socket(AF_INET, SOCK_DGRAM, 0);
        CHECK(receivers[i] >= 0 && senders[i] >= 0);
        CHECK(setsockopt(receivers[i], SOL_SOCKET, SO_REUSEPORT, &enabled, sizeof(enabled)) == 0);
        CHECK(bind(receivers[i], (void *)&addr, len) == 0);
        CHECK(getsockname(receivers[i], (void *)&addr, &len) == 0);
        struct sockaddr_in peer = {.sin_family = AF_INET, .sin_addr = addr.sin_addr};
        CHECK(bind(senders[i], (void *)&peer, len) == 0);
        CHECK(getsockname(senders[i], (void *)&peer, &len) == 0);
        CHECK(connect(receivers[i], (void *)&peer, len) == 0);
        CHECK(connect(senders[i], (void *)&addr, len) == 0);
    }
    int other = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(other >= 0);
    CHECK(bind(other, (void *)&addr, len) == -1 && errno == EADDRINUSE);
    // A later invalid vector reports the completed prefix and preserves
    // the failed slot's output field.
    struct iovec data[] = {{"a", 1}, {NULL, 1}};
    struct mmsghdr batch[] = {
        {.msg_hdr = {.msg_iov = &data[0], .msg_iovlen = 1}},
        {.msg_hdr = {.msg_iov = &data[1], .msg_iovlen = 1}, .msg_len = 42},
    };
    CHECK(sendmmsg(senders[0], batch, 2, 0) == 1);
    CHECK(batch[0].msg_len == 1 && batch[1].msg_len == 42);
    CHECK(write(senders[1], "b", 1) == 1);
    char byte;
    for (int i = 0; i < 2; i++) {
        ready(receivers[i]);
        CHECK(read(receivers[i], &byte, 1) == 1 && byte == 'a' + i);
        CHECK(read(receivers[i], &byte, 1) == -1 && errno == EAGAIN);
        close_fd(receivers[i]);
        close_fd(senders[i]);
        if (i == 0)
            CHECK(bind(other, (void *)&addr, len) == -1 && errno == EADDRINUSE);
    }
    CHECK(bind(other, (void *)&addr, len) == 0);
    close_fd(other);
}

// Linux v7.4 net/ipv4/ip_sockglue.c:ip_recv_error and
// net/ipv6/datagram.c:ipv6_recv_error distinguish the quoted destination
// from the reporting router. SO_ERROR and MSG_ERRQUEUE have separate reads.
static void datagram_errors(int family)
{
    const int v6 = family == AF_INET6;
    const int level = v6 ? IPPROTO_IPV6 : IPPROTO_IP;
    const int option = v6 ? IPV6_RECVERR : IP_RECVERR;
    const int mtu = v6 ? IPV6_MTU : IP_MTU;
    struct sockaddr_in v4 = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    struct sockaddr_in6 v6addr = {.sin6_family = AF_INET6, .sin6_addr = IN6ADDR_LOOPBACK_INIT};
    struct sockaddr *peer = v6 ? (void *)&v6addr : (void *)&v4;
    socklen_t len = v6 ? sizeof(v6addr) : sizeof(v4);
    int target = socket(family, SOCK_DGRAM, 0);
    int fd = socket(family, SOCK_DGRAM, 0);
    int value = 0, on = 1;
    socklen_t size = sizeof(value);
    CHECK(fd >= 0 && target >= 0);
    CHECK(getsockopt(fd, level, mtu, &value, &size) == -1 && errno == ENOTCONN);
    CHECK(setsockopt(fd, level, option, &on, sizeof(on)) == 0);
    CHECK(getsockopt(fd, level, option, &value, &size) == 0 && value == 1);
    if (v6)
        CHECK(getsockopt(fd, IPPROTO_IP, IP_RECVERR, &value, &size) == 0 && value == 0);
    CHECK(bind(target, peer, len) == 0 && getsockname(target, peer, &len) == 0);
    CHECK(connect(fd, peer, len) == 0);
    CHECK(getsockopt(fd, level, mtu, &value, &size) == 0 && value >= (v6 ? 1280 : 68));
    close_fd(target);

    struct pollfd p = {.fd = fd};
    struct sockaddr_storage destination;
    union {
        struct cmsghdr align;
        unsigned char data[128];
    } control;
    char payload[8];
    struct iovec iov = {.iov_base = payload, .iov_len = sizeof(payload)};
    struct msghdr msg = {.msg_name = &destination, .msg_namelen = sizeof(destination),
                         .msg_iov = &iov, .msg_iovlen = 1,
                         .msg_control = control.data, .msg_controllen = sizeof(control.data)};
    CHECK(recvmsg(fd, &msg, MSG_ERRQUEUE) == -1 && errno == EAGAIN);
    CHECK(send(fd, "quoted", 6, 0) == 6);
    CHECK(poll(&p, 1, 2000) == 1 && (p.revents & POLLERR));
    CHECK(getsockopt(fd, SOL_SOCKET, SO_ERROR, &value, &size) == 0 && value == ECONNREFUSED);
    CHECK(poll(&p, 1, 0) == 1 && (p.revents & POLLERR));
    CHECK(recvmsg(fd, &msg, MSG_ERRQUEUE) == 6 && !memcmp(payload, "quoted", 6));
    CHECK(msg.msg_flags == MSG_ERRQUEUE && msg.msg_namelen == len);
    CHECK(!memcmp(&destination, peer, len));
    struct cmsghdr *c = CMSG_FIRSTHDR(&msg);
    CHECK(c && c->cmsg_level == level && c->cmsg_type == option);
    CHECK(c->cmsg_len == CMSG_LEN(sizeof(struct sock_extended_err) + len));
    struct sock_extended_err *err = (void *)CMSG_DATA(c);
    CHECK(err->ee_errno == ECONNREFUSED && err->ee_info == 0 && err->ee_data == 0);
    CHECK(err->ee_origin == (v6 ? SO_EE_ORIGIN_ICMP6 : SO_EE_ORIGIN_ICMP));
    CHECK(err->ee_type == (v6 ? 1 : 3) && err->ee_code == (v6 ? 4 : 3));
    struct sockaddr *offender = SO_EE_OFFENDER(err);
    CHECK(offender->sa_family == family);
    if (v6) {
        struct sockaddr_in6 *addr = (void *)offender;
        CHECK(addr->sin6_port == 0 && IN6_IS_ADDR_LOOPBACK(&addr->sin6_addr));
    } else {
        struct sockaddr_in *addr = (void *)offender;
        CHECK(addr->sin_port == 0 && addr->sin_addr.s_addr == htonl(INADDR_LOOPBACK));
    }
    CHECK(poll(&p, 1, 0) == 0);
    CHECK(send(fd, "again", 5, 0) == 5);
    CHECK(poll(&p, 1, 2000) == 1 && (p.revents & POLLERR));
    iov.iov_len = 2;
    msg.msg_controllen = CMSG_LEN(sizeof(*err));
    CHECK(recvmsg(fd, &msg, MSG_ERRQUEUE | MSG_TRUNC | MSG_PEEK) == 2);
    CHECK(!memcmp(payload, "ag", 2) && msg.msg_flags == (MSG_ERRQUEUE | MSG_TRUNC | MSG_CTRUNC));
    c = CMSG_FIRSTHDR(&msg);
    CHECK(c && c->cmsg_len == CMSG_LEN(sizeof(*err)));
    CHECK(recvmsg(fd, &msg, MSG_ERRQUEUE) == -1 && errno == EAGAIN);
    close_fd(fd);
}

// Linux v7.4 net/ipv6/datagram.c emits packet information before the hop
// limit. A short control buffer still receives the prefix of the next cmsg.
static void ipv6_control(void)
{
    int rx = socket(AF_INET6, SOCK_DGRAM, 0);
    int tx = socket(AF_INET6, SOCK_DGRAM, 0);
    struct sockaddr_in6 peer = {.sin6_family = AF_INET6, .sin6_addr = IN6ADDR_LOOPBACK_INIT};
    struct ifreq lo = {.ifr_name = "lo"};
    socklen_t len = sizeof(peer);
    CHECK(rx >= 0 && tx >= 0 && ioctl(tx, SIOCGIFINDEX, &lo) == 0);
    CHECK(bind(rx, (void *)&peer, len) == 0 && getsockname(rx, (void *)&peer, &len) == 0);
    CHECK(connect(tx, (void *)&peer, len) == 0);
    struct in6_pktinfo info = {.ipi6_addr = IN6ADDR_LOOPBACK_INIT, .ipi6_ifindex = lo.ifr_ifindex};
    CHECK(setsockopt(tx, IPPROTO_IPV6, IPV6_PKTINFO, &info, sizeof(info) - 1) == -1 && errno == EINVAL);
    CHECK(setsockopt(tx, IPPROTO_IPV6, IPV6_PKTINFO, &info, sizeof(info)) == 0);

    enum { CAP = CMSG_SPACE(sizeof(info)) + CMSG_SPACE(sizeof(int)) };
    union {
        struct cmsghdr align;
        unsigned char bytes[CAP];
    } ctl = {0};
    char data[2] = {'a', 0};
    struct iovec iov = {.iov_base = data, .iov_len = 1};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1,
                         .msg_control = ctl.bytes, .msg_controllen = CAP};
    struct cmsghdr *pkt = CMSG_FIRSTHDR(&msg);
    pkt->cmsg_level = IPPROTO_IPV6;
    pkt->cmsg_type = IPV6_PKTINFO;
    pkt->cmsg_len = CMSG_LEN(sizeof(info));
    memcpy(CMSG_DATA(pkt), &info, sizeof(info));
    struct cmsghdr *hop = next_control(&msg, pkt);
    CHECK(hop);
    hop->cmsg_level = IPPROTO_IPV6;
    hop->cmsg_type = IPV6_HOPLIMIT;
    hop->cmsg_len = CMSG_LEN(sizeof(int));
    int limit = 256;
    memcpy(CMSG_DATA(hop), &limit, sizeof(limit));
    CHECK(sendmsg(tx, &msg, 0) == -1 && errno == EINVAL);

    int on = 1, off = 0, enabled;
    socklen_t size = sizeof(enabled);
    CHECK(setsockopt(rx, IPPROTO_IPV6, IPV6_RECVPKTINFO, &on, sizeof(on)) == 0);
    CHECK(setsockopt(rx, IPPROTO_IPV6, IPV6_RECVHOPLIMIT, &on, sizeof(on)) == 0);
    CHECK(getsockopt(rx, IPPROTO_IPV6, IPV6_RECVPKTINFO, &enabled, &size) == 0 && enabled == 1);
    CHECK(getsockopt(rx, IPPROTO_IPV6, IPV6_RECVHOPLIMIT, &enabled, &size) == 0 && enabled == 1);
    limit = 37;
    memcpy(CMSG_DATA(hop), &limit, sizeof(limit));
    CHECK(sendmsg(tx, &msg, MSG_MORE) == 1);
    CHECK(write(tx, "b", 1) == 1);
    ready(rx);
    iov.iov_len = 2;
    msg.msg_controllen = CMSG_SPACE(sizeof(info)) + CMSG_LEN(1);
    CHECK(recvmsg(rx, &msg, MSG_PEEK) == 2 && msg.msg_flags == MSG_CTRUNC);
    pkt = CMSG_FIRSTHDR(&msg);
    CHECK(pkt && pkt->cmsg_len == CMSG_LEN(sizeof(info)));
    hop = next_control(&msg, pkt);
    CHECK(hop && hop->cmsg_type == IPV6_HOPLIMIT && hop->cmsg_len == CMSG_LEN(1));
    memset(&ctl, 0, sizeof(ctl));
    msg.msg_controllen = CAP;
    CHECK(recvmsg(rx, &msg, 0) == 2 && !memcmp(data, "ab", 2) && msg.msg_flags == 0);
    pkt = CMSG_FIRSTHDR(&msg);
    CHECK(pkt && pkt->cmsg_level == IPPROTO_IPV6 && pkt->cmsg_type == IPV6_PKTINFO);
    CHECK(pkt->cmsg_len == CMSG_LEN(sizeof(info)) && !memcmp(CMSG_DATA(pkt), &info, sizeof(info)));
    hop = next_control(&msg, pkt);
    CHECK(hop && hop->cmsg_level == IPPROTO_IPV6 && hop->cmsg_type == IPV6_HOPLIMIT);
    CHECK(hop->cmsg_len == CMSG_LEN(sizeof(limit)) && !memcmp(CMSG_DATA(hop), &limit, sizeof(limit)));

    CHECK(setsockopt(rx, IPPROTO_IPV6, IPV6_RECVPKTINFO, &off, sizeof(off)) == 0);
    CHECK(setsockopt(rx, IPPROTO_IPV6, IPV6_RECVHOPLIMIT, &off, sizeof(off)) == 0);
    // The observer must be active at socket creation, before bind or the first read.
    int raw = socket(AF_INET6, SOCK_RAW, IPPROTO_UDP);
    CHECK(raw >= 0);
    CHECK(write(tx, "x", 1) == 1);
    ready(rx);
    msg.msg_controllen = CAP;
    CHECK(recvmsg(rx, &msg, 0) == 1 && data[0] == 'x' && msg.msg_controllen == 0 && msg.msg_flags == 0);
    // An IPv6 raw reader sees the transport header and payload, without the IPv6 header.
    ready(raw);
    unsigned char packet[64];
    int available;
    CHECK(ioctl(raw, FIONREAD, &available) == 0 && available == 9);
    struct iovec header = {.iov_base = packet, .iov_len = 8};
    struct mmsghdr peek = {.msg_hdr = {.msg_iov = &header, .msg_iovlen = 1}};
    CHECK(recvmmsg(raw, &peek, 1, MSG_PEEK | MSG_TRUNC, NULL) == 1);
    CHECK(peek.msg_len == 9 && (peek.msg_hdr.msg_flags & MSG_TRUNC));
    CHECK(!memcmp(packet + 2, &peer.sin6_port, 2));
    CHECK(recvfrom(raw, packet, sizeof(packet), 0, NULL, NULL) == 9);
    CHECK(!memcmp(packet + 2, &peer.sin6_port, 2));
    CHECK(packet[4] == 0 && packet[5] == 9 && packet[8] == 'x');
    CHECK(ioctl(raw, FIONREAD, &available) == 0 && available == 0);
    struct sockaddr_in6 observer = {.sin6_family = AF_INET6, .sin6_addr = IN6ADDR_LOOPBACK_INIT};
    CHECK(bind(raw, (void *)&observer, sizeof(observer)) == 0);
    len = sizeof(observer);
    CHECK(getsockname(raw, (void *)&observer, &len) == 0 && len == sizeof(observer));
    CHECK(IN6_IS_ADDR_LOOPBACK(&observer.sin6_addr) && observer.sin6_port == htons(IPPROTO_UDP));
    CHECK(write(tx, "y", 1) == 1);
    ready(raw);
    CHECK(read(raw, packet, sizeof(packet)) == 9 && packet[8] == 'y');
    ready(rx);
    CHECK(recv(rx, data, sizeof(data), 0) == 1 && data[0] == 'y');
    close_fd(raw);
    close_fd(tx);
    close_fd(rx);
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

// Keep the child alive until the parent has joined its namespace by pidfd.
// The socketpair itself must remain usable across both namespace changes.
static void child_namespace(int use_clone3, int orig, int inherited, uint64_t original)
{
    int channel[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, channel) == 0);
    struct clone_args args = {.flags = CLONE_NEWNET, .exit_signal = SIGCHLD};
    pid_t pid = use_clone3 ? syscall(SYS_clone3, &args, sizeof(args))
                           : syscall(SYS_clone, CLONE_NEWNET | SIGCHLD, 0, 0, 0, 0);
    CHECK(pid >= 0);
    if (pid == 0) {
        close_fd(channel[0]);
        int fd = socket(AF_INET, SOCK_DGRAM, 0);
        CHECK(fd >= 0 && net_cookie(inherited) == original);
        uint64_t id = net_cookie(fd);
        CHECK(id != original);
        CHECK(write(channel[1], &id, sizeof(id)) == sizeof(id));
        char ack;
        CHECK(read(channel[1], &ack, 1) == 1 && ack == 'x');
        _exit(0);
    }

    close_fd(channel[1]);
    uint64_t id;
    CHECK(recv(channel[0], &id, sizeof(id), MSG_WAITALL) == sizeof(id));
    int pidfd = syscall(SYS_pidfd_open, pid, 0);
    CHECK(pidfd >= 0 && id != original);
    CHECK(setns(pidfd, 0) == -1 && errno == EINVAL);
    int before = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(before >= 0 && net_cookie(before) == original);
    CHECK(setns(pidfd, CLONE_NEWNET) == 0);
    int joined = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(joined >= 0 && net_cookie(joined) == id && net_cookie(before) == original);
    CHECK(write(channel[0], "x", 1) == 1);
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    close_fd(pidfd);
    close_fd(channel[0]);
    CHECK(setns(orig, CLONE_NEWNET) == 0);
    struct sockaddr_in any = {.sin_family = AF_INET};
    CHECK(net_cookie(joined) == id && bind(joined, (void *)&any, sizeof(any)) == 0);
    close_fd(joined);
    close_fd(before);
}

static void check_snmp(unsigned received, unsigned sent, unsigned opens)
{
    FILE *f = fopen("/proc/net/snmp", "r");
    CHECK(f);
    char line[512];
    unsigned long long in, out, active, passive;
    int tcp = 0, udp = 0;
    while (fgets(line, sizeof(line), f)) {
        if (sscanf(line, "Udp: %llu %*u %*u %llu", &in, &out) == 2) {
            CHECK(in == received && out == sent);
            udp++;
        }
        if (sscanf(line, "Tcp: %*u %*u %*u %*d %llu %llu", &active, &passive) == 2) {
            CHECK(active == opens && passive == opens);
            tcp++;
        }
    }
    CHECK(!ferror(f) && tcp == 1 && udp == 1 && fclose(f) == 0);
}

static int socket_option(int fd, int option)
{
    int value = -1;
    socklen_t len = sizeof(value);
    CHECK(getsockopt(fd, SOL_SOCKET, option, &value, &len) == 0 && len == sizeof(value));
    return value;
}

static int check_buffers(int fd)
{
    int send_size = 8192, recv_size = 12288;
    CHECK(setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &send_size, sizeof(send_size)) == 0);
    CHECK(setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &recv_size, sizeof(recv_size)) == 0);
    CHECK(socket_option(fd, SO_SNDBUF) == 2 * send_size);
    CHECK(socket_option(fd, SO_RCVBUF) == 2 * recv_size);
    return 2 * send_size;
}

static void local_record_buffers(void)
{
    // Both datagrams and sequenced packets use Linux unix_dgram_sendmsg.
    const int types[] = { SOCK_DGRAM, SOCK_SEQPACKET };
    for (size_t i = 0; i < sizeof(types) / sizeof(types[0]); i++) {
        int pair[2];
        CHECK(socketpair(AF_UNIX, types[i], 0, pair) == 0);
        size_t limit = check_buffers(pair[0]) - 32;
        char *data = malloc(limit + 1), *received = malloc(limit + 1);
        CHECK(data && received);
        memset(data, 0x5a, limit + 1);
        CHECK(send(pair[0], data, limit + 1, MSG_DONTWAIT) == -1 && errno == EMSGSIZE);
        CHECK(socket_option(pair[0], SO_ERROR) == 0);
        CHECK(recv(pair[1], received, limit + 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
        CHECK(send(pair[0], data, limit, MSG_DONTWAIT) == (ssize_t)limit);
        CHECK(recv(pair[1], received, 1, MSG_DONTWAIT | MSG_PEEK) == 1);
        struct pollfd out = {.fd = pair[0], .events = POLLOUT};
        CHECK(poll(&out, 1, 0) == 0);
        CHECK(send(pair[0], "x", 1, MSG_DONTWAIT) == -1 && errno == EAGAIN);
        CHECK(recv(pair[1], received, limit + 1, MSG_DONTWAIT) == (ssize_t)limit);
        CHECK(!memcmp(data, received, limit));
        CHECK(poll(&out, 1, 0) == 1 && out.revents == POLLOUT);
        free(received);
        free(data);
        close_fd(pair[1]);
        close_fd(pair[0]);
    }
}

static void peer_reset(int type)
{
    int pair[2];
    CHECK(socketpair(AF_UNIX, type, 0, pair) == 0);
    CHECK(send(pair[0], "x", 1, 0) == 1);
    close_fd(pair[1]);
    struct pollfd p = {.fd = pair[0]};
    CHECK(poll(&p, 1, 0) == 1 && (p.revents & POLLERR));
    CHECK(socket_option(pair[0], SO_ERROR) == ECONNRESET);
    CHECK(socket_option(pair[0], SO_ERROR) == 0);
    CHECK(poll(&p, 1, 0) == 1 && !(p.revents & POLLERR) && (p.revents & POLLHUP));
    char c;
    CHECK(recv(pair[0], &c, 1, MSG_DONTWAIT) == 0);
    close_fd(pair[0]);
}

static void shutdown_and_drain(void)
{
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(addr);
    const int types[] = { SOCK_STREAM, SOCK_DGRAM };
    for (size_t i = 0; i < sizeof(types) / sizeof(types[0]); i++) {
        for (int bound = 0; bound < 2; bound++) {
            int fd = socket(AF_INET, types[i], 0);
            CHECK(fd >= 0);
            if (bound)
                CHECK(bind(fd, (void *)&addr, len) == 0);
            else
                check_buffers(fd);
            for (int how = SHUT_RD; how <= SHUT_RDWR; how++)
                CHECK(shutdown(fd, how) == -1 && errno == ENOTCONN);
            CHECK(shutdown(fd, -1) == -1 && errno == EINVAL);
            CHECK(shutdown(fd, 3) == -1 && errno == EINVAL);
            close_fd(fd);
        }
        int local = socket(AF_UNIX, types[i], 0);
        CHECK(local >= 0 && shutdown(local, SHUT_RDWR) == 0);
        close_fd(local);
    }

    int pair[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
    check_buffers(pair[1]);
    CHECK(send(pair[1], "end", 3, 0) == 3);
    close_fd(pair[1]);
    char buf[8];
    CHECK(recv(pair[0], buf, sizeof(buf), MSG_DONTWAIT) == 3 && !memcmp(buf, "end", 3));
    CHECK(recv(pair[0], buf, sizeof(buf), MSG_DONTWAIT) == 0);
    close_fd(pair[0]);

    int rx = socket(AF_INET, SOCK_DGRAM, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(rx >= 0 && tx >= 0 && bind(rx, (void *)&addr, len) == 0);
    CHECK(getsockname(rx, (void *)&addr, &len) == 0);
    CHECK(connect(tx, (void *)&addr, len) == 0);
    int mode;
    socklen_t size = sizeof(mode);
    CHECK(getsockopt(tx, IPPROTO_IP, IP_MTU_DISCOVER, &mode, &size) == 0 && mode == 1);
    for (int i = 0; i <= 5; i++) {
        CHECK(setsockopt(tx, IPPROTO_IP, IP_MTU_DISCOVER, &i, sizeof(i)) == 0);
        CHECK(getsockopt(tx, IPPROTO_IP, IP_MTU_DISCOVER, &mode, &size) == 0 && mode == i);
    }
    mode = 6;
    CHECK(setsockopt(tx, IPPROTO_IP, IP_MTU_DISCOVER, &mode, size) == -1 && errno == EINVAL);
    CHECK(send(tx, "last", 4, 0) == 4);
    close_fd(tx);
    ready(rx);
    CHECK(recv(rx, buf, sizeof(buf), MSG_DONTWAIT) == 4 && !memcmp(buf, "last", 4));
    close_fd(rx);
}

int main(void)
{
    alarm(20);
    check_net_tracing();
    local_credentials();
    local_record_buffers();
    peer_reset(SOCK_STREAM);
    peer_reset(SOCK_SEQPACKET);
    int orig = open("/proc/self/ns/net", O_RDONLY);
    CHECK(orig >= 0);
    int old = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(addr);
    CHECK(old >= 0 && bind(old, (void *)&addr, len) == 0);
    CHECK(getsockname(old, (void *)&addr, &len) == 0);
    uint64_t original = net_cookie(old);
    child_namespace(0, orig, old, original);
    child_namespace(1, orig, old, original);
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
    // A connected socket must see changes to its own route. The interface
    // belongs to this unshared namespace and is discarded with it.
    int limit, discover = IP_PMTUDISC_DO;
    socklen_t limit_len = sizeof(limit);
    CHECK(getsockopt(client, IPPROTO_IP, IP_MTU, &limit, &limit_len) == 0 && limit == 65535);
    lo.ifr_mtu = 1400;
    CHECK(ioctl(client, SIOCSIFMTU, &lo) == 0);
    CHECK(getsockopt(client, IPPROTO_IP, IP_MTU, &limit, &limit_len) == 0 && limit == 1400);
    CHECK(setsockopt(client, IPPROTO_IP, IP_MTU_DISCOVER, &discover, sizeof(discover)) == 0);
    char too_large[1400 - 20 - 8 + 1] = {0};
    CHECK(send(client, too_large, sizeof(too_large), 0) == -1 && errno == EMSGSIZE);
    check_snmp(0, 0, 0);
    CHECK(send(client, "abcd", 4, 0) == 4);
    ready(server);
    char buf[8] = {0};
    CHECK(recv(server, buf, 2, MSG_PEEK | MSG_TRUNC) == 4 && !memcmp(buf, "ab", 2));
    CHECK(recv(old, buf, sizeof(buf), 0) == -1 && errno == EAGAIN);
    check_snmp(0, 1, 0);
    stream(AF_INET);
    stream(AF_INET6);
    check_snmp(0, 1, 4);
    CHECK(recv(server, buf, sizeof(buf), 0) == 4 && !memcmp(buf, "abcd", 4));
    check_snmp(1, 1, 4);
    test_snmp();
    check_pipe_splice();
    test_linger();
    check_datagram_shutdown();
    check_loopback_mtu();
    CHECK(send(client, "tail", 4, 0) == 4);
    ready(server);
    concurrent_streams();
    shutdown_and_drain();
    connected_datagrams();
    datagram_errors(AF_INET);
    datagram_errors(AF_INET6);
    ipv6_control();
    CHECK(setns(orig, CLONE_NEWNET) == 0);
    CHECK(net_cookie(old) == original && net_cookie(server) != original);
    CHECK(recv(server, buf, sizeof(buf), 0) == 4 && !memcmp(buf, "tail", 4));
    CHECK(send(client, "", 0, 0) == 0);
    ready(server);
    CHECK(recv(server, buf, sizeof(buf), 0) == 0);
    close_fd(server);
    close_fd(client);
    close_fd(old);
    close_fd(orig);
    return 0;
}
