#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

/*
 * Regression test for a race between io_getevents() and io_destroy().
 *
 * On Linux, io_destroy() may remove a context while another thread is already
 * blocked in io_getevents() on it.  The blocked call must be woken and return
 * EINVAL without touching freed/unmapped kernel state.  It
 * must never return EFAULT because the kernel unmapped the user-visible AIO
 * ring while the waiter still held a reference to the context.
 *
 * MariaDB/InnoDB hits this race during graceful shutdown: io_destroy() runs
 * while an I/O thread waits in io_getevents(); the EFAULT turns into a fatal
 * "io_getevents returned -14" abort that leaves mariadb-admin shutdown and
 * the restart stage hanging.
 */

typedef unsigned long aio_context_t;

struct io_event {
    uint64_t data;
    uint64_t obj;
    int64_t res;
    int64_t res2;
};

enum {
    ROUNDS = 8,
    WAITER_EVENTS = 8,
    CTX_EVENTS = 32,
};

static atomic_int waiter_entered;
static atomic_int waiter_tid;
static aio_context_t waiter_ctx;
static long waiter_ret;
static int waiter_errno;

static int task_is_blocked(int tid)
{
    char path[64];
    int length = snprintf(path, sizeof(path), "/proc/self/task/%d/status", tid);
    if (length < 0 || (size_t)length >= sizeof(path))
        return 0;

    FILE *status = fopen(path, "r");
    if (status == NULL)
        return 0;

    char line[128];
    int blocked = 0;
    while (fgets(line, sizeof(line), status) != NULL) {
        if (strncmp(line, "State:\tS", 8) == 0) {
            blocked = 1;
            break;
        }
    }
    fclose(status);
    return blocked;
}

static int wait_until_blocked(int tid)
{
    for (int attempt = 0; attempt < 500; attempt++) {
        if (task_is_blocked(tid))
            return 1;
        usleep(10000);
    }
    errno = ETIMEDOUT;
    return 0;
}

static void *waiter_thread(void *arg)
{
    (void)arg;
    struct io_event events[WAITER_EVENTS];

    atomic_store(&waiter_tid, (int)syscall(SYS_gettid));
    atomic_store(&waiter_entered, 1);
    errno = 0;
    waiter_ret = syscall(SYS_io_getevents, waiter_ctx, 1, WAITER_EVENTS, events, NULL);
    waiter_errno = errno;
    return NULL;
}

int main(void)
{
    TEST_START("io_destroy wakes blocked io_getevents without EFAULT");

    for (int round = 0; round < ROUNDS; round++) {
        aio_context_t ctx = 0;
        errno = 0;
        long ret = syscall(SYS_io_setup, CTX_EVENTS, &ctx);
        CHECK(ret == 0 && ctx != 0, "io_setup creates a context");

        atomic_store(&waiter_entered, 0);
        atomic_store(&waiter_tid, 0);
        waiter_ctx = ctx;
        waiter_ret = -999;
        waiter_errno = 0;

        pthread_t thread;
        int pr = pthread_create(&thread, NULL, waiter_thread, NULL);
        CHECK(pr == 0, "create io_getevents waiter thread");

        while (atomic_load(&waiter_entered) == 0) {
            usleep(1000);
        }
        /* Wait until the empty context has actually blocked the waiter.  It
         * must already hold the context reference when io_destroy starts. */
        CHECK(wait_until_blocked(atomic_load(&waiter_tid)),
              "waiter is blocked in io_getevents before io_destroy");

        errno = 0;
        long destroy_ret = syscall(SYS_io_destroy, ctx);
        CHECK(destroy_ret == 0, "io_destroy succeeds while a waiter is blocked");

        pr = pthread_join(thread, NULL);
        CHECK(pr == 0, "waiter thread completes after io_destroy");

        errno = waiter_errno;
        CHECK(waiter_ret == -1 && waiter_errno == EINVAL,
              "blocked io_getevents returns EINVAL after io_destroy");

        struct io_event events[WAITER_EVENTS];
        errno = 0;
        long post_ret = syscall(SYS_io_getevents, ctx, 0, WAITER_EVENTS, events, NULL);
        CHECK(post_ret == -1 && errno == EINVAL,
              "io_getevents on the destroyed context returns EINVAL");
    }

    TEST_DONE();
    return __fail == 0 ? 0 : 1;
}
