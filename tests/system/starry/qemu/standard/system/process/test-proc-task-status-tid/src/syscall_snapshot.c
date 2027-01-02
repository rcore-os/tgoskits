#define _GNU_SOURCE

#include "common.h"

#include <errno.h>
#include <fcntl.h>
#include <sys/mman.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int check_self_syscall_snapshot(void)
{
    char line[256];
    int self = open("/proc/self/syscall", O_RDONLY);
    if (self < 0) {
        return fail("open /proc/self/syscall");
    }

    struct stat st;
    if (fstat(self, &st) < 0) {
        close(self);
        return fail("fstat /proc/self/syscall");
    }
    if ((st.st_mode & 0777) != 0400) {
        printf("FAIL: expected /proc/self/syscall mode 0400, got %04o\n",
               (unsigned)(st.st_mode & 0777));
        close(self);
        return 1;
    }

    struct parsed_syscall self_snap;
    ssize_t n = syscall(SYS_read, self, line, sizeof(line) - 1, 0UL, 0UL, 0UL);
    close(self);
    if (n <= 0) {
        return fail("read /proc/self/syscall");
    }
    line[n] = '\0';
    if (parse_syscall_line(line, &self_snap) != 0 || self_snap.is_running ||
        self_snap.nr != SYS_read || self_snap.args[0] != (unsigned long)self ||
        self_snap.args[1] != (unsigned long)line || self_snap.args[2] != sizeof(line) - 1 ||
        !self_snap.sp || !self_snap.pc) {
        printf("FAIL: unexpected self syscall snapshot: %s\n", line);
        return 1;
    }
    return 0;
}

/* Verify that a target already blocked in a syscall BEFORE any observer ever
 * opens /proc/<pid>/syscall immediately exposes its syscall number and args on
 * the very first open + read (proving eager trap publishing, not open-only). */
static int check_blocked_before_first_open(void)
{
    int ready[2] = { -1, -1 };
    int block[2] = { -1, -1 };
    unsigned char byte = 0;
    int fd = -1;
    int result = 1;

    if (pipe(ready) < 0 || pipe(block) < 0) {
        close_pipe(ready);
        close_pipe(block);
        return fail("create blocked-before-open pipes");
    }
    int block_rd = block[0];

    pid_t child = fork();
    if (child == 0) {
        close_fd(&ready[0]);
        close_fd(&block[1]);
        char c = 'b';
        if (write(ready[1], &c, 1) != 1) {
            _exit(1);
        }
        close_fd(&ready[1]);
        if (syscall(SYS_read, block[0], &byte, 1UL, 0x31UL, 0x32UL, 0x33UL) != 1) {
            _exit(2);
        }
        _exit(0);
    }
    close_fd(&ready[1]);
    close_fd(&block[0]);
    if (child < 0) {
        close_pipe(ready);
        close_pipe(block);
        return fail("fork blocked-before-open target");
    }

    unsigned char c = 0;
    if (read_full_bounded(ready[0], &c, 1, TEST_WAIT_TIMEOUT_MS) != 0 || c != 'b') {
        fail("wait blocked-before-open ready handshake");
        goto cleanup;
    }
    close_fd(&ready[0]);

    /* Wait for sleeping state via /proc/<pid>/status before opening syscall. */
    if (wait_for_proc_sleeping(child) != 0) {
        fail("wait blocked-before-open sleeping state");
        goto cleanup;
    }

    char path[64], line[256];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)child);
    fd = open(path, O_RDONLY);
    if (fd < 0) {
        fail("first open /proc/<pid>/syscall on already-blocked target");
        goto cleanup;
    }

    if (wait_until_blocked_read(fd, block_rd, (unsigned long)&byte,
                                0x31UL, 0x32UL, 0x33UL, line, sizeof(line), NULL) != 0) {
        printf("FAIL: first open on pre-blocked target missed syscall args: %s\n", line);
        goto cleanup;
    }
    result = 0;

cleanup:
    close_fd(&fd);
    close_pipe(ready);
    if (block[1] >= 0 && write(block[1], "w", 1) != 1) {
        kill(child, SIGKILL);
        result = 1;
    }
    close_pipe(block);
    int status = 0;
    if (waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        kill_and_reap(child, &status);
        result = 1;
    }
    return result;
}

static int check_running_and_sigstop_snapshot(void)
{
    int ready[2] = { -1, -1 };
    int fd = -1;
    uint32_t *in_spin = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                             MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (in_spin == MAP_FAILED) {
        return fail("mmap shared running-check flag");
    }
    *in_spin = 0;
    if (pipe(ready) < 0) {
        munmap(in_spin, 4096);
        return fail("create running-check pipe");
    }

    pid_t spinner = fork();
    if (spinner == 0) {
        close_fd(&ready[0]);
        char c = 'r';
        if (write(ready[1], &c, 1) != 1) {
            _exit(1);
        }
        close_fd(&ready[1]);
        /* Publish spin entry strictly AFTER the last syscall returns so even
         * on UP (-smp 1) SIGSTOP never catches the child mid-SYS_close. */
        __atomic_store_n(in_spin, 1U, __ATOMIC_RELEASE);
        for (;;) {
            __asm__ volatile("" ::: "memory");
        }
    }
    close_fd(&ready[1]);
    if (spinner < 0) {
        close_pipe(ready);
        munmap(in_spin, 4096);
        return fail("fork running target");
    }

    unsigned char c = 0;
    int result = 1;
    if (read_full_bounded(ready[0], &c, 1, TEST_WAIT_TIMEOUT_MS) != 0) {
        fail("wait running target ready");
        goto cleanup;
    }
    close_fd(&ready[0]);
    {
        int64_t spin_deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
        while (__atomic_load_n(in_spin, __ATOMIC_ACQUIRE) == 0U) {
            if (monotonic_ms() >= spin_deadline) {
                fail("wait running target enter user spin loop");
                goto cleanup;
            }
            usleep(1000);
        }
    }

    char path[64];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)spinner);
    fd = open(path, O_RDONLY);
    if (fd < 0) {
        fail("open running target syscall");
        goto cleanup;
    }

    char line[256] = "<unread>";
    ssize_t last_n = 0;
    int64_t running_deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
    for (;;) {
        ssize_t n = pread(fd, line, sizeof(line) - 1, 0);
        if (n <= 0) {
            fail("read running target syscall");
            break;
        }
        last_n = n;
        line[n] = '\0';
        if (strcmp(line, "running\n") == 0) {
            result = 0;
            break;
        }
        if (monotonic_ms() >= running_deadline) {
            break;
        }
        usleep(5000);
    }
    if (result != 0 && last_n > 0) {
        printf("FAIL: expected running\\n for busy child, last=%s\n", line);
    }

    /* Stop the busy child outside any syscall and verify the `-1 sp pc` snapshot. */
    if (result == 0) {
        result = 1;
        int st = 0;
        if (kill(spinner, SIGSTOP) != 0 ||
            waitpid_bounded(spinner, &st, WUNTRACED, TEST_WAIT_TIMEOUT_MS) != 0 ||
            !WIFSTOPPED(st) || WSTOPSIG(st) != SIGSTOP) {
            fail("stop spinning target with SIGSTOP");
        } else {
            struct parsed_syscall stopped;
            int got_stopped = 0;
            int64_t stopped_deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
            for (;;) {
                if (read_syscall_snapshot_at0(fd, line, sizeof(line), &stopped) != 0) {
                    break;
                }
                if (!stopped.is_running) {
                    got_stopped = 1;
                    break;
                }
                if (monotonic_ms() >= stopped_deadline) {
                    break;
                }
                usleep(5000);
            }
            if (!got_stopped || stopped.nr != -1 || !stopped.sp || !stopped.pc) {
                printf("FAIL: expected -1 sp pc for SIGSTOP'd busy child, got=%s\n", line);
            } else {
                result = 0;
            }
        }
    }

cleanup:
    close_fd(&fd);
    close_pipe(ready);
    int status = 0;
    if (kill_and_reap(spinner, &status) != 0) {
        result = fail("reap running target");
    }
    munmap(in_spin, 4096);
    return result;
}

struct mt_child_worker_args {
    int tid_pipe_wr;
    int block_rd;
    unsigned char *byte_ptr;
};

static void *mt_child_worker(void *arg)
{
    struct mt_child_worker_args *w = arg;
    pid_t tid = raw_gettid();
    if (write(w->tid_pipe_wr, &tid, sizeof(tid)) != (ssize_t)sizeof(tid)) {
        _exit(2);
    }
    if (syscall(SYS_read, w->block_rd, w->byte_ptr, 1UL, 0x44UL, 0x55UL, 0x66UL) != 1) {
        _exit(3);
    }
    return NULL;
}

static int check_multithread_distinct_tid_snapshots(void)
{
    int leader_pipe[2] = { -1, -1 };
    int worker_pipe[2] = { -1, -1 };
    int tid_pipe[2] = { -1, -1 };
    int leader_fd = -1;
    int worker_fd = -1;
    unsigned char leader_byte = 0;
    unsigned char worker_byte = 0;
    int result = 1;

    if (pipe(leader_pipe) < 0 || pipe(worker_pipe) < 0 || pipe(tid_pipe) < 0) {
        fail("create multithread pipes");
        goto close_pipes;
    }
    int leader_rd = leader_pipe[0];
    int worker_rd = worker_pipe[0];

    pid_t child = fork();
    if (child == 0) {
        close_fd(&leader_pipe[1]);
        close_fd(&worker_pipe[1]);
        close_fd(&tid_pipe[0]);
        struct mt_child_worker_args warg = {
            .tid_pipe_wr = tid_pipe[1],
            .block_rd = worker_pipe[0],
            .byte_ptr = &worker_byte,
        };
        pthread_t th;
        if (pthread_create(&th, NULL, mt_child_worker, &warg) != 0) {
            _exit(4);
        }
        if (syscall(SYS_read, leader_pipe[0], &leader_byte, 1UL, 0x11UL, 0x22UL, 0x33UL) != 1) {
            _exit(5);
        }
        if (pthread_join(th, NULL) != 0) {
            _exit(6);
        }
        _exit(0);
    }
    if (child < 0) {
        fail("fork multithread target");
        goto close_pipes;
    }
    close_fd(&leader_pipe[0]);
    close_fd(&worker_pipe[0]);
    close_fd(&tid_pipe[1]);

    pid_t worker_tid = 0;
    if (read_full_bounded(tid_pipe[0], &worker_tid, sizeof(worker_tid), TEST_WAIT_TIMEOUT_MS) != 0 ||
        worker_tid <= 0 || worker_tid == child) {
        fail("receive distinct worker tid");
        goto reap_child;
    }

    char leader_path[96], worker_path[96], line[256];
    snprintf(leader_path, sizeof(leader_path), "/proc/%ld/task/%ld/syscall",
             (long)child, (long)child);
    snprintf(worker_path, sizeof(worker_path), "/proc/%ld/task/%ld/syscall",
             (long)child, (long)worker_tid);
    leader_fd = open(leader_path, O_RDONLY);
    worker_fd = open(worker_path, O_RDONLY);
    if (leader_fd < 0 || worker_fd < 0) {
        fail("open leader/worker task syscall");
        goto reap_child;
    }

    int leader_ok = 0, worker_ok = 0;
    int64_t mt_deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
    while (!leader_ok || !worker_ok) {
        struct parsed_syscall s;
        if (!leader_ok && read_syscall_snapshot_at0(leader_fd, line, sizeof(line), &s) == 0 &&
            !s.is_running && s.nr == SYS_read &&
            s.args[0] == (unsigned long)leader_rd &&
            s.args[1] == (unsigned long)&leader_byte && s.args[2] == 1 &&
            s.args[3] == 0x11UL && s.args[4] == 0x22UL && s.args[5] == 0x33UL && s.sp && s.pc) {
            leader_ok = 1;
        }
        if (!worker_ok && read_syscall_snapshot_at0(worker_fd, line, sizeof(line), &s) == 0 &&
            !s.is_running && s.nr == SYS_read &&
            s.args[0] == (unsigned long)worker_rd &&
            s.args[1] == (unsigned long)&worker_byte && s.args[2] == 1 &&
            s.args[3] == 0x44UL && s.args[4] == 0x55UL && s.args[5] == 0x66UL && s.sp && s.pc) {
            worker_ok = 1;
        }
        if (leader_ok && worker_ok) {
            break;
        }
        if (monotonic_ms() >= mt_deadline) {
            break;
        }
        usleep(5000);
    }

    if (!leader_ok || !worker_ok) {
        printf("FAIL: distinct TID observation failed (leader_ok=%d worker_ok=%d child=%ld worker=%ld)\n",
               leader_ok, worker_ok, (long)child, (long)worker_tid);
    } else {
        result = 0;
    }

reap_child:
    close_fd(&leader_fd);
    close_fd(&worker_fd);
    if (write(worker_pipe[1], "w", 1) != 1 || write(leader_pipe[1], "l", 1) != 1) {
        kill(child, SIGKILL);
        result = 1;
    }
    int status = 0;
    if (waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        kill_and_reap(child, &status);
        printf("FAIL: multithread target exit status=%#x\n", status);
        result = 1;
    }
close_pipes:
    close_pipe(leader_pipe);
    close_pipe(worker_pipe);
    close_pipe(tid_pipe);
    return result;
}

int run_syscall_snapshot_checks(void)
{
    test_set_stage("2a:self_syscall_snapshot");
    if (check_self_syscall_snapshot() != 0) {
        return 1;
    }
    test_set_stage("2b:blocked_before_first_open");
    if (check_blocked_before_first_open() != 0) {
        return 1;
    }
    test_set_stage("2c:running_and_sigstop_snapshot");
    if (check_running_and_sigstop_snapshot() != 0) {
        return 1;
    }
    test_set_stage("2d:multithread_distinct_tid_snapshots");
    if (check_multithread_distinct_tid_snapshots() != 0) {
        return 1;
    }
    puts("PASS: proc syscall snapshots (self, pre-blocked first open, running/SIGSTOP, multi-TID)");
    return 0;
}
