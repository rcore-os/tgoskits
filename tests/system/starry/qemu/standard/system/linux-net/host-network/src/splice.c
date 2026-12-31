// SPDX-License-Identifier: MIT
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "splice:%d: %s (%s)\n", __LINE__, #expr, strerror(errno)); \
    exit(1); \
} } while (0)

void check_pipe_splice(void)
{
    enum { PAGE = 4096, PREFIX = PAGE + 31, TAIL = 79 };
    unsigned char data[PREFIX + TAIL], received[PREFIX + 2];
    for (unsigned i = 0; i < sizeof(data); ++i)
        data[i] = (unsigned char)(i * 37);
    int p[2], queued;
    int tx = socket(AF_INET, SOCK_DGRAM, 0), rx = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(addr);
    CHECK(tx >= 0 && rx >= 0 && pipe(p) == 0);
    CHECK(bind(rx, (void *)&addr, len) == 0 && getsockname(rx, (void *)&addr, &len) == 0);
    CHECK(connect(tx, (void *)&addr, len) == 0);
    CHECK(splice(p[0], NULL, tx, NULL, 1, SPLICE_F_NONBLOCK) == -1 && errno == EAGAIN);
    CHECK(write(p[1], data, sizeof(data)) == sizeof(data));
    CHECK(send(tx, "a", 1, MSG_MORE) == 1);
    CHECK(splice(p[0], NULL, tx, NULL, PREFIX, SPLICE_F_MORE) == PREFIX);
    CHECK(ioctl(p[0], FIONREAD, &queued) == 0 && queued == TAIL);
    CHECK(recv(rx, received, sizeof(received), MSG_DONTWAIT) == -1 && errno == EAGAIN);
    // Append to the partially consumed page while its prefix is still corked.
    CHECK(write(p[1], "z", 1) == 1);
    CHECK(read(p[0], received, TAIL + 1) == TAIL + 1);
    CHECK(!memcmp(received, data + PREFIX, TAIL) && received[TAIL] == 'z');
    // Force immediate page reuse before flushing the socket.
    memset(received, 0xff, sizeof(received));
    CHECK(write(p[1], received, sizeof(received)) == sizeof(received));
    CHECK(send(tx, "b", 1, 0) == 1);
    CHECK(recv(rx, received, sizeof(received), MSG_TRUNC) == sizeof(received));
    CHECK(received[0] == 'a' && !memcmp(received + 1, data, PREFIX) && received[PREFIX + 1] == 'b');
    CHECK(close(tx) == 0 && close(rx) == 0);

    int listener = socket(AF_INET, SOCK_STREAM, 0);
    tx = socket(AF_INET, SOCK_STREAM, 0);
    addr.sin_port = 0;
    CHECK(listener >= 0 && tx >= 0 && bind(listener, (void *)&addr, len) == 0);
    CHECK(listen(listener, 1) == 0 && getsockname(listener, (void *)&addr, &len) == 0);
    CHECK(connect(tx, (void *)&addr, len) == 0);
    rx = accept(listener, NULL, NULL);
    CHECK(rx >= 0 && close(listener) == 0);
    CHECK(splice(p[0], NULL, tx, NULL, sizeof(received), 0) == sizeof(received));
    CHECK(ioctl(p[0], FIONREAD, &queued) == 0 && queued == 0);
    CHECK(write(p[1], data, sizeof(data)) == sizeof(data));
    CHECK(recv(rx, received, sizeof(received), MSG_WAITALL) == sizeof(received));
    for (unsigned i = 0; i < sizeof(received); ++i)
        CHECK(received[i] == 0xff);
    CHECK(close(tx) == 0 && close(rx) == 0);
    CHECK(close(p[0]) == 0 && close(p[1]) == 0);
}
