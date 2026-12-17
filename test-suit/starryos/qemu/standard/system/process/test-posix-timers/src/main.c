#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define REQUIRE(condition) do { if (!(condition)) { \
    fprintf(stderr, "POSIX_TIMERS_FAILED line=%d errno=%d\n", __LINE__, errno); \
    exit(1); } } while (0)

struct kernel_event {
    unsigned long value;
    int signo;
    int notify;
    int tid;
    int padding[11];
};

_Static_assert(sizeof(struct kernel_event) == 64, "Linux sigevent ABI size");

static int ready[2], start[2];
static sigset_t timer_mask;
static pid_t worker_tid;
static int received;
static int callback_pipe[2];

static void timer_callback(union sigval value)
{
    char byte = (char)value.sival_int;
    REQUIRE(write(callback_pipe[1], &byte, 1) == 1);
}

static int create_timer(int notify, int tid)
{
    struct kernel_event event = {
        .value = 0x12345678UL, .signo = SIGUSR1,
        .notify = notify, .tid = tid,
    };
    int id = -1;
    long result = syscall(SYS_timer_create, CLOCK_MONOTONIC, &event, &id);
    if (result < 0)
        fprintf(stderr, "timer_create notify=%d tid=%d -> errno=%d\n",
                notify, tid, errno);
    REQUIRE(result == 0);
    return id;
}

static void *receive_timer(void *unused)
{
    (void)unused;
    worker_tid = (pid_t)syscall(SYS_gettid);
    REQUIRE(write(ready[1], "r", 1) == 1);
    char byte;
    REQUIRE(read(start[0], &byte, 1) == 1);
    siginfo_t info;
    struct timespec timeout = { .tv_sec = 5 };
    received = sigtimedwait(&timer_mask, &info, &timeout);
    REQUIRE(received == SIGUSR1);
    REQUIRE(info.si_code == SI_TIMER);
    REQUIRE(info.si_value.sival_int == 0x12345678);
    REQUIRE((pid_t)syscall(SYS_gettid) == worker_tid);
    return NULL;
}

int main(void)
{
    sigemptyset(&timer_mask);
    sigaddset(&timer_mask, SIGUSR1);
    REQUIRE(pthread_sigmask(SIG_BLOCK, &timer_mask, NULL) == 0);
    REQUIRE(pipe(ready) == 0 && pipe(start) == 0);
    pthread_t thread;
    REQUIRE(pthread_create(&thread, NULL, receive_timer, NULL) == 0);
    char byte;
    REQUIRE(read(ready[0], &byte, 1) == 1);
    int id = create_timer(SIGEV_THREAD_ID, worker_tid);
    struct itimerspec spec = { .it_value.tv_nsec = 1000000 };
    REQUIRE(syscall(SYS_timer_settime, id, 0, &spec, NULL) == 0);
    REQUIRE(write(start[1], "s", 1) == 1);
    REQUIRE(pthread_join(thread, NULL) == 0);
    REQUIRE(received == SIGUSR1);
    struct timespec zero = {0};
    REQUIRE(sigtimedwait(&timer_mask, NULL, &zero) == -1 && errno == EAGAIN);
    struct itimerspec state;
    REQUIRE(syscall(SYS_timer_gettime, id, &state) == 0);
    REQUIRE(state.it_value.tv_sec == 0 && state.it_value.tv_nsec == 0);
    REQUIRE(syscall(SYS_timer_settime, id, 0, &spec, NULL) == 0);
    struct timespec guard = { .tv_nsec = 100000000 };
    REQUIRE(sigtimedwait(&timer_mask, NULL, &guard) == -1 && errno == EAGAIN);
    /* The target has exited. A periodic timer still reports its logical
       next expiry even though there is no thread to wake. */
    struct itimerspec periodic = {
        .it_value.tv_nsec = 1,
        .it_interval.tv_nsec = 10000000,
    };
    REQUIRE(syscall(SYS_timer_settime, id, TIMER_ABSTIME, &periodic, NULL) == 0);
    REQUIRE(sigtimedwait(&timer_mask, NULL, &guard) == -1 && errno == EAGAIN);
    REQUIRE(syscall(SYS_timer_gettime, id, &state) == 0);
    REQUIRE(state.it_interval.tv_sec == 0 &&
            state.it_interval.tv_nsec == periodic.it_interval.tv_nsec);
    REQUIRE(state.it_value.tv_sec == 0 && state.it_value.tv_nsec > 0 &&
            state.it_value.tv_nsec <= periodic.it_interval.tv_nsec);
    struct itimerspec disarm = {0};
    REQUIRE(syscall(SYS_timer_settime, id, 0, &disarm, &state) == 0);
    REQUIRE(state.it_interval.tv_sec == 0 &&
            state.it_interval.tv_nsec == periodic.it_interval.tv_nsec);
    REQUIRE(state.it_value.tv_sec == 0 && state.it_value.tv_nsec > 0 &&
            state.it_value.tv_nsec <= periodic.it_interval.tv_nsec);
    REQUIRE(syscall(SYS_timer_gettime, id, &state) == 0);
    REQUIRE(state.it_value.tv_sec == 0 && state.it_value.tv_nsec == 0);
    REQUIRE(syscall(SYS_timer_delete, id) == 0);

    /* An exited target cannot be reused or replaced with a process target. */
    struct kernel_event event = { .signo = SIGUSR1,
        .notify = SIGEV_THREAD_ID, .tid = worker_tid };
    REQUIRE(syscall(SYS_timer_create, CLOCK_MONOTONIC, &event, &id) == -1
            && errno == EINVAL);

    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        REQUIRE(read(start[0], &byte, 1) == 1);
        _exit(0);
    }
    event.tid = child;
    event.signo = SIGUSR1;
    REQUIRE(syscall(SYS_timer_create, CLOCK_MONOTONIC, &event, &id) == -1
            && errno == EINVAL);
    REQUIRE(write(start[1], "s", 1) == 1);
    int status;
    REQUIRE(waitpid(child, &status, 0) == child);
    REQUIRE(WIFEXITED(status) && WEXITSTATUS(status) == 0);
    event.tid = (int)syscall(SYS_gettid);
    event.signo = 0;
    REQUIRE(syscall(SYS_timer_create, CLOCK_MONOTONIC, &event, &id) == -1
            && errno == EINVAL);

    /* Existing process-wide and notification-free timers remain usable. */
    id = create_timer(SIGEV_SIGNAL, 0);
    REQUIRE(syscall(SYS_timer_settime, id, 0, &spec, NULL) == 0);
    struct timespec timeout = { .tv_sec = 5 };
    siginfo_t info;
    REQUIRE(sigtimedwait(&timer_mask, &info, &timeout) == SIGUSR1);
    REQUIRE(info.si_code == SI_TIMER && info.si_value.sival_int == 0x12345678);
    REQUIRE(syscall(SYS_timer_delete, id) == 0);
    id = create_timer(SIGEV_NONE, 0);
    REQUIRE(syscall(SYS_timer_settime, id, 0, &spec, NULL) == 0);
    spec.it_value.tv_nsec = 0;
    REQUIRE(syscall(SYS_timer_settime, id, 0, &spec, &state) == 0);
    REQUIRE(syscall(SYS_timer_gettime, id, &state) == 0);
    REQUIRE(state.it_interval.tv_sec == 0 && state.it_interval.tv_nsec == 0);
    REQUIRE(syscall(SYS_timer_delete, id) == 0);
    REQUIRE(syscall(SYS_timer_gettime, id, &state) == -1 && errno == EINVAL);

    /* Exercise musl's SIGEV_THREAD -> SIGEV_THREAD_ID callback path used by Vim. */
    REQUIRE(pipe(callback_pipe) == 0);
    struct sigevent callback = { .sigev_notify = SIGEV_THREAD,
        .sigev_notify_function = timer_callback, .sigev_value.sival_int = 'v' };
    timer_t timer;
    REQUIRE(timer_create(CLOCK_MONOTONIC, &callback, &timer) == 0);
    spec.it_value.tv_nsec = 1000000;
    REQUIRE(timer_settime(timer, 0, &spec, NULL) == 0);
    struct pollfd pending = { .fd = callback_pipe[0], .events = POLLIN };
    REQUIRE(poll(&pending, 1, 5000) == 1);
    REQUIRE(read(callback_pipe[0], &byte, 1) == 1 && byte == 'v');
    REQUIRE(timer_delete(timer) == 0);
    puts("POSIX_TIMERS_PASSED");
    return 0;
}
