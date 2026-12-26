#include "test_framework.h"

#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <unistd.h>

int main(void)
{
    const struct itimerspec disarmed = {0};
    const struct itimerspec invalid = {.it_value = {.tv_nsec = 1000000000L}};

    TEST_START("timerfd_settime validation order");

    /* TFD_CLOEXEC is valid for timerfd_create, not timerfd_settime. */
    CHECK_ERR(syscall(SYS_timerfd_settime, -1, TFD_CLOEXEC, NULL, NULL), EFAULT,
              "Uncopyable new value takes precedence over unknown flags");
    CHECK_ERR(syscall(SYS_timerfd_settime, -1, 0, NULL, NULL), EFAULT,
              "Uncopyable new value takes precedence over an invalid fd");
    CHECK_ERR(syscall(SYS_timerfd_settime, -1, TFD_CLOEXEC, &disarmed, NULL), EINVAL,
              "Unknown flags take precedence over an invalid fd");
    CHECK_ERR(syscall(SYS_timerfd_settime, -1, 0, &invalid, NULL), EINVAL,
              "An out-of-range tv_nsec takes precedence over an invalid fd");

    TEST_DONE();
}
