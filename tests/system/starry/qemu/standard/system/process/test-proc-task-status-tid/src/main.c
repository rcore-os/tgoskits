#define _GNU_SOURCE

#include "common.h"

#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static const char *volatile g_current_stage = "init";

void test_set_stage(const char *stage)
{
    g_current_stage = (stage != NULL) ? stage : "unknown";
}

static void write_all_async_safe(int fd, const char *s)
{
    size_t len = 0;
    while (s[len] != '\0') {
        ++len;
    }
    while (len > 0) {
        ssize_t n = write(fd, s, len);
        if (n <= 0) {
            break;
        }
        s += n;
        len -= (size_t)n;
    }
}

static void watchdog_handler(int sig)
{
    (void)sig;
    write_all_async_safe(STDOUT_FILENO, "FAIL: internal watchdog timeout during stage ");
    write_all_async_safe(STDOUT_FILENO, g_current_stage);
    write_all_async_safe(STDOUT_FILENO, "\n");
    _exit(124);
}

int main(void)
{
    int passed = 0;
    int skipped = 0;

    setvbuf(stdout, NULL, _IOLBF, 0);
    setvbuf(stderr, NULL, _IONBF, 0);

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = watchdog_handler;
    sigemptyset(&sa.sa_mask);
    (void)sigaction(SIGALRM, &sa, NULL);
    alarm(30);

    test_set_stage("1/5:task_status");
    if (run_task_status_checks() != 0) {
        return 1;
    }
    ++passed;

    test_set_stage("2/5:syscall_snapshot");
    if (run_syscall_snapshot_checks() != 0) {
        return 1;
    }
    ++passed;

    test_set_stage("3/5:syscall_cache");
    if (run_syscall_cache_checks(&skipped) != 0) {
        return 1;
    }
    ++passed;

    test_set_stage("4/5:syscall_permission");
    if (run_syscall_permission_checks(&skipped) != 0) {
        return 1;
    }
    ++passed;

    test_set_stage("5/5:ptrace_registers");
    if (run_ptrace_register_checks() != 0) {
        return 1;
    }
    ++passed;

    alarm(0);
    if (skipped > 0) {
        printf("DONE: %d pass, 0 fail, %d skip\n", passed, skipped);
    } else {
        printf("DONE: %d pass, 0 fail\n", passed);
    }
    return 0;
}
