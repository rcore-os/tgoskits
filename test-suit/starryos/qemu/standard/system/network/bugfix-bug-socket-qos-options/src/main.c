#define _GNU_SOURCE

#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <netinet/tcp.h>
#include "linux_tcp_info.h"
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#ifndef IPV6_TCLASS
#define IPV6_TCLASS 67
#endif

static int passed;
static int failed;

static void note_pass(const char *name)
{
    printf("PASS: %s\n", name);
    passed++;
}

static void note_fail(const char *name, const char *detail)
{
    printf("FAIL: %s: %s\n", name, detail);
    failed++;
}

static void expect_set_get_int(int fd, int level, int optname, int value,
                               int expected, const char *name)
{
    errno = 0;
    int ret = setsockopt(fd, level, optname, &value, sizeof(value));
    if (ret != 0) {
        char detail[160];
        snprintf(detail, sizeof(detail),
                 "setsockopt ret=%d errno=%d (%s), expected success", ret,
                 errno, strerror(errno));
        note_fail(name, detail);
        return;
    }

    int got = -1;
    socklen_t got_len = sizeof(got);
    errno = 0;
    ret = getsockopt(fd, level, optname, &got, &got_len);
    if (ret == 0 && got == expected && got_len == sizeof(got)) {
        note_pass(name);
        return;
    }

    char detail[180];
    snprintf(detail, sizeof(detail),
             "getsockopt ret=%d errno=%d (%s), got=%d len=%u, expected=%d",
             ret, errno, strerror(errno), got, (unsigned)got_len, expected);
    note_fail(name, detail);
}

static void expect_sockopt_errno(int fd, int level, int optname, int value,
                                 int expected_errno, const char *name)
{
    errno = 0;
    int ret = setsockopt(fd, level, optname, &value, sizeof(value));
    int saved_errno = errno;
    if (ret == -1 && saved_errno == expected_errno) {
        note_pass(name);
        return;
    }

    char detail[160];
    snprintf(detail, sizeof(detail),
             "ret=%d errno=%d (%s), expected -1/%d", ret, saved_errno,
             strerror(saved_errno), expected_errno);
    note_fail(name, detail);
}

static void test_ipv4_tos(void)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        note_fail("create AF_INET TCP socket", strerror(errno));
        return;
    }

    expect_set_get_int(fd, IPPROTO_IP, IP_TOS, 0x2e, 0x2c,
                       "IP_TOS masks user ECN bits");
    expect_set_get_int(fd, IPPROTO_IP, IP_TOS, -1, 0xfc,
                       "IP_TOS truncates negative int like Linux");
    expect_set_get_int(fd, IPPROTO_IP, IP_TOS, 256, 0,
                       "IP_TOS truncates values above 255");
    expect_sockopt_errno(fd, IPPROTO_IPV6, IPV6_TCLASS, 0x20, ENOPROTOOPT,
                         "AF_INET rejects IPV6_TCLASS");

    close(fd);
}

static void test_ipv6_tclass(void)
{
    int fd = socket(AF_INET6, SOCK_STREAM, 0);
    if (fd < 0) {
        note_fail("create AF_INET6 TCP socket", strerror(errno));
        return;
    }

    expect_set_get_int(fd, IPPROTO_IPV6, IPV6_TCLASS, 0x2e, 0x2c,
                       "IPV6_TCLASS masks user ECN bits");
    expect_set_get_int(fd, IPPROTO_IPV6, IPV6_TCLASS, -1, 0,
                       "IPV6_TCLASS -1 resets to default");
    expect_set_get_int(fd, IPPROTO_IPV6, IPV6_TCLASS, 255, 252,
                       "IPV6_TCLASS accepts max byte value");
    expect_sockopt_errno(fd, IPPROTO_IPV6, IPV6_TCLASS, 256, EINVAL,
                         "IPV6_TCLASS rejects values above 255");
    expect_sockopt_errno(fd, IPPROTO_IPV6, IPV6_TCLASS, -2, EINVAL,
                         "IPV6_TCLASS rejects values below -1");

    close(fd);
}

static void test_so_priority(void)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        note_fail("create SO_PRIORITY TCP socket", strerror(errno));
        return;
    }

    expect_set_get_int(fd, SOL_SOCKET, SO_PRIORITY, 0, 0,
                       "SO_PRIORITY accepts zero");
    expect_set_get_int(fd, SOL_SOCKET, SO_PRIORITY, 6, 6,
                       "SO_PRIORITY accepts unprivileged max");
    expect_sockopt_errno(fd, SOL_SOCKET, SO_PRIORITY, 7, EPERM,
                         "SO_PRIORITY rejects privileged value");
    expect_sockopt_errno(fd, SOL_SOCKET, SO_PRIORITY, -1, EPERM,
                         "SO_PRIORITY rejects negative value");

    close(fd);
}

static int expect_recv_ttl(int fd, int expected, const char *name)
{
    int value = -1;
    socklen_t len = sizeof(value);
    if (syscall(SYS_getsockopt, fd, IPPROTO_IP, IP_RECVTTL,
                &value, &len) == 0 && value == expected &&
        len == sizeof(value)) {
        note_pass(name);
        return 1;
    }
    char detail[128];
    snprintf(detail, sizeof(detail), "value=%d len=%u errno=%d expected=%d",
             value, (unsigned)len, errno, expected);
    note_fail(name, detail);
    return 0;
}

static int set_recv_ttl(int fd, int value)
{
    if (syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_RECVTTL,
                &value, sizeof(value)) == 0)
        return 1;
    note_fail("TCP IP_RECVTTL update", strerror(errno));
    return 0;
}

/* Uses the existing three completed handshakes, not another connection batch. */
static int expect_packet_info(int fd, int expected, const char *name)
{
    int value = -1;
    socklen_t len = sizeof(value);
    if (syscall(SYS_getsockopt, fd, IPPROTO_IP, IP_PKTINFO,
                &value, &len) == 0 && value == expected && len == sizeof(value)) {
        note_pass(name);
        return 1;
    }
    char detail[128];
    snprintf(detail, sizeof(detail), "value=%d len=%u errno=%d expected=%d",
             value, (unsigned)len, errno, expected);
    note_fail(name, detail);
    return 0;
}

static int set_packet_info(int fd, int value)
{
    if (syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_PKTINFO,
                &value, sizeof(value)) == 0)
        return 1;
    note_fail("TCP IP_PKTINFO update", strerror(errno));
    return 0;
}

static int readable(int fd)
{
    struct pollfd pending = {.fd = fd, .events = POLLIN};
    struct timespec timeout = {.tv_sec = 5};
    if (syscall(SYS_ppoll, &pending, 1, &timeout, NULL, 0) == 1 &&
        (pending.revents & POLLIN))
        return 1;
    note_fail("TCP connection becomes readable", strerror(errno));
    return 0;
}

static int recv_without_ttl_cmsg(int fd, int flags)
{
    char byte = 0;
    struct iovec vector = {.iov_base = &byte, .iov_len = 1};
    union {
        struct cmsghdr align;
        unsigned char bytes[CMSG_SPACE(sizeof(int))];
    } control;
    memset(&control, 0xa5, sizeof(control));
    struct msghdr message = {
        .msg_iov = &vector,
        .msg_iovlen = 1,
        .msg_control = control.bytes,
        .msg_controllen = sizeof(control.bytes),
    };
    if (syscall(SYS_recvmsg, fd, &message, flags) == 1 && byte == 'T' &&
        message.msg_controllen == 0 && !(message.msg_flags & MSG_CTRUNC)) {
        note_pass(flags ? "TCP PEEK has no IP_TTL cmsg" :
                         "TCP receive has no IP_TTL cmsg");
        return 1;
    }
    note_fail("TCP receive preserves stream ancillary semantics", strerror(errno));
    return 0;
}

/*
 * Linux separates unacknowledged and not-yet-sent bytes. ax-net currently
 * reports its whole, ACK-retained smoltcp send_queue in notsent_bytes; its
 * unacked field is not used as evidence of progress. In both cases this
 * condition requires the actual queued byte to have reached the peer.
 */
static int wait_for_data_ack(int fd)
{
    struct timespec start, now;
    if (syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &start) != 0)
        goto failure;
    for (;;) {
        struct linux_tcp_info_tail info = {0};
        socklen_t len = sizeof(info);
        if (syscall(SYS_getsockopt, fd, IPPROTO_TCP, TCP_INFO, &info, &len) != 0 ||
            len < offsetof(struct linux_tcp_info_tail, tcpi_notsent_bytes) +
                  sizeof(info.tcpi_notsent_bytes))
            goto failure;
        if (info.tcpi_state == 1 && info.tcpi_unacked == 0 &&
            info.tcpi_notsent_bytes == 0)
            return 1;
        if (syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &now) != 0 ||
            now.tv_sec - start.tv_sec >= 5)
            goto failure;
        (void)syscall(SYS_sched_yield);
    }
failure:
    note_fail("peer acknowledges the queued TCP byte", strerror(errno));
    return 0;
}

static int ready_tcp_client(const struct sockaddr_in *address, in_port_t *port)
{
    int fd = (int)syscall(SYS_socket, AF_INET, SOCK_STREAM, 0);
    const char byte = 'T';
    struct sockaddr_in local;
    socklen_t len = sizeof(local);
    if (fd >= 0 &&
        syscall(SYS_connect, fd, address, sizeof(*address)) == 0 &&
        syscall(SYS_sendto, fd, &byte, 1, MSG_NOSIGNAL, NULL, 0) == 1 &&
        wait_for_data_ack(fd) &&
        syscall(SYS_getsockname, fd, &local, &len) == 0) {
        *port = local.sin_port;
        return fd;
    }
    note_fail("establish a completed TCP receive TTL handshake", strerror(errno));
    if (fd >= 0) close(fd);
    return -1;
}

static void test_tcp_receive_ttl_lifecycle(void)
{
    int listener = -1, duplicate = -1;
    int clients[3] = {-1, -1, -1};
    int accepted[3] = {-1, -1, -1};
    int child_duplicate = -1;
    in_port_t ports[3];
    int seen[3] = {0};
    listener = (int)syscall(SYS_socket, AF_INET, SOCK_STREAM, 0);
    if (listener < 0) {
        note_fail("create TCP receive TTL listener", strerror(errno));
        goto cleanup;
    }
    if (!expect_packet_info(listener, 0, "fresh TCP packet info is disabled") ||
        !expect_recv_ttl(listener, 0, "fresh TCP receive TTL is disabled"))
        goto cleanup;
    duplicate = (int)syscall(SYS_dup, listener);
    if (duplicate < 0 || !set_packet_info(duplicate, -7) ||
        !expect_packet_info(listener, 1, "dup shares TCP packet info state") ||
        !set_recv_ttl(duplicate, -7) ||
        !expect_recv_ttl(listener, 1, "dup shares TCP receive TTL state"))
        goto cleanup;

    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    socklen_t address_len = sizeof(address);
    if (syscall(SYS_bind, listener, &address, sizeof(address)) != 0 ||
        syscall(SYS_listen, listener, 4) != 0 ||
        syscall(SYS_getsockname, listener, &address, &address_len) != 0) {
        note_fail("listen for TCP receive TTL inheritance", strerror(errno));
        goto cleanup;
    }

    /* Two pending children preserve different completed-handshake values. */
    if (!set_packet_info(listener, 0) || !set_recv_ttl(listener, 0))
        goto cleanup;
    clients[0] = ready_tcp_client(&address, &ports[0]);
    /* Change packet info first: the following TTL update must not mask a
     * missing packet-info freeze by taking the snapshot after the change. */
    if (clients[0] < 0 || !readable(listener) || !set_packet_info(duplicate, 1) ||
        !set_recv_ttl(duplicate, 1))
        goto cleanup;
    clients[1] = ready_tcp_client(&address, &ports[1]);
    if (clients[1] < 0 || !set_packet_info(duplicate, 0) ||
        !set_recv_ttl(duplicate, 0))
        goto cleanup;

    const int inherited[] = {0, 1, 1};
    for (unsigned i = 0; i < 3; ++i) {
        if (i == 2) {
            /* No update after this handshake: exercise the unfrozen path. */
            if (!set_packet_info(listener, 1) || !set_recv_ttl(listener, 1))
                goto cleanup;
            clients[2] = ready_tcp_client(&address, &ports[2]);
            if (clients[2] < 0)
                goto cleanup;
        }
        if (!readable(listener))
            goto cleanup;
        struct sockaddr_in peer;
        socklen_t peer_len = sizeof(peer);
        int fd = (int)syscall(SYS_accept4, listener, &peer, &peer_len, SOCK_CLOEXEC);
        if (fd < 0) {
            note_fail("accept TCP receive TTL child", strerror(errno));
            goto cleanup;
        }
        int which = -1;
        for (unsigned j = 0; j < 3; ++j)
            if (clients[j] >= 0 && ports[j] == peer.sin_port)
                which = (int)j;
        if (which < 0 || seen[which]) {
            note_fail("identify the accepted connection", "unexpected peer port");
            close(fd);
            goto cleanup;
        }
        seen[which] = 1;
        accepted[which] = fd;
        if (!expect_packet_info(accepted[which], inherited[which],
                                "accept inherits packet info at completed handshake") ||
            !expect_recv_ttl(accepted[which], inherited[which],
                             "accept inherits the completed handshake option"))
            goto cleanup;
    }

    /* Verify both pending children before any further listener option changes. */
    for (unsigned which = 0; which < 3; ++which) {
        child_duplicate = (int)syscall(SYS_dup, accepted[which]);
        if (child_duplicate < 0 || !set_packet_info(listener, 1) ||
            !set_packet_info(child_duplicate, 0) ||
            !expect_packet_info(accepted[which], 0, "accepted dup shares packet info") ||
            !expect_packet_info(listener, 1, "child packet info is independent of listener") ||
            !expect_packet_info(clients[which], 0, "packet info does not affect the peer") ||
            !set_packet_info(child_duplicate, 1) ||
            !set_recv_ttl(listener, 1) ||
            !set_recv_ttl(child_duplicate, 0) ||
            !expect_recv_ttl(accepted[which], 0, "accepted dup shares its own option") ||
            !expect_recv_ttl(listener, 1, "accepted option is independent of listener") ||
            !expect_recv_ttl(clients[which], 0, "receive TTL does not affect the peer") ||
            !set_recv_ttl(child_duplicate, 1) ||
            !readable(accepted[which]) || !recv_without_ttl_cmsg(accepted[which], MSG_PEEK) ||
            !recv_without_ttl_cmsg(accepted[which], 0))
            goto cleanup;
        close(child_duplicate);
        close(accepted[which]);
        close(clients[which]);
        child_duplicate = accepted[which] = clients[which] = -1;
    }
cleanup:
    if (child_duplicate >= 0) close(child_duplicate);
    for (unsigned i = 0; i < 3; ++i) {
        if (accepted[i] >= 0) close(accepted[i]);
        if (clients[i] >= 0) close(clients[i]);
    }
    if (duplicate >= 0) close(duplicate);
    if (listener >= 0) close(listener);
}

int main(void)
{
    printf("=== bug-socket-qos-options ===\n");

    test_ipv4_tos();
    test_ipv6_tclass();
    test_so_priority();
    test_tcp_receive_ttl_lifecycle();

    printf("=== Results: %d passed, %d failed ===\n", passed, failed);
    if (failed == 0) {
        printf("STARRY_GROUPED_TEST_PASSED: bug-socket-qos-options\n");
        return EXIT_SUCCESS;
    }
    printf("STARRY_GROUPED_TEST_FAILED: bug-socket-qos-options\n");
    return EXIT_FAILURE;
}
