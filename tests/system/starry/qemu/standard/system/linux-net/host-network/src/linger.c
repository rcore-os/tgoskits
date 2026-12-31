// SPDX-License-Identifier: MIT
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "%s:%d: %s (%s)\n", __FILE__, __LINE__, #expr, strerror(errno)); \
    exit(1); \
} } while (0)

static void check_value(int fd, int enabled, int seconds)
{
    struct linger value = {-1, -1};
    socklen_t len = sizeof(value);
    CHECK(getsockopt(fd, SOL_SOCKET, SO_LINGER, &value, &len) == 0);
    CHECK(len == sizeof(value) && value.l_onoff == enabled && value.l_linger == seconds);
}

void test_linger(void)
{
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(listener >= 0);
    check_value(listener, 0, 0);
    struct linger value = {2, 3};
    CHECK(setsockopt(listener, SOL_SOCKET, SO_LINGER, &value, sizeof(value) - 1) == -1);
    CHECK(errno == EINVAL);
    CHECK(setsockopt(listener, SOL_SOCKET, SO_LINGER, &value, sizeof(value)) == 0);
    check_value(listener, 1, 3);
    socklen_t len = sizeof(int);
    CHECK(getsockopt(listener, SOL_SOCKET, SO_LINGER, &value, &len) == 0);
    CHECK(len == sizeof(int) && value.l_onoff == 1 && value.l_linger == 3);
    value = (struct linger){0, 5};
    CHECK(setsockopt(listener, SOL_SOCKET, SO_LINGER, &value, sizeof(value)) == 0);
    check_value(listener, 0, 3);

    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    len = sizeof(addr);
    CHECK(bind(listener, (void *)&addr, len) == 0);
    CHECK(getsockname(listener, (void *)&addr, &len) == 0);
    CHECK(listen(listener, 4) == 0);
    enum { ABORT, SHUTDOWN, WAIT, NONBLOCK };
    for (int mode = ABORT; mode <= NONBLOCK; mode++) {
        int client = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(client >= 0 && connect(client, (void *)&addr, len) == 0);
        int peer = accept(listener, NULL, NULL);
        CHECK(peer >= 0);
        value = (struct linger){1, mode >= WAIT ? 2 : 0};
        CHECK(setsockopt(client, SOL_SOCKET, SO_LINGER, &value, sizeof(value)) == 0);
        if (mode == SHUTDOWN)
            CHECK(shutdown(client, SHUT_WR) == 0);
        if (mode == NONBLOCK)
            CHECK(fcntl(client, F_SETFL, O_NONBLOCK) == 0);
        CHECK(close(client) == 0);
        struct pollfd p = {.fd = peer, .events = POLLIN};
        CHECK(poll(&p, 1, 2000) == 1);
        char byte;
        ssize_t n = recv(peer, &byte, 1, 0);
        if (mode == ABORT)
            CHECK(n == -1 && errno == ECONNRESET);
        else
            CHECK(n == 0);
        CHECK(close(peer) == 0);
    }
    CHECK(close(listener) == 0);
}
