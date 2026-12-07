/*
 * bugfix-wait4-rusage: Linux wait4(2) and waitid(2) report the reaped child's
 * CPU time through their optional `struct rusage *` argument. StarryOS used to
 * ignore that pointer, so `wait4(pid, &status, 0, &ru)` and
 * `waitid(P_PID, pid, &si, WEXITED, &ru)` left the caller's buffer untouched
 * (or zeroed) and programs that account for child CPU time read nothing.
 *
 * The test compares against the Linux contract:
 *  - a reaped child reports non-zero utime+stime through wait4 and waitid;
 *  - RUSAGE_CHILDREN never reports less CPU time than the single wait4 result;
 *  - WNOHANG that finds no reaped child leaves the rusage buffer untouched and
 *    a NULL rusage pointer is still accepted.
 */
#define _GNU_SOURCE

#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

static void fail(const char *what)
{
    fprintf(stderr, "FAIL: %s (errno=%d)\n", what, errno);
    failures++;
}

static int64_t timeval_us(struct timeval tv)
{
    return (int64_t)tv.tv_sec * 1000000 + tv.tv_usec;
}

static int64_t rusage_us(const struct rusage *ru)
{
    return timeval_us(ru->ru_utime) + timeval_us(ru->ru_stime);
}

/* Burn user-mode CPU without depending on timer precision under TCG. */
static void spin_ms(long ms)
{
    struct timespec start;
    struct timespec now;
    volatile unsigned long sink = 0;

    clock_gettime(CLOCK_MONOTONIC, &start);
    for (;;) {
        for (unsigned long i = 0; i < 10000; i++)
            sink += i;
        clock_gettime(CLOCK_MONOTONIC, &now);
        long elapsed_ms = (now.tv_sec - start.tv_sec) * 1000L
                          + (now.tv_nsec - start.tv_nsec) / 1000000L;
        if (elapsed_ms >= ms)
            break;
    }
}

static int buffer_is(const void *buf, size_t len, unsigned char value)
{
    const unsigned char *bytes = buf;

    for (size_t i = 0; i < len; i++) {
        if (bytes[i] != value)
            return 0;
    }
    return 1;
}

static void check_exited_child_rusage(void)
{
    pid_t pid = fork();
    int status = -1;
    struct rusage ru;
    int64_t child_us;

    if (pid < 0) {
        fail("fork exited child");
        return;
    }
    if (pid == 0) {
        spin_ms(200);
        _exit(7);
    }

    memset(&ru, 0xaa, sizeof(ru));
    if (wait4(pid, &status, 0, &ru) != pid) {
        fail("wait4(pid, &status, 0, &ru)");
        return;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 7)
        fail("wait4 status is not a normal exit with code 7");

    child_us = rusage_us(&ru);
    if (child_us <= 0) {
        fail("wait4 rusage reports no child CPU time");
    } else if (child_us > 60 * 1000000) {
        fail("wait4 rusage reports implausible child CPU time");
    } else {
        printf("wait4 rusage: utime=%lldus stime=%lldus\n",
               (long long)timeval_us(ru.ru_utime),
               (long long)timeval_us(ru.ru_stime));
    }

    struct rusage children;
    memset(&children, 0, sizeof(children));
    if (getrusage(RUSAGE_CHILDREN, &children) != 0) {
        fail("getrusage(RUSAGE_CHILDREN)");
    } else if (child_us > 0 && rusage_us(&children) < child_us) {
        fail("RUSAGE_CHILDREN reports less CPU time than wait4");
    }
}

static void check_wnohang_leaves_rusage_untouched(void)
{
    pid_t pid = fork();
    int status = -1;
    struct rusage ru;
    pid_t waited;

    if (pid < 0) {
        fail("fork WNOHANG child");
        return;
    }
    if (pid == 0) {
        spin_ms(300);
        _exit(3);
    }

    memset(&ru, 0x5a, sizeof(ru));
    waited = wait4(pid, &status, WNOHANG, &ru);
    if (waited != 0) {
        fail("wait4(WNOHANG) reported a result for a live child");
    } else if (!buffer_is(&ru, sizeof(ru), 0x5a)) {
        fail("wait4(WNOHANG) modified the rusage buffer");
    }

    if (wait4(pid, &status, 0, NULL) != pid)
        fail("wait4(pid, &status, 0, NULL)");
}

static void check_waitid_rusage(void)
{
    pid_t pid = fork();
    siginfo_t info;
    struct rusage ru;
    long ret;

    if (pid < 0) {
        fail("fork waitid child");
        return;
    }
    if (pid == 0) {
        spin_ms(200);
        _exit(9);
    }

    memset(&info, 0, sizeof(info));
    memset(&ru, 0xaa, sizeof(ru));
    errno = 0;
    /* musl's waitid() wrapper has no rusage argument, so call the syscall. */
    ret = syscall(SYS_waitid, P_PID, pid, &info, WEXITED, &ru);
    if (ret != 0) {
        fail("waitid(WEXITED, &ru)");
        return;
    }
    if (info.si_pid != pid || info.si_status != 9)
        fail("waitid siginfo does not describe the reaped child");
    if (rusage_us(&ru) <= 0) {
        fail("waitid rusage reports no child CPU time");
    } else {
        printf("waitid rusage: utime=%lldus stime=%lldus\n",
               (long long)timeval_us(ru.ru_utime),
               (long long)timeval_us(ru.ru_stime));
    }
}

int main(void)
{
    check_exited_child_rusage();
    check_wnohang_leaves_rusage_untouched();
    check_waitid_rusage();

    if (failures != 0) {
        fprintf(stderr, "bugfix-wait4-rusage: %d failure(s)\n", failures);
        return 1;
    }
    puts("bugfix-wait4-rusage: PASS");
    return 0;
}
