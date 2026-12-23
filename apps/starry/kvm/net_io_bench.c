#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define MAGIC_PING 0x53544152u /* "STAR" */
#define CMD_PING   1u
#define CMD_TX_SINK 2u
#define CMD_RX_SRC  3u
#define CMD_CONN_PROBE 4u
#define CHUNK_SIZE 65536

struct ctrl_hdr {
    uint32_t magic;
    uint32_t cmd;
    uint64_t payload_bytes;
};

static uint64_t now_ns(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static int write_full(int fd, const void *buf, size_t len)
{
    const uint8_t *p = (const uint8_t *)buf;
    size_t rem = len;
    while (rem > 0) {
        ssize_t n = write(fd, p, rem);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (n == 0)
            return -1;
        p += (size_t)n;
        rem -= (size_t)n;
    }
    return 0;
}

static int read_full(int fd, void *buf, size_t len)
{
    uint8_t *p = (uint8_t *)buf;
    size_t rem = len;
    while (rem > 0) {
        ssize_t n = read(fd, p, rem);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (n == 0)
            return -1;
        p += (size_t)n;
        rem -= (size_t)n;
    }
    return 0;
}

static void set_nodelay(int fd)
{
    int one = 1;
    (void)setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
}

static int cmp_u64(const void *a, const void *b)
{
    uint64_t va = *(const uint64_t *)a;
    uint64_t vb = *(const uint64_t *)b;
    return (va > vb) - (va < vb);
}

static void handle_tcp_client(int cfd)
{
    static uint8_t buf[CHUNK_SIZE];
    set_nodelay(cfd);

    struct ctrl_hdr hdr;
    if (read_full(cfd, &hdr, sizeof(hdr)) != 0)
        return;
    if (ntohl(hdr.magic) != MAGIC_PING)
        return;

    uint32_t cmd = ntohl(hdr.cmd);
    uint64_t total = ((uint64_t)ntohl((uint32_t)(hdr.payload_bytes >> 32)) << 32) |
                     (uint64_t)ntohl((uint32_t)(hdr.payload_bytes & 0xffffffffULL));
    /* Note: client encodes payload_bytes in network order via htobe64-equivalent below. */
    (void)total;
    uint64_t raw_be = hdr.payload_bytes;
    uint64_t bytes = 0;
    const uint8_t *bp = (const uint8_t *)&raw_be;
    for (int i = 0; i < 8; i++)
        bytes = (bytes << 8) | bp[i];

    if (cmd == CMD_CONN_PROBE) {
        uint8_t ack = 0x5a;
        (void)write_full(cfd, &ack, 1);
        return;
    }

    if (cmd == CMD_PING) {
        uint8_t pkt[64];
        for (uint64_t i = 0; i < bytes; i++) {
            if (read_full(cfd, pkt, sizeof(pkt)) != 0)
                return;
            if (write_full(cfd, pkt, sizeof(pkt)) != 0)
                return;
        }
        return;
    }

    if (cmd == CMD_TX_SINK) {
        uint64_t rem = bytes;
        while (rem > 0) {
            size_t chunk = rem > CHUNK_SIZE ? CHUNK_SIZE : (size_t)rem;
            ssize_t n = read(cfd, buf, chunk);
            if (n < 0) {
                if (errno == EINTR)
                    continue;
                return;
            }
            if (n == 0)
                break;
            rem -= (uint64_t)n;
        }
        uint64_t done_be = hdr.payload_bytes;
        (void)write_full(cfd, &done_be, sizeof(done_be));
        return;
    }

    if (cmd == CMD_RX_SRC) {
        memset(buf, 0xA5, sizeof(buf));
        uint64_t rem = bytes;
        while (rem > 0) {
            size_t chunk = rem > CHUNK_SIZE ? CHUNK_SIZE : (size_t)rem;
            if (write_full(cfd, buf, chunk) != 0)
                return;
            rem -= chunk;
        }
        return;
    }
}

static uint64_t to_be64(uint64_t v)
{
    uint64_t out = 0;
    uint8_t *p = (uint8_t *)&out;
    for (int i = 7; i >= 0; i--) {
        p[i] = (uint8_t)(v & 0xffU);
        v >>= 8;
    }
    return out;
}

static int run_server(const char *bind_ip, uint16_t port)
{
    signal(SIGPIPE, SIG_IGN);

    int tfd = socket(AF_INET, SOCK_STREAM, 0);
    int ufd = socket(AF_INET, SOCK_DGRAM, 0);
    if (tfd < 0 || ufd < 0) {
        perror("socket");
        return 1;
    }
    int one = 1;
    (void)setsockopt(tfd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    (void)setsockopt(ufd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_port = htons(port);
    if (inet_pton(AF_INET, bind_ip, &addr.sin_addr) != 1) {
        fprintf(stderr, "invalid bind IP: %s\n", bind_ip);
        return 1;
    }

    if (bind(tfd, (struct sockaddr *)&addr, sizeof(addr)) != 0 ||
        listen(tfd, 64) != 0 ||
        bind(ufd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        perror("bind/listen");
        return 1;
    }

    printf("NET_BENCH_SERVER_READY bind=%s port=%u\n", bind_ip, (unsigned)port);
    fflush(stdout);

    int maxfd = tfd > ufd ? tfd : ufd;
    uint8_t udp_buf[2048];

    for (;;) {
        fd_set rfds;
        FD_ZERO(&rfds);
        FD_SET(tfd, &rfds);
        FD_SET(ufd, &rfds);
        int rc = select(maxfd + 1, &rfds, NULL, NULL, NULL);
        if (rc < 0) {
            if (errno == EINTR)
                continue;
            perror("select");
            return 1;
        }
        if (FD_ISSET(ufd, &rfds)) {
            struct sockaddr_in peer;
            socklen_t plen = sizeof(peer);
            ssize_t n = recvfrom(ufd, udp_buf, sizeof(udp_buf), 0,
                                 (struct sockaddr *)&peer, &plen);
            if (n > 0) {
                (void)sendto(ufd, udp_buf, (size_t)n, 0,
                             (struct sockaddr *)&peer, plen);
            }
        }
        if (FD_ISSET(tfd, &rfds)) {
            int cfd = accept(tfd, NULL, NULL);
            if (cfd >= 0) {
                handle_tcp_client(cfd);
                close(cfd);
            }
        }
    }
}

static int connect_tcp(const struct sockaddr_in *dst)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0)
        return -1;
    set_nodelay(fd);
    if (connect(fd, (const struct sockaddr *)dst, sizeof(*dst)) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int bench_tcp_rtt(const char *label, const struct sockaddr_in *dst, size_t count)
{
    int fd = connect_tcp(dst);
    if (fd < 0) {
        perror("connect tcp_rtt");
        return -1;
    }
    size_t warmup = 16;
    struct ctrl_hdr hdr;
    hdr.magic = htonl(MAGIC_PING);
    hdr.cmd = htonl(CMD_PING);
    hdr.payload_bytes = to_be64((uint64_t)(warmup + count));
    if (write_full(fd, &hdr, sizeof(hdr)) != 0) {
        close(fd);
        return -1;
    }

    uint64_t *samples = (uint64_t *)calloc(count, sizeof(uint64_t));
    if (!samples) {
        close(fd);
        return -1;
    }

    uint8_t tx[64];
    uint8_t rx[64];
    memset(tx, 0x42, sizeof(tx));

    for (size_t i = 0; i < warmup + count; i++) {
        tx[0] = (uint8_t)(i & 0xffU);
        uint64_t t0 = now_ns();
        if (write_full(fd, tx, sizeof(tx)) != 0 || read_full(fd, rx, sizeof(rx)) != 0 || rx[0] != tx[0]) {
            free(samples);
            close(fd);
            return -1;
        }
        uint64_t dt = now_ns() - t0;
        if (i >= warmup)
            samples[i - warmup] = dt;
    }
    close(fd);

    qsort(samples, count, sizeof(uint64_t), cmp_u64);
    uint64_t sum = 0;
    for (size_t i = 0; i < count; i++)
        sum += samples[i];

    double avg_us = (double)sum / (double)count / 1000.0;
    double min_us = (double)samples[0] / 1000.0;
    double p50_us = (double)samples[count * 50 / 100] / 1000.0;
    double p95_us = (double)samples[count * 95 / 100] / 1000.0;
    double p99_us = (double)samples[count * 99 / 100] / 1000.0;
    double pps = avg_us > 0.0 ? 1000000.0 / avg_us : 0.0;

    printf("NET_BENCH_TCP_RTT label=%s samples=%zu min_us=%.2f p50_us=%.2f p95_us=%.2f p99_us=%.2f avg_us=%.2f rps=%.1f\n",
           label, count, min_us, p50_us, p95_us, p99_us, avg_us, pps);
    free(samples);
    return 0;
}

static int bench_udp_rtt(const char *label, const struct sockaddr_in *dst, size_t count)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0)
        return -1;
    struct timeval tv;
    tv.tv_sec = 0;
    tv.tv_usec = 200000;
    (void)setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));

    uint64_t *samples = (uint64_t *)calloc(count, sizeof(uint64_t));
    if (!samples) {
        close(fd);
        return -1;
    }

    uint8_t tx[64];
    uint8_t rx[64];
    memset(tx, 0x55, sizeof(tx));
    size_t warmup = 16;
    size_t ok = 0;
    size_t consecutive_miss = 0;
    size_t total_tries = 0;

    while (ok < warmup + count && total_tries < (warmup + count) * 2) {
        total_tries++;
        uint32_t seq = (uint32_t)total_tries;
        memcpy(tx, &seq, sizeof(seq));
        uint64_t t0 = now_ns();
        if (sendto(fd, tx, sizeof(tx), 0, (const struct sockaddr *)dst, sizeof(*dst)) != (ssize_t)sizeof(tx)) {
            consecutive_miss++;
            if (ok == 0 && consecutive_miss >= 5)
                break;
            continue;
        }
        ssize_t got = recvfrom(fd, rx, sizeof(rx), 0, NULL, NULL);
        if (got != (ssize_t)sizeof(rx) || memcmp(rx, &seq, sizeof(seq)) != 0) {
            consecutive_miss++;
            if (ok == 0 && consecutive_miss >= 5)
                break;
            continue;
        }
        consecutive_miss = 0;
        uint64_t dt = now_ns() - t0;
        if (ok >= warmup)
            samples[ok - warmup] = dt;
        ok++;
    }
    close(fd);

    if (ok < warmup + count) {
        free(samples);
        printf("NET_BENCH_UDP_RTT label=%s status=skipped ok=%zu\n", label, ok);
        return 0;
    }

    qsort(samples, count, sizeof(uint64_t), cmp_u64);
    uint64_t sum = 0;
    for (size_t i = 0; i < count; i++)
        sum += samples[i];

    double avg_us = (double)sum / (double)count / 1000.0;
    double min_us = (double)samples[0] / 1000.0;
    double p50_us = (double)samples[count * 50 / 100] / 1000.0;
    double p95_us = (double)samples[count * 95 / 100] / 1000.0;
    double p99_us = (double)samples[count * 99 / 100] / 1000.0;

    printf("NET_BENCH_UDP_RTT label=%s samples=%zu min_us=%.2f p50_us=%.2f p95_us=%.2f p99_us=%.2f avg_us=%.2f\n",
           label, count, min_us, p50_us, p95_us, p99_us, avg_us);
    free(samples);
    return 0;
}

static int bench_tcp_connect(const char *label, const struct sockaddr_in *dst, size_t conns)
{
    struct ctrl_hdr hdr;
    hdr.magic = htonl(MAGIC_PING);
    hdr.cmd = htonl(CMD_CONN_PROBE);
    hdr.payload_bytes = 0;

    uint64_t t0 = now_ns();
    for (size_t i = 0; i < conns; i++) {
        int fd = connect_tcp(dst);
        if (fd < 0)
            return -1;
        uint8_t ack = 0;
        if (write_full(fd, &hdr, sizeof(hdr)) != 0 || read_full(fd, &ack, 1) != 0 || ack != 0x5a) {
            close(fd);
            return -1;
        }
        close(fd);
    }
    uint64_t elapsed_ns = now_ns() - t0;
    double avg_us = (double)elapsed_ns / (double)conns / 1000.0;
    double cps = avg_us > 0.0 ? 1000000.0 / avg_us : 0.0;
    printf("NET_BENCH_TCP_CONN label=%s conns=%zu avg_us=%.2f cps=%.1f\n",
           label, conns, avg_us, cps);
    return 0;
}

static int bench_tcp_throughput(const char *label, const struct sockaddr_in *dst, uint64_t total_bytes, int is_tx)
{
    static uint8_t buf[CHUNK_SIZE];
    memset(buf, 0x3C, sizeof(buf));

    int fd = connect_tcp(dst);
    if (fd < 0)
        return -1;

    struct ctrl_hdr hdr;
    hdr.magic = htonl(MAGIC_PING);
    hdr.cmd = htonl(is_tx ? CMD_TX_SINK : CMD_RX_SRC);
    hdr.payload_bytes = to_be64(total_bytes);

    uint64_t t0 = now_ns();
    if (write_full(fd, &hdr, sizeof(hdr)) != 0) {
        close(fd);
        return -1;
    }

    if (is_tx) {
        uint64_t rem = total_bytes;
        while (rem > 0) {
            size_t chunk = rem > CHUNK_SIZE ? CHUNK_SIZE : (size_t)rem;
            if (write_full(fd, buf, chunk) != 0) {
                close(fd);
                return -1;
            }
            rem -= chunk;
        }
        (void)shutdown(fd, SHUT_WR);
        uint64_t done_be = 0;
        if (read_full(fd, &done_be, sizeof(done_be)) != 0) {
            close(fd);
            return -1;
        }
    } else {
        uint64_t rem = total_bytes;
        while (rem > 0) {
            size_t chunk = rem > CHUNK_SIZE ? CHUNK_SIZE : (size_t)rem;
            ssize_t n = read(fd, buf, chunk);
            if (n < 0) {
                if (errno == EINTR)
                    continue;
                close(fd);
                return -1;
            }
            if (n == 0) {
                close(fd);
                return -1;
            }
            rem -= (uint64_t)n;
        }
    }
    uint64_t elapsed_ns = now_ns() - t0;
    close(fd);

    double secs = (double)elapsed_ns / 1000000000.0;
    double mib = (double)total_bytes / (1024.0 * 1024.0);
    double mib_s = secs > 0.0 ? mib / secs : 0.0;
    double mbps = secs > 0.0 ? ((double)total_bytes * 8.0 / 1000000.0) / secs : 0.0;

    printf("NET_BENCH_TCP_%s label=%s bytes=%llu elapsed_ms=%.2f mib_s=%.2f mbps=%.2f\n",
           is_tx ? "TX" : "RX",
           label,
           (unsigned long long)total_bytes,
           secs * 1000.0,
           mib_s,
           mbps);
    return 0;
}

static int run_client_suite(const char *label, const char *target_ip, uint16_t port,
                            size_t pings, size_t conns, uint64_t stream_mib)
{
    signal(SIGPIPE, SIG_IGN);
    struct sockaddr_in dst;
    memset(&dst, 0, sizeof(dst));
    dst.sin_family = AF_INET;
    dst.sin_port = htons(port);
    if (inet_pton(AF_INET, target_ip, &dst.sin_addr) != 1) {
        fprintf(stderr, "invalid target IP: %s\n", target_ip);
        return 1;
    }

    /* Wait up to 5 seconds for server port readiness. */
    int ready = 0;
    for (int retry = 0; retry < 50; retry++) {
        int fd = connect_tcp(&dst);
        if (fd >= 0) {
            struct ctrl_hdr hdr = { htonl(MAGIC_PING), htonl(CMD_CONN_PROBE), 0 };
            uint8_t ack = 0;
            if (write_full(fd, &hdr, sizeof(hdr)) == 0 && read_full(fd, &ack, 1) == 0 && ack == 0x5a) {
                close(fd);
                ready = 1;
                break;
            }
            close(fd);
        }
        usleep(100000);
    }
    if (!ready) {
        fprintf(stderr, "error: server %s:%u not reachable\n", target_ip, (unsigned)port);
        return 1;
    }

    uint64_t total_bytes = stream_mib * 1024ULL * 1024ULL;
    if (bench_tcp_rtt(label, &dst, pings) != 0)
        return 1;
    if (bench_udp_rtt(label, &dst, pings) != 0)
        return 1;
    if (bench_tcp_connect(label, &dst, conns) != 0)
        return 1;
    if (bench_tcp_throughput(label, &dst, total_bytes, 1) != 0)
        return 1;
    if (bench_tcp_throughput(label, &dst, total_bytes, 0) != 0)
        return 1;

    fflush(stdout);
    return 0;
}

int main(int argc, char **argv)
{
    int serve_mode = 0;
    int self_loopback = 0;
    const char *bind_ip = "0.0.0.0";
    const char *target_ip = "127.0.0.1";
    const char *label = "loopback";
    uint16_t port = 19430;
    size_t pings = 200;
    size_t conns = 50;
    uint64_t stream_mib = 16;

    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--serve") == 0) {
            serve_mode = 1;
        } else if (strcmp(argv[i], "--self-loopback") == 0) {
            self_loopback = 1;
        } else if (strcmp(argv[i], "--bind") == 0 && i + 1 < argc) {
            bind_ip = argv[++i];
        } else if (strcmp(argv[i], "--target") == 0 && i + 1 < argc) {
            target_ip = argv[++i];
        } else if (strcmp(argv[i], "--label") == 0 && i + 1 < argc) {
            label = argv[++i];
        } else if (strcmp(argv[i], "--port") == 0 && i + 1 < argc) {
            port = (uint16_t)atoi(argv[++i]);
        } else if (strcmp(argv[i], "--pings") == 0 && i + 1 < argc) {
            pings = (size_t)atol(argv[++i]);
        } else if (strcmp(argv[i], "--conns") == 0 && i + 1 < argc) {
            conns = (size_t)atol(argv[++i]);
        } else if (strcmp(argv[i], "--mib") == 0 && i + 1 < argc) {
            stream_mib = (uint64_t)atoll(argv[++i]);
        } else {
            fprintf(stderr,
                    "Usage:\n"
                    "  %s --serve [--bind IP] [--port PORT]\n"
                    "  %s --self-loopback [--label NAME] [--port PORT] [--pings N] [--conns N] [--mib M]\n"
                    "  %s --target IP [--label NAME] [--port PORT] [--pings N] [--conns N] [--mib M]\n",
                    argv[0], argv[0], argv[0]);
            return 1;
        }
    }

    if (serve_mode)
        return run_server(bind_ip, port);

    if (self_loopback) {
        pid_t srv = fork();
        if (srv < 0) {
            perror("fork");
            return 1;
        }
        if (srv == 0) {
            int fd_null = 0;
            (void)fd_null;
            _exit(run_server("127.0.0.1", port));
        }
        int rc = run_client_suite(label, "127.0.0.1", port, pings, conns, stream_mib);
        kill(srv, SIGTERM);
        (void)waitpid(srv, NULL, 0);
        return rc;
    }

    return run_client_suite(label, target_ip, port, pings, conns, stream_mib);
}
