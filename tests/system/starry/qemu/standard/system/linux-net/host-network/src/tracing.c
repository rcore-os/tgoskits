// SPDX-License-Identifier: MIT
// Physical queue events must run in the initial namespace. Each echo reply
// proves the guest traversed the transmit and receive paths in this phase.
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define ROOT "/sys/kernel/debug/tracing"
#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "%s:%d: %s (%s)\n", __FILE__, __LINE__, #expr, strerror(errno)); \
    exit(1); \
} } while (0)
#define GROUP "discovery_order", "group_id", "owner_cpu"
enum { POLL, TX, RX, YIELD, REARM, PRESSURE, EVENTS };
static const struct {
    const char *name;
    const char *fields[7];
} specs[EVENTS] = {
    [POLL] = {"queue_poll_round", {GROUP, "budget", "work_units", "outcome"}},
    [TX] = {"tx_submit", {GROUP, "frame_len"}},
    [RX] = {"rx_publish", {GROUP, "frame_len"}},
    [YIELD] = {"proto_yield", {"owner_cpu", "reason", "work_pending"}},
    [REARM] = {"queue_rearm", {GROUP, "outcome"}},
    [PRESSURE] = {"queue_backpressure", {GROUP, "stage", "reason"}}
};

static char switches[EVENTS][128], saved[EVENTS];
static int dirty;

static int write_control(const char *path, char value)
{
    FILE *file = fopen(path, "w");
    if (!file)
        return -1;
    int ok = fputc(value, file) != EOF;
    return fclose(file) == 0 && ok ? 0 : -1;
}

static void restore(void)
{
    if (!dirty)
        return;
    int failed = 0;
    for (int i = 0; i < EVENTS; i++)
        failed |= write_control(switches[i], '0');
    failed |= write_control(ROOT "/trace", '\n');
    for (int i = 0; i < EVENTS; i++)
        if (saved[i] == '1')
            failed |= write_control(switches[i], '1');
    dirty = 0;
    if (failed) {
        fprintf(stderr, "cannot restore network trace gates\n");
        _Exit(1);
    }
}

static char *read_text(const char *path)
{
    static char text[256 * 1024];
    FILE *file = fopen(path, "r");
    CHECK(file);
    size_t n = fread(text, 1, sizeof(text) - 1, file);
    CHECK(feof(file) && !ferror(file) && fclose(file) == 0);
    text[n] = 0;
    return text;
}

static void gates(char state)
{
    for (int i = 0; i < EVENTS; i++) {
        CHECK(write_control(switches[i], state) == 0);
        CHECK(*read_text(switches[i]) == state);
    }
}

static int ping_socket(void)
{
    int fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    if (fd >= 0 || errno != EACCES)
        return fd;

    // A fresh namespace can exclude every group, including root. Only the
    // socket creation needs permission. Restore the range before any traffic.
    const char *path = "/proc/sys/net/ipv4/ping_group_range";
    char previous[32], current[32];
    int n = snprintf(previous, sizeof(previous), "%s", read_text(path));
    CHECK(n > 0 && (size_t)n < sizeof(previous));
    unsigned gid = getegid();
    int len = snprintf(current, sizeof(current), "%u %u\n", gid, gid);
    CHECK(len > 0 && (size_t)len < sizeof(current));
    int restore_fd = open(path, O_WRONLY);
    int set_fd = open(path, O_WRONLY);
    CHECK(set_fd >= 0 && restore_fd >= 0);
    CHECK(write(set_fd, current, len) == len);
    fd = socket(AF_INET, SOCK_DGRAM, IPPROTO_ICMP);
    int saved_errno = errno;
    CHECK(write(restore_fd, previous, n) == n);
    CHECK(close(set_fd) == 0 && close(restore_fd) == 0);
    CHECK(!strcmp(read_text(path), previous));
    errno = saved_errno;
    return fd;
}

static void exchange(int fd, unsigned seq)
{
    const struct sockaddr_in gateway = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(0x0a000202)};
    unsigned char request[] = {8,0,0,0,0,0,0,seq}, reply[64];
    // The ping socket fills the identifier and checksum. The first exchange
    // may need to wait for DHCP to install a usable route.
    for (int attempt = 0; attempt < 25; attempt++) {
        ssize_t n = sendto(fd, request, sizeof(request), 0, (const void *)&gateway, sizeof(gateway));
        if (n < 0) {
            CHECK(errno == ENETUNREACH || errno == EADDRNOTAVAIL || errno == EHOSTUNREACH);
            CHECK(poll(NULL, 0, 200) == 0);
            continue;
        }
        CHECK(n == sizeof(request));
        struct pollfd p = {.fd = fd, .events = POLLIN};
        int ready = poll(&p, 1, 200);
        CHECK(ready >= 0);
        if (ready && (p.revents & POLLIN)) {
            CHECK(recv(fd, reply, sizeof(reply), 0) >= 8 && reply[0] == 0);
            if (reply[7] == seq)
                return;
        }
    }
    CHECK(0 && "gateway echo timed out");
}

static void validate_record(int i, char *p)
{
    unsigned long v[6] = {0};
    for (int j = 0; specs[i].fields[j]; j++) {
        const char *key = specs[i].fields[j];
        size_t n = strlen(key);
        CHECK(!strncmp(p, key, n) && p[n] == '=');
        char *start = p + n + 1;
        v[j] = strtoul(start, &p, 10);
        CHECK(p != start && v[j] <= UINT_MAX);
        if (specs[i].fields[j + 1])
            CHECK(*p++ == ' ');
    }
    CHECK(*p == ')');
    long cpus = sysconf(_SC_NPROCESSORS_ONLN);
    CHECK(cpus > 0 && v[i == YIELD ? 0 : 2] < (unsigned long)cpus);
    switch (i) {
    case POLL: CHECK(v[3] && v[4] <= v[3] && v[5] <= 3); break;
    case TX: case RX: CHECK(v[3] >= 14); break;
    case YIELD: CHECK(v[1] <= 2 && v[2] <= 1); break;
    case REARM: CHECK(v[3] <= 3); break;
    case PRESSURE: CHECK(v[3] <= 1 && v[4] <= 1 && !(v[3] && v[4])); break;
    }
}

void check_net_tracing(void)
{
    for (int i = 0; i < EVENTS; i++) {
        char path[128], *end;
        snprintf(path, sizeof(path), ROOT "/events/net/%s/id", specs[i].name);
        char *id = read_text(path);
        CHECK(strtoul(id, &end, 10) <= UINT_MAX && end != id && *end == '\n');
        snprintf(path, sizeof(path), ROOT "/events/net/%s/format", specs[i].name);
        char *format = read_text(path);
        CHECK(strstr(format, specs[i].name));
        for (int j = 0; specs[i].fields[j]; j++)
            CHECK(strstr(format, specs[i].fields[j]));
        snprintf(switches[i], sizeof(switches[i]), ROOT "/events/net/%s/enable", specs[i].name);
        saved[i] = *read_text(switches[i]);
        CHECK(saved[i] == '0' || saved[i] == '1');
    }
    int fd = ping_socket();
    CHECK(fd >= 0);
    exchange(fd, 0);
    CHECK(atexit(restore) == 0);
    dirty = 1;
    gates('0');
    CHECK(write_control(ROOT "/trace", '\n') == 0);
    gates('1');
    // Ten protocol polls exhaust even a fresh scheduler budget.
    for (unsigned seq = 1; seq <= 12; seq++)
        exchange(fd, seq);
    char *trace = read_text(ROOT "/trace");
    for (int i = 0; i < EVENTS; i++) {
        char marker[64];
        snprintf(marker, sizeof(marker), "%s(", specs[i].name);
        char *record = strstr(trace, marker);
        // Only non-idle rearms and driver refusals emit these two events.
        if (!record && (i == REARM || i == PRESSURE))
            continue;
        CHECK(record);
        validate_record(i, record + strlen(marker));
    }
    gates('0');
    exchange(fd, 13);
    CHECK(write_control(ROOT "/trace", '\n') == 0);
    for (unsigned seq = 14; seq <= 25; seq++)
        exchange(fd, seq);
    trace = read_text(ROOT "/trace");
    for (int i = 0; i < EVENTS; i++)
        CHECK(!strstr(trace, specs[i].name));
    CHECK(close(fd) == 0);
    restore();
}
