#define _GNU_SOURCE
#include "test_framework.h"

#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

/* Linux UAPI operations. The suite's musl sysroot omits linux/futex.h. */
enum {
    FUTEX_PRIVATE_FLAG = 128,
    FUTEX_WAIT_PRIVATE = FUTEX_PRIVATE_FLAG | 0,
    FUTEX_WAKE_PRIVATE = FUTEX_PRIVATE_FLAG | 1,
    FUTEX_REQUEUE_PRIVATE = FUTEX_PRIVATE_FLAG | 3,
    FUTEX_WAIT_BITSET_PRIVATE = FUTEX_PRIVATE_FLAG | 9,
    FUTEX_WAKE_BITSET_PRIVATE = FUTEX_PRIVATE_FLAG | 10,
};

static int source, target;
static volatile sig_atomic_t handled;

static void on_signal(int signo)
{
    handled = signo;
}

struct wait_result {
    unsigned mask;
    long ret;
    int error;
};

static void *wait_on_source(void *arg)
{
    struct wait_result *result = arg;
    struct timespec limit = { .tv_sec = 2 };
    int op = FUTEX_WAIT_PRIVATE;
    if (result->mask) {
        op = FUTEX_WAIT_BITSET_PRIVATE;
        if (clock_gettime(CLOCK_MONOTONIC, &limit) != 0)
            exit(EXIT_FAILURE);
        limit.tv_sec += 10;
    }
    result->ret = syscall(SYS_futex, &source, op, 0, &limit, NULL, result->mask);
    result->error = errno;
    return NULL;
}

/* Only a successful transfer proves the waiter was actually queued. */
static long move_waiter(void)
{
    struct timespec start, now;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
        return -1;
    do {
        long moved = syscall(SYS_futex, &source, FUTEX_REQUEUE_PRIVATE, 0, 1L, &target, 0);
        if (moved != 0)
            return moved;
        sched_yield();
        if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
            return -1;
    } while (now.tv_sec - start.tv_sec < 3);
    return 0;
}

static long wake(int *word)
{
    return syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
}

static void check_requeue(int expected_error)
{
    struct wait_result result = {0};
    pthread_t waiter;
    int rc = pthread_create(&waiter, NULL, wait_on_source, &result);
    CHECK_RET(rc, 0, "create waiter");
    if (rc != 0)
        return;

    long moved = move_waiter();
    CHECK_RET(moved, 1, "move exactly one waiter without waking it");
    if (moved == 1) {
        CHECK_RET(wake(&source), 0, "source no longer owns the waiter");
        if (expected_error == EINTR)
            CHECK_RET(pthread_kill(waiter, SIGUSR1), 0, "interrupt requeued waiter");
        else if (expected_error == 0)
            CHECK_RET(wake(&target), 1, "target wake wins before timeout");
    }
    rc = pthread_join(waiter, NULL);
    CHECK_RET(rc, 0, "join waiter");
    if (rc != 0)
        exit(EXIT_FAILURE);
    CHECK_RET(result.ret, expected_error ? -1 : 0, "FUTEX_WAIT return");
    if (expected_error)
        CHECK_RET(result.error, expected_error, "FUTEX_WAIT errno");
    if (expected_error == EINTR)
        CHECK_RET(handled, SIGUSR1, "non-restarting handler ran");
    CHECK_RET(wake(&target), 0, "no further target wake");
}

static long wake_mask(unsigned mask)
{
    return syscall(SYS_futex, &target, FUTEX_WAKE_BITSET_PRIVATE, 2, NULL, NULL, mask);
}

static void check_requeued_masks(void)
{
    struct wait_result results[] = { { .mask = 1 }, { .mask = 6 } };
    pthread_t threads[2];

    /* Transfer separately so both registrations are known before selection. */
    for (int i = 0; i < 2; ++i) {
        int rc = pthread_create(&threads[i], NULL, wait_on_source, &results[i]);
        CHECK_RET(rc, 0, "create masked waiter");
        if (rc || move_waiter() != 1) {
            fprintf(stderr, "cannot queue masked waiter %d on target\n", i);
            exit(EXIT_FAILURE);
        }
    }

    CHECK_ERR(wake_mask(0), EINVAL, "zero mask rejected with live waiters");
    CHECK_RET(wake_mask(8), 0, "disjoint mask selects neither waiter");
    CHECK_RET(wake_mask(4), 1, "partial overlap selects only the second waiter");
    /* Joining before the next wake proves identity. Absolute deadlines bound failure. */
    if (pthread_join(threads[1], NULL) != 0)
        exit(EXIT_FAILURE);
    CHECK_RET(results[1].ret, 0, "second waiter received the selective wake");
    CHECK_RET(wake_mask(1), 1, "first waiter remained queued");
    if (pthread_join(threads[0], NULL) != 0)
        exit(EXIT_FAILURE);
    CHECK_RET(results[0].ret, 0, "first waiter received its own wake");
    CHECK_RET(wake(&target), 0, "no masked waiter remains");
}

int main(void)
{
    TEST_START("private futex requeue: timeout, signal and target wake");
    struct sigaction action = { .sa_handler = on_signal };
    sigemptyset(&action.sa_mask);
    CHECK_RET(sigaction(SIGUSR1, &action, NULL), 0, "install non-restarting handler");
    check_requeue(ETIMEDOUT);
    check_requeue(EINTR);
    check_requeue(0);
    check_requeued_masks();
    TEST_DONE();
}
