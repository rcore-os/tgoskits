#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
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
    WAITERS = 8,
    WAITER_EVENTS = 8,
    CTX_EVENTS = 32,
    PROBE_BYTES = 4096,
};

struct waiter {
    pthread_t thread;
    atomic_int entered;
    atomic_int tid;
    long ret;
    int err;
};

static struct waiter waiters[WAITERS];
static aio_context_t waiter_ctx;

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
    struct waiter *waiter = arg;
    struct io_event events[WAITER_EVENTS];

    atomic_store(&waiter->tid, (int)syscall(SYS_gettid));
    atomic_store(&waiter->entered, 1);
    errno = 0;
    waiter->ret = syscall(SYS_io_getevents, waiter_ctx, 1, WAITER_EVENTS, events, NULL);
    waiter->err = errno;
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

        waiter_ctx = ctx;
        int created = 0;
        for (int i = 0; i < WAITERS; i++) {
            atomic_store(&waiters[i].entered, 0);
            atomic_store(&waiters[i].tid, 0);
            waiters[i].ret = -999;
            waiters[i].err = 0;
            if (pthread_create(&waiters[i].thread, NULL, waiter_thread, &waiters[i]) != 0)
                break;
            created++;
        }
        CHECK(created == WAITERS, "create io_getevents waiter threads");

        int all_blocked = created == WAITERS;
        for (int i = 0; i < created; i++) {
            while (atomic_load(&waiters[i].entered) == 0) {
                usleep(1000);
            }
            /* Every waiter must already hold a context reference and be
             * blocked in the kernel when io_destroy starts. Multiple waiters
             * keep the old Arc-delayed mapping alive while we probe it. */
            if (!wait_until_blocked(atomic_load(&waiters[i].tid)))
                all_blocked = 0;
        }
        CHECK(all_blocked, "all waiters are blocked in io_getevents before io_destroy");

        errno = 0;
        long destroy_ret = syscall(SYS_io_destroy, ctx);
        CHECK(destroy_ret == 0, "io_destroy succeeds while waiters are blocked");

        /* The ring must already be gone when io_destroy returns. A mapping
         * merely deferred to the last waiter's Arc would still be resident. */
        unsigned char residency = 0;
        errno = 0;
        long map_probe = mincore((void *)ctx, PROBE_BYTES, &residency);
        CHECK(map_probe == -1 && errno == ENOMEM,
              "io_destroy returns only after unmapping the AIO ring");

        /* Reuse the old ring address while waiters still hold their Arc.
         * No later kernel teardown may unmap this unrelated replacement. */
        errno = 0;
        volatile unsigned char *replacement = mmap((void *)ctx, PROBE_BYTES,
                                                   PROT_READ | PROT_WRITE,
                                                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
        int have_replacement = replacement == (void *)ctx;
        CHECK(have_replacement, "reuse destroyed ring address for a new mapping");
        const unsigned char pattern = 0xa5;
        if (have_replacement)
            *replacement = pattern;

        int all_joined = 1;
        int all_einval = 1;
        for (int i = 0; i < created; i++) {
            if (pthread_join(waiters[i].thread, NULL) != 0)
                all_joined = 0;
            if (waiters[i].ret != -1 || waiters[i].err != EINVAL)
                all_einval = 0;
        }
        CHECK(all_joined, "all waiter threads complete after io_destroy");
        CHECK(all_einval, "blocked io_getevents calls return EINVAL after io_destroy");

        unsigned char replacement_residency = 0;
        int replacement_alive = have_replacement
            && mincore((void *)replacement, PROBE_BYTES, &replacement_residency) == 0;
        CHECK(replacement_alive && *replacement == pattern,
              "new mapping at the reused ring address survives waiter exit");
        if (have_replacement)
            munmap((void *)replacement, PROBE_BYTES);

        struct io_event events[WAITER_EVENTS];
        errno = 0;
        long post_ret = syscall(SYS_io_getevents, ctx, 0, WAITER_EVENTS, events, NULL);
        CHECK(post_ret == -1 && errno == EINVAL,
              "io_getevents on the destroyed context returns EINVAL");
    }

    TEST_DONE();
    return __fail == 0 ? 0 : 1;
}
