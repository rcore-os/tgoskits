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

/*
 * Choose a realtime signal whose signal number is strictly greater than both
 * SIGCONT and SIGTSTP on every Linux architecture (x86_64, aarch64, riscv64,
 * loongarch64). Because pending signals are dequeued lowest-number first, any
 * queued SIGCONT/SIGTSTP is guaranteed to be inspected before `wake_sig`.
 */
static int wake_signal_number(void) {
    return SIGRTMIN + 1;
}

static atomic_int g_wake_count = 0;

static void wake_handler(int sig) {
    (void)sig;
    atomic_fetch_add_explicit(&g_wake_count, 1, memory_order_acq_rel);
}

/*
 * Wait until /proc/<pid>/status reports State: S (sleeping), or notice early
 * exit via waitpid(WNOHANG). Returns:
 *   0  -> child observed in State: S (sleeping)
 *   1  -> child already exited/terminated (status stored in *out_status)
 *  -1  -> timed out
 */
static int wait_child_sleeping_or_exited(pid_t child, int *out_status, int timeout_ms) {
    char path[64];
    snprintf(path, sizeof(path), "/proc/%d/status", (int)child);

    for (int elapsed = 0; elapsed < timeout_ms; elapsed++) {
        int st = 0;
        pid_t w = waitpid(child, &st, WNOHANG);
        if (w == child) {
            if (out_status) {
                *out_status = st;
            }
            return 1;
        }
        FILE *fp = fopen(path, "r");
        if (fp) {
            char line[256];
            int sleeping = 0;
            while (fgets(line, sizeof(line), fp)) {
                if (strncmp(line, "State:", 6) == 0) {
                    char *p = line + 6;
                    while (*p == ' ' || *p == '\t') {
                        p++;
                    }
                    if (*p == 'S') {
                        sleeping = 1;
                    }
                    break;
                }
            }
            fclose(fp);
            if (sleeping) {
                return 0;
            }
        }
        sleep_ms(1);
    }
    return -1;
}

/* -------------------------------------------------------------------------
 * Case 1 (Deterministic, single-thread, zero-sleep):
 * Pending kernel-handled SIGCONT (SIG_DFL) + pending handled SIGRTMIN+1
 *
 * Both signals are synchronously queued via raise() while blocked BEFORE
 * entering sigsuspend(&wait_mask). Because SIGCONT < SIGRTMIN+1, the kernel
 * must inspect SIGCONT first when sigsuspend unblocks both.
 *
 * - Buggy baseline: check_signals() treats SIGCONT (SignalOSAction::Continue)
 *   as handled, returns true immediately, and sys_rt_sigsuspend returns -EINTR
 *   without restoring old_blocked (permanently leaking wait_mask: SIGINT stays
 *   blocked while SIGCONT and wake_sig stay unblocked).
 * - Fixed StarryOS / Linux: SIGCONT is handled in kernel without a user
 *   handler, so sys_rt_sigsuspend keeps looping, delivers wake_sig with
 *   old_blocked saved in the signal frame, and rt_sigreturn restores old_blocked.
 * ------------------------------------------------------------------------- */
static void test_pending_sigcont_before_sigsuspend(void) {
    const int wake_sig = wake_signal_number();
    atomic_store(&g_wake_count, 0);

    struct sigaction sa_dfl;
    memset(&sa_dfl, 0, sizeof(sa_dfl));
    sa_dfl.sa_handler = SIG_DFL;
    sigaction(SIGCONT, &sa_dfl, NULL);

    struct sigaction sa_wake;
    memset(&sa_wake, 0, sizeof(sa_wake));
    sa_wake.sa_handler = wake_handler;
    if (sigaction(wake_sig, &sa_wake, NULL) != 0) {
        check(0, "case1_pending_sigcont_sigsuspend", "sigaction(wake_sig) failed");
        return;
    }

    sigset_t orig_mask, block_mask, wait_mask, after_mask;
    sigemptyset(&block_mask);
    sigaddset(&block_mask, SIGCONT);
    sigaddset(&block_mask, wake_sig);
    sigprocmask(SIG_SETMASK, &block_mask, &orig_mask);

    /* Synchronously queue both while blocked; no timing race possible. */
    if (raise(SIGCONT) != 0 || raise(wake_sig) != 0) {
        sigprocmask(SIG_SETMASK, &orig_mask, NULL);
        check(0, "case1_pending_sigcont_sigsuspend", "raise failed");
        return;
    }

    /* wait_mask blocks SIGINT and unblocks SIGCONT + wake_sig. */
    sigfillset(&wait_mask);
    sigdelset(&wait_mask, SIGCONT);
    sigdelset(&wait_mask, wake_sig);

    int rc = sigsuspend(&wait_mask);
    int saved_errno = errno;

    sigemptyset(&after_mask);
    sigprocmask(SIG_SETMASK, NULL, &after_mask);

    /* Restore caller mask cleanly before reporting. */
    sigprocmask(SIG_SETMASK, &orig_mask, NULL);

    int wakes = atomic_load(&g_wake_count);
    int cont_blk = sigismember(&after_mask, SIGCONT);
    int wake_blk = sigismember(&after_mask, wake_sig);
    int int_blk = sigismember(&after_mask, SIGINT);

    int ok = (rc == -1 && saved_errno == EINTR &&
              wakes == 1 && cont_blk == 1 && wake_blk == 1 && int_blk == 0);
    char msg[200];
    snprintf(msg, sizeof(msg),
             "rc=%d errno=%d wakes=%d cont_blk=%d wake_blk=%d int_blk=%d",
             rc, saved_errno, wakes, cont_blk, wake_blk, int_blk);
    check(ok, "case1_pending_sigcont_sigsuspend", msg);
}

/* -------------------------------------------------------------------------
 * Case 2 (Deterministic, synchronized by waitpid(WUNTRACED/WCONTINUED)):
 * Queued SIGTSTP stops child strictly INSIDE sys_rt_sigsuspend; after SIGCONT
 * the child must keep waiting inside sys_rt_sigsuspend, survive a second
 * parked SIGSTOP/SIGCONT cycle, and only return once wake_sig arrives with
 * old_blocked restored.
 *
 * Why this cannot flake on the buggy baseline:
 *   The child blocks SIGTSTP and calls raise(SIGTSTP) before sigsuspend().
 *   It CANNOT enter job-stop until sys_rt_sigsuspend installs wait_mask
 *   (which unblocks SIGTSTP). Therefore, once the parent's blocking
 *   waitpid(child, &st, WUNTRACED) observes WSTOPSIG(st) == SIGTSTP, the
 *   child is mathematically guaranteed to be stopped inside sys_rt_sigsuspend.
 *   After SIGCONT, the buggy baseline immediately returns -EINTR from
 *   sys_rt_sigsuspend with wait_mask permanently leaked (SIGINT blocked,
 *   SIGTSTP and wake_sig unblocked), regardless of scheduling delays.
 * ------------------------------------------------------------------------- */
static void test_queued_sigtstp_and_parked_sigstop_sigsuspend(void) {
    const int wake_sig = wake_signal_number();

    pid_t child = fork();
    if (child < 0) {
        check(0, "case2_sigtstp_sigstop_sigsuspend", "fork failed");
        return;
    }

    if (child == 0) {
        /* Place child in its own process group within the parent's session so
         * the group is never orphaned (POSIX ignores SIGTSTP in orphaned pgrps). */
        if (setpgid(0, 0) != 0) {
            _exit(2);
        }
        atomic_store(&g_wake_count, 0);

        struct sigaction sa_dfl;
        memset(&sa_dfl, 0, sizeof(sa_dfl));
        sa_dfl.sa_handler = SIG_DFL;
        sigaction(SIGTSTP, &sa_dfl, NULL);
        sigaction(SIGCONT, &sa_dfl, NULL);

        struct sigaction sa_wake;
        memset(&sa_wake, 0, sizeof(sa_wake));
        sa_wake.sa_handler = wake_handler;
        if (sigaction(wake_sig, &sa_wake, NULL) != 0) {
            _exit(2);
        }

        sigset_t block_mask, wait_mask, after_mask;
        sigemptyset(&block_mask);
        sigaddset(&block_mask, SIGTSTP);
        sigaddset(&block_mask, wake_sig);
        sigprocmask(SIG_SETMASK, &block_mask, NULL);

        /* Queue SIGTSTP synchronously while blocked; cannot stop before sigsuspend. */
        if (raise(SIGTSTP) != 0) {
            _exit(2);
        }

        /* wait_mask blocks SIGINT and unblocks SIGTSTP, SIGCONT, wake_sig. */
        sigfillset(&wait_mask);
        sigdelset(&wait_mask, SIGTSTP);
        sigdelset(&wait_mask, SIGCONT);
        sigdelset(&wait_mask, wake_sig);

        int rc = sigsuspend(&wait_mask);
        int saved_errno = errno;

        sigemptyset(&after_mask);
        sigprocmask(SIG_SETMASK, NULL, &after_mask);

        int bad = 0;
        if (rc != -1 || saved_errno != EINTR) bad |= 1;
        if (atomic_load(&g_wake_count) != 1) bad |= 2;
        if (!sigismember(&after_mask, SIGTSTP)) bad |= 4;
        if (!sigismember(&after_mask, wake_sig)) bad |= 8;
        if (sigismember(&after_mask, SIGINT)) bad |= 16;
        _exit(bad);
    }

    /* Phase A: wait for deterministic stop strictly inside sys_rt_sigsuspend. */
    int st = 0;
    pid_t w = waitpid(child, &st, WUNTRACED);
    if (w != child || !WIFSTOPPED(st) || WSTOPSIG(st) != SIGTSTP) {
        char msg[160];
        snprintf(msg, sizeof(msg), "phaseA stop w=%d st=0x%x", (int)w, st);
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        check(0, "case2_sigtstp_sigstop_sigsuspend", msg);
        return;
    }

    kill(child, SIGCONT);
    st = 0;
    w = waitpid(child, &st, WCONTINUED);
    if (w != child || !WIFCONTINUED(st)) {
        char msg[160];
        snprintf(msg, sizeof(msg), "phaseA cont w=%d st=0x%x (exited_early=%d)",
                 (int)w, st, WIFEXITED(st) ? 1 : 0);
        if (!WIFEXITED(st) && !WIFSIGNALED(st)) {
            kill(child, SIGKILL);
            waitpid(child, NULL, 0);
        }
        check(0, "case2_sigtstp_sigstop_sigsuspend", msg);
        return;
    }

    /* Confirm child stayed in sigsuspend (sleeping) rather than exiting early. */
    int early_st = 0;
    int sleep_res = wait_child_sleeping_or_exited(child, &early_st, 3000);
    if (sleep_res != 0) {
        char msg[160];
        snprintf(msg, sizeof(msg), "phaseA after SIGCONT: sleep_res=%d early_st=0x%x",
                 sleep_res, early_st);
        if (sleep_res != 1) {
            kill(child, SIGKILL);
            waitpid(child, NULL, 0);
        }
        check(0, "case2_sigtstp_sigstop_sigsuspend", msg);
        return;
    }

    /*
     * Phase B: child is now confirmed parked inside sys_rt_sigsuspend (nothing
     * after sigsuspend sleeps). Send SIGSTOP + SIGCONT while parked to verify
     * UserWaitOutcome::Interrupted during a parked wait also keeps waiting.
     */
    kill(child, SIGSTOP);
    st = 0;
    w = waitpid(child, &st, WUNTRACED);
    if (w != child || !WIFSTOPPED(st) || WSTOPSIG(st) != SIGSTOP) {
        char msg[160];
        snprintf(msg, sizeof(msg), "phaseB stop w=%d st=0x%x", (int)w, st);
        if (!WIFEXITED(st) && !WIFSIGNALED(st)) {
            kill(child, SIGKILL);
            waitpid(child, NULL, 0);
        }
        check(0, "case2_sigtstp_sigstop_sigsuspend", msg);
        return;
    }

    kill(child, SIGCONT);
    st = 0;
    w = waitpid(child, &st, WCONTINUED);
    if (w != child || !WIFCONTINUED(st)) {
        char msg[160];
        snprintf(msg, sizeof(msg), "phaseB cont w=%d st=0x%x (exited_early=%d)",
                 (int)w, st, WIFEXITED(st) ? 1 : 0);
        if (!WIFEXITED(st) && !WIFSIGNALED(st)) {
            kill(child, SIGKILL);
            waitpid(child, NULL, 0);
        }
        check(0, "case2_sigtstp_sigstop_sigsuspend", msg);
        return;
    }

    early_st = 0;
    sleep_res = wait_child_sleeping_or_exited(child, &early_st, 3000);
    if (sleep_res != 0) {
        char msg[160];
        snprintf(msg, sizeof(msg), "phaseB after SIGCONT: sleep_res=%d early_st=0x%x",
                 sleep_res, early_st);
        if (sleep_res != 1) {
            kill(child, SIGKILL);
            waitpid(child, NULL, 0);
        }
        check(0, "case2_sigtstp_sigstop_sigsuspend", msg);
        return;
    }

    /* Phase C: wake child with handled wake_sig and verify exit status == 0. */
    kill(child, wake_sig);
    st = 0;
    w = waitpid(child, &st, 0);

    int ok = (w == child && WIFEXITED(st) && WEXITSTATUS(st) == 0);
    char msg[160];
    snprintf(msg, sizeof(msg), "phaseC w=%d status=0x%x exit_code=%d",
             (int)w, st, WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    check(ok, "case2_sigtstp_sigstop_sigsuspend", msg);
}

/* -------------------------------------------------------------------------
 * Case 3: Rapid JSC-style suspend/resume handshake using SIGPWR + sigsuspend
 *
 * JavaScriptCore's ThreadSuspend sends SIGPWR to suspend a target thread.
 * Inside the SIGPWR handler (with SIGPWR blocked by sa_mask), the target
 * notifies the suspender and calls sigsuspend(&resume_mask) where resume_mask
 * blocks every signal except SIGPWR. The suspender then sends SIGPWR again
 * to resume it.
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
        atomic_fetch_add_explicit(&g_resume_hits, 1, memory_order_acq_rel);
        atomic_store_explicit(&g_state, STATE_RESUMED, memory_order_release);
        return;
    }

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
    sigset_t empty;
    sigemptyset(&empty);
    pthread_sigmask(SIG_SETMASK, &empty, NULL);

    atomic_store_explicit(&g_worker_tid, (int)get_tid(), memory_order_release);
    volatile unsigned long spin = 0;
    while (!atomic_load_explicit(&g_stop_worker, memory_order_acquire)) {
        spin++;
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
        check(0, "case3_jsc_suspend_resume", "sigaction(SIGPWR) failed");
        return;
    }

    pthread_t worker;
    if (pthread_create(&worker, NULL, jsc_worker_fn, NULL) != 0) {
        check(0, "case3_jsc_suspend_resume", "pthread_create failed");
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

        if (send_tgkill(pid, wtid, SIGPWR) != 0) {
            fprintf(stderr, "tgkill(resume) failed at iter %d: %d\n", i, errno);
            timed_out = 1;
            break;
        }
        waited = 0;
        while (atomic_load_explicit(&g_state, memory_order_acquire) != STATE_RUNNING) {
            if (++waited > 3000) {
                fprintf(stderr, "timed out waiting for RUNNING at iter %d\n", i);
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
          "case3_jsc_suspend_resume", msg);
}

/* The blocked set must never contain SIGKILL/SIGSTOP: Linux
 * `set_current_blocked` (and the sigreturn restore path that calls it) drops
 * the unmaskable bits on every architecture, so this generic mask contract is
 * asserted here rather than inside an aarch64-specific frame test. */
static void test_unmaskable_bits_never_blocked(void)
{
    sigset_t set, got;

    sigemptyset(&set);
    sigaddset(&set, SIGKILL);
    sigaddset(&set, SIGSTOP);
    sigprocmask(SIG_BLOCK, &set, NULL);
    sigemptyset(&got);
    sigprocmask(SIG_SETMASK, NULL, &got);
    if (sigismember(&got, SIGKILL) || sigismember(&got, SIGSTOP)) {
        fprintf(stderr,
                "FAIL: SIGKILL/SIGSTOP present in the blocked set after "
                "sigprocmask\n");
        failures++;
    }
}

/* -------------------------------------------------------------------------
 * Case 4: direct rt_sigreturn mask commit (red-green).
 *
 * The sigprocmask case above only covers the setter path. Here the SA_SIGINFO
 * handler rewrites the live signal frame's uc_sigmask to contain SIGKILL,
 * SIGSTOP and a control bit (SIGUSR2), then returns into rt_sigreturn. The
 * committed blocked set must keep the control bit (proving the frame mask was
 * applied) but must never contain the unmaskable bits.
 *
 * Red-green: a restore path that writes the raw frame mask commits SIGKILL/
 * SIGSTOP and fails this check; the sanitized path (matching Linux
 * `set_current_blocked`) strips them and passes.
 * ------------------------------------------------------------------------- */
static volatile sig_atomic_t g_frame_mask_ran = 0;

static void frame_mask_handler(int sig, siginfo_t *info, void *opaque)
{
    ucontext_t *uc = opaque;
    (void)sig;
    (void)info;
    sigaddset(&uc->uc_sigmask, SIGKILL);
    sigaddset(&uc->uc_sigmask, SIGSTOP);
    sigaddset(&uc->uc_sigmask, SIGUSR2);
    g_frame_mask_ran = 1;
}

static void test_sigreturn_frame_mask_strips_unmaskable(void)
{
    struct sigaction sa, old_sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_sigaction = frame_mask_handler;
    sa.sa_flags = SA_SIGINFO;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, &old_sa) != 0) {
        check(0, "case4_sigreturn_frame_mask", "sigaction(SIGUSR1) failed");
        return;
    }

    sigset_t orig_mask, none, got;
    sigemptyset(&none);
    if (sigprocmask(SIG_SETMASK, &none, &orig_mask) != 0) {
        sigaction(SIGUSR1, &old_sa, NULL);
        check(0, "case4_sigreturn_frame_mask", "sigprocmask setup failed");
        return;
    }

    g_frame_mask_ran = 0;
    int raised = raise(SIGUSR1);

    sigemptyset(&got);
    sigprocmask(SIG_SETMASK, NULL, &got);
    int kill_blk = sigismember(&got, SIGKILL);
    int stop_blk = sigismember(&got, SIGSTOP);
    int usr2_blk = sigismember(&got, SIGUSR2);

    /* Restore caller state before reporting. */
    sigprocmask(SIG_SETMASK, &orig_mask, NULL);
    sigaction(SIGUSR1, &old_sa, NULL);

    char msg[160];
    snprintf(msg, sizeof(msg),
             "raised=%d ran=%d kill_blk=%d stop_blk=%d usr2_blk=%d",
             raised, g_frame_mask_ran, kill_blk, stop_blk, usr2_blk);
    check(raised == 0 && g_frame_mask_ran == 1 &&
              !kill_blk && !stop_blk && usr2_blk,
          "case4_sigreturn_frame_mask", msg);
}

int main(void) {
    test_pending_sigcont_before_sigsuspend();
    test_queued_sigtstp_and_parked_sigstop_sigsuspend();
    test_jsc_suspend_resume_handshake();
    test_unmaskable_bits_never_blocked();
    test_sigreturn_frame_mask_strips_unmaskable();

    if (failures != 0) {
        fprintf(stderr, "FAILED: %d check(s) failed\n", failures);
        return 1;
    }
    printf("ALL PASSED\n");
    return 0;
}
