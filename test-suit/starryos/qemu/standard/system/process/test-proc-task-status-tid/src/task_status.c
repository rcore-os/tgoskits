#define _GNU_SOURCE

#include "common.h"

#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static int read_status_value(pid_t tid, const char *key)
{
    char path[128];
    snprintf(path, sizeof(path), "/proc/self/task/%ld/status", (long)tid);

    FILE *file = fopen(path, "r");
    if (file == NULL) {
        return -1;
    }

    char line[256];
    int value = -1;
    while (fgets(line, sizeof(line), file) != NULL) {
        if (sscanf(line, "Tgid:\t%d", &value) == 1 && strcmp(key, "Tgid") == 0) {
            fclose(file);
            return value;
        }
        if (sscanf(line, "Pid:\t%d", &value) == 1 && strcmp(key, "Pid") == 0) {
            fclose(file);
            return value;
        }
    }

    fclose(file);
    errno = ENOENT;
    return -1;
}

int run_task_status_checks(void)
{
    struct thread_sync sync;
    pthread_t worker;
    pid_t worker_tid = 0;

    if (start_worker(&sync, &worker, worker_main, &worker_tid) != 0) {
        return fail("start status worker thread");
    }

    int tgid = read_status_value(worker_tid, "Tgid");
    int pid = read_status_value(worker_tid, "Pid");
    int saved_errno = errno;
    stop_worker(&sync, worker);

    if (tgid < 0 || pid < 0) {
        errno = saved_errno;
        return fail("read /proc/self/task/<tid>/status");
    }

    pid_t self_pid = getpid();
    if (tgid != self_pid || pid != worker_tid) {
        printf("FAIL: expected Tgid=%ld Pid=%ld, got Tgid=%d Pid=%d\n",
               (long)self_pid, (long)worker_tid, tgid, pid);
        return 1;
    }

    printf("PASS: /proc/self/task/%ld/status reports Tgid=%d Pid=%d\n",
           (long)worker_tid, tgid, pid);
    return 0;
}
