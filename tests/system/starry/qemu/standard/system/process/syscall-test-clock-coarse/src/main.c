/* Verify the _COARSE clocks against the fixed 4 ms tick: a coarse
 * reading must lie on a 4 ms grid between the fine reading before it
 * (rounded down to the tick) and the fine reading after it, and
 * clock_getres must report 4 ms. All comparisons use timespec seconds
 * and nanoseconds separately, so no multiplication can overflow. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/syscall.h>

#define NS_PER_SEC 1000000000L
#define TICK_NS 4000000L /* 4 ms */

static int get_time(clockid_t id, struct timespec *ts)
{
    if (syscall(__NR_clock_gettime, id, ts) != 0) {
        fprintf(stderr, "FAIL clock_gettime(%d): %s\n", (int)id, strerror(errno));
        return -1;
    }
    if (ts->tv_nsec < 0 || ts->tv_nsec >= NS_PER_SEC) {
        fprintf(stderr, "FAIL clock_gettime(%d): tv_nsec=%ld out of range\n",
                (int)id, ts->tv_nsec);
        return -1;
    }
    return 0;
}

/* cmp(a, b) = -1/0/1 for a < / == / > b. */
static int cmp(const struct timespec *a, const struct timespec *b)
{
    if (a->tv_sec != b->tv_sec)
        return a->tv_sec < b->tv_sec ? -1 : 1;
    if (a->tv_nsec != b->tv_nsec)
        return a->tv_nsec < b->tv_nsec ? -1 : 1;
    return 0;
}

/* out = t rounded DOWN to the tick, as (tv_sec, tv_nsec). */
static void tick_floor(struct timespec *out, const struct timespec *t)
{
    out->tv_sec = t->tv_sec;
    out->tv_nsec = t->tv_nsec - t->tv_nsec % TICK_NS;
}

static int check_res(clockid_t id, const char *name)
{
    struct timespec res;
    if (syscall(__NR_clock_getres, id, &res) != 0) {
        fprintf(stderr, "FAIL clock_getres(%s): %s\n", name, strerror(errno));
        return -1;
    }
    if (res.tv_sec != 0 || res.tv_nsec != TICK_NS) {
        fprintf(stderr, "FAIL clock_getres(%s) = %lld.%09ld s, want 4 ms\n",
                name, (long long)res.tv_sec, res.tv_nsec);
        return -1;
    }
    return 0;
}

int main(void)
{
    const clockid_t fine[2] = { CLOCK_MONOTONIC, CLOCK_REALTIME };
    const clockid_t coarse[2] = { CLOCK_MONOTONIC_COARSE, CLOCK_REALTIME_COARSE };
    const char *name[2] = { "MONOTONIC_COARSE", "REALTIME_COARSE" };

    for (int i = 0; i < 2; i++) {
        struct timespec t0, c, t1, floor0;
        if (get_time(fine[i], &t0) != 0)
            return 1;
        if (get_time(coarse[i], &c) != 0)
            return 1;
        if (get_time(fine[i], &t1) != 0)
            return 1;

        if (c.tv_nsec % TICK_NS != 0) {
            fprintf(stderr, "FAIL %s tv_nsec=%ld not on %ld ns grid\n",
                    name[i], c.tv_nsec, TICK_NS);
            return 1;
        }
        /* Coarse is fine time rounded down to the tick, so it cannot
         * precede floor(t0) nor exceed t1 (t1 may be later than the
         * tick due to scheduling, which is why the coarse value may lag
         * it). */
        tick_floor(&floor0, &t0);
        if (cmp(&c, &floor0) < 0 || cmp(&c, &t1) > 0) {
            fprintf(stderr, "FAIL %s outside [%lld.%09ld s, %lld.%09ld s]\n",
                    name[i],
                    (long long)floor0.tv_sec, floor0.tv_nsec,
                    (long long)t1.tv_sec, t1.tv_nsec);
            return 1;
        }
        if (check_res(coarse[i], name[i]) != 0)
            return 1;
    }
    printf("PASS: coarse clocks on 4 ms grid, tick-bounded, res 4 ms\n");
    return 0;
}
