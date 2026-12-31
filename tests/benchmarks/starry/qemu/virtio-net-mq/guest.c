// SPDX-License-Identifier: MIT
// Send one batch at a time so every flow has an outstanding packet.
#include <arpa/inet.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

enum { FLOWS = 32, ROUNDS = 200 };
struct packet {
    uint32_t flow, seq;
    unsigned char padding[56];
};

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "net-mq:%d: %s (%s)\n", __LINE__, #expr, strerror(errno)); \
    exit(1); \
} } while (0)

static void snapshot(const char *label)
{
    FILE *file = fopen("/sys/kernel/debug/net_queue", "r");
    CHECK(file);
    puts(label);
    char line[1024];
    while (fgets(line, sizeof(line), file))
        fputs(line, stdout);
    CHECK(!ferror(file) && fclose(file) == 0);
}

// Exercise segmentation independently of the UDP flow distribution.
// The peer confirms the exact byte sequence only after receiving the FIN.
static void upload(const struct sockaddr *host, socklen_t host_len)
{
    int fd = socket(host->sa_family, SOCK_STREAM, 0);
    const struct timeval timeout = {.tv_sec = 10};
    CHECK(fd >= 0);
    CHECK(!setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)));
    CHECK(!setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)));
    CHECK(!connect(fd, host, host_len));
    uint32_t block[8192];
    for (unsigned round = 0; round < 32; round++) {
        for (unsigned i = 0; i < 8192; i++)
            block[i] = htonl(round * 8192 + i);
        size_t sent = 0;
        while (sent < sizeof(block)) {
            ssize_t n = send(fd, (unsigned char *)block + sent, sizeof(block) - sent, 0);
            CHECK(n > 0);
            sent += (size_t)n;
        }
    }
    CHECK(!shutdown(fd, SHUT_WR));
    char result;
    CHECK(recv(fd, &result, 1, 0) == 1 && result == 'K');
    CHECK(!close(fd));
}

int main(void)
{
    const struct sockaddr_in host = {
        .sin_family = AF_INET, .sin_port = htons(55000),
        .sin_addr.s_addr = htonl(0x0a000202),
    };
    int fd[FLOWS];
    const struct timeval timeout = {.tv_sec = 10};
    for (int i = 0; i < FLOWS; i++) {
        fd[i] = socket(AF_INET, SOCK_DGRAM, 0);
        CHECK(fd[i] >= 0);
        CHECK(!setsockopt(fd[i], SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)));
        CHECK(!connect(fd[i], (const struct sockaddr *)&host, sizeof(host)));
    }
    snapshot("NET_MQ_BEFORE");
    for (unsigned seq = 0; seq < ROUNDS; seq++) {
        struct packet sent[FLOWS] = {0};
        for (int i = 0; i < FLOWS; i++) {
            sent[i].flow = htonl(i);
            sent[i].seq = htonl(seq);
            CHECK(send(fd[i], &sent[i], sizeof(sent[i]), 0) == sizeof(sent[i]));
        }
        for (int i = 0; i < FLOWS; i++) {
            unsigned char response[sizeof(struct packet) + 1];
            CHECK(recv(fd[i], response, sizeof(response), 0) == sizeof(sent[i]));
            CHECK(!memcmp(response, &sent[i], sizeof(sent[i])));
        }
    }
    snapshot("NET_MQ_UDP");
    upload((const struct sockaddr *)&host, sizeof(host));
    snapshot("NET_MQ_TCP4");
    struct sockaddr_in6 host6 = {.sin6_family = AF_INET6, .sin6_port = htons(55000)};
    CHECK(inet_pton(AF_INET6, "fd73:6773::2", &host6.sin6_addr) == 1);
    upload((const struct sockaddr *)&host6, sizeof(host6));
    snapshot("NET_MQ_AFTER");
    for (int i = 0; i < FLOWS; i++)
        CHECK(!close(fd[i]));
    puts("NET_MQ_PASSED");
    return 0;
}
