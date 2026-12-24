// Include guest launch, execution, waitpid and result validation.
#define _POSIX_C_SOURCE 200809L
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include "qemu.h"

enum { samples = 5 };

static int64_t now(void)
{
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts)) { perror("clock_gettime"); exit(1); }
    return (int64_t)ts.tv_sec * 1000000 + ts.tv_nsec / 1000;
}

static int compare(const void *a, const void *b)
{
    int64_t x = *(const int64_t *)a, y = *(const int64_t *)b;
    return (x > y) - (x < y);
}

int main(void)
{
    int64_t times[2][samples];
    for (unsigned i = 0; i <= samples; i++) {
        for (unsigned j = 0; j < 2; j++) {
            int kvm = !((i + j) & 1);
            int64_t start = now();
            if (boot_qemu(kvm)) return 1;
            int64_t us = now() - start;
            if (us <= 0) return 1;
            printf("mode=%s sample=%u us=%" PRId64 "\n", kvm ? "kvm" : "tcg", i, us);
            fflush(stdout);
            if (i != 0) times[kvm][i - 1] = us;
        }
    }
    for (unsigned i = 0; i < 2; i++)
        qsort(times[i], samples, sizeof(times[i][0]), compare);
    int64_t tcg = times[0][samples / 2], kvm = times[1][samples / 2];
    printf("median_us kvm=%" PRId64 " tcg=%" PRId64 " speedup=%.3fx\n",
           kvm, tcg, (double)tcg / (double)kvm);
    puts("NESTED_BENCH_PASSED");
    return 0;
}
