// SPDX-License-Identifier: MIT
// Compare ethtool's published channel layout with the actual IRQ/poll owners.
#define _GNU_SOURCE
#include <errno.h>
#include <net/if.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "net-hardware:%d: %s (%s)\n", __LINE__, #expr, strerror(errno)); \
    exit(1); \
} } while (0)

enum { GET_RXCSUM = 0x14, GET_TXCSUM = 0x16, GET_TSO = 0x1e,
       GET_RINGS = 0x2d, GET_CHANNELS = 0x3c };

static void query(int fd, const char *name, void *data)
{
    struct ifreq req = {0};
    CHECK(strlen(name) < sizeof(req.ifr_name));
    strcpy(req.ifr_name, name);
    req.ifr_data = data;
    CHECK(ioctl(fd, 0x8946, &req) == 0);
}

static unsigned flag(int fd, const char *name, unsigned cmd)
{
    uint32_t value[2] = { cmd, UINT32_MAX };
    query(fd, name, value);
    CHECK(value[0] == cmd && value[1] <= 1);
    return value[1];
}

static void check_device(int fd, const char *name)
{
    uint32_t c[9] = {GET_CHANNELS};
    query(fd, name, c);
    CHECK(c[0] == GET_CHANNELS && c[5] <= c[1] && c[6] <= c[2] && !c[7] && c[8] <= c[4]);
    unsigned rx = c[5] + c[8], tx = c[6] + c[8];
    CHECK(rx > 0 && tx > 0);
    uint64_t rings[24] = {GET_RINGS};
    query(fd, name, rings);
    CHECK(rings[1] == rx);
    unsigned rxc = flag(fd, name, GET_RXCSUM), txc = flag(fd, name, GET_TXCSUM);
    unsigned tso = flag(fd, name, GET_TSO);
    CHECK(rxc && txc && (rx == 1 || tso));
    printf("STARRY_ETHTOOL %s rx=%u tx=%u rxcsum=%u txcsum=%u tso=%u\n",
           name, rx, tx, rxc, txc, tso);

    FILE *f = fopen("/sys/kernel/debug/net_queue", "r");
    CHECK(f != NULL);
    char line[1024];
    CHECK(fgets(line, sizeof(line), f) && strstr(line, "rx_rss") && strstr(line, "tx_tso"));
    unsigned count = 0, seen = 0;
    while (fgets(line, sizeof(line), f)) {
        char dev[IFNAMSIZ], irq[24], poll[24];
        unsigned order, group, owner;
        CHECK(sscanf(line, "%u %u %15s %u %*s %*s %*s %*s %*s %*s %*s %*s %23s %23s",
                     &order, &group, dev, &owner, irq, poll) == 6);
        if (strcmp(dev, name))
            continue;
        CHECK(group < 32 && !(seen & (1u << group)));
        seen |= 1u << group;
        CHECK(!strcmp(irq, "-") || strtoul(irq, NULL, 10) == owner);
        CHECK(!strcmp(poll, "-") || strtoul(poll, NULL, 10) == owner);
        count++;
    }
    CHECK(!ferror(f) && fclose(f) == 0 && count == c[5] + c[6] + c[8]);
}

int main(void)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(fd >= 0);
    check_device(fd, "eth0");
    check_device(fd, "eth1");
    CHECK(close(fd) == 0);
    puts("STARRY_ETHTOOL_OK");
    return 0;
}
