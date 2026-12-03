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
#include <sys/mman.h>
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

static int recv_ttl_matches(int fd, int expected)
{
    int got = -1;
    socklen_t len = sizeof(got);
    return syscall(SYS_getsockopt, fd, IPPROTO_IP, IP_RECVTTL, &got, &len) == 0 &&
           len == sizeof(got) && got == expected;
}

static void ttl_abi_note(int correct, const char *kind, const char *operation,
                         unsigned length, long ret, int saved_errno)
{
    char name[128], detail[160];
    snprintf(name, sizeof(name), "%s IP_RECVTTL %s length %u",
             kind, operation, length);
    if (correct) {
        note_pass(name);
        return;
    }
    snprintf(detail, sizeof(detail),
             "ret=%ld errno=%d; unexpected length, bytes, or socket state",
             ret, saved_errno);
    note_fail(name, detail);
}

static void test_receive_ttl_optlen(int fd, const char *kind)
{
    long page_size = sysconf(_SC_PAGESIZE);
    if (page_size <= (long)sizeof(int)) {
        note_fail("receive TTL ABI page size", "invalid page size");
        return;
    }
    size_t page = (size_t)page_size;
    unsigned char *mapping = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE,
                                  MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (mapping == MAP_FAILED) {
        note_fail("receive TTL ABI mapping", strerror(errno));
        return;
    }
    unsigned char *guard = mapping + page;
    if (mprotect(guard, page, PROT_NONE) != 0) {
        note_fail("receive TTL ABI guard page", strerror(errno));
        munmap(mapping, 2 * page);
        return;
    }

    /* Short inputs read one byte; long inputs read four, even across a guard. */
    const int values[] = {1, 128, 0, 2, 256, 0};
    for (unsigned length = 0; length < sizeof(values) / sizeof(values[0]); ++length) {
        unsigned char *input = guard;
        if (length > 0 && length < sizeof(int)) {
            input--;
            *input = (unsigned char)values[length];
        } else if (length >= sizeof(int)) {
            input -= sizeof(int);
            memcpy(input, &values[length], sizeof(int));
        }
        errno = 0;
        long ret = syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_RECVTTL,
                           input, (socklen_t)length);
        int saved_errno = errno;
        int expected = length == 0 ? 0 : values[length] != 0;
        ttl_abi_note(ret == 0 && recv_ttl_matches(fd, expected), kind, "set",
                     length, ret, saved_errno);
    }

    int enabled = 1;
    if (syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_RECVTTL,
                &enabled, sizeof(enabled)) != 0) {
        note_fail("prepare receive TTL output checks", strerror(errno));
        goto cleanup;
    }
    for (unsigned request = 0; request <= sizeof(int) + 1; ++request) {
        unsigned char output[8], expected[8];
        memset(output, 0xa5, sizeof(output));
        memset(expected, 0xa5, sizeof(expected));
        socklen_t length = request;
        socklen_t copied = request == 0 ? 0 : request < sizeof(int) ? 1 : sizeof(int);
        if (copied == 1)
            expected[0] = 1;
        else if (copied == sizeof(int))
            memcpy(expected, &enabled, sizeof(enabled));
        errno = 0;
        long ret = syscall(SYS_getsockopt, fd, IPPROTO_IP, IP_RECVTTL,
                           request == 0 ? guard : output, &length);
        int saved_errno = errno;
        ttl_abi_note(ret == 0 && length == copied &&
                     memcmp(output, expected, sizeof(output)) == 0,
                     kind, "get", request, ret, saved_errno);
    }

    const socklen_t bad_input_lengths[] = {1, sizeof(int)};
    for (unsigned i = 0; i < sizeof(bad_input_lengths) / sizeof(bad_input_lengths[0]); ++i) {
        socklen_t length = bad_input_lengths[i];
        errno = 0;
        long ret = syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_RECVTTL, guard, length);
        int saved_errno = errno;
        ttl_abi_note(ret == -1 && saved_errno == EFAULT && recv_ttl_matches(fd, 1),
                     kind, "faulting set preserves state", length, ret, saved_errno);
    }
    const socklen_t bad_output_lengths[] = {2, sizeof(int) + 1};
    for (unsigned i = 0; i < sizeof(bad_output_lengths) / sizeof(bad_output_lengths[0]); ++i) {
        socklen_t request = bad_output_lengths[i], length = request;
        errno = 0;
        long ret = syscall(SYS_getsockopt, fd, IPPROTO_IP, IP_RECVTTL, guard, &length);
        int saved_errno = errno;
        socklen_t copied = request < sizeof(int) ? 1 : sizeof(int);
        ttl_abi_note(ret == -1 && saved_errno == EFAULT && length == copied,
                     kind, "faulting get publishes length", request, ret, saved_errno);
    }

    socklen_t negative = (socklen_t)-1;
    errno = 0;
    long ret = syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_RECVTTL, guard, negative);
    int saved_errno = errno;
    ttl_abi_note(ret == -1 && saved_errno == EINVAL && recv_ttl_matches(fd, 1),
                 kind, "negative set length", negative, ret, saved_errno);
    errno = 0;
    ret = syscall(SYS_getsockopt, fd, IPPROTO_IP, IP_RECVTTL, guard, &negative);
    saved_errno = errno;
    ttl_abi_note(ret == -1 && saved_errno == EINVAL && negative == (socklen_t)-1,
                 kind, "negative get length", negative, ret, saved_errno);

    enabled = 0;
    errno = 0;
    ret = syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_RECVTTL, &enabled, sizeof(enabled));
    saved_errno = errno;
    ttl_abi_note(ret == 0 && recv_ttl_matches(fd, 0), kind, "restore disabled",
                 sizeof(enabled), ret, saved_errno);
cleanup:
    munmap(mapping, 2 * page);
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
    test_receive_ttl_optlen(listener, "TCP");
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
