#define _GNU_SOURCE
#include "starry_test_rounds.h"
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/*
 * Control test confirming SIGKILL promptly interrupts a child that has
 * demonstrably entered epoll_wait (observed as state 'S' in /proc/<pid>/stat
 * after emitting its readiness byte, without relying on any fixed sleep).
 */

#define NUM_WORKERS 4
#define ROUNDS_PER_WORKER STARRY_TEST_ROUNDS(8, 256)
#define WATCHDOG_MS 5000LL
#define CLEANUP_REAP_MS 500LL

static long long elapsed_ms_since(const struct timespec *start)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return WATCHDOG_MS;
    return (long long)(now.tv_sec - start->tv_sec) * 1000LL +
           (long long)(now.tv_nsec - start->tv_nsec) / 1000000LL;
}

static int read_proc_stat(pid_t pid, char *state_out, char *raw_out, size_t raw_cap)
{
    char path[64], buf[512];
    if (raw_out && raw_cap > 0)
        raw_out[0] = '\0';
    if (state_out)
        *state_out = '?';

    int plen = snprintf(path, sizeof(path), "/proc/%ld/stat", (long)pid);
    if (plen <= 0 || (size_t)plen >= sizeof(path))
        return -EINVAL;

    int fd;
    do {
        fd = open(path, O_RDONLY | O_CLOEXEC);
    } while (fd < 0 && errno == EINTR);
    if (fd < 0)
        return (errno == ENOENT || errno == ESRCH) ? -ENOENT : -errno;

    ssize_t n;
    do {
        n = read(fd, buf, sizeof(buf) - 1);
    } while (n < 0 && errno == EINTR);
    int saved_errno = errno;
    close(fd);

    if (n < 0)
        return (saved_errno == ENOENT || saved_errno == ESRCH) ? -ENOENT : -saved_errno;
    if (n == 0)
        return -EAGAIN;

    buf[n] = '\0';
    if (raw_out && raw_cap > 0) {
        size_t len = (size_t)n;
        while (len > 0 && (buf[len - 1] == '\n' || buf[len - 1] == '\r'))
            len--;
        if (len >= raw_cap)
            len = raw_cap - 1;
        memcpy(raw_out, buf, len);
        raw_out[len] = '\0';
    }

    const char *rparen = strrchr(buf, ')');
    if (!rparen || (size_t)(rparen - buf) + 2 >= (size_t)n ||
        rparen[1] != ' ' || rparen[2] == '\0')
        return -EPROTO;

    if (state_out)
        *state_out = rparen[2];
    return 0;
}

static int wait_child_sleeping(pid_t cpid, int w, int it, int *reaped_out)
{
    if (reaped_out)
        *reaped_out = 0;

    struct timespec start;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
        return -1;

    char last_state = '?', raw[256] = "";
    for (;;) {
        char st = '?';
        int rc = read_proc_stat(cpid, &st, raw, sizeof(raw));
        if (rc == 0) {
            last_state = st;
            if (st == 'S')
                return 0;
            if (st == 'Z' || st == 'X' || st == 'x') {
                printf("FAIL | stage=wait_sleeping w=%d it=%d cpid=%ld | "
                       "early exit state='%c' stat=[%s]\n",
                       w, it, (long)cpid, st, raw);
                fflush(stdout);
                return -1;
            }
        } else if (rc == -EAGAIN) {
            int wst = 0;
            pid_t wr = waitpid(cpid, &wst, WNOHANG);
            if (wr == cpid || (wr < 0 && errno == ECHILD)) {
                if (reaped_out)
                    *reaped_out = 1;
                printf("FAIL | stage=wait_sleeping w=%d it=%d cpid=%ld | "
                       "early exit wr=%ld status=0x%x\n",
                       w, it, (long)cpid, (long)wr, wst);
                fflush(stdout);
                return -1;
            }
        } else {
            printf("FAIL | stage=wait_sleeping w=%d it=%d cpid=%ld | "
                   "read_proc_stat rc=%d\n", w, it, (long)cpid, rc);
            fflush(stdout);
            return -1;
        }

        if (elapsed_ms_since(&start) >= WATCHDOG_MS) {
            printf("WATCHDOG TIMEOUT: stage=wait_sleeping w=%d it=%d cpid=%ld "
                   "last_state='%c' stat=[%s]\n",
                   w, it, (long)cpid, last_state, raw);
            fflush(stdout);
            return -1;
        }
        sched_yield();
    }
}

static int watchdog_pipe_eof(int fd, int w, int it, pid_t cpid)
{
    struct timespec start;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
        return -1;

    for (;;) {
        long long rem = WATCHDOG_MS - elapsed_ms_since(&start);
        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int pr = (rem > 0) ? poll(&pfd, 1, (int)rem) : 0;
        if (pr < 0) {
            if (errno == EINTR)
                continue;
            printf("FAIL | w=%d it=%d cpid=%ld | poll(pipe_eof) errno=%d (%s)\n",
                   w, it, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            return -1;
        }
        if (pr == 0) {
            char st = '?', raw[256] = "";
            (void)read_proc_stat(cpid, &st, raw, sizeof(raw));
            printf("WATCHDOG TIMEOUT: stage=pipe_eof w=%d it=%d cpid=%ld "
                   "proc_state='%c' stat=[%s]\n",
                   w, it, (long)cpid, st, raw);
            fflush(stdout);
            return -1;
        }

        char buf[16];
        ssize_t nr = read(fd, buf, sizeof(buf));
        if (nr == 0)
            return 0;
        if (nr < 0 && errno == EINTR)
            continue;
        printf("FAIL | w=%d it=%d cpid=%ld | pipe_eof read=%zd revents=0x%x errno=%d (%s)\n",
               w, it, (long)cpid, nr, (unsigned)pfd.revents, errno, strerror(errno));
        fflush(stdout);
        return -1;
    }
}

static int watchdog_waitpid(pid_t cpid, int w, int it, int *reaped_out)
{
    if (reaped_out)
        *reaped_out = 0;

    struct timespec start;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
        return -1;

    for (int spin = 0;;) {
        int st = 0;
        pid_t wr = waitpid(cpid, &st, WNOHANG);
        if (wr == cpid) {
            if (reaped_out)
                *reaped_out = 1;
            if (!(WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL)) {
                printf("FAIL | w=%d it=%d cpid=%ld | unexpected status=0x%x\n",
                       w, it, (long)cpid, st);
                fflush(stdout);
                return -1;
            }
            return 0;
        }
        if (wr < 0) {
            if (errno == EINTR)
                continue;
            if (errno == ECHILD && reaped_out)
                *reaped_out = 1;
            printf("FAIL | w=%d it=%d cpid=%ld | waitpid errno=%d (%s)\n",
                   w, it, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            return -1;
        }
        if (elapsed_ms_since(&start) >= WATCHDOG_MS) {
            char pst = '?', raw[256] = "";
            (void)read_proc_stat(cpid, &pst, raw, sizeof(raw));
            printf("WATCHDOG TIMEOUT: stage=waitpid w=%d it=%d cpid=%ld "
                   "proc_state='%c' stat=[%s]\n",
                   w, it, (long)cpid, pst, raw);
            fflush(stdout);
            return -1;
        }
        if (spin < 64) {
            spin++;
            sched_yield();
        } else {
            (void)poll(NULL, 0, 1);
        }
    }
}

static void bounded_reap(pid_t pid, long long timeout_ms)
{
    struct timespec start;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
        return;
    for (;;) {
        int st = 0;
        pid_t wr = waitpid(pid, &st, WNOHANG);
        if (wr == pid || (wr < 0 && errno == ECHILD))
            return;
        if (elapsed_ms_since(&start) >= timeout_ms)
            return;
        sched_yield();
    }
}

static int read_ready_byte(int fd, char *out)
{
    struct timespec start;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
        return -1;
    for (;;) {
        long long rem = WATCHDOG_MS - elapsed_ms_since(&start);
        if (rem <= 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, (int)rem);
        if (pr < 0 && errno == EINTR)
            continue;
        if (pr <= 0) {
            if (pr == 0)
                errno = ETIMEDOUT;
            return -1;
        }
        ssize_t nr = read(fd, out, 1);
        if (nr < 0 && errno == EINTR)
            continue;
        if (nr == 1)
            return 0;
        if (nr == 0)
            errno = EPIPE;
        return -1;
    }
}

static int run_worker(int w)
{
    for (int it = 0; it < ROUNDS_PER_WORKER; it++) {
        int c2p[2];
        if (pipe(c2p) != 0) {
            printf("FAIL | w=%d it=%d | pipe errno=%d (%s)\n", w, it, errno, strerror(errno));
            fflush(stdout);
            return 1;
        }
        pid_t cpid = fork();
        if (cpid < 0) {
            printf("FAIL | w=%d it=%d | fork errno=%d (%s)\n", w, it, errno, strerror(errno));
            fflush(stdout);
            close(c2p[0]);
            close(c2p[1]);
            return 1;
        }
        if (cpid == 0) {
            close(c2p[0]);
            int p_ctrl[2];
            if (pipe(p_ctrl) != 0)
                _exit(2);
            int epfd = epoll_create1(EPOLL_CLOEXEC);
            if (epfd < 0)
                _exit(3);
            struct epoll_event ev = { .events = EPOLLIN, .data = { .fd = p_ctrl[0] } };
            if (epoll_ctl(epfd, EPOLL_CTL_ADD, p_ctrl[0], &ev) != 0)
                _exit(4);

            struct epoll_event ready[1];
            char r = 'R';
            ssize_t nw;
            do {
                nw = write(c2p[1], &r, 1);
            } while (nw < 0 && errno == EINTR);
            if (nw != 1)
                _exit(5);

            for (;;) {
                int n = epoll_wait(epfd, ready, 1, -1);
                if (n < 0 && errno == EINTR)
                    continue;
                break;
            }
            _exit(0);
        }

        close(c2p[1]);
        char ch = 0;
        if (read_ready_byte(c2p[0], &ch) != 0 || ch != 'R') {
            printf("FAIL | w=%d it=%d cpid=%ld | read('R') ch=%d errno=%d (%s)\n",
                   w, it, (long)cpid, (int)ch, errno, strerror(errno));
            fflush(stdout);
            (void)kill(cpid, SIGKILL);
            bounded_reap(cpid, CLEANUP_REAP_MS);
            close(c2p[0]);
            return 1;
        }

        int reaped = 0;
        if (wait_child_sleeping(cpid, w, it, &reaped) != 0) {
            if (!reaped) {
                (void)kill(cpid, SIGKILL);
                bounded_reap(cpid, CLEANUP_REAP_MS);
            }
            close(c2p[0]);
            return 1;
        }

        if (kill(cpid, SIGKILL) != 0) {
            printf("FAIL | w=%d it=%d cpid=%ld | kill(SIGKILL) errno=%d (%s)\n",
                   w, it, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            bounded_reap(cpid, CLEANUP_REAP_MS);
            close(c2p[0]);
            return 1;
        }

        if (watchdog_pipe_eof(c2p[0], w, it, cpid) != 0) {
            close(c2p[0]);
            bounded_reap(cpid, CLEANUP_REAP_MS);
            return 1;
        }
        close(c2p[0]);

        reaped = 0;
        if (watchdog_waitpid(cpid, w, it, &reaped) != 0) {
            if (!reaped)
                bounded_reap(cpid, CLEANUP_REAP_MS);
            return 1;
        }
    }
    return 0;
}

int main(void)
{
    TEST_START("bugfix-sigkill-epoll-race");

    pid_t workers[NUM_WORKERS];
    for (int w = 0; w < NUM_WORKERS; w++) {
        fflush(stdout);
        pid_t pid = fork();
        if (pid == 0)
            _exit(run_worker(w));
        CHECK(pid >= 0, "fork worker");
        if (pid < 0) {
            for (int j = 0; j < w; j++) {
                (void)kill(workers[j], SIGKILL);
                (void)waitpid(workers[j], NULL, 0);
            }
            TEST_DONE();
        }
        workers[w] = pid;
    }

    for (int w = 0; w < NUM_WORKERS; w++) {
        int st = 0;
        pid_t wr;
        do {
            wr = waitpid(workers[w], &st, 0);
        } while (wr < 0 && errno == EINTR);
        CHECK(wr == workers[w], "waitpid worker");
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0, "worker completed all rounds");
    }

    TEST_DONE();
}
