// SPDX-License-Identifier: MIT
// Keep a single request outstanding and check the sequence before recording a sample.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define WARM 200
#define COUNT 2000
#define ROUNDS 3
#define TOTAL (ROUNDS * (WARM + COUNT))

struct context {
    int fd, udp, error;
};

static int set_timeouts(int fd)
{
    struct timeval t = {15, 0};
    return setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &t, sizeof(t)) ||
           setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &t, sizeof(t));
}

static int transfer_all(int fd, void *buf, size_t len, int send_side)
{
    size_t n = 0;
    while (n < len) {
        ssize_t r = send_side ? send(fd, (char *)buf + n, len - n, 0)
                              : recv(fd, (char *)buf + n, len - n, 0);
        if (r < 0 && errno == EINTR)
            continue;
        if (r <= 0)
            return -1;
        n += (size_t)r;
    }
    return 0;
}

static void *server(void *arg)
{
    struct context *c = arg;
    int fd = c->fd;
    if (!c->udp) {
        fd = accept(fd, NULL, NULL);
        if (fd < 0 || set_timeouts(fd)) {
            if (fd >= 0)
                close(fd);
            c->error = 1;
            return NULL;
        }
        int one = 1;
        if (setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one))) {
            c->error = 1;
            close(fd);
            return NULL;
        }
    }
    for (int i = 0; i < TOTAL; i++) {
        uint64_t v;
        if (c->udp) {
            struct sockaddr_in from;
            socklen_t addr_len = sizeof(from);
            ssize_t n = recvfrom(fd, &v, sizeof(v), 0, (void *)&from, &addr_len);
            if (n != sizeof(v) || v != (uint64_t)i ||
                sendto(fd, &v, sizeof(v), 0, (void *)&from, addr_len) != sizeof(v)) {
                c->error = 1;
                break;
            }
        } else if (transfer_all(fd, &v, sizeof(v), 0) || v != (uint64_t)i ||
                   transfer_all(fd, &v, sizeof(v), 1)) {
            c->error = 1;
            break;
        }
    }
    if (!c->udp)
        close(fd);
    return NULL;
}

static int compare_ns(const void *a, const void *b)
{
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static uint64_t now_ns(void)
{
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t)) {
        perror("LATENCY_FAILED clock_gettime");
        exit(1);
    }
    return (uint64_t)t.tv_sec * 1000000000ull + t.tv_nsec;
}

static int run(int udp)
{
    int server_fd = socket(AF_INET, udp ? SOCK_DGRAM : SOCK_STREAM, 0), client_fd = -1, started = 0,
        rc = 1;
    pthread_t thread;
    struct context ctx = {server_fd, udp, 0};
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(addr);
    if (server_fd < 0 || set_timeouts(server_fd) || bind(server_fd, (void *)&addr, sizeof(addr)) ||
        getsockname(server_fd, (void *)&addr, &len) || (!udp && listen(server_fd, 1))) {
        perror("server setup");
        goto out;
    }
    if (pthread_create(&thread, NULL, server, &ctx)) {
        fprintf(stderr, "pthread_create failed\n");
        goto out;
    }
    started = 1;
    client_fd = socket(AF_INET, udp ? SOCK_DGRAM : SOCK_STREAM, 0);
    if (client_fd < 0 || set_timeouts(client_fd) ||
        connect(client_fd, (void *)&addr, sizeof(addr))) {
        perror("client setup");
        goto out;
    }
    if (!udp) {
        int one = 1;
        if (setsockopt(client_fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one))) {
            perror("TCP_NODELAY");
            goto out;
        }
    }
    uint64_t samples[COUNT];
    int seq = 0;
    for (int round = 1; round <= ROUNDS; round++) {
        for (int i = 0; i < WARM + COUNT; i++, seq++) {
            uint64_t value = seq, reply = 0, begin = now_ns();
            int failed;
            if (udp)
                failed = send(client_fd, &value, sizeof(value), 0) != sizeof(value) ||
                         recv(client_fd, &reply, sizeof(reply), 0) != sizeof(reply);
            else
                failed = transfer_all(client_fd, &value, sizeof(value), 1) ||
                         transfer_all(client_fd, &reply, sizeof(reply), 0);
            uint64_t end = now_ns();
            if (failed || reply != value) {
                fprintf(stderr, "LATENCY_FAILED protocol=%s round=%d seq=%d errno=%d\n",
                        udp ? "udp" : "tcp", round, seq, errno);
                goto out;
            }
            if (i >= WARM)
                samples[i - WARM] = end - begin;
        }
        qsort(samples, COUNT, sizeof(samples[0]), compare_ns);
        printf("LATENCY_RESULT protocol=%s round=%d warm=%d samples=%d bytes=8 p50_ns=%llu "
               "p99_ns=%llu\n",
               udp ? "udp" : "tcp", round, WARM, COUNT,
               (unsigned long long)samples[(COUNT * 50 + 99) / 100 - 1],
               (unsigned long long)samples[(COUNT * 99 + 99) / 100 - 1]);
        fflush(stdout);
    }
    rc = 0;
out:
    if (client_fd >= 0)
        close(client_fd);
    if (started) {
        if (pthread_join(thread, NULL) || ctx.error) {
            fprintf(stderr, "server failed protocol=%s\n", udp ? "udp" : "tcp");
            rc = 1;
        }
    }
    if (server_fd >= 0)
        close(server_fd);
    return rc;
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    if (run(0) || run(1)) {
        puts("LATENCY_FAILED");
        return 1;
    }
    puts("LATENCY_ALL_PASSED");
    return 0;
}
