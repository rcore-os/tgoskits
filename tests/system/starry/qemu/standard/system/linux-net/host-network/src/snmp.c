// SPDX-License-Identifier: MIT
// Run in the host-network netns after lowering the loopback MTU to 1400.
#include <arpa/inet.h>
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "%s:%d: %s (%s)\n", __FILE__, __LINE__, #expr, strerror(errno)); \
    exit(1); \
} } while (0)

enum field {
    RECEIVES, DELIVERS, REQDS, REASSEMBLED, FRAGMENTED, CREATED, TRANSMITTED,
    ICMP_IN, ICMP_OUT, UNREACH_IN, UNREACH_OUT, TYPE_IN, TYPE_OUT,
    UDP_IN, UDP_OUT, NO_PORTS, MEM_ERRORS, FIELD_COUNT
};
struct snapshot { unsigned long long value[FIELD_COUNT]; };

static struct snapshot snapshot(void)
{
    static const char *const fields[FIELD_COUNT] = {
        "Ip:InReceives", "Ip:InDelivers", "Ip:ReasmReqds", "Ip:ReasmOKs", "Ip:FragOKs",
        "Ip:FragCreates", "Ip:OutTransmits", "Icmp:InMsgs", "Icmp:OutMsgs",
        "Icmp:InDestUnreachs", "Icmp:OutDestUnreachs", "IcmpMsg:InType3", "IcmpMsg:OutType3",
        "Udp:InDatagrams", "Udp:OutDatagrams", "Udp:NoPorts", "Udp:MemErrors"
    };
    struct snapshot result = {0};
    FILE *f = fopen("/proc/net/snmp", "r");
    char names[1024], values[1024];
    int ip = 0, icmp = 0, tcp = 0, udp = 0;
    CHECK(f);
    while (fgets(names, sizeof(names), f)) {
        CHECK(fgets(values, sizeof(values), f));
        char *a, *b;
        char *section = strtok_r(names, " \n", &a);
        char *prefix = strtok_r(values, " \n", &b);
        CHECK(section && prefix && !strcmp(section, prefix));
        int columns = 0;
        for (;;) {
            char *key = strtok_r(NULL, " \n", &a);
            char *text = strtok_r(NULL, " \n", &b);
            CHECK(!!key == !!text);
            if (!key)
                break;
            columns++;
            char *end;
            unsigned long long number = strtoull(text, &end, 10);
            CHECK(*text && !*end);
            char full[96];
            CHECK(snprintf(full, sizeof(full), "%s%s", section, key) < (int)sizeof(full));
            for (int i = 0; i < FIELD_COUNT; i++)
                if (!strcmp(full, fields[i]))
                    result.value[i] = number;
            if (!strcmp(section, "IcmpMsg:"))
                CHECK(number > 0 && columns <= 16);
        }
        if (!strcmp(section, "Ip:")) CHECK(++ip == 1 && columns == 20);
        if (!strcmp(section, "Icmp:")) CHECK(++icmp == 1 && columns == 29);
        if (!strcmp(section, "Tcp:")) CHECK(++tcp == 1 && columns == 15);
        if (!strcmp(section, "Udp:")) CHECK(++udp == 1 && columns == 9);
    }
    CHECK(feof(f) && !ferror(f) && ip && icmp && tcp && udp);
    CHECK(fclose(f) == 0);
    return result;
}

void test_snmp(void)
{
    int rx = socket(AF_INET, SOCK_DGRAM, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t len = sizeof(addr);
    int discover = IP_PMTUDISC_DONT;
    CHECK(rx >= 0 && tx >= 0);
    CHECK(bind(rx, (void *)&addr, len) == 0 && getsockname(rx, (void *)&addr, &len) == 0);
    CHECK(connect(tx, (void *)&addr, len) == 0);
    CHECK(setsockopt(tx, IPPROTO_IP, IP_MTU_DISCOVER, &discover, sizeof(discover)) == 0);

    struct snapshot before = snapshot();
    char payload[2048] = {0};
    CHECK(send(tx, payload, sizeof(payload), 0) == sizeof(payload));
    struct pollfd p = {.fd = rx, .events = POLLIN};
    CHECK(poll(&p, 1, 2000) == 1 && (p.revents & POLLIN));
    CHECK(recv(rx, payload, sizeof(payload), 0) == sizeof(payload));
    struct snapshot after = snapshot();
    CHECK(after.value[REQDS] == before.value[REQDS] + 2);
    CHECK(after.value[REASSEMBLED] == before.value[REASSEMBLED] + 1);
    CHECK(after.value[FRAGMENTED] == before.value[FRAGMENTED] + 1);
    CHECK(after.value[CREATED] == before.value[CREATED] + 2);
    CHECK(after.value[TRANSMITTED] >= before.value[TRANSMITTED] + 2);
    CHECK(after.value[RECEIVES] >= before.value[RECEIVES] + 2);
    CHECK(after.value[DELIVERS] > before.value[DELIVERS]);
    CHECK(after.value[UDP_IN] == before.value[UDP_IN] + 1);
    CHECK(after.value[UDP_OUT] == before.value[UDP_OUT] + 1);
    CHECK(after.value[MEM_ERRORS] == before.value[MEM_ERRORS]);

    // A connected UDP error synchronizes both the generated ICMP packet
    // and its reception. No timer-based polling for counter changes.
    CHECK(close(rx) == 0);
    CHECK(send(tx, "x", 1, 0) == 1);
    p = (struct pollfd){.fd = tx};
    CHECK(poll(&p, 1, 2000) == 1 && (p.revents & POLLERR));
    CHECK(recv(tx, payload, sizeof(payload), MSG_DONTWAIT) == -1 && errno == ECONNREFUSED);
    struct snapshot final = snapshot();
    CHECK(final.value[NO_PORTS] == after.value[NO_PORTS] + 1);
    for (int i = ICMP_IN; i <= TYPE_OUT; ++i)
        CHECK(final.value[i] == after.value[i] + 1);
    CHECK(close(tx) == 0);
}
