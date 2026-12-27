#define _GNU_SOURCE
#include "starry_test_rounds.h"
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/*
 * Regression test for WaitQueue::wait_if losing sticky SIGKILL when a peer
 * F_UNLCK wake coalesces with SIGKILL during Parking and a second retained
 * conflicting lock forces re-entry into WaitQueue::wait_if.
 *
 * Each worker uses its own inode (avoiding cross-worker wakeups on per-inode
 * lock wait queues):
 *   - Holder B (worker): retains [1, 2) continuously across every round.
 *   - Holder A (persistent helper): locks [0, 1) before waiters block, then
 *     runs a closed-loop F_UNLCK/F_WRLCK burst on [0, 1) to churn waiters
 *     through wq.inner.lock() / Parking until SIGKILL has been sent.
 *   - Waiters C[0..WAITERS_PER_ROUND-1]: block in F_SETLKW([0, 2)), confirmed
 *     via /proc/<pid>/stat state == 'S' without any fixed sleep.
 */

#define NUM_WORKERS 2
#define WAITERS_PER_ROUND 4
#define ROUNDS_PER_WORKER STARRY_TEST_ROUNDS(8, 128)
#define MAX_BURST_ITERS 65536U
#define REGION_SIZE 4096
#define LOCK_A_OFFSET ((off_t)0)
#define LOCK_A_LEN ((off_t)1)
#define LOCK_B_OFFSET ((off_t)1)
#define LOCK_B_LEN ((off_t)1)
#define WAITER_OFFSET ((off_t)0)
#define WAITER_LEN ((off_t)2)
#define WATCHDOG_MS 5000LL
#define CLEANUP_REAP_MS 500LL
#define LOCK_PATH_FMT "/var/tmp/sigkill_fcntl_repro_%d.dat"

enum helper_cmd_kind {
    CMD_VERIFY_AND_LOCK_A = 1,
    CMD_BURST_TOGGLE_A = 2,
    CMD_VERIFY_HOLDER_B_ONLY = 3,
    CMD_VERIFY_ALL_UNLOCKED = 4,
    CMD_QUIT = 5,
};

struct helper_req {
    uint32_t kind;
    uint32_t round;
    pid_t target_pid;
};

struct helper_rep {
    int32_t status;
    int32_t errnum;
    int32_t lock_type;
    pid_t lock_pid;
};

struct helper_sync {
    _Atomic uint32_t burst_iters;
    _Atomic uint32_t kill_done;
    _Atomic uint32_t burst_done;
    _Atomic uint32_t abort_flag;
};

static long long elapsed_ms_since(const struct timespec *start)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return WATCHDOG_MS;
    return (long long)(now.tv_sec - start->tv_sec) * 1000LL +
           (long long)(now.tv_nsec - start->tv_nsec) / 1000000LL;
}

static int write_full(int fd, const void *buf, size_t len)
{
    const unsigned char *p = (const unsigned char *)buf;
    for (size_t done = 0; done < len;) {
        ssize_t nw = write(fd, p + done, len - done);
        if (nw < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (nw == 0) {
            errno = EIO;
            return -1;
        }
        done += (size_t)nw;
    }
    return 0;
}

/* Returns 1 on full read, 0 on clean EOF at offset 0, -1 on error/partial EOF. */
static int read_full_blocking(int fd, void *buf, size_t len)
{
    unsigned char *p = (unsigned char *)buf;
    for (size_t done = 0; done < len;) {
        ssize_t nr = read(fd, p + done, len - done);
        if (nr < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (nr == 0) {
            if (done == 0)
                return 0;
            errno = EPIPE;
            return -1;
        }
        done += (size_t)nr;
    }
    return 1;
}

static int read_full_watchdog(int fd, void *buf, size_t len, long long timeout_ms)
{
    struct timespec start;
    if (clock_gettime(CLOCK_MONOTONIC, &start) != 0)
        return -1;

    unsigned char *p = (unsigned char *)buf;
    for (size_t done = 0; done < len;) {
        long long rem = timeout_ms - elapsed_ms_since(&start);
        if (rem <= 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        struct pollfd pfd = { .fd = fd, .events = POLLIN, .revents = 0 };
        int pr = poll(&pfd, 1, (int)rem);
        if (pr < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (pr == 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        ssize_t nr = read(fd, p + done, len - done);
        if (nr < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        if (nr == 0) {
            errno = EPIPE;
            return -1;
        }
        done += (size_t)nr;
    }
    return 0;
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

/*
 * Wait deterministically for /proc/<pid>/stat state == 'S' (zero fixed sleep).
 * Sets *reaped_out = 1 if waitpid(WNOHANG) already reaped cpid.
 */
static int wait_child_sleeping(pid_t cpid, int w, int it, int slot, int *reaped_out)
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
                printf("FAIL | stage=wait_sleeping w=%d it=%d slot=%d cpid=%ld | "
                       "early exit state='%c' stat=[%s]\n",
                       w, it, slot, (long)cpid, st, raw);
                fflush(stdout);
                return -1;
            }
        } else if (rc == -EAGAIN) {
            int wst = 0;
            pid_t wr = waitpid(cpid, &wst, WNOHANG);
            if (wr == cpid || (wr < 0 && errno == ECHILD)) {
                if (reaped_out)
                    *reaped_out = 1;
                printf("FAIL | stage=wait_sleeping w=%d it=%d slot=%d cpid=%ld | "
                       "early exit wr=%ld status=0x%x\n",
                       w, it, slot, (long)cpid, (long)wr, wst);
                fflush(stdout);
                return -1;
            }
        } else {
            printf("FAIL | stage=wait_sleeping w=%d it=%d slot=%d cpid=%ld | "
                   "read_proc_stat rc=%d\n", w, it, slot, (long)cpid, rc);
            fflush(stdout);
            return -1;
        }

        if (elapsed_ms_since(&start) >= WATCHDOG_MS) {
            printf("WATCHDOG TIMEOUT: stage=wait_sleeping w=%d it=%d slot=%d cpid=%ld "
                   "last_state='%c' stat=[%s]\n",
                   w, it, slot, (long)cpid, last_state, raw);
            fflush(stdout);
            return -1;
        }
        sched_yield();
    }
}

static int watchdog_pipe_eof(int fd, int w, int it, int slot, pid_t cpid)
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
            printf("FAIL | w=%d it=%d slot=%d cpid=%ld | poll(pipe_eof) errno=%d (%s)\n",
                   w, it, slot, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            return -1;
        }
        if (pr == 0) {
            char st = '?', raw[256] = "";
            (void)read_proc_stat(cpid, &st, raw, sizeof(raw));
            printf("WATCHDOG TIMEOUT: stage=pipe_eof w=%d it=%d slot=%d cpid=%ld "
                   "proc_state='%c' stat=[%s]\n",
                   w, it, slot, (long)cpid, st, raw);
            fflush(stdout);
            return -1;
        }

        char buf[16];
        ssize_t nr = read(fd, buf, sizeof(buf));
        if (nr == 0)
            return 0;
        if (nr < 0 && errno == EINTR)
            continue;
        printf("FAIL | w=%d it=%d slot=%d cpid=%ld | pipe_eof read=%zd revents=0x%x "
               "errno=%d (%s)\n",
               w, it, slot, (long)cpid, nr, (unsigned)pfd.revents, errno, strerror(errno));
        fflush(stdout);
        return -1;
    }
}

static int watchdog_waitpid(pid_t cpid, int w, int it, int slot, int *reaped_out)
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
                printf("FAIL | w=%d it=%d slot=%d cpid=%ld | unexpected status=0x%x\n",
                       w, it, slot, (long)cpid, st);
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
            printf("FAIL | w=%d it=%d slot=%d cpid=%ld | waitpid errno=%d (%s)\n",
                   w, it, slot, (long)cpid, errno, strerror(errno));
            fflush(stdout);
            return -1;
        }
        if (elapsed_ms_since(&start) >= WATCHDOG_MS) {
            char pst = '?', raw[256] = "";
            (void)read_proc_stat(cpid, &pst, raw, sizeof(raw));
            printf("WATCHDOG TIMEOUT: stage=waitpid w=%d it=%d slot=%d cpid=%ld "
                   "proc_state='%c' stat=[%s]\n",
                   w, it, slot, (long)cpid, pst, raw);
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

static int set_lock(int fd, int cmd, short type, off_t offset, off_t len)
{
    struct flock fl = {
        .l_type = type, .l_whence = SEEK_SET, .l_start = offset, .l_len = len
    };
    return fcntl(fd, cmd, &fl);
}

static int get_lock(int fd, short type, off_t offset, off_t len, struct flock *out)
{
    memset(out, 0, sizeof(*out));
    out->l_type = type;
    out->l_whence = SEEK_SET;
    out->l_start = offset;
    out->l_len = len;
    return fcntl(fd, F_GETLK, out);
}

static int verify_holder_b_only(int afd, pid_t holder_b_pid, struct helper_rep *rep)
{
    struct flock chk;
    if (get_lock(afd, F_WRLCK, LOCK_A_OFFSET, LOCK_A_LEN, &chk) != 0) {
        rep->status = -2;
        rep->errnum = errno;
        return -1;
    }
    if (chk.l_type != F_UNLCK) {
        rep->status = -3;
        rep->lock_type = chk.l_type;
        rep->lock_pid = chk.l_pid;
        return -1;
    }
    if (get_lock(afd, F_WRLCK, LOCK_B_OFFSET, LOCK_B_LEN, &chk) != 0) {
        rep->status = -4;
        rep->errnum = errno;
        return -1;
    }
    if (chk.l_type != F_WRLCK || chk.l_pid != holder_b_pid) {
        rep->status = -5;
        rep->lock_type = chk.l_type;
        rep->lock_pid = chk.l_pid;
        return -1;
    }
    return 0;
}

static int run_helper_a(const char *lock_path, int req_fd, int rep_fd,
                        struct helper_sync *sync)
{
    int afd = open(lock_path, O_RDWR);
    int open_err = (afd < 0) ? errno : 0;

    for (;;) {
        struct helper_req req;
        if (read_full_blocking(req_fd, &req, sizeof(req)) <= 0 || req.kind == CMD_QUIT)
            break;

        struct helper_rep rep;
        memset(&rep, 0, sizeof(rep));
        if (afd < 0) {
            rep.status = -1;
            rep.errnum = open_err;
            (void)write_full(rep_fd, &rep, sizeof(rep));
            break;
        }

        if (req.kind == CMD_VERIFY_AND_LOCK_A) {
            if (verify_holder_b_only(afd, req.target_pid, &rep) == 0 &&
                set_lock(afd, F_SETLK, F_WRLCK, LOCK_A_OFFSET, LOCK_A_LEN) != 0) {
                rep.status = -6;
                rep.errnum = errno;
            }
        } else if (req.kind == CMD_BURST_TOGGLE_A) {
            /* Entry holds [0, 1). Each iteration ends unlocked so observing
             * kill_done == req.round stops with no trailing F_UNLCK rescue. */
            int held = 1;
            uint32_t iters = 0;
            while (atomic_load_explicit(&sync->kill_done, memory_order_acquire) != req.round &&
                   atomic_load_explicit(&sync->abort_flag, memory_order_acquire) == 0 &&
                   iters < MAX_BURST_ITERS) {
                if (!held) {
                    if (set_lock(afd, F_SETLK, F_WRLCK, LOCK_A_OFFSET, LOCK_A_LEN) != 0) {
                        rep.status = -10;
                        rep.errnum = errno;
                        break;
                    }
                    held = 1;
                }
                if (set_lock(afd, F_SETLK, F_UNLCK, LOCK_A_OFFSET, LOCK_A_LEN) != 0) {
                    rep.status = -11;
                    rep.errnum = errno;
                    break;
                }
                held = 0;
                iters++;
                atomic_store_explicit(&sync->burst_iters, iters, memory_order_release);
                if ((iters & 15U) == 0)
                    sched_yield();
            }
            if (held && set_lock(afd, F_SETLK, F_UNLCK, LOCK_A_OFFSET, LOCK_A_LEN) != 0 &&
                rep.status == 0) {
                rep.status = -12;
                rep.errnum = errno;
            }
            atomic_store_explicit(&sync->burst_done, req.round, memory_order_release);
        } else if (req.kind == CMD_VERIFY_HOLDER_B_ONLY) {
            (void)verify_holder_b_only(afd, req.target_pid, &rep);
        } else if (req.kind == CMD_VERIFY_ALL_UNLOCKED) {
            struct flock chk;
            if (get_lock(afd, F_WRLCK, WAITER_OFFSET, WAITER_LEN, &chk) != 0) {
                rep.status = -15;
                rep.errnum = errno;
            } else if (chk.l_type != F_UNLCK) {
                rep.status = -16;
                rep.lock_type = chk.l_type;
                rep.lock_pid = chk.l_pid;
            }
        } else {
            rep.status = -99;
        }

        if (write_full(rep_fd, &rep, sizeof(rep)) != 0)
            break;
    }

    if (afd >= 0) {
        (void)set_lock(afd, F_SETLK, F_UNLCK, LOCK_A_OFFSET, LOCK_A_LEN);
        close(afd);
    }
    close(req_fd);
    close(rep_fd);
    return 0;
}

static int helper_rpc(int p2a_w, int a2p_r, const struct helper_req *req,
                      struct helper_rep *rep, int w, int it, const char *label)
{
    memset(rep, 0, sizeof(*rep));
    if (write_full(p2a_w, req, sizeof(*req)) != 0 ||
        read_full_watchdog(a2p_r, rep, sizeof(*rep), WATCHDOG_MS) != 0) {
        printf("FAIL | w=%d it=%d | helper io(%s) errno=%d (%s)\n",
               w, it, label, errno, strerror(errno));
        fflush(stdout);
        return -1;
    }
    if (rep->status != 0) {
        printf("FAIL | w=%d it=%d | helper %s status=%d errno=%d (%s) lock_type=%d lock_pid=%ld\n",
               w, it, label, rep->status, rep->errnum, strerror(rep->errnum),
               rep->lock_type, (long)rep->lock_pid);
        fflush(stdout);
        return -1;
    }
    return 0;
}

static int run_worker(int w)
{
    char lock_path[128];
    snprintf(lock_path, sizeof(lock_path), LOCK_PATH_FMT, w);

    /* Create and size the per-worker file before forking Helper A so Helper A
     * never inherits Holder B's fd and Holder B never closes another fd to the
     * same inode (avoiding POSIX close-release of Holder B's lock). */
    int init_fd = open(lock_path, O_CREAT | O_RDWR | O_TRUNC, 0644);
    if (init_fd < 0 || ftruncate(init_fd, REGION_SIZE) != 0) {
        printf("FAIL | w=%d | init(%s) errno=%d (%s)\n", w, lock_path, errno, strerror(errno));
        fflush(stdout);
        if (init_fd >= 0)
            close(init_fd);
        (void)unlink(lock_path);
        return 1;
    }
    close(init_fd);

    struct helper_sync *sync = mmap(NULL, sizeof(*sync), PROT_READ | PROT_WRITE,
                                    MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (sync == MAP_FAILED) {
        printf("FAIL | w=%d | mmap errno=%d (%s)\n", w, errno, strerror(errno));
        fflush(stdout);
        (void)unlink(lock_path);
        return 1;
    }
    atomic_init(&sync->burst_iters, 0);
    atomic_init(&sync->kill_done, 0);
    atomic_init(&sync->burst_done, 0);
    atomic_init(&sync->abort_flag, 0);

    int p2a[2] = {-1, -1}, a2p[2] = {-1, -1};
    pid_t helper_pid = -1;
    if (pipe(p2a) != 0 || pipe(a2p) != 0 || (helper_pid = fork()) < 0) {
        printf("FAIL | w=%d | setup helper_a errno=%d (%s)\n", w, errno, strerror(errno));
        fflush(stdout);
        for (int k = 0; k < 2; k++) {
            if (p2a[k] >= 0) close(p2a[k]);
            if (a2p[k] >= 0) close(a2p[k]);
        }
        munmap(sync, sizeof(*sync));
        (void)unlink(lock_path);
        return 1;
    }
    if (helper_pid == 0) {
        close(p2a[1]);
        close(a2p[0]);
        _exit(run_helper_a(lock_path, p2a[0], a2p[1], sync));
    }
    close(p2a[0]);
    close(a2p[1]);

    int rc = 1, bfd = -1;
    int c2p_r[WAITERS_PER_ROUND];
    pid_t cpids[WAITERS_PER_ROUND];
    for (int i = 0; i < WAITERS_PER_ROUND; i++) {
        c2p_r[i] = -1;
        cpids[i] = -1;
    }
    pid_t self_pid = getpid();

    bfd = open(lock_path, O_RDWR);
    if (bfd < 0 || set_lock(bfd, F_SETLK, F_WRLCK, LOCK_B_OFFSET, LOCK_B_LEN) != 0) {
        printf("FAIL | w=%d | Holder B lock([1,2)) errno=%d (%s)\n", w, errno, strerror(errno));
        fflush(stdout);
        goto cleanup;
    }

    for (int it = 0; it < ROUNDS_PER_WORKER; it++) {
        uint32_t round_id = (uint32_t)(it + 1);
        struct helper_req req = {
            .kind = CMD_VERIFY_AND_LOCK_A, .round = round_id, .target_pid = self_pid
        };
        struct helper_rep rep;
        if (helper_rpc(p2a[1], a2p[0], &req, &rep, w, it, "lock_a") != 0)
            goto cleanup;

        for (int i = 0; i < WAITERS_PER_ROUND; i++) {
            int c2p[2];
            if (pipe(c2p) != 0) {
                printf("FAIL | w=%d it=%d slot=%d | pipe errno=%d (%s)\n",
                       w, it, i, errno, strerror(errno));
                fflush(stdout);
                goto cleanup;
            }
            pid_t cpid = fork();
            if (cpid < 0) {
                printf("FAIL | w=%d it=%d slot=%d | fork errno=%d (%s)\n",
                       w, it, i, errno, strerror(errno));
                fflush(stdout);
                close(c2p[0]);
                close(c2p[1]);
                goto cleanup;
            }
            if (cpid == 0) {
                close(c2p[0]);
                close(bfd);
                close(p2a[1]);
                close(a2p[0]);
                for (int j = 0; j < i; j++) {
                    if (c2p_r[j] >= 0)
                        close(c2p_r[j]);
                }
                int cfd = open(lock_path, O_RDWR);
                if (cfd < 0)
                    _exit(2);
                struct flock fl = {
                    .l_type = F_WRLCK, .l_whence = SEEK_SET,
                    .l_start = WAITER_OFFSET, .l_len = WAITER_LEN
                };
                char ready = 'R';
                ssize_t nw;
                do {
                    nw = write(c2p[1], &ready, 1);
                } while (nw < 0 && errno == EINTR);
                if (nw != 1)
                    _exit(3);
                for (;;) {
                    if (fcntl(cfd, F_SETLKW, &fl) == 0)
                        _exit(4); /* Impossible while Holder B holds [1, 2). */
                    if (errno == EINTR)
                        continue;
                    _exit(5);
                }
            }
            close(c2p[1]);
            c2p_r[i] = c2p[0];
            cpids[i] = cpid;
        }

        for (int i = 0; i < WAITERS_PER_ROUND; i++) {
            char ch = 0;
            if (read_full_watchdog(c2p_r[i], &ch, 1, WATCHDOG_MS) != 0 || ch != 'R') {
                printf("FAIL | w=%d it=%d slot=%d cpid=%ld | read('R') ch=%d errno=%d (%s)\n",
                       w, it, i, (long)cpids[i], (int)ch, errno, strerror(errno));
                fflush(stdout);
                goto cleanup;
            }
            int reaped = 0;
            if (wait_child_sleeping(cpids[i], w, it, i, &reaped) != 0) {
                if (reaped)
                    cpids[i] = -1;
                goto cleanup;
            }
        }

        atomic_store_explicit(&sync->burst_iters, 0, memory_order_release);
        req.kind = CMD_BURST_TOGGLE_A;
        req.round = round_id;
        req.target_pid = 0;
        if (write_full(p2a[1], &req, sizeof(req)) != 0) {
            printf("FAIL | w=%d it=%d | write(burst) errno=%d (%s)\n",
                   w, it, errno, strerror(errno));
            fflush(stdout);
            goto cleanup;
        }

        uint32_t target_iters = (uint32_t)(1 + (it % 4));
        struct timespec bstart;
        if (clock_gettime(CLOCK_MONOTONIC, &bstart) != 0)
            goto cleanup;
        for (unsigned bspin = 0;
             atomic_load_explicit(&sync->burst_iters, memory_order_acquire) < target_iters &&
             atomic_load_explicit(&sync->burst_done, memory_order_acquire) != round_id;) {
            if (elapsed_ms_since(&bstart) >= WATCHDOG_MS) {
                printf("WATCHDOG TIMEOUT: stage=burst_start w=%d it=%d\n", w, it);
                fflush(stdout);
                goto cleanup;
            }
            if (++bspin >= 16) {
                bspin = 0;
                sched_yield();
            }
        }

        for (int i = 0; i < WAITERS_PER_ROUND; i++) {
            if (kill(cpids[i], SIGKILL) != 0) {
                printf("FAIL | w=%d it=%d slot=%d cpid=%ld | kill(SIGKILL) errno=%d (%s)\n",
                       w, it, i, (long)cpids[i], errno, strerror(errno));
                fflush(stdout);
                atomic_store_explicit(&sync->kill_done, round_id, memory_order_release);
                goto cleanup;
            }
        }
        atomic_store_explicit(&sync->kill_done, round_id, memory_order_release);

        memset(&rep, 0, sizeof(rep));
        if (read_full_watchdog(a2p[0], &rep, sizeof(rep), WATCHDOG_MS) != 0 || rep.status != 0) {
            int err = (rep.status != 0 && rep.errnum != 0) ? rep.errnum : errno;
            printf("FAIL | w=%d it=%d | helper burst status=%d errno=%d (%s)\n",
                   w, it, rep.status, err, strerror(err));
            fflush(stdout);
            goto cleanup;
        }

        for (int i = 0; i < WAITERS_PER_ROUND; i++) {
            if (watchdog_pipe_eof(c2p_r[i], w, it, i, cpids[i]) != 0)
                goto cleanup;
            close(c2p_r[i]);
            c2p_r[i] = -1;

            int reaped = 0;
            if (watchdog_waitpid(cpids[i], w, it, i, &reaped) != 0) {
                if (reaped)
                    cpids[i] = -1;
                goto cleanup;
            }
            cpids[i] = -1;
        }
    }

    {
        struct helper_req req = { .kind = CMD_VERIFY_HOLDER_B_ONLY, .target_pid = self_pid };
        struct helper_rep rep;
        if (helper_rpc(p2a[1], a2p[0], &req, &rep, w, ROUNDS_PER_WORKER, "final_holder_b") != 0)
            goto cleanup;
        if (set_lock(bfd, F_SETLK, F_UNLCK, LOCK_B_OFFSET, LOCK_B_LEN) != 0) {
            printf("FAIL | w=%d | final Holder B F_UNLCK errno=%d (%s)\n",
                   w, errno, strerror(errno));
            fflush(stdout);
            goto cleanup;
        }
        req.kind = CMD_VERIFY_ALL_UNLOCKED;
        req.target_pid = 0;
        if (helper_rpc(p2a[1], a2p[0], &req, &rep, w, ROUNDS_PER_WORKER, "final_unlocked") != 0)
            goto cleanup;
        req.kind = CMD_QUIT;
        (void)write_full(p2a[1], &req, sizeof(req));
    }

    {
        int hst = 0;
        pid_t wr;
        do {
            wr = waitpid(helper_pid, &hst, 0);
        } while (wr < 0 && errno == EINTR);
        helper_pid = -1;
        if (wr < 0 || !WIFEXITED(hst) || WEXITSTATUS(hst) != 0) {
            printf("FAIL | w=%d | helper_a exit status=0x%x errno=%d (%s)\n",
                   w, hst, errno, strerror(errno));
            fflush(stdout);
            goto cleanup;
        }
    }

    rc = 0;

cleanup:
    atomic_store_explicit(&sync->abort_flag, 1, memory_order_release);
    if (bfd >= 0) {
        (void)set_lock(bfd, F_SETLK, F_UNLCK, LOCK_B_OFFSET, LOCK_B_LEN);
        close(bfd);
    }
    for (int i = 0; i < WAITERS_PER_ROUND; i++) {
        if (c2p_r[i] >= 0)
            close(c2p_r[i]);
        if (cpids[i] > 0) {
            (void)kill(cpids[i], SIGKILL);
            bounded_reap(cpids[i], CLEANUP_REAP_MS);
        }
    }
    close(p2a[1]);
    close(a2p[0]);
    if (helper_pid > 0) {
        (void)kill(helper_pid, SIGKILL);
        while (waitpid(helper_pid, NULL, 0) < 0 && errno == EINTR) {}
    }
    munmap(sync, sizeof(*sync));
    (void)unlink(lock_path);
    return rc;
}

int main(void)
{
    TEST_START("bugfix-sigkill-fcntl-race");

    (void)mkdir("/var", 0755);
    (void)mkdir("/var/tmp", 01777);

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
            for (int j = 0; j < NUM_WORKERS; j++) {
                char path[128];
                snprintf(path, sizeof(path), LOCK_PATH_FMT, j);
                (void)unlink(path);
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

    for (int w = 0; w < NUM_WORKERS; w++) {
        char path[128];
        snprintf(path, sizeof(path), LOCK_PATH_FMT, w);
        (void)unlink(path);
    }

    TEST_DONE();
}
