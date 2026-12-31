#define _GNU_SOURCE
#include "test_framework.h"
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define THREADS 64
#define SLACK_KB 1024

static int gate[2];

static void *park(void *arg)
{
    char byte;
    if (read(gate[0], &byte, 1) != 1)
        return arg;
    return NULL;
}

static ssize_t read_raw(const char *path, char *buf, size_t cap)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n < 0)
        return -1;
    buf[n] = '\0';
    return n;
}

static void check_single_line(const char *path, const char *want)
{
    char buf[128] = "";
    ssize_t n = read_raw(path, buf, sizeof buf);
    char msg[256];
    snprintf(msg, sizeof msg, "%s is readable with single trailing newline", path);
    CHECK(n >= 1 && buf[n - 1] == '\n' && (n < 2 || buf[n - 2] != '\n'), msg);
    if (n >= 1 && buf[n - 1] == '\n')
        buf[n - 1] = '\0';
    if (want) {
        snprintf(msg, sizeof msg, "%s == \"%s\"", path, want);
        CHECK(strcmp(buf, want) == 0, msg);
    }
}

static long parse_kb(const char *path, const char *label)
{
    FILE *f = fopen(path, "r");
    if (!f)
        return -1;
    char line[256];
    long kb = -1;
    while (kb < 0 && fgets(line, sizeof line, f)) {
        char *at = strstr(line, label);
        if (at && sscanf(at + strlen(label), "%ld", &kb) != 1)
            kb = -1;
    }
    fclose(f);
    return kb;
}

int main(void)
{
    TEST_START("node0 meminfo and /sys/devices/system/node ABI");

    /* Basic node directory attributes and single-newline byte ABI. */
    check_single_line("/sys/devices/system/node/online", "0");
    check_single_line("/sys/devices/system/node/possible", "0");
    check_single_line("/sys/devices/system/node/has_cpu", "0");
    check_single_line("/sys/devices/system/node/has_normal_memory", "0");

    char online[64] = "";
    ssize_t on = read_raw("/sys/devices/system/cpu/online", online, sizeof online);
    CHECK(on >= 1 && online[on - 1] == '\n' && (on < 2 || online[on - 2] != '\n'),
          "cpu/online has single trailing newline");
    if (on >= 1 && online[on - 1] == '\n')
        online[on - 1] = '\0';
    check_single_line("/sys/devices/system/node/node0/cpulist", online);

    char cpumap[64] = "";
    ssize_t mn = read_raw("/sys/devices/system/node/node0/cpumap", cpumap, sizeof cpumap);
    CHECK(mn >= 1 && cpumap[mn - 1] == '\n' && (mn < 2 || cpumap[mn - 2] != '\n'),
          "node0/cpumap has single trailing newline");

    /* Format and accounting identity checks migrated from sysfs_carpet.c. */
    long n_total = parse_kb("/sys/devices/system/node/node0/meminfo", "Node 0 MemTotal:");
    long n_free = parse_kb("/sys/devices/system/node/node0/meminfo", "Node 0 MemFree:");
    long n_used = parse_kb("/sys/devices/system/node/node0/meminfo", "Node 0 MemUsed:");
    printf("  node0: MemTotal=%ld kB MemFree=%ld kB MemUsed=%ld kB\n", n_total, n_free, n_used);
    CHECK(n_total > 0, "Node 0 MemTotal > 0");
    CHECK(n_used > 0, "Node 0 MemUsed > 0");
    CHECK(n_free < n_total, "Node 0 MemFree < MemTotal");
    CHECK(n_used == n_total - n_free, "Node 0 MemUsed == MemTotal - MemFree");

    CHECK_RET(pipe(gate), 0, "pipe");

    pthread_t threads[THREADS];
    int started = 0;
    while (started < THREADS && pthread_create(&threads[started], NULL, park, NULL) == 0)
        started++;
    CHECK(started == THREADS, "start 64 parked threads");

    for (int round = 0; round < 3; round++) {
        long before = parse_kb("/proc/meminfo", "MemFree:");
        long node = parse_kb("/sys/devices/system/node/node0/meminfo", "MemFree:");
        long after = parse_kb("/proc/meminfo", "MemFree:");
        printf("  round %d: /proc/meminfo %ld..%ld kB, node0 %ld kB\n", round, before, after, node);
        CHECK(before > 0 && node > 0 && after > 0, "both files report MemFree");
        long lo = (before < after ? before : after) - SLACK_KB;
        long hi = (before > after ? before : after) + SLACK_KB;
        CHECK(node >= lo && node <= hi, "node0 MemFree lies within /proc/meminfo MemFree");
    }

    char release[THREADS];
    memset(release, 1, sizeof release);
    CHECK(write(gate[1], release, started) == started, "release the parked threads");
    for (int i = 0; i < started; i++)
        pthread_join(threads[i], NULL);
    TEST_DONE();
}
