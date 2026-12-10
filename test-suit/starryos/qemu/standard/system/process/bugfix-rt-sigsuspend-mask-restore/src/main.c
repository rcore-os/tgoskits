#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures = 0;

static void check(int cond, const char *name, const char *detail) {
    if (cond) {
        printf("[PASS] %s\n", name);
    } else {
        fprintf(stderr, "[FAIL] %s: %s\n", name, detail);
        failures++;
    }
}

static pid_t get_tid(void) {
    return (pid_t)syscall(SYS_gettid);
}

static int send_tgkill(pid_t tgid, pid_t tid, int sig) {
    return (int)syscall(SYS_tgkill, tgid, tid, sig);
}

static void sleep_ms(long ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (ms % 1000) * 1000000L;
    while (nanosleep(&ts, &ts) == -1 && errno == EINTR) {
    }
}

/* -------------------------------------------------------------------------
 * Case 1: Rapid JSC-style suspend/resume handshake using SIGPWR + sigsuspend
 *
 * JavaScriptCore's ThreadSuspend sends SIGPWR to suspend a target thread.
 * Inside the SIGPWR handler (with SIGPWR blocked by sa_mask), the target
 * notifies the suspender and calls sigsuspend(&resume_mask) where resume_mask
 * blocks every signal except SIGPWR. The suspender then sends SIGPWR again
 * to resume it.
 *
 * If sys_rt_sigsuspend returns early on UserWaitOutcome::Interrupted without
 * delivering the signal under old_blocked, resume_mask leaks permanently as
 * the thread's signal mask (SIGINT becomes blocked, SIGPWR stays unblocked)
 * and the handshake deadlocks or corrupts state.
 * ------------------------------------------------------------------------- */
enum {
    STATE_RUNNING = 0,
    STATE_SUSPENDED = 1,
    STATE_RESUMED = 2,
};

static atomic_int g_state = STATE_RUNNING;
static atomic_int g_resume_hits = 0;
static atomic_int g_mask_corrupted = 0;
static atomic_int g_spurious_eintr = 0;
static atomic_int g_stop_worker = 0;
static atomic_int g_worker_tid = 0;

static void sigpwr_handler(int sig) {
    (void)sig;
    int st = atomic_load_explicit(&g_state, memory_order_acquire);
    if (st == STATE_SUSPENDED) {
        /* Nested resume delivery while inside sigsuspend. */
        atomic_fetch_add_explicit(&g_resume_hits, 1, memory_order_acq_rel);
        atomic_store_explicit(&g_state, STATE_RESUMED, memory_order_release);
        return;
    }

    /* Outer suspend delivery: SIGPWR must be blocked, SIGINT must NOT be blocked. */
    sigset_t entry_mask;
    sigemptyset(&entry_mask);
    sigprocmask(SIG_SETMASK, NULL, &entry_mask);
    if (!sigismember(&entry_mask, SIGPWR) || sigismember(&entry_mask, SIGINT)) {
        atomic_fetch_add_explicit(&g_mask_corrupted, 1, memory_order_acq_rel);
    }

    sigset_t resume_mask;
    sigfillset(&resume_mask);
    sigdelset(&resume_mask, SIGPWR);

    int before_hits = atomic_load_explicit(&g_resume_hits, memory_order_acquire);
    atomic_store_explicit(&g_state, STATE_SUSPENDED, memory_order_release);

    while (atomic_load_explicit(&g_state, memory_order_acquire) == STATE_SUSPENDED) {
        int rc = sigsuspend(&resume_mask);
        int saved_errno = errno;

        /* Immediately after sigsuspend returns, old_blocked MUST be restored:
         * SIGPWR must be blocked again and SIGINT must NOT have leaked as blocked. */
        sigset_t after_mask;
        sigemptyset(&after_mask);
        sigprocmask(SIG_SETMASK, NULL, &after_mask);
        if (!sigismember(&after_mask, SIGPWR) || sigismember(&after_mask, SIGINT)) {
            atomic_fetch_add_explicit(&g_mask_corrupted, 1, memory_order_acq_rel);
        }
        if (rc != -1 || saved_errno != EINTR ||
            atomic_load_explicit(&g_resume_hits, memory_order_acquire) == before_hits) {
            atomic_fetch_add_explicit(&g_spurious_eintr, 1, memory_order_acq_rel);
            break;
        }
    }

    atomic_store_explicit(&g_state, STATE_RUNNING, memory_order_release);
}

static void *jsc_worker_fn(void *arg) {
    (void)arg;
    /* Start with SIGPWR and SIGINT unblocked. */
    sigset_t empty;
    sigemptyset(&empty);
    pthread_sigmask(SIG_SETMASK, &empty, NULL);

    atomic_store_explicit(&g_worker_tid, (int)get_tid(), memory_order_release);
    volatile unsigned long spin = 0;
    while (!atomic_load_explicit(&g_stop_worker, memory_order_acquire)) {
        spin++;
        /* Exercise brief syscall + userspace transitions so suspend lands at varied points. */
        if ((spin & 0x3ffUL) == 0) {
            sched_yield();
        }
    }
    return NULL;
}

static void test_jsc_suspend_resume_handshake(void) {
    const int iterations = 250;
    atomic_store(&g_state, STATE_RUNNING);
    atomic_store(&g_resume_hits, 0);
    atomic_store(&g_mask_corrupted, 0);
    atomic_store(&g_spurious_eintr, 0);
    atomic_store(&g_stop_worker, 0);
    atomic_store(&g_worker_tid, 0);

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = sigpwr_handler;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = SA_RESTART;
    if (sigaction(SIGPWR, &sa, NULL) != 0) {
        check(0, "case1_jsc_suspend_resume", "sigaction(SIGPWR) failed");
        return;
    }

    pthread_t worker;
    if (pthread_create(&worker, NULL, jsc_worker_fn, NULL) != 0) {
        check(0, "case1_jsc_suspend_resume", "pthread_create failed");
        return;
    }

    pid_t pid = getpid();
    pid_t wtid = 0;
    while ((wtid = (pid_t)atomic_load_explicit(&g_worker_tid, memory_order_acquire)) == 0) {
        sleep_ms(1);
    }

    int timed_out = 0;
    for (int i = 0; i < iterations; i++) {
        if (send_tgkill(pid, wtid, SIGPWR) != 0) {
            fprintf(stderr, "tgkill(suspend) failed at iter %d: %d\n", i, errno);
            timed_out = 1;
            break;
        }
        int waited = 0;
        while (atomic_load_explicit(&g_state, memory_order_acquire) != STATE_SUSPENDED) {
            if (++waited > 3000) {
                fprintf(stderr, "timed out waiting for SUSPENDED at iter %d\n", i);
                timed_out = 1;
                break;
            }
            sleep_ms(1);
        }
        if (timed_out) {
            break;
        }

        /* Send resume SIGPWR immediately (tight race with sigsuspend entry/park). */
        if (send_tgkill(pid, wtid, SIGPWR) != 0) {
            fprintf(stderr, "tgkill(resume) failed at iter %d: %d\n", i, errno);
            timed_out = 1;
            break;
        }
        waited = 0;
        while (atomic_load_explicit(&g_state, memory_order_acquire) != STATE_RUNNING) {
            if (++waited > 3000) {
                fprintf(stderr, "timed out waiting for RUNNING (deadlock in sigsuspend) at iter %d\n", i);
                timed_out = 1;
                break;
            }
            sleep_ms(1);
        }
        if (timed_out || atomic_load(&g_mask_corrupted) > 0 || atomic_load(&g_spurious_eintr) > 0) {
            break;
        }
    }

    atomic_store_explicit(&g_stop_worker, 1, memory_order_release);
    if (!timed_out) {
        pthread_join(worker, NULL);
    }

    int hits = atomic_load(&g_resume_hits);
    int corrupted = atomic_load(&g_mask_corrupted);
    int spurious = atomic_load(&g_spurious_eintr);

    char msg[160];
    snprintf(msg, sizeof(msg), "timed_out=%d hits=%d/%d corrupted=%d spurious=%d",
             timed_out, hits, iterations, corrupted, spurious);
    check(!timed_out && hits == iterations && corrupted == 0 && spurious == 0,
          "case1_jsc_suspend_resume", msg);
}

/* -------------------------------------------------------------------------
 * Case 2: Ignored signal must not wake rt_sigsuspend early or leak mask
 * ------------------------------------------------------------------------- */
static atomic_int g_usr1_count = 0;
static atomic_int g_case2_tid = 0;

static void usr1_handler(int sig) {
    (void)sig;
    atomic_fetch_add_explicit(&g_usr1_count, 1, memory_order_acq_rel);
}

static void *case2_sender_fn(void *arg) {
    (void)arg;
    pid_t pid = getpid();
    pid_t target = 0;
    while ((target = (pid_t)atomic_load_explicit(&g_case2_tid, memory_order_acquire)) == 0) {
        sleep_ms(1);
    }
    sleep_ms(30);
    /* Send ignored SIGUSR2 first; must not wake sigsuspend. */
    send_tgkill(pid, target, SIGUSR2);
    sleep_ms(50);
    /* Now send handled SIGUSR1; must wake sigsuspend and run handler. */
    send_tgkill(pid, target, SIGUSR1);
    return NULL;
}

static void test_ignored_signal_does_not_wake_sigsuspend(void) {
    atomic_store(&g_usr1_count, 0);
    atomic_store(&g_case2_tid, 0);

    struct sigaction sa_ign;
    memset(&sa_ign, 0, sizeof(sa_ign));
    sa_ign.sa_handler = SIG_IGN;
    sigaction(SIGUSR2, &sa_ign, NULL);

    struct sigaction sa_h;
    memset(&sa_h, 0, sizeof(sa_h));
    sa_h.sa_handler = usr1_handler;
    sigaction(SIGUSR1, &sa_h, NULL);

    sigset_t old_mask, block_usr1, wait_mask, after_mask;
    sigemptyset(&block_usr1);
    sigaddset(&block_usr1, SIGUSR1);
    pthread_sigmask(SIG_SETMASK, &block_usr1, &old_mask);

    /* Wait mask blocks SIGINT/SIGTERM but unblocks SIGUSR1 and SIGUSR2. */
    sigfillset(&wait_mask);
    sigdelset(&wait_mask, SIGUSR1);
    sigdelset(&wait_mask, SIGUSR2);

    pthread_t sender;
    if (pthread_create(&sender, NULL, case2_sender_fn, NULL) != 0) {
        pthread_sigmask(SIG_SETMASK, &old_mask, NULL);
        check(0, "case2_ignored_signal_sigsuspend", "pthread_create failed");
        return;
    }

    atomic_store_explicit(&g_case2_tid, (int)get_tid(), memory_order_release);
    int rc = sigsuspend(&wait_mask);
    int saved_errno = errno;

    sigemptyset(&after_mask);
    pthread_sigmask(SIG_SETMASK, NULL, &after_mask);

    pthread_join(sender, NULL);
    pthread_sigmask(SIG_SETMASK, &old_mask, NULL);

    int ok = (rc == -1 && saved_errno == EINTR &&
              atomic_load(&g_usr1_count) == 1 &&
              sigismember(&after_mask, SIGUSR1) &&
              !sigismember(&after_mask, SIGINT));
    char msg[160];
    snprintf(msg, sizeof(msg), "rc=%d errno=%d usr1=%d usr1_blk=%d int_blk=%d",
             rc, saved_errno, atomic_load(&g_usr1_count),
             sigismember(&after_mask, SIGUSR1), sigismember(&after_mask, SIGINT));
    check(ok, "case2_ignored_signal_sigsuspend", msg);
}

/* -------------------------------------------------------------------------
 * Case 3: SIGSTOP + SIGCONT during rt_sigsuspend must keep waiting until a
 *         handled signal arrives, then restore old_blocked cleanly.
 * ------------------------------------------------------------------------- */
static void test_sigstop_sigcont_during_sigsuspend(void) {
    int pfd[2];
    if (pipe(pfd) != 0) {
        check(0, "case3_sigstop_sigcont_sigsuspend", "pipe failed");
        return;
    }

    pid_t child = fork();
    if (child < 0) {
        close(pfd[0]);
        close(pfd[1]);
        check(0, "case3_sigstop_sigcont_sigsuspend", "fork failed");
        return;
    }

    if (child == 0) {
        close(pfd[0]);
        atomic_store(&g_usr1_count, 0);
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_handler = usr1_handler;
        sigaction(SIGUSR1, &sa, NULL);

        sigset_t block_usr1, wait_mask, after_mask;
        sigemptyset(&block_usr1);
        sigaddset(&block_usr1, SIGUSR1);
        sigprocmask(SIG_SETMASK, &block_usr1, NULL);

        sigfillset(&wait_mask);
        sigdelset(&wait_mask, SIGUSR1);

        char ready = 'R';
        if (write(pfd[1], &ready, 1) != 1) {
            _exit(2);
        }
        close(pfd[1]);

        int rc = sigsuspend(&wait_mask);
        int saved_errno = errno;
        sigemptyset(&after_mask);
        sigprocmask(SIG_SETMASK, NULL, &after_mask);

        if (rc == -1 && saved_errno == EINTR &&
            atomic_load(&g_usr1_count) == 1 &&
            sigismember(&after_mask, SIGUSR1) &&
            !sigismember(&after_mask, SIGINT)) {
            _exit(0);
        }
        _exit(3);
    }

    close(pfd[1]);
    char ready = 0;
    if (read(pfd[0], &ready, 1) != 1) {
        close(pfd[0]);
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        check(0, "case3_sigstop_sigcont_sigsuspend", "child ready read failed");
        return;
    }
    close(pfd[0]);

    sleep_ms(30);
    kill(child, SIGSTOP);
    int status = 0;
    pid_t wr = waitpid(child, &status, WUNTRACED);
    if (wr != child || !WIFSTOPPED(status)) {
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        check(0, "case3_sigstop_sigcont_sigsuspend", "child did not stop on SIGSTOP");
        return;
    }

    kill(child, SIGCONT);
    sleep_ms(50);

    /* Child must STILL be blocked in sigsuspend (not exited early on SIGCONT). */
    int exited_early = (waitpid(child, &status, WNOHANG) == child);
    if (!exited_early) {
        kill(child, SIGUSR1);
        wr = waitpid(child, &status, 0);
    }

    int ok = (!exited_early && wr == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    char msg[128];
    snprintf(msg, sizeof(msg), "exited_early=%d status=0x%x", exited_early, status);
    check(ok, "case3_sigstop_sigcont_sigsuspend", msg);
}

int main(void) {
    test_jsc_suspend_resume_handshake();
    test_ignored_signal_does_not_wake_sigsuspend();
    test_sigstop_sigcont_during_sigsuspend();

    if (failures != 0) {
        fprintf(stderr, "FAILED: %d check(s) failed\n", failures);
        return 1;
    }
    printf("ALL PASSED\n");
    return 0;
}
