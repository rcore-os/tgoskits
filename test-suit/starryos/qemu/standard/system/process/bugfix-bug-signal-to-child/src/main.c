/*
 * bug-signal-to-child: Parent sends SIGUSR1 to child via kill(),
 * child should receive it and wake from pause().
 *
 * Uses a pipe for synchronization: child writes "ready" before calling
 * pause(), parent reads it before sending the signal.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef SI_QUEUE
#define SI_QUEUE (-1)
#endif

struct raw_kernel_sigaction {
    void (*handler)(int);
    unsigned long flags;
#if defined(__x86_64__) || defined(__aarch64__)
    void (*restorer)(void);
#endif
    unsigned long mask[1];
};

static long raw_rt_sigaction(int sig, const struct raw_kernel_sigaction *act,
                             struct raw_kernel_sigaction *oldact,
                             size_t sigsetsize)
{
    return syscall(SYS_rt_sigaction, sig, act, oldact, sigsetsize);
}

static volatile sig_atomic_t got_signal = 0;
static void handler(int sig) { (void)sig; got_signal = 1; }

static int check_errno(const char *name, int sig, long ret, int expected_errno)
{
    int saved_errno = errno;
    if (ret == -1 && saved_errno == expected_errno) {
        return 0;
    }
    printf("FAIL: %s(sig=%d) returned %ld errno=%d, expected -1 errno=%d\n",
           name, sig, ret, saved_errno, expected_errno);
    return 1;
}

static int check_zero(const char *name, int sig, long ret)
{
    int saved_errno = errno;
    if (ret == 0) {
        return 0;
    }
    printf("FAIL: %s(sig=%d) returned %ld errno=%d, expected 0\n",
           name, sig, ret, saved_errno);
    return 1;
}

static int test_truncated_invalid_signo(void)
{
    struct sigaction ign = {0};
    struct sigaction prev = {0};
    ign.sa_handler = SIG_IGN;
    sigemptyset(&ign.sa_mask);
    if (sigaction(SIGUSR1, &ign, &prev) != 0) {
        printf("FAIL: sigaction(SIGUSR1, SIG_IGN): %s\n", strerror(errno));
        return 1;
    }

    pid_t self_pid = getpid();
    pid_t self_tid = (pid_t)syscall(SYS_gettid);
    siginfo_t si;
    memset(&si, 0, sizeof(si));
    si.si_signo = SIGUSR1;
    si.si_code = SI_QUEUE;

    int failed = 0;
    int bad_sigs[] = { 256 + SIGUSR1, -256 + SIGUSR1 };
    for (size_t i = 0; i < sizeof(bad_sigs) / sizeof(bad_sigs[0]); i++) {
        int sig = bad_sigs[i];

        errno = 0;
        failed |= check_errno("kill", sig, syscall(SYS_kill, self_pid, sig), EINVAL);

        errno = 0;
        failed |= check_errno("tkill", sig, syscall(SYS_tkill, self_tid, sig), EINVAL);

        errno = 0;
        failed |= check_errno("tgkill", sig, syscall(SYS_tgkill, self_pid, self_tid, sig), EINVAL);

        errno = 0;
        failed |= check_errno("rt_sigqueueinfo", sig,
                              syscall(SYS_rt_sigqueueinfo, self_pid, sig, &si), EINVAL);

        errno = 0;
        failed |= check_errno("rt_tgsigqueueinfo", sig,
                              syscall(SYS_rt_tgsigqueueinfo, self_pid, self_tid, sig, &si), EINVAL);

        /* Bad uinfo pointer must report EFAULT before validating signo. */
        errno = 0;
        failed |= check_errno("rt_sigqueueinfo(bad_uinfo)", sig,
                              syscall(SYS_rt_sigqueueinfo, self_pid, sig, (void *)1), EFAULT);

        errno = 0;
        failed |= check_errno("rt_tgsigqueueinfo(bad_uinfo)", sig,
                              syscall(SYS_rt_tgsigqueueinfo, self_pid, self_tid, sig, (void *)1),
                              EFAULT);
    }

    struct raw_kernel_sigaction raw_act;
    memset(&raw_act, 0, sizeof(raw_act));
    raw_act.handler = SIG_IGN;
    int bad_action_sigs[] = { 256 + SIGHUP, -256 + SIGHUP };
    for (size_t i = 0; i < sizeof(bad_action_sigs) / sizeof(bad_action_sigs[0]); i++) {
        int sig = bad_action_sigs[i];

        errno = 0;
        failed |= check_errno("rt_sigaction", sig,
                              raw_rt_sigaction(sig, &raw_act, NULL, sizeof(unsigned long)),
                              EINVAL);

        errno = 0;
        failed |= check_errno("rt_sigaction(bad_act)", sig,
                              raw_rt_sigaction(sig, (const struct raw_kernel_sigaction *)-1, NULL,
                                               sizeof(unsigned long)),
                              EFAULT);
    }

    /*
     * Linux do_rt_tgsigqueueinfo checks `pid <= 0 || tgid <= 0` (EINVAL)
     * before rejecting si_code >= 0 (EPERM).
     */
    siginfo_t si_zero_code;
    memset(&si_zero_code, 0, sizeof(si_zero_code));
    si_zero_code.si_signo = SIGUSR1;
    si_zero_code.si_code = 0;
    errno = 0;
    failed |= check_errno("rt_tgsigqueueinfo(tgid=0, si_code=0)", SIGUSR1,
                          syscall(SYS_rt_tgsigqueueinfo, 0, self_tid, SIGUSR1, &si_zero_code),
                          EINVAL);

    /* Missing/reaped target must report ESRCH before validating signo. */
    pid_t dead_pid = fork();
    if (dead_pid < 0) {
        printf("FAIL: fork(dead_pid): %s\n", strerror(errno));
        failed = 1;
    } else if (dead_pid == 0) {
        _exit(0);
    } else {
        int dead_st = 0;
        if (waitpid(dead_pid, &dead_st, 0) != dead_pid) {
            printf("FAIL: waitpid(dead_pid): %s\n", strerror(errno));
            failed = 1;
        } else {
            for (size_t i = 0; i < sizeof(bad_sigs) / sizeof(bad_sigs[0]); i++) {
                int sig = bad_sigs[i];

                errno = 0;
                failed |= check_errno("kill(dead)", sig, syscall(SYS_kill, dead_pid, sig), ESRCH);

                errno = 0;
                failed |= check_errno("tkill(dead)", sig, syscall(SYS_tkill, dead_pid, sig), ESRCH);

                errno = 0;
                failed |= check_errno("tgkill(dead)", sig,
                                      syscall(SYS_tgkill, dead_pid, dead_pid, sig), ESRCH);

                errno = 0;
                failed |= check_errno("rt_sigqueueinfo(dead)", sig,
                                      syscall(SYS_rt_sigqueueinfo, dead_pid, sig, &si), ESRCH);

                errno = 0;
                failed |= check_errno("rt_tgsigqueueinfo(dead)", sig,
                                      syscall(SYS_rt_tgsigqueueinfo, dead_pid, dead_pid, sig, &si),
                                      ESRCH);
            }
        }
    }

    /* Existing unauthorized target must report EINVAL before EPERM. */
    if (getuid() == 0) {
        pid_t parent_pid = self_pid;
        pid_t parent_tid = self_tid;
        pid_t unpriv = fork();
        if (unpriv < 0) {
            printf("FAIL: fork(unpriv): %s\n", strerror(errno));
            failed = 1;
        } else if (unpriv == 0) {
            int child_failed = 0;
            if (setgid(1000) != 0 || setuid(1000) != 0) {
                printf("FAIL: drop privileges: %s\n", strerror(errno));
                _exit(1);
            }

            errno = 0;
            child_failed |= check_errno("kill(unauth, 0)", 0, syscall(SYS_kill, parent_pid, 0),
                                        EPERM);
            errno = 0;
            child_failed |= check_errno("tkill(unauth, 0)", 0, syscall(SYS_tkill, parent_tid, 0),
                                        EPERM);
            errno = 0;
            child_failed |= check_errno("tgkill(unauth, 0)", 0,
                                        syscall(SYS_tgkill, parent_pid, parent_tid, 0), EPERM);
            errno = 0;
            child_failed |= check_errno("rt_sigqueueinfo(unauth, 0)", 0,
                                        syscall(SYS_rt_sigqueueinfo, parent_pid, 0, &si), EPERM);
            errno = 0;
            child_failed |= check_errno("rt_tgsigqueueinfo(unauth, 0)", 0,
                                        syscall(SYS_rt_tgsigqueueinfo, parent_pid, parent_tid, 0,
                                                &si),
                                        EPERM);

            for (size_t i = 0; i < sizeof(bad_sigs) / sizeof(bad_sigs[0]); i++) {
                int sig = bad_sigs[i];

                errno = 0;
                child_failed |= check_errno("kill(unauth)", sig,
                                            syscall(SYS_kill, parent_pid, sig), EINVAL);

                errno = 0;
                child_failed |= check_errno("tkill(unauth)", sig,
                                            syscall(SYS_tkill, parent_tid, sig), EINVAL);

                errno = 0;
                child_failed |= check_errno("tgkill(unauth)", sig,
                                            syscall(SYS_tgkill, parent_pid, parent_tid, sig),
                                            EINVAL);

                errno = 0;
                child_failed |= check_errno("rt_sigqueueinfo(unauth)", sig,
                                            syscall(SYS_rt_sigqueueinfo, parent_pid, sig, &si),
                                            EINVAL);

                errno = 0;
                child_failed |= check_errno("rt_tgsigqueueinfo(unauth)", sig,
                                            syscall(SYS_rt_tgsigqueueinfo, parent_pid, parent_tid,
                                                    sig, &si),
                                            EINVAL);
            }

            /* Ordinary cross-UID signal via queue syscalls must fail with EPERM. */
            errno = 0;
            child_failed |= check_errno("rt_sigqueueinfo(unauth, SIGUSR1)", SIGUSR1,
                                        syscall(SYS_rt_sigqueueinfo, parent_pid, SIGUSR1, &si),
                                        EPERM);
            errno = 0;
            child_failed |= check_errno("rt_tgsigqueueinfo(unauth, SIGUSR1)", SIGUSR1,
                                        syscall(SYS_rt_tgsigqueueinfo, parent_pid, parent_tid,
                                                SIGUSR1, &si),
                                        EPERM);

            /* Same-session cross-UID SIGCONT must be permitted for job control. */
            siginfo_t si_cont;
            memset(&si_cont, 0, sizeof(si_cont));
            si_cont.si_signo = SIGCONT;
            si_cont.si_code = SI_QUEUE;

            errno = 0;
            child_failed |= check_zero("rt_sigqueueinfo(same-session SIGCONT)", SIGCONT,
                                       syscall(SYS_rt_sigqueueinfo, parent_pid, SIGCONT,
                                               &si_cont));
            errno = 0;
            child_failed |= check_zero("rt_tgsigqueueinfo(same-session SIGCONT)", SIGCONT,
                                       syscall(SYS_rt_tgsigqueueinfo, parent_pid, parent_tid,
                                               SIGCONT, &si_cont));
            errno = 0;
            child_failed |= check_zero("kill(same-session SIGCONT)", SIGCONT,
                                       syscall(SYS_kill, parent_pid, SIGCONT));
            errno = 0;
            child_failed |= check_zero("tkill(same-session SIGCONT)", SIGCONT,
                                       syscall(SYS_tkill, parent_tid, SIGCONT));
            errno = 0;
            child_failed |= check_zero("tgkill(same-session SIGCONT)", SIGCONT,
                                       syscall(SYS_tgkill, parent_pid, parent_tid, SIGCONT));

            /* Moving to a new session must revoke the cross-UID SIGCONT exception. */
            if (setsid() == (pid_t)-1) {
                printf("FAIL: setsid in unpriv child: %s\n", strerror(errno));
                child_failed = 1;
            } else {
                errno = 0;
                child_failed |= check_errno("rt_sigqueueinfo(diff-session SIGCONT)", SIGCONT,
                                            syscall(SYS_rt_sigqueueinfo, parent_pid, SIGCONT,
                                                    &si_cont),
                                            EPERM);
                errno = 0;
                child_failed |= check_errno("rt_tgsigqueueinfo(diff-session SIGCONT)", SIGCONT,
                                            syscall(SYS_rt_tgsigqueueinfo, parent_pid, parent_tid,
                                                    SIGCONT, &si_cont),
                                            EPERM);
                errno = 0;
                child_failed |= check_errno("kill(diff-session SIGCONT)", SIGCONT,
                                            syscall(SYS_kill, parent_pid, SIGCONT), EPERM);
            }

            _exit(child_failed ? 1 : 0);
        } else {
            int unpriv_st = 0;
            if (waitpid(unpriv, &unpriv_st, 0) != unpriv || !WIFEXITED(unpriv_st) ||
                WEXITSTATUS(unpriv_st) != 0) {
                printf("FAIL: unauthorized target priority checks failed\n");
                failed = 1;
            }
        }
    }

    if (sigaction(SIGUSR1, &prev, NULL) != 0) {
        printf("FAIL: restore SIGUSR1 disposition: %s\n", strerror(errno));
        return 1;
    }
    return failed;
}

int main(void)
{
    printf("=== bug-signal-to-child ===\n");
    printf("Expected: parent kill(child, SIGUSR1) wakes child from pause()\n\n");

    if (test_truncated_invalid_signo() != 0) {
        printf("TEST FAILED\n");
        return 1;
    }

    int sync_pipe[2];
    if (pipe(sync_pipe) != 0) {
        printf("FAIL: pipe: %s\n", strerror(errno));
        printf("TEST FAILED\n");
        return 1;
    }

    pid_t pid = fork();
    if (pid < 0) {
        printf("FAIL: fork: %s\n", strerror(errno));
        printf("TEST FAILED\n");
        return 1;
    }

    if (pid == 0) {
        /* child */
        close(sync_pipe[0]); /* close read end */

        struct sigaction sa = {0};
        sa.sa_handler = handler;
        sigemptyset(&sa.sa_mask);
        sigaction(SIGUSR1, &sa, NULL);
        got_signal = 0;

        /* tell parent we're ready */
        write(sync_pipe[1], "R", 1);
        close(sync_pipe[1]);

        /* wait for signal */
        int pr = pause();
        /* if we get here, pause returned */
        _exit(got_signal == 1 ? 0 : 2 + (pr == -1 ? errno : 100 + pr));
    }

    /* parent */
    close(sync_pipe[1]); /* close write end */

    /* wait for child to be ready */
    char buf;
    read(sync_pipe[0], &buf, 1);
    close(sync_pipe[0]);

    /* check if child is still alive */
    int status_check = 0;
    pid_t w_check = waitpid(pid, &status_check, WNOHANG);
    if (w_check == 0) {
        printf("parent: child is still running (good)\n");
    } else if (w_check == pid) {
        printf("parent: child already exited with code %d BEFORE signal!\n",
               WIFEXITED(status_check) ? WEXITSTATUS(status_check) : -1);
        printf("TEST FAILED\n");
        return 1;
    } else {
        printf("parent: waitpid(WNOHANG) returned %d errno=%d\n", w_check, errno);
    }

    /* small extra delay to ensure child is in pause() */
    struct timespec ts = {0, 100000000}; /* 100ms */
    nanosleep(&ts, NULL);

    printf("parent: sending SIGUSR1 to child %d\n", pid);
    int kr = kill(pid, SIGUSR1);
    printf("parent: kill returned %d (errno=%d)\n", kr, errno);

    int status = 0;
    pid_t w = waitpid(pid, &status, 0);

    if (w == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0) {
        printf("PASS: child received signal and exited 0\n");
        printf("TEST PASSED\n");
        return 0;
    }

    if (w != pid) {
        printf("FAIL: waitpid returned %d, expected %d (errno=%d)\n", w, pid, errno);
    } else if (!WIFEXITED(status)) {
        printf("FAIL: child killed by signal %d\n", WTERMSIG(status));
    } else {
        printf("FAIL: child exited with code %d (expected 0)\n", WEXITSTATUS(status));
    }
    printf("TEST FAILED\n");
    return 1;
}
