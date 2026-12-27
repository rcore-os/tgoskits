#include "test_framework.h"

#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static void run_nanosleep_case(int flags)
{
    const struct timespec delay = {.tv_nsec = 2000000L};
    struct timespec target, end;

    if (clock_gettime(CLOCK_BOOTTIME, &target) != 0) {
        CHECK(0, "clock_gettime(CLOCK_BOOTTIME) before sleep succeeds");
        return;
    }

    target.tv_nsec += delay.tv_nsec;
    if (target.tv_nsec >= 1000000000L) {
        target.tv_sec += 1;
        target.tv_nsec -= 1000000000L;
    }

    const struct timespec *req = flags == TIMER_ABSTIME ? &target : &delay;
    long ret = syscall(SYS_clock_nanosleep, CLOCK_BOOTTIME, flags, req, NULL);
    CHECK(ret == 0,
          flags == TIMER_ABSTIME ? "clock_nanosleep accepts an absolute CLOCK_BOOTTIME deadline"
                                 : "clock_nanosleep accepts a relative CLOCK_BOOTTIME delay");
    if (ret != 0) {
        return;
    }

    if (clock_gettime(CLOCK_BOOTTIME, &end) != 0) {
        CHECK(0, "clock_gettime(CLOCK_BOOTTIME) after sleep succeeds");
        return;
    }

    CHECK(end.tv_sec > target.tv_sec ||
              (end.tv_sec == target.tv_sec && end.tv_nsec >= target.tv_nsec),
          flags == TIMER_ABSTIME ? "absolute sleep reaches the deadline"
                                 : "relative sleep lasts at least 2 ms");
}

int main(void)
{
    TEST_START("clock_nanosleep with CLOCK_BOOTTIME");

    run_nanosleep_case(0);
    run_nanosleep_case(TIMER_ABSTIME);

    TEST_DONE();
}
