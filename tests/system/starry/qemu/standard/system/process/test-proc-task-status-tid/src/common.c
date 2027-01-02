#define _GNU_SOURCE

#include "common.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

int64_t monotonic_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + (int64_t)(ts.tv_nsec / 1000000);
}

int fail(const char *msg)
{
    printf("FAIL: %s: errno=%d (%s)\n", msg, errno, strerror(errno));
    return 1;
}

pid_t raw_gettid(void)
{
    return (pid_t)syscall(SYS_gettid);
}

void close_fd(int *fd)
{
    if (*fd >= 0) {
        close(*fd);
        *fd = -1;
    }
}

void close_pipe(int p[2])
{
    close_fd(&p[0]);
    close_fd(&p[1]);
}

void thread_sync_init(struct thread_sync *sync)
{
    memset(sync, 0, sizeof(*sync));
    pthread_mutex_init(&sync->lock, NULL);
    pthread_cond_init(&sync->ready, NULL);
    pthread_cond_init(&sync->done, NULL);
}

static void *worker_body(struct thread_sync *sync, int enable_keepcaps)
{
    if (enable_keepcaps && prctl(PR_SET_KEEPCAPS, 1, 0, 0, 0) < 0) {
        pthread_mutex_lock(&sync->lock);
        sync->init_failed = 1;
        pthread_cond_signal(&sync->ready);
        pthread_mutex_unlock(&sync->lock);
        return NULL;
    }

    pid_t tid = raw_gettid();
    pthread_mutex_lock(&sync->lock);
    sync->tid = tid;
    pthread_cond_signal(&sync->ready);
    while (!sync->should_exit) {
        pthread_cond_wait(&sync->done, &sync->lock);
    }
    pthread_mutex_unlock(&sync->lock);
    return NULL;
}

void *worker_main(void *arg)
{
    return worker_body(arg, 0);
}

void *keepcaps_worker_main(void *arg)
{
    return worker_body(arg, 1);
}

int start_worker(struct thread_sync *sync, pthread_t *worker, void *(*fn)(void *), pid_t *out_tid)
{
    thread_sync_init(sync);
    int rc = pthread_create(worker, NULL, fn, sync);
    if (rc != 0) {
        errno = rc;
        return -1;
    }

    struct timespec deadline;
    clock_gettime(CLOCK_REALTIME, &deadline);
    deadline.tv_sec += TEST_WAIT_TIMEOUT_MS / 1000;

    pthread_mutex_lock(&sync->lock);
    int timed_out = 0;
    while (sync->tid == 0 && !sync->init_failed) {
        int wrc = pthread_cond_timedwait(&sync->ready, &sync->lock, &deadline);
        if (wrc == ETIMEDOUT) {
            timed_out = 1;
            break;
        }
    }
    pid_t tid = sync->tid;
    int init_failed = sync->init_failed;
    pthread_mutex_unlock(&sync->lock);

    if (timed_out || init_failed || tid <= 0) {
        stop_worker(sync, *worker);
        errno = timed_out ? ETIMEDOUT : EIO;
        return -1;
    }

    *out_tid = tid;
    return 0;
}

void stop_worker(struct thread_sync *sync, pthread_t worker)
{
    pthread_mutex_lock(&sync->lock);
    sync->should_exit = 1;
    pthread_cond_signal(&sync->done);
    pthread_mutex_unlock(&sync->lock);
    pthread_join(worker, NULL);
    pthread_cond_destroy(&sync->done);
    pthread_cond_destroy(&sync->ready);
    pthread_mutex_destroy(&sync->lock);
}

int parse_syscall_line(const char *line, struct parsed_syscall *out)
{
    memset(out, 0, sizeof(*out));
    if (strcmp(line, "running\n") == 0) {
        out->is_running = 1;
        return 0;
    }
    if (sscanf(line, "%ld %lx %lx %lx %lx %lx %lx %lx %lx", &out->nr, &out->args[0],
               &out->args[1], &out->args[2], &out->args[3], &out->args[4], &out->args[5],
               &out->sp, &out->pc) == 9 &&
        out->nr >= 0) {
        return 0;
    }
    if (sscanf(line, "%ld %lx %lx", &out->nr, &out->sp, &out->pc) == 3 && out->nr == -1) {
        return 0;
    }
    return -1;
}

int read_syscall_snapshot_at0(int fd, char *line, size_t line_sz, struct parsed_syscall *out)
{
    ssize_t n = pread(fd, line, line_sz - 1, 0);
    if (n <= 0) {
        return -1;
    }
    line[n] = '\0';
    return parse_syscall_line(line, out);
}

int wait_until_blocked_read(int fd, int expected_fd, unsigned long expected_buf,
                            unsigned long a3, unsigned long a4, unsigned long a5,
                            char *line, size_t line_sz, ssize_t *out_len)
{
    line[0] = '\0';
    int64_t deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
    for (;;) {
        ssize_t n = pread(fd, line, line_sz - 1, 0);
        if (n <= 0) {
            return -1;
        }
        line[n] = '\0';
        struct parsed_syscall s;
        if (parse_syscall_line(line, &s) == 0 && !s.is_running &&
            s.nr == SYS_read && s.args[0] == (unsigned long)expected_fd &&
            s.args[1] == expected_buf && s.args[2] == 1 &&
            s.args[3] == a3 && s.args[4] == a4 && s.args[5] == a5 && s.sp && s.pc) {
            if (out_len != NULL) {
                *out_len = n;
            }
            return 0;
        }
        if (monotonic_ms() >= deadline) {
            break;
        }
        usleep(5000);
    }
    errno = ETIMEDOUT;
    return -1;
}

int wait_for_blocked_read(pid_t child)
{
    char path[64], line[256];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)child);
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }
    int ok = -1;
    int64_t deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
    for (;;) {
        struct parsed_syscall snap;
        if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) == 0 &&
            !snap.is_running && snap.nr == SYS_read) {
            ok = 0;
            break;
        }
        if (monotonic_ms() >= deadline) {
            break;
        }
        usleep(5000);
    }
    close(fd);
    if (ok != 0) {
        errno = ETIMEDOUT;
    }
    return ok;
}

int wait_for_proc_sleeping(pid_t pid)
{
    char path[64];
    snprintf(path, sizeof(path), "/proc/%ld/status", (long)pid);
    int64_t deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
    for (;;) {
        FILE *f = fopen(path, "r");
        if (f != NULL) {
            char line[256];
            int sleeping = 0;
            while (fgets(line, sizeof(line), f) != NULL) {
                if (strncmp(line, "State:\tS", 8) == 0) {
                    sleeping = 1;
                    break;
                }
            }
            fclose(f);
            if (sleeping) {
                return 0;
            }
        }
        if (monotonic_ms() >= deadline) {
            break;
        }
        usleep(5000);
    }
    errno = ETIMEDOUT;
    return -1;
}

int read_byte_eintr(int fd, unsigned char *out, ssize_t *bad_n, int *bad_errno)
{
    unsigned char b = 0;
    for (;;) {
        errno = 0;
        ssize_t n = read(fd, &b, 1);
        if (n == 1) {
            if (out != NULL) {
                *out = b;
            }
            return 0;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (bad_n != NULL) {
            *bad_n = n;
        }
        if (bad_errno != NULL) {
            *bad_errno = errno;
        }
        return -1;
    }
}

int read_full_bounded(int fd, void *buf, size_t len, int timeout_ms)
{
    unsigned char *dst = buf;
    size_t got = 0;
    int64_t deadline = monotonic_ms() + timeout_ms;
    while (got < len) {
        int64_t remaining = deadline - monotonic_ms();
        if (remaining <= 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int prc = poll(&pfd, 1, (int)remaining);
        if (prc < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (prc == 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        ssize_t n = read(fd, dst + got, len - got);
        if (n > 0) {
            got += (size_t)n;
            continue;
        }
        if (n == 0) {
            errno = EPIPE;
            return -1;
        }
        if (errno == EINTR) {
            continue;
        }
        return -1;
    }
    return 0;
}

int waitpid_bounded(pid_t pid, int *status, int options, int timeout_ms)
{
    int local_status = 0;
    int64_t deadline = monotonic_ms() + timeout_ms;
    for (;;) {
        pid_t rc = waitpid(pid, &local_status, options | WNOHANG);
        if (rc == pid) {
            if (status != NULL) {
                *status = local_status;
            }
            return 0;
        }
        if (rc < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (monotonic_ms() >= deadline) {
            break;
        }
        usleep(5000);
    }
    errno = ETIMEDOUT;
    return -1;
}

int waitid_bounded(idtype_t idtype, id_t id, siginfo_t *infop, int options, int timeout_ms)
{
    int64_t deadline = monotonic_ms() + timeout_ms;
    for (;;) {
        memset(infop, 0, sizeof(*infop));
        int rc = waitid(idtype, id, infop, options | WNOHANG);
        if (rc == 0 && infop->si_pid != 0) {
            return 0;
        }
        if (rc < 0) {
            if (errno == EINTR) {
                continue;
            }
            return -1;
        }
        if (monotonic_ms() >= deadline) {
            break;
        }
        usleep(5000);
    }
    errno = ETIMEDOUT;
    return -1;
}

int kill_and_reap(pid_t pid, int *out_status)
{
    if (pid <= 0) {
        return 0;
    }
    kill(pid, SIGKILL);
    return waitpid_bounded(pid, out_status, 0, TEST_WAIT_TIMEOUT_MS);
}
