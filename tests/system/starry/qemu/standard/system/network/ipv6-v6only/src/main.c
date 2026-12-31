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
#include <fcntl.h>
#include <netinet/in.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#ifndef IPV6_V6ONLY
#define IPV6_V6ONLY 26
#endif

static void set_nonblocking(int fd)
{
    int flags = fcntl(fd, F_GETFL, 0);
    CHECK(flags >= 0, "read socket flags");
    if (flags >= 0)
        CHECK_RET(fcntl(fd, F_SETFL, flags | O_NONBLOCK), 0, "set O_NONBLOCK");
}

static void build_mapped_loopback(struct sockaddr_in6 *addr, unsigned short port)
{
    memset(addr, 0, sizeof(*addr));
    addr->sin6_family = AF_INET6;
    addr->sin6_port = htons(port);
    CHECK(inet_pton(AF_INET6, "::ffff:127.0.0.1", &addr->sin6_addr) == 1,
          "build IPv4-mapped loopback address");
}

struct shared_set_result {
    int fd;
    int rc;
    int err;
};

static void *set_v6only_thread(void *arg)
{
    struct shared_set_result *result = arg;
    int enabled = 1;
    result->rc = setsockopt(result->fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled));
    result->err = errno;
    return NULL;
}

struct bind_race_args {
    int fd;
    atomic_int *start;
    struct sockaddr_in6 addr;
    int rc;
    int err;
};

static void *bind_race_thread(void *arg)
{
    struct bind_race_args *args = arg;
    while (!atomic_load(args->start))
        ;
    args->rc = bind(args->fd, (struct sockaddr *)&args->addr, sizeof(args->addr));
    args->err = errno;
    return NULL;
}

static void *set_race_thread(void *arg)
{
    struct bind_race_args *args = arg;
    int enabled = 1;
    while (!atomic_load(args->start))
        ;
    args->rc = setsockopt(args->fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled));
    args->err = errno;
    return NULL;
}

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

static void test_v6only_zero_allows_mapped_bind(void)
{
    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK(fd >= 0, "open UDP socket for V6ONLY=0 mapped bind");
    if (fd < 0)
        return;

    int disabled = 0;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)),
              0, "keep IPV6_V6ONLY disabled before mapped bind");

    struct sockaddr_in6 addr;
    build_mapped_loopback(&addr, 0);
    CHECK_RET(bind(fd, (struct sockaddr *)&addr, sizeof(addr)), 0,
              "V6ONLY=0 socket accepts an IPv4-mapped bind");

    close(fd);
}

static void test_v6only_zero_allows_mapped_sendto(void)
{
    int receiver = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(receiver >= 0, "open IPv4 UDP receiver for mapped sendto");
    if (receiver < 0)
        return;

    struct sockaddr_in receiver_addr;
    memset(&receiver_addr, 0, sizeof(receiver_addr));
    receiver_addr.sin_family = AF_INET;
    receiver_addr.sin_port = 0;
    CHECK(inet_pton(AF_INET, "127.0.0.1", &receiver_addr.sin_addr) == 1,
          "build IPv4 UDP receiver address");
    CHECK_RET(bind(receiver, (struct sockaddr *)&receiver_addr, sizeof(receiver_addr)), 0,
              "bind IPv4 UDP receiver for mapped sendto");
    socklen_t receiver_len = sizeof(receiver_addr);
    CHECK_RET(getsockname(receiver, (struct sockaddr *)&receiver_addr, &receiver_len), 0,
              "read IPv4 UDP receiver port");

    int fd = socket(AF_INET6, SOCK_DGRAM, 0);
    CHECK(fd >= 0, "open UDP socket for V6ONLY=0 mapped sendto");
    if (fd >= 0)
    {
        int disabled = 0;
        CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)),
                  0, "keep IPV6_V6ONLY disabled before mapped sendto");
        struct sockaddr_in6 dest;
        build_mapped_loopback(&dest, ntohs(receiver_addr.sin_port));
        char payload = 'x';
        ssize_t sent = sendto(fd, &payload, 1, 0, (struct sockaddr *)&dest, sizeof(dest));
        CHECK(sent == 1, "V6ONLY=0 socket sends to an IPv4-mapped loopback destination");
        close(fd);
    }
    close(receiver);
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

static void test_v6only_shutdown_preserves_local_addr(void)
{
    int listener = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(listener >= 0, "open TCP listener for shutdown local address");
    if (listener < 0)
        return;

    struct sockaddr_in6 addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin6_family = AF_INET6;
    addr.sin6_port = 0;
    CHECK(inet_pton(AF_INET6, "::1", &addr.sin6_addr) == 1,
          "build listener address for shutdown local address");
    CHECK_RET(bind(listener, (struct sockaddr *)&addr, sizeof(addr)), 0,
              "bind TCP listener for shutdown local address");
    socklen_t addrlen = sizeof(addr);
    CHECK_RET(getsockname(listener, (struct sockaddr *)&addr, &addrlen), 0,
              "read listener port for shutdown local address");
    CHECK_RET(listen(listener, 1), 0, "listen for shutdown local address");

    int client = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(client >= 0, "open TCP client for shutdown local address");
    if (client >= 0)
    {
        int rc = connect(client, (struct sockaddr *)&addr, sizeof(addr));
        CHECK(rc == 0, "connect TCP client for shutdown local address");
        if (rc == 0)
        {
            int accepted = accept(listener, NULL, NULL);
            CHECK(accepted >= 0, "accept TCP connection for shutdown local address");

            struct sockaddr_in6 before;
            socklen_t before_len = sizeof(before);
            CHECK_RET(getsockname(client, (struct sockaddr *)&before, &before_len), 0,
                      "read local address before shutdown");
            CHECK(before.sin6_port != 0, "connected socket has a local port");

            CHECK_RET(shutdown(client, SHUT_RDWR), 0, "shutdown connected TCP socket");
            struct sockaddr_in6 after;
            socklen_t after_len = sizeof(after);
            CHECK_RET(getsockname(client, (struct sockaddr *)&after, &after_len), 0,
                      "read local address after shutdown");
            CHECK(after.sin6_family == AF_INET6 && after.sin6_port == before.sin6_port &&
                      memcmp(&after.sin6_addr, &before.sin6_addr, sizeof(before.sin6_addr)) == 0,
                  "shutdown preserves the original local address and port");

            int enabled = 1;
            CHECK_ERR(setsockopt(client, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)),
                      EINVAL, "shutdown leaves IPV6_V6ONLY locked");
            if (accepted >= 0)
                close(accepted);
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

static void test_v6only_connect_in_progress_locks_shared_fd(void)
{
    int fd = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(fd >= 0, "open TCP socket for in-progress connect");
    if (fd < 0)
        return;

    int disabled = 0;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)), 0,
              "keep IPV6_V6ONLY disabled before nonblocking connect");
    set_nonblocking(fd);

    struct sockaddr_in6 addr;
    build_mapped_loopback(&addr, 9);
    int rc = connect(fd, (struct sockaddr *)&addr, sizeof(addr));
    CHECK(rc == -1 && errno == EINPROGRESS, "nonblocking connect starts in progress");

    struct shared_set_result result = {.fd = fd, .rc = -1, .err = 0};
    pthread_t thread;
    CHECK_RET(pthread_create(&thread, NULL, set_v6only_thread, &result), 0,
              "start thread to change IPV6_V6ONLY");
    CHECK_RET(pthread_join(thread, NULL), 0, "join IPV6_V6ONLY thread");
    CHECK(result.rc == -1 && result.err == EINVAL,
          "in-progress connect freezes IPV6_V6ONLY for another thread");

    int got = -1;
    socklen_t got_len = sizeof(got);
    CHECK_RET(getsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &got, &got_len), 0,
              "read IPV6_V6ONLY after rejected concurrent update");
    CHECK(got == 0, "failed concurrent update preserves IPV6_V6ONLY");

    close(fd);
}

static void test_v6only_failed_connect_does_not_bind(void)
{
    int fd = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(fd >= 0, "open TCP socket for rejected mapped connect");
    if (fd < 0)
        return;

    int enabled = 1;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)), 0,
              "enable IPV6_V6ONLY before rejected mapped connect");
    struct sockaddr_in6 addr;
    build_mapped_loopback(&addr, 9);
    CHECK_ERR(connect(fd, (struct sockaddr *)&addr, sizeof(addr)), ENETUNREACH,
              "V6ONLY socket rejects mapped connect before start");

    int disabled = 0;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)), 0,
              "rejected connect leaves socket unbound for option updates");
    close(fd);
}

struct blocking_connect_args {
    int fd;
    struct sockaddr_in6 addr;
    int rc;
    int err;
};

static void noop_signal_handler(int signo)
{
    (void)signo;
}

static void *blocking_connect_thread(void *arg)
{
    struct blocking_connect_args *args = arg;
    args->rc = connect(args->fd, (struct sockaddr *)&args->addr, sizeof(args->addr));
    args->err = errno;
    return NULL;
}

static void test_v6only_blocking_connect_failure_releases_lock(void)
{
    int fd = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(fd >= 0, "open TCP socket for blocking connect");
    if (fd < 0)
        return;

    int disabled = 0;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)), 0,
              "keep IPV6_V6ONLY disabled before blocking connect");
    struct blocking_connect_args args = {.fd = fd, .rc = 0, .err = 0};
    build_mapped_loopback(&args.addr, 9);

    pthread_t thread;
    CHECK_RET(pthread_create(&thread, NULL, blocking_connect_thread, &args), 0,
              "start blocking connect thread");
    CHECK_RET(pthread_join(thread, NULL), 0, "join blocking connect thread");
    CHECK(args.rc == -1, "blocking connect to closed loopback port fails");

    int enabled = 1;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)), 0,
              "failed blocking connect releases its automatic port");
    int got = -1;
    socklen_t got_len = sizeof(got);
    CHECK_RET(getsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &got, &got_len), 0,
              "read IPV6_V6ONLY after failed blocking connect");
    CHECK(got == 1, "failed blocking connect allows the option to be updated");
    close(fd);
}

static void test_v6only_interrupted_connect_stays_bound(void)
{
    int fd = socket(AF_INET6, SOCK_STREAM, 0);
    CHECK(fd >= 0, "open TCP socket for interrupted connect");
    if (fd < 0)
        return;
    int disabled = 0;
    CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &disabled, sizeof(disabled)), 0,
              "keep IPV6_V6ONLY disabled before interrupted connect");
    signal(SIGUSR1, noop_signal_handler);

    struct blocking_connect_args args = {.fd = fd, .rc = 0, .err = 0};
    build_mapped_loopback(&args.addr, 9);
    pthread_t thread;
    CHECK_RET(pthread_create(&thread, NULL, blocking_connect_thread, &args), 0,
              "start connect thread for interruption");
    usleep(1000);
    CHECK_RET(pthread_kill(thread, SIGUSR1), 0, "interrupt connect wait");
    CHECK_RET(pthread_join(thread, NULL), 0, "join interrupted connect thread");
    CHECK(args.rc == -1, "blocking connect to the closed loopback port fails");

    int enabled = 1;
    if (args.err == EINTR)
    {
        // A genuine signal interruption leaves the connection attempt running,
        // so its local port and the option lock remain.
        CHECK_ERR(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)), EINVAL,
                  "interrupted connect wait leaves the socket bound");
    }
    else
    {
        // Loopback refusal may win the race against the signal. Once the
        // connection attempt has failed, Linux releases its automatic port.
        CHECK(args.err == ECONNREFUSED, "failed loopback connect reports ECONNREFUSED");
        CHECK_RET(setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &enabled, sizeof(enabled)), 0,
                  "refused connect releases its automatic port before the signal");
    }
    close(fd);
}

static void test_v6only_mapped_bind_vs_set_race(void)
{
    for (int i = 0; i < 32; i++)
    {
        int fd = socket(AF_INET6, SOCK_DGRAM, 0);
        CHECK(fd >= 0, "open UDP socket for bind/set race");
        if (fd < 0)
            return;

        atomic_int start = 0;
        struct bind_race_args bind_args = {.fd = fd, .start = &start, .rc = 0, .err = 0};
        struct bind_race_args set_args = {.fd = fd, .start = &start, .rc = 0, .err = 0};
        build_mapped_loopback(&bind_args.addr, 0);
        pthread_t bind_thread;
        pthread_t set_thread;
        CHECK_RET(pthread_create(&bind_thread, NULL, bind_race_thread, &bind_args), 0,
                  "start mapped bind thread");
        CHECK_RET(pthread_create(&set_thread, NULL, set_race_thread, &set_args), 0,
                  "start IPV6_V6ONLY thread");
        atomic_store(&start, 1);
        CHECK_RET(pthread_join(bind_thread, NULL), 0, "join mapped bind thread");
        CHECK_RET(pthread_join(set_thread, NULL), 0, "join IPV6_V6ONLY thread");

        int bind_ok = bind_args.rc == 0;
        int set_ok = set_args.rc == 0;
        CHECK(bind_ok != set_ok, "mapped bind and V6ONLY=1 both succeed");
        if (!bind_ok)
            CHECK(bind_args.err == EINVAL, "losing mapped bind reports EINVAL");
        if (!set_ok)
            CHECK(set_args.err == EINVAL, "losing V6ONLY update reports EINVAL");
        close(fd);
    }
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
    test_v6only_zero_allows_mapped_bind();
    test_v6only_zero_allows_mapped_sendto();
    test_v6only_accept_inherits();
    test_v6only_shutdown_preserves_local_addr();
    test_v6only_listen_implicit_bind_locks();
    test_v6only_sendto_implicit_bind_locks();
    test_v6only_connect_in_progress_locks_shared_fd();
    test_v6only_failed_connect_does_not_bind();
    test_v6only_blocking_connect_failure_releases_lock();
    test_v6only_interrupted_connect_stays_bound();
    test_v6only_mapped_bind_vs_set_race();

    TEST_DONE();
}
