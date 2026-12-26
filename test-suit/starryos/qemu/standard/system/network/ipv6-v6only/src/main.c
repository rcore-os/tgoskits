/*
 * ipv6-v6only.c - Regression for IPV6_V6ONLY socket option semantics.
 *
 * Linux requires IPV6_V6ONLY to be stored per AF_INET6 socket, rejects changing
 * it after the socket has been bound, and prevents a V6ONLY socket from
 * connecting to an IPv4-mapped destination.  See issue #2345.
 */

#include "test_framework.h"

#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#ifndef IPV6_V6ONLY
#define IPV6_V6ONLY 26
#endif

static void test_v6only_bound_socket(int type, const char *name)
{
    int fd = socket(AF_INET6, type, 0);
    CHECK(fd >= 0, name);
    if (fd < 0)
        return;

    int enabled = 1;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)),
              0, "set IPV6_V6ONLY before bind");
    int got = -1;
    socklen_t got_len = sizeof(got);
    CHECK_RET(getsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &got, &got_len),
              0, "get IPV6_V6ONLY before bind");
    CHECK(got == 1, "IPV6_V6ONLY stores the value assigned before bind");

    struct sockaddr_in6 addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin6_family = AF_INET6;
    addr.sin6_port = 0;
    CHECK(inet_pton(AF_INET6, "::1", &addr.sin6_addr) == 1, "build ::1 bind address");
    CHECK_RET(bind(fd, (struct sockaddr *)&addr, sizeof(addr)), 0,
              "bind an AF_INET6 socket");

    int disabled = 0;
    CHECK_ERR(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)),
              EINVAL, "changing IPV6_V6ONLY after bind");

    got = -1;
    got_len = sizeof(got);
    CHECK_RET(getsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &got, &got_len),
              0, "re-read IPV6_V6ONLY after rejected update");
    CHECK(got == 1, "failed IPV6_V6ONLY update preserves the previous value");

    close(fd);
}

static void test_v6only_blocks_mapped_connect(int type, const char *name)
{
    int fd = socket(AF_INET6, type, 0);
    CHECK(fd >= 0, name);
    if (fd < 0)
        return;

    int enabled = 1;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)),
              0, "enable IPV6_V6ONLY for mapped connect test");

    struct sockaddr_in6 addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin6_family = AF_INET6;
    addr.sin6_port = htons(9);
    CHECK(inet_pton(AF_INET6, "::ffff:127.0.0.1", &addr.sin6_addr) == 1,
          "build IPv4-mapped connect address");
    CHECK_ERR(connect(fd, (struct sockaddr *)&addr, sizeof(addr)), ENETUNREACH,
              "V6ONLY socket rejects an IPv4-mapped destination");

    close(fd);
}

int main(void)
{
    TEST_START("IPV6_V6ONLY socket option state and lifecycle");

    test_v6only_bound_socket(SOCK_DGRAM, "open UDP AF_INET6 socket");
    test_v6only_bound_socket(SOCK_STREAM, "open TCP AF_INET6 socket");
    test_v6only_blocks_mapped_connect(SOCK_DGRAM, "open UDP AF_INET6 socket for connect");
    test_v6only_blocks_mapped_connect(SOCK_STREAM, "open TCP AF_INET6 socket for connect");

    TEST_DONE();
}
