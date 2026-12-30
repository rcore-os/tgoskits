// SPDX-License-Identifier: MIT
#pragma once
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

// The caller synchronizes entry into the operation before checking its
// sleep state. The deadline only bounds failures; it cannot signal success.
static inline void wait_until_sleeping(pid_t waiter)
{
    char path[64], buf[512];
    snprintf(path, sizeof(path), "/proc/%ld/stat", (long)waiter);
    struct timespec start, now;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &start) == 0);
    for (;;) {
        int stat = open(path, O_RDONLY);
        CHECK(stat >= 0);
        ssize_t n = read(stat, buf, sizeof(buf) - 1);
        CHECK(n > 0 && close(stat) == 0);
        buf[n] = 0;
        char *end = strrchr(buf, ')');
        CHECK(end && end + 2 < buf + n);
        if (end[2] == 'S')
            break;
        CHECK(clock_gettime(CLOCK_MONOTONIC, &now) == 0 && now.tv_sec - start.tv_sec < 5);
        sched_yield();
    }
}
