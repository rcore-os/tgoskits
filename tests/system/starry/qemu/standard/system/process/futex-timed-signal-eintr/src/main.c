/*
 * futex-timed-signal-eintr: verify Linux signal interruption semantics for
 * timed vs. untimed FUTEX_WAIT / FUTEX_WAIT_BITSET under SA_RESTART.
 *
 * - Timed waits (timeout != NULL) must NOT restart across a signal handler
 *   installed with SA_RESTART: they must return -1 with errno == EINTR.
 * - Untimed waits (timeout == NULL) must transparently restart under
 *   SA_RESTART and return 0 once subsequently woken via FUTEX_WAKE*.
 */

#define _GNU_SOURCE
#include "test_framework.h"

#include <errno.h>
/* Portable Linux futex ABI constants (musl staging roots omit <linux/futex.h>). */
#ifndef FUTEX_WAIT
#define FUTEX_WAIT 0
#endif
#ifndef FUTEX_WAKE
#define FUTEX_WAKE 1
#endif
#ifndef FUTEX_WAIT_BITSET
#define FUTEX_WAIT_BITSET 9
#endif
#ifndef FUTEX_WAKE_BITSET
#define FUTEX_WAKE_BITSET 10
#endif
#ifndef FUTEX_PRIVATE_FLAG
#define FUTEX_PRIVATE_FLAG 128
#endif
#ifndef FUTEX_WAIT_PRIVATE
#define FUTEX_WAIT_PRIVATE (FUTEX_WAIT | FUTEX_PRIVATE_FLAG)
#endif
#ifndef FUTEX_WAKE_PRIVATE
#define FUTEX_WAKE_PRIVATE (FUTEX_WAKE | FUTEX_PRIVATE_FLAG)
#endif
#ifndef FUTEX_WAIT_BITSET_PRIVATE
#define FUTEX_WAIT_BITSET_PRIVATE (FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG)
#endif
#ifndef FUTEX_WAKE_BITSET_PRIVATE
#define FUTEX_WAKE_BITSET_PRIVATE (FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG)
#endif
#ifndef FUTEX_BITSET_MATCH_ANY
#define FUTEX_BITSET_MATCH_ANY 0xffffffffU
#endif
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static atomic_int g_sig_count;
static uint32_t g_word;
static pid_t g_tgid;
static atomic_int g_waiter_tid;

struct signal_task {
    int op;
    int wake_after_signal;
};

static pid_t my_gettid(void)
{
    return (pid_t)syscall(SYS_gettid);
}

static int my_tgkill(pid_t tgid, pid_t tid, int sig)
{
    return (int)syscall(SYS_tgkill, tgid, tid, sig);
}

static void sigusr1_handler(int sig)
{
    (void)sig;
    atomic_fetch_add(&g_sig_count, 1);
}

static void sleep_ms(long ms)
{
    struct timespec ts = {
        .tv_sec = ms / 1000,
        .tv_nsec = (ms % 1000) * 1000000L,
    };
    nanosleep(&ts, NULL);
}

static int wait_for_sleeping_state(pid_t tid, int max_rounds)
{
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/task/%d/stat", tid);
    for (int i = 0; i < max_rounds; i++) {
        FILE *fp = fopen(path, "r");
        if (fp != NULL) {
            char buf[256];
            size_t n = fread(buf, 1, sizeof(buf) - 1, fp);
            fclose(fp);
            if (n > 0) {
                buf[n] = '\0';
                char *rparen = strrchr(buf, ')');
                if (rparen != NULL && rparen[1] == ' ' && rparen[2] == 'S') {
                    return 1;
                }
            }
        }
        sleep_ms(5);
    }
    return 0;
}

static void *signaler_thread(void *arg)
{
    const struct signal_task *task = (const struct signal_task *)arg;
    pid_t tid = 0;
    while ((tid = atomic_load(&g_waiter_tid)) == 0) {
        sleep_ms(1);
    }
    if (!wait_for_sleeping_state(tid, 200)) {
        sleep_ms(40);
    }
    my_tgkill(g_tgid, tid, SIGUSR1);

    if (task->wake_after_signal) {
        for (int i = 0; i < 200 && atomic_load(&g_sig_count) < 1; i++) {
            sleep_ms(2);
        }
        /* Wait until the restarted waiter is sleeping again in futex_wait. */
        if (!wait_for_sleeping_state(tid, 200)) {
            sleep_ms(40);
        }
        atomic_store_explicit((_Atomic uint32_t *)&g_word, 1, memory_order_seq_cst);
        uint32_t bitset = (task->op == FUTEX_WAIT_BITSET_PRIVATE) ? FUTEX_BITSET_MATCH_ANY : 0;
        int wake_op = (task->op == FUTEX_WAIT_BITSET_PRIVATE)
                          ? FUTEX_WAKE_BITSET_PRIVATE
                          : FUTEX_WAKE_PRIVATE;
        syscall(SYS_futex, &g_word, wake_op, 1, NULL, NULL, bitset);
    }
    return NULL;
}

static void run_case(const char *label, int op, int timed, int relative)
{
    atomic_store(&g_sig_count, 0);
    atomic_store_explicit((_Atomic uint32_t *)&g_word, 0, memory_order_seq_cst);
    atomic_store(&g_waiter_tid, my_gettid());

    struct signal_task task = {
        .op = op,
        .wake_after_signal = !timed,
    };
    pthread_t th;
    int rc = pthread_create(&th, NULL, signaler_thread, &task);
    CHECK(rc == 0, "pthread_create signaler");
    if (rc != 0) {
        return;
    }

    struct timespec ts;
    const struct timespec *ts_ptr = NULL;
    if (timed) {
        if (relative) {
            ts.tv_sec = 0;
            ts.tv_nsec = 400000000L;
        } else {
            clock_gettime(CLOCK_MONOTONIC, &ts);
            ts.tv_nsec += 400000000L;
            if (ts.tv_nsec >= 1000000000L) {
                ts.tv_sec += 1;
                ts.tv_nsec -= 1000000000L;
            }
        }
        ts_ptr = &ts;
    }

    uint32_t bitset = (op == FUTEX_WAIT_BITSET_PRIVATE) ? FUTEX_BITSET_MATCH_ANY : 0;
    errno = 0;
    long futex_rc = syscall(SYS_futex, &g_word, op, 0, ts_ptr, NULL, bitset);
    int saved_errno = errno;

    pthread_join(th, NULL);
    int sigs = atomic_load(&g_sig_count);

    char msg[160];
    if (timed) {
        snprintf(msg, sizeof(msg),
                 "%s returns -1/EINTR under SA_RESTART (rc=%ld errno=%d sigs=%d)",
                 label, futex_rc, saved_errno, sigs);
        CHECK(futex_rc == -1 && saved_errno == EINTR && sigs == 1, msg);
    } else {
        uint32_t word = atomic_load_explicit((_Atomic uint32_t *)&g_word, memory_order_seq_cst);
        snprintf(msg, sizeof(msg),
                 "%s restarts under SA_RESTART and wakes cleanly (rc=%ld errno=%d sigs=%d word=%u)",
                 label, futex_rc, saved_errno, sigs, word);
        CHECK(futex_rc == 0 && sigs == 1 && word == 1, msg);
    }
}

int main(void)
{
    TEST_START("futex timed vs untimed SA_RESTART semantics");

    g_tgid = getpid();
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = sigusr1_handler;
    sa.sa_flags = SA_RESTART;
    CHECK(sigaction(SIGUSR1, &sa, NULL) == 0, "install SIGUSR1 SA_RESTART handler");

    run_case("FUTEX_WAIT_PRIVATE (relative timeout)", FUTEX_WAIT_PRIVATE, 1, 1);
    run_case("FUTEX_WAIT_BITSET_PRIVATE (abs timeout)", FUTEX_WAIT_BITSET_PRIVATE, 1, 0);
    run_case("FUTEX_WAIT_PRIVATE (NULL timeout)", FUTEX_WAIT_PRIVATE, 0, 0);
    run_case("FUTEX_WAIT_BITSET_PRIVATE (NULL timeout)", FUTEX_WAIT_BITSET_PRIVATE, 0, 0);

    TEST_DONE();
}
