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

static void test_v6only_rejects_mapped_bind(void)
{
    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK(fd >= 0, "open UDP socket for mapped bind");
    if (fd < 0)
        return;

    int enabled = 1;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)),
              0, "enable IPV6_V6ONLY for mapped bind test");

    struct sockaddr_in6 addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin6_family = AF_INET6;
    addr.sin6_port = 0;
    CHECK(inet_pton(AF_INET6, "::ffff:127.0.0.1", &addr.sin6_addr) == 1,
          "build IPv4-mapped bind address");
    CHECK_ERR(bind(fd, (struct sockaddr *)&addr, sizeof(addr)), EINVAL,
              "V6ONLY socket rejects an IPv4-mapped bind address");

    close(fd);
}

static void test_v6only_rejects_mapped_sendto(void)
{
    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK(fd >= 0, "open UDP socket for mapped sendto");
    if (fd < 0)
        return;

    int enabled = 1;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)),
              0, "enable IPV6_V6ONLY for mapped sendto test");

    struct sockaddr_in6 addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin6_family = AF_INET6;
    addr.sin6_port = htons(9);
    CHECK(inet_pton(AF_INET6, "::ffff:127.0.0.1", &addr.sin6_addr) == 1,
          "build IPv4-mapped sendto address");
    char payload = 'x';
    CHECK_ERR(sendto(fd, &payload, 1, 0, (struct sockaddr *)&addr, sizeof(addr)),
              ENETUNREACH, "V6ONLY socket rejects an IPv4-mapped sendto destination");

    close(fd);
}

static void test_v6only_zero_allows_mapped_connect(void)
{
    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK(fd >= 0, "open UDP socket for V6ONLY=0 mapped connect");
    if (fd < 0)
        return;

    int disabled = 0;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)),
              0, "keep IPV6_V6ONLY disabled");

    struct sockaddr_in6 addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin6_family = AF_INET6;
    addr.sin6_port = htons(9);
    CHECK(inet_pton(AF_INET6, "::ffff:127.0.0.1", &addr.sin6_addr) == 1,
          "build IPv4-mapped connect address for V6ONLY=0");
    int rc = connect(fd, (struct sockaddr *)&addr, sizeof(addr));
    CHECK(rc == 0, "V6ONLY=0 socket still accepts an IPv4-mapped destination");

    close(fd);
}

static void test_v6only_accept_inherits(void)
{
    int listener = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(listener >= 0, "open TCP listener for accept inheritance");
    if (listener < 0)
        return;

    int enabled = 1;
    CHECK_RET(setsockopt(listener, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)),
              0, "enable IPV6_V6ONLY on listener");

    struct sockaddr_in6 addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin6_family = AF_INET6;
    addr.sin6_port = 0;
    CHECK(inet_pton(AF_INET6, "::1", &addr.sin6_addr) == 1, "build listener address");
    CHECK_RET(bind(listener, (struct sockaddr *)&addr, sizeof(addr)), 0,
              "bind TCP listener");
    socklen_t addrlen = sizeof(addr);
    CHECK_RET(getsockname(listener, (struct sockaddr *)&addr, &addrlen), 0,
              "read listener port");
    CHECK_RET(listen(listener, 1), 0, "listen on TCP listener");

    int client = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(client >= 0, "open TCP client for accept inheritance");
    if (client >= 0)
    {
        int rc = connect(client, (struct sockaddr *)&addr, sizeof(addr));
        CHECK(rc == 0, "connect TCP client to ::1 listener");
        if (rc == 0)
        {
            int accepted = accept(listener, NULL, NULL);
            CHECK(accepted >= 0, "accept TCP connection");
            if (accepted >= 0)
            {
                int got = -1;
                socklen_t got_len = sizeof(got);
                CHECK_RET(getsockopt(accepted, IPPROTO_IPV6, IPV6_V6ONLY, &got, &got_len),
                          0, "get accepted socket IPV6_V6ONLY");
                CHECK(got == 1, "accepted socket inherits IPV6_V6ONLY");
                int disabled = 0;
                CHECK_ERR(setsockopt(accepted, IPPROTO_IPV6, IPV6_V6ONLY, &disabled,
                                     sizeof(disabled)),
                          EINVAL, "accepted socket cannot change IPV6_V6ONLY");
                close(accepted);
            }
        }
        close(client);
    }
    close(listener);
}

static void test_v6only_listen_implicit_bind_locks(void)
{
    int fd = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(fd >= 0, "open TCP socket for implicit listen bind");
    if (fd < 0)
        return;

    int enabled = 1;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)),
              0, "enable IPV6_V6ONLY before implicit listen bind");
    if (listen(fd, 1) != 0)
    {
        CHECK(0, "listen without explicit bind");
        close(fd);
        return;
    }
    CHECK(1, "listen without explicit bind");

    int disabled = 0;
    CHECK_ERR(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)),
              EINVAL, "listen implicit bind locks IPV6_V6ONLY");

    close(fd);
}

static void test_v6only_sendto_implicit_bind_locks(void)
{
    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK(fd >= 0, "open UDP socket for implicit sendto bind");
    if (fd < 0)
        return;

    int enabled = 1;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)),
              0, "enable IPV6_V6ONLY before implicit sendto bind");

    struct sockaddr_in6 addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin6_family = AF_INET6;
    addr.sin6_port = htons(9);
    CHECK(inet_pton(AF_INET6, "::1", &addr.sin6_addr) == 1, "build sendto address");
    char payload = 'x';
    ssize_t sent = sendto(fd, &payload, 1, 0, (struct sockaddr *)&addr, sizeof(addr));
    CHECK(sent == 1, "sendto without explicit bind");
    if (sent != 1)
    {
        close(fd);
        return;
    }

    int disabled = 0;
    CHECK_ERR(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)),
              EINVAL, "sendto implicit bind locks IPV6_V6ONLY");

    close(fd);
}

static void test_v6only_rejects_sockaddr_in_sendto(void)
{
    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK(fd >= 0, "open UDP socket for AF_INET sendto");
    if (fd < 0)
        return;

    int enabled = 1;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)),
              0, "enable IPV6_V6ONLY for AF_INET sendto");

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(9);
    CHECK(inet_pton(AF_INET, "127.0.0.1", &addr.sin_addr) == 1,
          "build AF_INET sendto address");
    char payload = 'x';
    CHECK_ERR(sendto(fd, &payload, 1, 0, (struct sockaddr *)&addr, sizeof(addr)),
              ENETUNREACH, "V6ONLY socket rejects AF_INET sendto destination");

    close(fd);
}

int main(void)
{
    TEST_START("IPV6_V6ONLY socket option state and lifecycle");

    test_v6only_bound_socket(SOCK_DGRAM, "open UDP AF_INET6 socket");
    test_v6only_bound_socket(SOCK_STREAM, "open TCP AF_INET6 socket");
    test_v6only_blocks_mapped_connect(SOCK_DGRAM, "open UDP AF_INET6 socket for connect");
    test_v6only_blocks_mapped_connect(SOCK_STREAM, "open TCP AF_INET6 socket for connect");
    test_v6only_rejects_mapped_bind();
    test_v6only_rejects_mapped_sendto();
    test_v6only_rejects_sockaddr_in_sendto();
    test_v6only_zero_allows_mapped_connect();
    test_v6only_accept_inherits();
    test_v6only_listen_implicit_bind_locks();
    test_v6only_sendto_implicit_bind_locks();

    TEST_DONE();
}
