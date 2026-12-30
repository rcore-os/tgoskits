// Send bounded pairs to the station's test gateway. The driver decides
// whether both requests actually share an A-MSDU. Check its counters too.
#define _DEFAULT_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

enum { REQUESTS = 500, HEADER = 8, SIZE = HEADER + 700, DRAIN_TICKS = 20 };

static void request(unsigned char *packet, unsigned seq, uint32_t tag) {
    packet[0] = 8;
    packet[1] = packet[2] = packet[3] = 0;
    packet[4] = tag >> 8;
    packet[5] = tag;
    packet[6] = seq >> 8;
    packet[7] = seq;
    // Ping sockets may rewrite the identifier. Match the run in the payload.
    memcpy(packet + HEADER, &tag, sizeof(tag));
    // Bind the payload to the full sequence even when the byte pattern repeats.
    memcpy(packet + HEADER + sizeof(tag), packet + 6, 2);
    for (unsigned j = HEADER + sizeof(tag) + 2; j < SIZE; j++)
        packet[j] = j * 17 + seq * 31 + (seq >> 8);

    unsigned sum = 0;
    for (unsigned j = 0; j < SIZE; j += 2)
        sum += 256 * packet[j] + packet[j + 1];
    while (sum >> 16)
        sum = (sum & 65535) + (sum >> 16);
    packet[2] = (~sum) >> 8;
    packet[3] = ~sum;
}

// Flush before reading the optional debug view so a stalled read is visible.
static void progress(const char *interface, unsigned sent, unsigned received) {
    printf("PAIR_PROGRESS sent=%u unique=%u\n", sent, received);
    fflush(stdout);
    FILE *queues = fopen("/sys/kernel/debug/net_queue", "r");
    int found = 0;
    if (queues) {
        char row[512], name[16];
        while (fgets(row, sizeof(row), queues)) {
            if (sscanf(row, "%*s %*s %15s", name) == 1 && !strcmp(name, interface)) {
                printf("PAIR_QUEUE sent=%u %s", sent, row);
                found = 1;
            }
        }
        fclose(queues);
    }
    if (!found)
        printf("PAIR_QUEUE sent=%u unavailable\n", sent);
    fflush(stdout);
}

static int io_error(const char *op, unsigned sent, unsigned received, int error) {
    fprintf(stderr, "PAIR_IO_ERROR op=%s sent=%u unique=%u errno=%d\n",
            op, sent, received, error);
    return 2;
}

static int run(int fd, const struct sockaddr_in *gateway, uint32_t tag) {
    const char *trace = getenv("WIFI_PAIR_TRACE");
    if (trace && strcmp(trace, "wlan0") && strcmp(trace, "eth0")) {
        fprintf(stderr, "PAIR_CONFIG_INVALID\n");
        return 2;
    }
    unsigned char seen[REQUESTS] = {0};
    unsigned sent = 0, received = 0, duplicate = 0, invalid = 0;
    for (unsigned tick = 0; tick < REQUESTS / 2 + DRAIN_TICKS; tick++) {
        if (tick < REQUESTS / 2) {
            unsigned char pair[2][SIZE];
            request(pair[0], tick * 2, tag);
            request(pair[1], tick * 2 + 1, tag);
            for (unsigned i = 0; i < 2; i++) {
                ssize_t n = sendto(fd, pair[i], SIZE, 0, (const struct sockaddr *)gateway,
                                   sizeof(*gateway));
                if (n != SIZE)
                    return io_error("sendto", sent, received, n < 0 ? errno : EIO);
                sent++;
            }
        }
        if (usleep(50000) != 0)
            return io_error("usleep", sent, received, errno);
        // Bound the receive work even if unrelated ICMP traffic is present.
        for (unsigned k = 0; k < 32; k++) {
            struct sockaddr_in source = {0};
            socklen_t len = sizeof(source);
            unsigned char reply[SIZE + 1], expected[SIZE];
            ssize_t n = recvfrom(fd, reply, sizeof(reply), 0,
                                 (struct sockaddr *)&source, &len);
            if (n < 0) {
                if (errno == EAGAIN || errno == EWOULDBLOCK)
                    break;
                return io_error("recvfrom", sent, received, errno);
            }
            if (source.sin_addr.s_addr != gateway->sin_addr.s_addr ||
                n < (ssize_t)(HEADER + sizeof(tag)) || reply[0] != 0 ||
                memcmp(reply + HEADER, &tag, sizeof(tag)) != 0)
                continue;
            unsigned seq = reply[6] * 256 + reply[7];
            request(expected, seq, tag);
            if (n != SIZE || reply[1] != 0 || seq >= REQUESTS || seq / 2 > tick ||
                memcmp(reply + HEADER, expected + HEADER, SIZE - HEADER) != 0) {
                invalid++;
            } else if (seen[seq]) {
                duplicate++;
            } else {
                seen[seq] = 1;
                received++;
            }
        }
        if (trace && tick < REQUESTS / 2 && (tick + 1) % 50 == 0)
            progress(trace, sent, received);
    }
    if (trace) {
        unsigned missing_both = 0, missing_one = 0;
        for (unsigned i = 0; i < REQUESTS; i += 2) {
            missing_both += !seen[i] && !seen[i + 1];
            missing_one += seen[i] != seen[i + 1];
        }
        // Emit only after draining. Each digit covers four requests, earliest first.
        _Static_assert(REQUESTS % 4 == 0, "loss map requires whole hex digits");
        char missing[REQUESTS / 4 + 1];
        for (unsigned i = 0; i < REQUESTS; i += 4) {
            unsigned bits = 0;
            for (unsigned j = 0; j < 4; j++)
                bits = (bits << 1) | !seen[i + j];
            missing[i / 4] = "0123456789abcdef"[bits];
        }
        missing[REQUESTS / 4] = '\0';
        printf("PAIR_LOSS both=%u one=%u missing=%s\n", missing_both, missing_one, missing);
    }
    printf("PAIR_ECHO sent=%u unique=%u duplicate=%u invalid=%u\n",
           sent, received, duplicate, invalid);
    return (REQUESTS - received) * 100 >= REQUESTS || duplicate || invalid;
}

int main(int argc, char **argv) {
    struct sockaddr_in gateway = {.sin_family = AF_INET};
    struct timespec now;
    if (argc != 2 || inet_pton(AF_INET, argv[1], &gateway.sin_addr) != 1 ||
        !gateway.sin_addr.s_addr || ntohl(gateway.sin_addr.s_addr) >= 0xe0000000)
        return 2;
    if (clock_gettime(CLOCK_MONOTONIC, &now) < 0)
        return io_error("clock_gettime", 0, 0, errno);
    int fd = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, IPPROTO_ICMP);
    if (fd < 0)
        return io_error("socket", 0, 0, errno);
    int result = run(fd, &gateway, (uint32_t)now.tv_nsec ^ (uint32_t)getpid());
    close(fd);
    return result;
}
