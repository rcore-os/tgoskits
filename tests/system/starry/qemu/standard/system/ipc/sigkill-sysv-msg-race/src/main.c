#define _GNU_SOURCE
#include "starry_test_rounds.h"
#include "test_framework.h"

#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/mman.h>
#include <sys/msg.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/*
 * Regression test for SIGKILL racing with System V msgsnd/msgrcv peer wakeups.
 *
 * Both sys_msgsnd and sys_msgrcv block on the shared WaitQueue::wait_if. When
 * a peer operation calls WaitQueue::wake, the current wait_if attempt returns
 * Ok(true) and the outer syscall loop re-evaluates queue capacity or msgtyp;
 * if the condition is still unsatisfied, the task immediately re-enters the
 * initial Prepared path of the next WaitQueue::wait_if call.
 *
 * Crucially, the peer churner halts as soon as kill_done reaches the current
 * round so no trailing peer wake can accidentally rescue a waiter that re-parked
 * with a pending SIGKILL.
 */

#define NUM_WORKERS 2
#define WAITERS_PER_ROUND 4
#define ROUNDS_PER_MODE STARRY_TEST_ROUNDS(8, 32)
#define MAX_BURST_TICKS 64U
#define WATCHDOG_MS 5000LL
#define CLEANUP_REAP_MS 500LL

struct churn_ctrl {
    atomic_int stop;
    atomic_uint start_round;
    atomic_uint kill_done;
    atomic_uint burst_done;
    atomic_uint burst_ticks;
};

struct test_msg {
    long mtype;
    char mtext[2048];
};

static long long elapsed_ms_since(const struct timespec *start)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return WATCHDOG_MS;
    return (long long)(now.tv_sec - start->tv_sec) * 1000LL +
           (long long)(now.tv_nsec - start->tv_nsec) / 1000000LL;
}

static int read_proc_state(pid_t pid, char *state_out)
{
    char path[64], buf[512];
    *state_out = '?';
    int nlen = snprintf(path, sizeof(path), "/proc/%ld/stat", (long)pid);
    if (nlen <= 0 || (size_t)nlen >= sizeof(path))
        return -EINVAL;

    int fd;
    do {
        fd = open(path, O_RDONLY | O_CLOEXEC);
    } while (fd < 0 && errno == EINTR);
    if (fd < 0)
        return -errno;

    ssize_t nr;
    do {
        nr = read(fd, buf, sizeof(buf) - 1);
    } while (nr < 0 && errno == EINTR);
    int saved = errno;
    close(fd);
    if (nr <= 0)
        return nr < 0 ? -saved : -EIO;
    buf[nr] = '\0';

    char *rparen = strrchr(buf, ')');
    if (!rparen || rparen[1] != ' ' || rparen[2] == '\0')
        return -EBADMSG;
    *state_out = rparen[2];
    return 0;
}

static int wait_for_sleeping_state(pid_t pid, long long budget_ms, char *last_state)
{
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    for (;;) {
        int rc = read_proc_state(pid, last_state);
        if (rc == 0 && *last_state == 'S')
            return 0;
        if (elapsed_ms_since(&start) >= budget_ms)
            return -ETIMEDOUT;
        sched_yield();
    }
}

static int bounded_reap_sigkill(pid_t pid, long long budget_ms, int *status_out)
{
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    for (;;) {
        int st = 0;
        pid_t wr = waitpid(pid, &st, WNOHANG);
        if (wr == pid) {
            if (status_out)
                *status_out = st;
            return 0;
        }
        if (wr < 0 && errno != EINTR)
            return -errno;
        if (elapsed_ms_since(&start) >= budget_ms)
            return -ETIMEDOUT;
        sched_yield();
    }
}

static void run_msgrcv_churner(int msqid, struct churn_ctrl *ctrl)
{
    struct test_msg tx;
    struct test_msg rx;
    tx.mtype = 1;
    memset(tx.mtext, 'm', 16);

    uint32_t last_round = 0;
    while (!atomic_load_explicit(&ctrl->stop, memory_order_acquire)) {
        uint32_t round = atomic_load_explicit(&ctrl->start_round, memory_order_acquire);
        if (round == last_round) {
            sched_yield();
            continue;
        }
        last_round = round;

        uint32_t ticks = 0;
        while (atomic_load_explicit(&ctrl->kill_done, memory_order_acquire) != round &&
               !atomic_load_explicit(&ctrl->stop, memory_order_acquire) &&
               ticks < MAX_BURST_TICKS) {
            /* Send then immediately drain type=1 so observing kill_done == round
             * leaves the queue empty with no trailing recv_wait_queue wake. */
            if (msgsnd(msqid, &tx, 16, IPC_NOWAIT) == 0) {
                while (msgrcv(msqid, &rx, sizeof(rx.mtext), 1, IPC_NOWAIT) < 0) {
                    if (errno != EINTR || atomic_load_explicit(&ctrl->stop, memory_order_acquire))
                        break;
                }
                ticks++;
                atomic_store_explicit(&ctrl->burst_ticks, ticks, memory_order_release);
                if ((ticks & 15U) == 0)
                    sched_yield();
            } else {
                (void)msgrcv(msqid, &rx, sizeof(rx.mtext), 1, IPC_NOWAIT);
                sched_yield();
            }
        }
        atomic_store_explicit(&ctrl->burst_done, round, memory_order_release);
    }
}

static void run_msgsnd_churner(int msqid, struct churn_ctrl *ctrl, size_t small_sz)
{
    struct test_msg small_msg;
    struct test_msg rx;
    small_msg.mtype = 2;
    memset(small_msg.mtext, 's', small_sz);

    uint32_t last_round = 0;
    while (!atomic_load_explicit(&ctrl->stop, memory_order_acquire)) {
        uint32_t round = atomic_load_explicit(&ctrl->start_round, memory_order_acquire);
        if (round == last_round) {
            sched_yield();
            continue;
        }
        last_round = round;

        uint32_t ticks = 0;
        while (atomic_load_explicit(&ctrl->kill_done, memory_order_acquire) != round &&
               !atomic_load_explicit(&ctrl->stop, memory_order_acquire) &&
               ticks < MAX_BURST_TICKS) {
            /* Pop small slot (waking send_wait_queue while free space < blocked_send_sz),
             * then immediately refill so stopping on kill_done == round emits no
             * trailing msgrcv wake rescue. */
            if (msgrcv(msqid, &rx, sizeof(rx.mtext), 2, IPC_NOWAIT) >= 0) {
                while (msgsnd(msqid, &small_msg, small_sz, IPC_NOWAIT) != 0) {
                    if (atomic_load_explicit(&ctrl->stop, memory_order_acquire) ||
                        (errno != EAGAIN && errno != EINTR))
                        return;
                    sched_yield();
                }
                ticks++;
                atomic_store_explicit(&ctrl->burst_ticks, ticks, memory_order_release);
                if ((ticks & 15U) == 0)
                    sched_yield();
            } else {
                sched_yield();
            }
        }
        atomic_store_explicit(&ctrl->burst_done, round, memory_order_release);
    }
}

static int exercise_mode(int worker_id, int test_msgsnd_mode)
{
    int msqid = msgget(IPC_PRIVATE, IPC_CREAT | IPC_EXCL | 0600);
    if (msqid < 0) {
        printf("FAIL | w=%d mode=%d | msgget errno=%d\n", worker_id, test_msgsnd_mode, errno);
        return 1;
    }

    struct msqid_ds ds;
    memset(&ds, 0, sizeof(ds));
    if (msgctl(msqid, IPC_STAT, &ds) != 0 || ds.msg_qbytes < 2048) {
        printf("FAIL | w=%d mode=%d | IPC_STAT qbytes=%lu errno=%d\n",
               worker_id, test_msgsnd_mode, (unsigned long)ds.msg_qbytes, errno);
        (void)msgctl(msqid, IPC_RMID, NULL);
        return 1;
    }

    const size_t small_sz = 256;
    const size_t blocked_send_sz = 1024;
    if (test_msgsnd_mode) {
        size_t target_fill = (size_t)ds.msg_qbytes - small_sz;
        size_t filled = 0;
        struct test_msg filler;
        filler.mtype = 1;
        memset(filler.mtext, 'f', sizeof(filler.mtext));
        while (filled < target_fill) {
            size_t chunk = target_fill - filled;
            if (chunk > sizeof(filler.mtext))
                chunk = sizeof(filler.mtext);
            if (msgsnd(msqid, &filler, chunk, IPC_NOWAIT) != 0) {
                printf("FAIL | w=%d | prefill msgsnd errno=%d\n", worker_id, errno);
                (void)msgctl(msqid, IPC_RMID, NULL);
                return 1;
            }
            filled += chunk;
        }
        filler.mtype = 2;
        if (msgsnd(msqid, &filler, small_sz, IPC_NOWAIT) != 0) {
            printf("FAIL | w=%d | small slot msgsnd errno=%d\n", worker_id, errno);
            (void)msgctl(msqid, IPC_RMID, NULL);
            return 1;
        }
    }

    struct churn_ctrl *ctrl = mmap(NULL, sizeof(*ctrl), PROT_READ | PROT_WRITE,
                                   MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (ctrl == MAP_FAILED) {
        (void)msgctl(msqid, IPC_RMID, NULL);
        return 1;
    }
    atomic_init(&ctrl->stop, 0);
    atomic_init(&ctrl->start_round, 0U);
    atomic_init(&ctrl->kill_done, 0U);
    atomic_init(&ctrl->burst_done, 0U);
    atomic_init(&ctrl->burst_ticks, 0U);

    pid_t churn_pid = fork();
    if (churn_pid < 0) {
        munmap(ctrl, sizeof(*ctrl));
        (void)msgctl(msqid, IPC_RMID, NULL);
        return 1;
    }
    if (churn_pid == 0) {
        if (test_msgsnd_mode)
            run_msgsnd_churner(msqid, ctrl, small_sz);
        else
            run_msgrcv_churner(msqid, ctrl);
        _exit(0);
    }

    int rc = 0;
    for (int it = 0; it < ROUNDS_PER_MODE && rc == 0; it++) {
        uint32_t round_id = (uint32_t)(it + 1);
        pid_t waiters[WAITERS_PER_ROUND];
        int rpipes[WAITERS_PER_ROUND];
        for (int i = 0; i < WAITERS_PER_ROUND; i++) {
            waiters[i] = -1;
            rpipes[i] = -1;
        }

        for (int i = 0; i < WAITERS_PER_ROUND; i++) {
            int pfd[2] = {-1, -1};
            if (pipe2(pfd, O_CLOEXEC) != 0) {
                rc = 1;
                break;
            }
            pid_t pid = fork();
            if (pid < 0) {
                close(pfd[0]);
                close(pfd[1]);
                rc = 1;
                break;
            }
            if (pid == 0) {
                close(pfd[0]);
                for (int j = 0; j < i; j++) {
                    if (rpipes[j] >= 0)
                        close(rpipes[j]);
                }
                char ready = 'R';
                ssize_t nw;
                do {
                    nw = write(pfd[1], &ready, 1);
                } while (nw < 0 && errno == EINTR);
                close(pfd[1]);
                if (nw != 1)
                    _exit(3);

                struct test_msg buf;
                for (;;) {
                    int op_rc;
                    if (test_msgsnd_mode) {
                        buf.mtype = 3;
                        memset(buf.mtext, 'w', blocked_send_sz);
                        op_rc = msgsnd(msqid, &buf, blocked_send_sz, 0);
                    } else {
                        op_rc = (int)msgrcv(msqid, &buf, sizeof(buf.mtext), 2, 0);
                    }
                    if (op_rc < 0 && errno == EINTR)
                        continue;
                    _exit(op_rc == 0 ? 4 : 5);
                }
            }
            close(pfd[1]);
            rpipes[i] = pfd[0];
            waiters[i] = pid;
        }

        for (int i = 0; i < WAITERS_PER_ROUND && rc == 0; i++) {
            char ch = 0;
            ssize_t nr;
            do {
                nr = read(rpipes[i], &ch, 1);
            } while (nr < 0 && errno == EINTR);
            close(rpipes[i]);
            rpipes[i] = -1;
            if (nr != 1 || ch != 'R') {
                rc = 1;
                break;
            }
            char last_state = '?';
            if (wait_for_sleeping_state(waiters[i], WATCHDOG_MS, &last_state) != 0) {
                printf("FAIL | w=%d mode=%d it=%d slot=%d | waiter never reached S (last=%c)\n",
                       worker_id, test_msgsnd_mode, it, i, last_state);
                fflush(stdout);
                rc = 1;
                break;
            }
        }

        if (rc == 0) {
            atomic_store_explicit(&ctrl->burst_ticks, 0U, memory_order_release);
            atomic_store_explicit(&ctrl->start_round, round_id, memory_order_release);

            uint32_t target_ticks = (uint32_t)(1 + (it % 4));
            struct timespec bstart;
            clock_gettime(CLOCK_MONOTONIC, &bstart);
            for (unsigned spin = 0;
                 atomic_load_explicit(&ctrl->burst_ticks, memory_order_acquire) < target_ticks &&
                 atomic_load_explicit(&ctrl->burst_done, memory_order_acquire) != round_id;) {
                if (elapsed_ms_since(&bstart) >= WATCHDOG_MS) {
                    printf("FAIL | w=%d mode=%d it=%d | churn burst start timeout\n",
                           worker_id, test_msgsnd_mode, it);
                    fflush(stdout);
                    rc = 1;
                    break;
                }
                if (++spin >= 16) {
                    spin = 0;
                    sched_yield();
                }
            }
        }

        for (int i = 0; i < WAITERS_PER_ROUND; i++) {
            if (waiters[i] <= 0)
                continue;
            if (kill(waiters[i], SIGKILL) != 0 && rc == 0) {
                printf("FAIL | w=%d mode=%d it=%d slot=%d | kill(SIGKILL) errno=%d\n",
                       worker_id, test_msgsnd_mode, it, i, errno);
                fflush(stdout);
                rc = 1;
            }
        }
        atomic_store_explicit(&ctrl->kill_done, round_id, memory_order_release);

        if (rc == 0) {
            struct timespec dstart;
            clock_gettime(CLOCK_MONOTONIC, &dstart);
            while (atomic_load_explicit(&ctrl->burst_done, memory_order_acquire) != round_id) {
                if (elapsed_ms_since(&dstart) >= WATCHDOG_MS) {
                    printf("FAIL | w=%d mode=%d it=%d | churn burst stop timeout\n",
                           worker_id, test_msgsnd_mode, it);
                    fflush(stdout);
                    rc = 1;
                    break;
                }
                sched_yield();
            }
        }

        for (int i = 0; i < WAITERS_PER_ROUND; i++) {
            if (rpipes[i] >= 0)
                close(rpipes[i]);
            if (waiters[i] <= 0)
                continue;
            int st = 0;
            if (bounded_reap_sigkill(waiters[i], rc == 0 ? WATCHDOG_MS : CLEANUP_REAP_MS, &st) != 0) {
                char stuck_state = '?';
                (void)read_proc_state(waiters[i], &stuck_state);
                printf("FAIL | w=%d mode=%d it=%d slot=%d pid=%ld | SIGKILL waiter stuck in state '%c'\n",
                       worker_id, test_msgsnd_mode, it, i, (long)waiters[i], stuck_state);
                fflush(stdout);
                rc = 1;
            } else if (rc == 0 && !(WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL)) {
                printf("FAIL | w=%d mode=%d it=%d slot=%d | unexpected wait status=0x%x\n",
                       worker_id, test_msgsnd_mode, it, i, st);
                fflush(stdout);
                rc = 1;
            }
        }
    }

    atomic_store_explicit(&ctrl->stop, 1, memory_order_release);
    (void)msgctl(msqid, IPC_RMID, NULL);
    if (bounded_reap_sigkill(churn_pid, CLEANUP_REAP_MS, NULL) != 0) {
        (void)kill(churn_pid, SIGKILL);
        while (waitpid(churn_pid, NULL, 0) < 0 && errno == EINTR) {}
    }
    munmap(ctrl, sizeof(*ctrl));
    return rc;
}

static int run_worker(int worker_id)
{
    if (exercise_mode(worker_id, 0) != 0)
        return 1;
    if (exercise_mode(worker_id, 1) != 0)
        return 1;
    return 0;
}

int main(void)
{
    TEST_START("bugfix-sigkill-sysv-msg-race");

    pid_t workers[NUM_WORKERS];
    for (int w = 0; w < NUM_WORKERS; w++) {
        fflush(stdout);
        pid_t pid = fork();
        if (pid == 0)
            _exit(run_worker(w));
        CHECK(pid >= 0, "fork sysv msg race worker");
        if (pid < 0) {
            for (int j = 0; j < w; j++) {
                (void)kill(workers[j], SIGKILL);
                while (waitpid(workers[j], NULL, 0) < 0 && errno == EINTR) {}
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
        CHECK(wr == workers[w], "waitpid sysv msg race worker");
        CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0,
              "sysv msgsnd and msgrcv SIGKILL race rounds passed");
    }

    TEST_DONE();
}
