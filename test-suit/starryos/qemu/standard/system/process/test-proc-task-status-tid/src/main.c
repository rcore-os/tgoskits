#define _GNU_SOURCE

#include "common.h"

#include <stdio.h>

int main(void)
{
    int passed = 0;
    int skipped = 0;

    if (run_task_status_checks() != 0) {
        return 1;
    }
    ++passed;

    if (run_syscall_snapshot_checks() != 0) {
        return 1;
    }
    ++passed;

    if (run_syscall_cache_checks(&skipped) != 0) {
        return 1;
    }
    ++passed;

    if (run_syscall_permission_checks(&skipped) != 0) {
        return 1;
    }
    ++passed;

    if (run_ptrace_register_checks() != 0) {
        return 1;
    }
    ++passed;

    if (skipped > 0) {
        printf("DONE: %d pass, 0 fail, %d skip\n", passed, skipped);
    } else {
        printf("DONE: %d pass, 0 fail\n", passed);
    }
    return 0;
}
