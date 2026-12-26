#define _GNU_SOURCE

#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef PTRACE_EVENT_STOP
#define PTRACE_EVENT_STOP 128
#endif

struct thread_sync {
    pthread_mutex_t lock;
    pthread_cond_t ready;
    pthread_cond_t done;
    pid_t tid;
    int should_exit;
};

struct parsed_syscall {
    int is_running;
    long nr;
    unsigned long args[6];
    unsigned long sp;
    unsigned long pc;
};

#if defined(__x86_64__)
struct arch_user_regs {
    uint64_t r15, r14, r13, r12, rbp, rbx, r11, r10, r9, r8;
    uint64_t rax, rcx, rdx, rsi, rdi, orig_rax, rip, cs, eflags, rsp, ss;
    uint64_t fs_base, gs_base, ds, es, fs, gs;
};
static unsigned long regs_get_sp(const struct arch_user_regs *r) { return (unsigned long)r->rsp; }
static unsigned long regs_get_pc(const struct arch_user_regs *r) { return (unsigned long)r->rip; }
static void regs_set_sp(struct arch_user_regs *r, unsigned long v) { r->rsp = (uint64_t)v; }
static void regs_set_arg4(struct arch_user_regs *r, unsigned long v) { r->r8 = (uint64_t)v; }
static void regs_set_retval(struct arch_user_regs *r, unsigned long v) { r->rax = (uint64_t)v; }
#elif defined(__aarch64__)
struct arch_user_regs {
    uint64_t regs[31];
    uint64_t sp;
    uint64_t pc;
    uint64_t pstate;
};
static unsigned long regs_get_sp(const struct arch_user_regs *r) { return (unsigned long)r->sp; }
static unsigned long regs_get_pc(const struct arch_user_regs *r) { return (unsigned long)r->pc; }
static void regs_set_sp(struct arch_user_regs *r, unsigned long v) { r->sp = (uint64_t)v; }
static void regs_set_arg4(struct arch_user_regs *r, unsigned long v) { r->regs[4] = (uint64_t)v; }
static void regs_set_retval(struct arch_user_regs *r, unsigned long v) { r->regs[0] = (uint64_t)v; }
#elif defined(__riscv)
struct arch_user_regs {
    unsigned long pc, ra, sp, gp, tp, t0, t1, t2, s0, s1;
    unsigned long a0, a1, a2, a3, a4, a5, a6, a7;
    unsigned long s2, s3, s4, s5, s6, s7, s8, s9, s10, s11;
    unsigned long t3, t4, t5, t6;
};
static unsigned long regs_get_sp(const struct arch_user_regs *r) { return r->sp; }
static unsigned long regs_get_pc(const struct arch_user_regs *r) { return r->pc; }
static void regs_set_sp(struct arch_user_regs *r, unsigned long v) { r->sp = v; }
static void regs_set_arg4(struct arch_user_regs *r, unsigned long v) { r->a4 = v; }
static void regs_set_retval(struct arch_user_regs *r, unsigned long v) { r->a0 = v; }
#elif defined(__loongarch__)
struct arch_user_regs {
    uint64_t regs[32];
    uint64_t orig_a0;
    uint64_t csr_era;
    uint64_t csr_badv;
    uint64_t reserved[10];
};
static unsigned long regs_get_sp(const struct arch_user_regs *r) { return (unsigned long)r->regs[3]; }
static unsigned long regs_get_pc(const struct arch_user_regs *r) { return (unsigned long)r->csr_era; }
static void regs_set_sp(struct arch_user_regs *r, unsigned long v) { r->regs[3] = (uint64_t)v; }
static void regs_set_arg4(struct arch_user_regs *r, unsigned long v) { r->regs[8] = (uint64_t)v; }
static void regs_set_retval(struct arch_user_regs *r, unsigned long v) { r->regs[4] = (uint64_t)v; }
#endif

static int fail(const char *msg)
{
    printf("FAIL: %s: errno=%d (%s)\n", msg, errno, strerror(errno));
    return 1;
}

static pid_t raw_gettid(void)
{
    return (pid_t)syscall(SYS_gettid);
}

static void *worker_main(void *arg)
{
    struct thread_sync *sync = arg;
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

static void *keepcaps_worker_main(void *arg)
{
    struct thread_sync *sync = arg;
    if (prctl(PR_SET_KEEPCAPS, 1, 0, 0, 0) < 0) {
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

static void stop_worker(struct thread_sync *sync, pthread_t worker)
{
    pthread_mutex_lock(&sync->lock);
    sync->should_exit = 1;
    pthread_cond_signal(&sync->done);
    pthread_mutex_unlock(&sync->lock);
    pthread_join(worker, NULL);
}

static int parse_syscall_line(const char *line, struct parsed_syscall *out)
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

static int read_syscall_snapshot_at0(int fd, char *line, size_t line_sz,
                                     struct parsed_syscall *out)
{
    ssize_t n = pread(fd, line, line_sz - 1, 0);
    if (n <= 0) {
        return -1;
    }
    line[n] = '\0';
    return parse_syscall_line(line, out);
}

static int wait_until_blocked_read(int fd, int expected_fd, unsigned long expected_buf,
                                   unsigned long a3, unsigned long a4, unsigned long a5,
                                   char *line, size_t line_sz, ssize_t *out_len)
{
    line[0] = '\0';
    for (int attempt = 0; attempt < 3000; ++attempt) {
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
        usleep(1000);
    }
    errno = ETIMEDOUT;
    return -1;
}

static int check_running_snapshot(void)
{
    int ready[2];
    if (pipe(ready) < 0) {
        return fail("create running-check pipe");
    }
    pid_t spinner = fork();
    if (spinner == 0) {
        close(ready[0]);
        char c = 'r';
        if (write(ready[1], &c, 1) != 1) {
            _exit(1);
        }
        close(ready[1]);
        for (;;) {
            __asm__ volatile("" ::: "memory");
        }
    }
    close(ready[1]);
    if (spinner < 0) {
        close(ready[0]);
        return fail("fork running target");
    }

    char c;
    int result = 1;
    if (read(ready[0], &c, 1) != 1) {
        fail("wait running target ready");
        goto cleanup;
    }
    close(ready[0]);
    ready[0] = -1;

    char path[64];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)spinner);
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        fail("open running target syscall");
        goto cleanup;
    }

    char line[256] = "<unread>";
    ssize_t last_n = 0;
    for (int attempt = 0; attempt < 3000; ++attempt) {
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
        usleep(1000);
    }
    if (result != 0 && last_n > 0) {
        printf("FAIL: expected running\\n for busy child, last=%s\n", line);
    }

    /* Stop the busy child outside any syscall and verify the `-1 sp pc` snapshot. */
    if (result == 0) {
        result = 1;
        int st = 0;
        if (kill(spinner, SIGSTOP) != 0 ||
            waitpid(spinner, &st, WUNTRACED) != spinner ||
            !WIFSTOPPED(st) || WSTOPSIG(st) != SIGSTOP) {
            fail("stop spinning target with SIGSTOP");
        } else {
            struct parsed_syscall stopped;
            int got_stopped = 0;
            for (int attempt = 0; attempt < 3000; ++attempt) {
                if (read_syscall_snapshot_at0(fd, line, sizeof(line), &stopped) != 0) {
                    break;
                }
                if (!stopped.is_running) {
                    got_stopped = 1;
                    break;
                }
                usleep(1000);
            }
            if (!got_stopped || stopped.nr != -1 || !stopped.sp || !stopped.pc) {
                printf("FAIL: expected -1 sp pc for SIGSTOP'd busy child, got=%s\n", line);
            } else {
                result = 0;
            }
        }
    }
    close(fd);

cleanup:
    if (ready[0] >= 0) {
        close(ready[0]);
    }
    kill(spinner, SIGKILL);
    int status;
    if (waitpid(spinner, &status, 0) != spinner) {
        result = fail("wait for running target");
    }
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
    unsigned char leader_byte = 0;
    unsigned char worker_byte = 0;
    int result = 1;

    if (pipe(leader_pipe) < 0 || pipe(worker_pipe) < 0 || pipe(tid_pipe) < 0) {
        fail("create multithread pipes");
        goto close_pipes;
    }

    pid_t child = fork();
    if (child == 0) {
        close(leader_pipe[1]);
        close(worker_pipe[1]);
        close(tid_pipe[0]);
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
    close(leader_pipe[0]);
    leader_pipe[0] = -1;
    close(worker_pipe[0]);
    worker_pipe[0] = -1;
    close(tid_pipe[1]);
    tid_pipe[1] = -1;

    pid_t worker_tid = 0;
    if (read(tid_pipe[0], &worker_tid, sizeof(worker_tid)) != (ssize_t)sizeof(worker_tid) ||
        worker_tid <= 0 || worker_tid == child) {
        fail("receive distinct worker tid");
        goto reap_child;
    }

    char leader_path[96], worker_path[96], line[256];
    snprintf(leader_path, sizeof(leader_path), "/proc/%ld/task/%ld/syscall",
             (long)child, (long)child);
    snprintf(worker_path, sizeof(worker_path), "/proc/%ld/task/%ld/syscall",
             (long)child, (long)worker_tid);
    int leader_fd = open(leader_path, O_RDONLY);
    int worker_fd = open(worker_path, O_RDONLY);
    if (leader_fd < 0 || worker_fd < 0) {
        fail("open leader/worker task syscall");
        if (leader_fd >= 0) {
            close(leader_fd);
        }
        if (worker_fd >= 0) {
            close(worker_fd);
        }
        goto reap_child;
    }

    /*
     * In the child before closing, leader_pipe[0] and worker_pipe[0] keep the
     * exact fd numbers inherited from parent before parent closed them.
     * Reconstruct expected fd numbers by inspecting via the snapshots' distinct
     * args (0x11..0x33 for leader, 0x44..0x66 for worker).
     */
    int leader_ok = 0, worker_ok = 0;
    for (int attempt = 0; attempt < 3000 && (!leader_ok || !worker_ok); ++attempt) {
        struct parsed_syscall s;
        if (!leader_ok && read_syscall_snapshot_at0(leader_fd, line, sizeof(line), &s) == 0 &&
            !s.is_running && s.nr == SYS_read &&
            s.args[1] == (unsigned long)&leader_byte && s.args[2] == 1 &&
            s.args[3] == 0x11 && s.args[4] == 0x22 && s.args[5] == 0x33 && s.sp && s.pc) {
            leader_ok = 1;
        }
        if (!worker_ok && read_syscall_snapshot_at0(worker_fd, line, sizeof(line), &s) == 0 &&
            !s.is_running && s.nr == SYS_read &&
            s.args[1] == (unsigned long)&worker_byte && s.args[2] == 1 &&
            s.args[3] == 0x44 && s.args[4] == 0x55 && s.args[5] == 0x66 && s.sp && s.pc) {
            worker_ok = 1;
        }
        if (!leader_ok || !worker_ok) {
            usleep(1000);
        }
    }
    close(leader_fd);
    close(worker_fd);

    if (!leader_ok || !worker_ok) {
        printf("FAIL: distinct TID observation failed (leader_ok=%d worker_ok=%d child=%ld worker=%ld)\n",
               leader_ok, worker_ok, (long)child, (long)worker_tid);
    } else {
        result = 0;
    }

reap_child:
    if (write(worker_pipe[1], "w", 1) != 1 || write(leader_pipe[1], "l", 1) != 1) {
        kill(child, SIGKILL);
        result = 1;
    }
    int status = 0;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("FAIL: multithread target exit status=%#x\n", status);
        result = 1;
    }
close_pipes:
    if (leader_pipe[0] >= 0) close(leader_pipe[0]);
    if (leader_pipe[1] >= 0) close(leader_pipe[1]);
    if (worker_pipe[0] >= 0) close(worker_pipe[0]);
    if (worker_pipe[1] >= 0) close(worker_pipe[1]);
    if (tid_pipe[0] >= 0) close(tid_pipe[0]);
    if (tid_pipe[1] >= 0) close(tid_pipe[1]);
    return result;
}

static int check_ptrace_stop_register_consistency(void)
{
    int result = 1;
    int fd = -1;
    pid_t child = fork();
    if (child == 0) {
        if (ptrace(PTRACE_TRACEME, 0, NULL, NULL) != 0) {
            _exit(10);
        }
        if (raise(SIGSTOP) != 0) {
            _exit(11);
        }
        /* Use SYS_close on an invalid fd (0x1234) so arg0 != retval (-EBADF).
         * The tracer overwrites retval to 0x4242 at the exit stop; child checks
         * that it observes the patched retval. */
        long close_res = syscall(SYS_close, 0x1234UL, 0x2222UL, 0x3333UL, 0x4444UL, 0x5555UL,
                                 0x6666UL);
        if (close_res != 0x4242L) {
            _exit(12);
        }
        long got = syscall(SYS_getpid, 1UL, 2UL, 3UL, 4UL, 5UL, 6UL);
        _exit(got > 0 ? 0 : 13);
    }
    if (child < 0) {
        return fail("fork ptrace target");
    }

    int status = 0;
    if (waitpid(child, &status, 0) != child || !WIFSTOPPED(status) ||
        WSTOPSIG(status) != SIGSTOP) {
        printf("FAIL: expected initial SIGSTOP, status=%#x\n", status);
        goto kill_child;
    }

    char path[64], line[256];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)child);
    fd = open(path, O_RDONLY);
    if (fd < 0) {
        fail("open ptrace target syscall");
        goto kill_child;
    }

    /* 1. Initial ptrace stop: SP/PC match PTRACE_GETREGSET and PTRACE_SETREGSET is immediate. */
    struct arch_user_regs regs;
    struct iovec iov = { .iov_base = &regs, .iov_len = sizeof(regs) };
    if (ptrace(PTRACE_GETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("PTRACE_GETREGSET at signal stop");
        goto kill_child;
    }
    struct parsed_syscall snap;
    if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running ||
        snap.sp != regs_get_sp(&regs) || snap.pc != regs_get_pc(&regs)) {
        printf("FAIL: signal stop mismatch line=%s regs_sp=%#lx regs_pc=%#lx\n",
               line, regs_get_sp(&regs), regs_get_pc(&regs));
        goto kill_child;
    }

    /* Modify SP while stopped and verify /proc/<pid>/syscall reflects it immediately. */
    unsigned long orig_sp = regs_get_sp(&regs);
    unsigned long modified_sp = orig_sp - 16;
    regs_set_sp(&regs, modified_sp);
    iov.iov_len = sizeof(regs);
    if (ptrace(PTRACE_SETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("PTRACE_SETREGSET sp at signal stop");
        goto kill_child;
    }
    if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running || snap.sp != modified_sp) {
        printf("FAIL: immediate SP update not visible: line=%s want_sp=%#lx\n",
               line, modified_sp);
        goto kill_child;
    }
    regs_set_sp(&regs, orig_sp);
    iov.iov_len = sizeof(regs);
    if (ptrace(PTRACE_SETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("restore SP at signal stop");
        goto kill_child;
    }

    /* 2. Step to SYS_close(0x1234, ...) entry stop and verify arg0..5 + SETREGSET visibility. */
    if (ptrace(PTRACE_SETOPTIONS, child, NULL, (void *)(uintptr_t)PTRACE_O_TRACESYSGOOD) != 0) {
        fail("PTRACE_SETOPTIONS TRACESYSGOOD");
        goto kill_child;
    }
    int saw_close_entry = 0;
    for (int step = 0; step < 32; ++step) {
        if (ptrace(PTRACE_SYSCALL, child, NULL, NULL) != 0) {
            fail("PTRACE_SYSCALL to close entry");
            goto kill_child;
        }
        if (waitpid(child, &status, 0) != child || !WIFSTOPPED(status)) {
            printf("FAIL: unexpected wait status waiting for SYS_close entry: %#x\n", status);
            goto kill_child;
        }
        if (WSTOPSIG(status) != (SIGTRAP | 0x80)) {
            continue;
        }
        if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 || snap.is_running) {
            printf("FAIL: invalid snapshot at syscall entry stop: %s\n", line);
            goto kill_child;
        }
        if (snap.nr == SYS_close && snap.args[0] == 0x1234UL) {
            saw_close_entry = 1;
            break;
        }
        /* Finish this unrelated syscall's exit stop before continuing. */
        if (ptrace(PTRACE_SYSCALL, child, NULL, NULL) != 0 ||
            waitpid(child, &status, 0) != child || !WIFSTOPPED(status)) {
            fail("advance past unrelated syscall exit");
            goto kill_child;
        }
    }
    if (!saw_close_entry) {
        puts("FAIL: never observed SYS_close(0x1234) syscall-entry stop");
        goto kill_child;
    }
    if (snap.args[1] != 0x2222UL || snap.args[2] != 0x3333UL || snap.args[3] != 0x4444UL ||
        snap.args[4] != 0x5555UL || snap.args[5] != 0x6666UL) {
        printf("FAIL: SYS_close entry args mismatch: %s\n", line);
        goto kill_child;
    }

    iov.iov_len = sizeof(regs);
    if (ptrace(PTRACE_GETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("PTRACE_GETREGSET at SYS_close entry");
        goto kill_child;
    }
    const unsigned long patched_arg4 = 0x12345678UL;
    regs_set_arg4(&regs, patched_arg4);
    iov.iov_len = sizeof(regs);
    if (ptrace(PTRACE_SETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("PTRACE_SETREGSET arg4 at SYS_close entry");
        goto kill_child;
    }
    if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running || snap.nr != SYS_close || snap.args[0] != 0x1234UL ||
        snap.args[4] != patched_arg4) {
        printf("FAIL: modified arg4 not visible at SYS_close entry: line=%s\n", line);
        goto kill_child;
    }

    /* 3. Advance to SYS_close exit stop: nr AND original arg0 (0x1234) must NOT be clobbered by
     * retval (-EBADF), even on architectures where retval overlaps arg0 (aarch64/riscv/loongarch). */
    if (ptrace(PTRACE_SYSCALL, child, NULL, NULL) != 0 ||
        waitpid(child, &status, 0) != child || !WIFSTOPPED(status) ||
        WSTOPSIG(status) != (SIGTRAP | 0x80)) {
        printf("FAIL: expected SYS_close exit stop, status=%#x\n", status);
        goto kill_child;
    }
    iov.iov_len = sizeof(regs);
    if (ptrace(PTRACE_GETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("PTRACE_GETREGSET at SYS_close exit");
        goto kill_child;
    }
    if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running || snap.nr != SYS_close || snap.args[0] != 0x1234UL ||
        snap.args[1] != 0x2222UL || snap.args[4] != patched_arg4 ||
        snap.sp != regs_get_sp(&regs) || snap.pc != regs_get_pc(&regs)) {
        printf("FAIL: SYS_close exit stop clobbered nr/arg0 (must preserve 0x1234): line=%s\n",
               line);
        goto kill_child;
    }

    /* Overwrite return register at exit stop to 0x4242 and re-read /proc/<pid>/syscall:
     * overlapping architectures must STILL report original arg0 == 0x1234, not 0x4242. */
    regs_set_retval(&regs, 0x4242UL);
    iov.iov_len = sizeof(regs);
    if (ptrace(PTRACE_SETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("PTRACE_SETREGSET retval at SYS_close exit");
        goto kill_child;
    }
    if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running || snap.nr != SYS_close || snap.args[0] != 0x1234UL ||
        snap.args[1] != 0x2222UL) {
        printf("FAIL: exit-stop retval patch overwrote arg0: line=%s\n", line);
        goto kill_child;
    }

    /* 4. Step to SYS_getpid entry stop (also verifies x86_64 orig_rax rewrite). */
    int saw_entry = 0;
    for (int step = 0; step < 32; ++step) {
        if (ptrace(PTRACE_SYSCALL, child, NULL, NULL) != 0) {
            fail("PTRACE_SYSCALL to getpid entry");
            goto kill_child;
        }
        if (waitpid(child, &status, 0) != child || !WIFSTOPPED(status)) {
            printf("FAIL: unexpected wait status waiting for SYS_getpid entry: %#x\n", status);
            goto kill_child;
        }
        if (WSTOPSIG(status) != (SIGTRAP | 0x80)) {
            continue;
        }
        if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 || snap.is_running) {
            printf("FAIL: invalid snapshot at getpid entry stop: %s\n", line);
            goto kill_child;
        }
        if (snap.nr == SYS_getpid) {
            saw_entry = 1;
            break;
        }
        if (ptrace(PTRACE_SYSCALL, child, NULL, NULL) != 0 ||
            waitpid(child, &status, 0) != child || !WIFSTOPPED(status)) {
            fail("advance past unrelated syscall exit before getpid");
            goto kill_child;
        }
    }
    if (!saw_entry) {
        puts("FAIL: never observed SYS_getpid syscall-entry stop");
        goto kill_child;
    }

    iov.iov_len = sizeof(regs);
    if (ptrace(PTRACE_GETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("PTRACE_GETREGSET at getpid entry");
        goto kill_child;
    }
    long expected_nr = SYS_getpid;
#if defined(__x86_64__)
    regs.orig_rax = (uint64_t)SYS_getppid;
    expected_nr = SYS_getppid;
    iov.iov_len = sizeof(regs);
    if (ptrace(PTRACE_SETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("PTRACE_SETREGSET orig_rax at getpid entry");
        goto kill_child;
    }
    if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running || snap.nr != expected_nr) {
        printf("FAIL: orig_rax update not visible at entry: line=%s want_nr=%ld\n",
               line, expected_nr);
        goto kill_child;
    }
#endif

    if (ptrace(PTRACE_SYSCALL, child, NULL, NULL) != 0 ||
        waitpid(child, &status, 0) != child || !WIFSTOPPED(status) ||
        WSTOPSIG(status) != (SIGTRAP | 0x80)) {
        printf("FAIL: expected getpid exit stop, status=%#x\n", status);
        goto kill_child;
    }
    iov.iov_len = sizeof(regs);
    if (ptrace(PTRACE_GETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
        fail("PTRACE_GETREGSET at getpid exit");
        goto kill_child;
    }
    if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running || snap.nr != expected_nr ||
        snap.sp != regs_get_sp(&regs) || snap.pc != regs_get_pc(&regs)) {
        printf("FAIL: getpid exit stop mismatch: line=%s want_nr=%ld\n", line, expected_nr);
        goto kill_child;
    }

    /* Resume and let child exit cleanly. */
    if (ptrace(PTRACE_CONT, child, NULL, NULL) != 0) {
        fail("PTRACE_CONT after exit stop");
        goto kill_child;
    }
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("FAIL: ptrace target did not exit cleanly, status=%#x\n", status);
        goto cleanup;
    }
    result = 0;
    goto cleanup;

kill_child:
    kill(child, SIGKILL);
    waitpid(child, &status, 0);
cleanup:
    if (fd >= 0) {
        close(fd);
    }
    return result;
}

static int read_byte_eintr(int fd, unsigned char *out, ssize_t *bad_n, int *bad_errno)
{
    unsigned char b = 0;
    for (;;) {
        errno = 0;
        ssize_t n = read(fd, &b, 1);
        if (n == 1) {
            if (out) {
                *out = b;
            }
            return 0;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (bad_n) {
            *bad_n = n;
        }
        if (bad_errno) {
            *bad_errno = errno;
        }
        return -1;
    }
}

static int wait_for_blocked_read(pid_t child)
{
    char path[64], line[256];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)child);
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        return -1;
    }
    int ok = -1;
    for (int attempt = 0; attempt < 3000; ++attempt) {
        struct parsed_syscall snap;
        if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) == 0 &&
            !snap.is_running && snap.nr == SYS_read) {
            ok = 0;
            break;
        }
        usleep(1000);
    }
    close(fd);
    return ok;
}

static const char *unprivileged_runner_stage(int code)
{
    if (code >= 20 && code <= 26) {
        return "setup";
    }
    if (code >= 27 && code <= 29) {
        return "dumpable";
    }
    if (code >= 30 && code <= 33) {
        return "attach";
    }
    if (code >= 34 && code <= 37) {
        return "seize";
    }
    return "unknown";
}

/* Verify that a cached /proc/<pid>/syscall record bound to an open description
 * cannot be read past a security-context transition (dumpable 0 -> 1 or exec),
 * even when the inheriting reader is fully authorized on the target's NEW
 * state; non-zero retries must not splice old and new snapshots, while
 * restarting from offset 0 generates a fresh authorized snapshot. */
static int check_cached_record_context_invalidation(void)
{
    int result = 1;

    /* Subcase 1: target starts as UID 1000 with dumpable == 0. Root caches a
     * 4-byte prefix; target then enables dumpable == 1 and enters phase 2.
     * Unprivileged UID 1000 inheriting the same open fd is authorized on the
     * NEW state, but MUST NOT read the cached dumpable == 0 tail (nor splice
     * at non-zero offset), and MUST succeed when restarting at offset 0. */
    int p1[2] = { -1, -1 };
    int p2[2] = { -1, -1 };
    unsigned char b1 = 0, b2 = 0;
    if (pipe(p1) < 0 || pipe(p2) < 0) {
        if (p1[0] >= 0) { close(p1[0]); close(p1[1]); }
        return fail("create context-invalidation pipes");
    }
    int p1_rd = p1[0];
    int p2_rd = p2[0];
    pid_t target = fork();
    if (target == 0) {
        close(p1[1]);
        close(p2[1]);
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) < 0) {
            _exit(50);
        }
        if (syscall(SYS_read, p1[0], &b1, 1UL, 0x101UL, 0x102UL, 0x103UL) != 1) {
            _exit(51);
        }
        if (prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(52);
        }
        if (syscall(SYS_read, p2[0], &b2, 1UL, 0x201UL, 0x202UL, 0x203UL) != 1) {
            _exit(53);
        }
        _exit(0);
    }
    close(p1[0]);
    close(p2[0]);
    if (target < 0) {
        close(p1[1]);
        close(p2[1]);
        return fail("fork dumpable-transition target");
    }

    char path[64], line[256];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)target);
    int fd_shared = open(path, O_RDONLY);
    int fd_probe = open(path, O_RDONLY);
    int p1_sent = 0;
    if (fd_shared < 0 || fd_probe < 0) {
        fail("open dumpable-transition target syscall");
        goto cleanup_dumpable;
    }
    if (wait_until_blocked_read(fd_probe, p1_rd, (unsigned long)&b1,
                                0x101UL, 0x102UL, 0x103UL, line, sizeof(line), NULL) != 0) {
        printf("FAIL: dumpable-transition target never entered phase 1, last=%s\n", line);
        goto cleanup_dumpable;
    }
    char head[8];
    if (read(fd_shared, head, 4) != 4) {
        fail("cache dumpable=0 prefix on fd_shared");
        goto cleanup_dumpable;
    }
    if (write(p1[1], "1", 1) != 1) {
        fail("advance dumpable-transition target to phase 2");
        goto cleanup_dumpable;
    }
    p1_sent = 1;
    char phase2_line[256];
    if (wait_until_blocked_read(fd_probe, p2_rd, (unsigned long)&b2,
                                0x201UL, 0x202UL, 0x203UL, phase2_line, sizeof(phase2_line),
                                NULL) != 0) {
        printf("FAIL: dumpable-transition target never entered phase 2, last=%s\n", phase2_line);
        goto cleanup_dumpable;
    }

    pid_t reader_b = fork();
    if (reader_b == 0) {
        close(fd_probe);
        close(p1[1]);
        close(p2[1]);
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(60);
        }
        char tmp[256];
        /* First contiguous read at offset 4 must reject the stale dumpable=0 cache. */
        errno = 0;
        if (!(read(fd_shared, tmp, sizeof(tmp) - 1) == -1 && errno == EPERM)) {
            _exit(61);
        }
        /* Second retry at non-zero offset 4 must still fail (no splicing). */
        errno = 0;
        if (!(pread(fd_shared, tmp, sizeof(tmp) - 1, 4) == -1 && errno == EPERM)) {
            _exit(62);
        }
        /* Restarting from offset 0 must succeed and expose phase 2's fresh snapshot. */
        if (lseek(fd_shared, 0, SEEK_SET) != 0) {
            _exit(63);
        }
        ssize_t n = read(fd_shared, tmp, sizeof(tmp) - 1);
        if (n <= 0) {
            _exit(64);
        }
        tmp[n] = '\0';
        struct parsed_syscall snap;
        if (parse_syscall_line(tmp, &snap) != 0 || snap.is_running ||
            snap.nr != SYS_read || snap.args[3] != 0x201UL ||
            snap.args[4] != 0x202UL || snap.args[5] != 0x203UL) {
            _exit(65);
        }
        _exit(0);
    }
    int rb_st = 0;
    if (reader_b < 0 || waitpid(reader_b, &rb_st, 0) != reader_b ||
        !WIFEXITED(rb_st) || WEXITSTATUS(rb_st) != 0) {
        printf("FAIL: cached record survived dumpable 0->1 transition (status=%#x code=%d)\n",
               rb_st, WIFEXITED(rb_st) ? WEXITSTATUS(rb_st) : -1);
        goto cleanup_dumpable;
    }
    result = 0;

cleanup_dumpable:
    if (fd_probe >= 0) close(fd_probe);
    if (fd_shared >= 0) close(fd_shared);
    if (!p1_sent && write(p1[1], "1", 1) != 1) {
        kill(target, SIGKILL);
        result = 1;
    }
    if (write(p2[1], "2", 1) != 1) {
        kill(target, SIGKILL);
        result = 1;
    }
    close(p1[1]);
    close(p2[1]);
    int tst = 0;
    if (waitpid(target, &tst, 0) != target || !WIFEXITED(tst) || WEXITSTATUS(tst) != 0) {
        kill(target, SIGKILL);
        waitpid(target, &tst, 0);
        result = 1;
    }
    if (result != 0) {
        return 1;
    }

    /* Subcase 2: exec image transition within the same UID 1000 / dumpable == 1.
     * Pre-exec cached tail must be rejected after execve; reading from offset 0
     * must succeed and return a valid post-exec snapshot. */
    result = 1;
    int ep_in[2] = { -1, -1 };
    int ep_ready[2] = { -1, -1 };
    if (pipe(ep_in) < 0 || pipe(ep_ready) < 0) {
        if (ep_in[0] >= 0) { close(ep_in[0]); close(ep_in[1]); }
        return fail("create exec-invalidation pipes");
    }
    pid_t etarget = fork();
    if (etarget == 0) {
        close(ep_in[1]);
        close(ep_ready[0]);
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(70);
        }
        unsigned char go = 0;
        if (read(ep_in[0], &go, 1) != 1) {
            _exit(71);
        }
        if (dup2(ep_in[0], 0) < 0 || dup2(ep_ready[1], 3) < 0) {
            _exit(72);
        }
        if (ep_in[0] != 0 && ep_in[0] != 3) close(ep_in[0]);
        if (ep_ready[1] != 0 && ep_ready[1] != 3) close(ep_ready[1]);
        execl("/bin/sh", "sh", "-c", "printf R >&3; read _x", (char *)NULL);
        _exit(73);
    }
    close(ep_in[0]);
    close(ep_ready[1]);
    if (etarget < 0) {
        close(ep_in[1]);
        close(ep_ready[0]);
        return fail("fork exec-transition target");
    }

    char epath[64];
    snprintf(epath, sizeof(epath), "/proc/%ld/syscall", (long)etarget);
    int efd = open(epath, O_RDONLY);
    int ep_go_sent = 0;
    if (efd < 0) {
        fail("open exec-transition target syscall");
        goto cleanup_exec;
    }
    /* Wait until etarget dropped to UID 1000 and entered its pre-exec read. */
    for (int attempt = 0; attempt < 3000; ++attempt) {
        struct stat est;
        struct parsed_syscall esnap;
        if (stat(epath, &est) == 0 && est.st_uid == 1000 &&
            read_syscall_snapshot_at0(efd, line, sizeof(line), &esnap) == 0 &&
            !esnap.is_running && esnap.nr == SYS_read) {
            break;
        }
        usleep(1000);
    }
    if (lseek(efd, 0, SEEK_SET) != 0 || read(efd, head, 4) != 4) {
        fail("cache pre-exec prefix on efd");
        goto cleanup_exec;
    }
    if (write(ep_in[1], "g", 1) != 1) {
        fail("trigger execve in etarget");
        goto cleanup_exec;
    }
    ep_go_sent = 1;
    char ready_ch = 0;
    if (read(ep_ready[0], &ready_ch, 1) != 1 || ready_ch != 'R') {
        fail("wait for post-exec shell ready");
        goto cleanup_exec;
    }

    pid_t ereader = fork();
    if (ereader == 0) {
        close(ep_in[1]);
        close(ep_ready[0]);
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(74);
        }
        char tmp[256];
        errno = 0;
        if (!(read(efd, tmp, sizeof(tmp) - 1) == -1 && errno == EPERM)) {
            _exit(75);
        }
        errno = 0;
        if (!(pread(efd, tmp, sizeof(tmp) - 1, 4) == -1 && errno == EPERM)) {
            _exit(76);
        }
        if (lseek(efd, 0, SEEK_SET) != 0) {
            _exit(77);
        }
        ssize_t n = read(efd, tmp, sizeof(tmp) - 1);
        if (n <= 0) {
            _exit(78);
        }
        tmp[n] = '\0';
        struct parsed_syscall snap;
        if (parse_syscall_line(tmp, &snap) != 0) {
            _exit(79);
        }
        _exit(0);
    }
    int er_st = 0;
    if (ereader < 0 || waitpid(ereader, &er_st, 0) != ereader ||
        !WIFEXITED(er_st) || WEXITSTATUS(er_st) != 0) {
        printf("FAIL: cached record survived execve transition (status=%#x code=%d)\n",
               er_st, WIFEXITED(er_st) ? WEXITSTATUS(er_st) : -1);
        goto cleanup_exec;
    }
    result = 0;

cleanup_exec:
    if (efd >= 0) close(efd);
    close(ep_ready[0]);
    if (!ep_go_sent) {
        kill(etarget, SIGKILL);
    } else if (write(ep_in[1], "\n", 1) != 1) {
        kill(etarget, SIGKILL);
    }
    close(ep_in[1]);
    int est = 0;
    if (waitpid(etarget, &est, 0) != etarget ||
        (ep_go_sent && (!WIFEXITED(est) || WEXITSTATUS(est) != 0))) {
        kill(etarget, SIGKILL);
        waitpid(etarget, &est, 0);
        if (result == 0) {
            result = 1;
        }
    }
    return result;
}

static int check_unprivileged_permissions(int *skipped_checks)
{
    if (geteuid() != 0) {
        printf("SKIP: unprivileged permission check requires root (euid=%ld)\n",
               (long)geteuid());
        if (skipped_checks) {
            ++(*skipped_checks);
        }
        return 0;
    }

    int result = 1;
    pid_t runner = fork();
    if (runner == 0) {
        /* Drop root privileges and re-enable dumpable=1 (setuid clears it). */
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(20);
        }
        int p[2];
        if (pipe(p) < 0) {
            _exit(21);
        }
        pid_t target = fork();
        if (target == 0) {
            close(p[1]);
            unsigned char b = 0;
            /* Phase 1: dumpable == 1 (default), block on read. */
            if (read(p[0], &b, 1) != 1) {
                _exit(22);
            }
            /* Phase 2: become non-dumpable, block on read again. */
            if (prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) < 0) {
                _exit(23);
            }
            if (read(p[0], &b, 1) != 1) {
                _exit(24);
            }
            _exit(0);
        }
        close(p[0]);
        if (target < 0) {
            _exit(25);
        }

        char path[64], line[256];
        snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)target);
        int fd = open(path, O_RDONLY);
        if (fd < 0) {
            kill(target, SIGKILL);
            waitpid(target, NULL, 0);
            _exit(26);
        }

        /* Same UID + dumpable == 1 must succeed. */
        ssize_t n = pread(fd, line, sizeof(line) - 1, 0);
        if (n <= 0) {
            close(fd);
            kill(target, SIGKILL);
            waitpid(target, NULL, 0);
            _exit(27);
        }

        /* Advance target to dumpable == 0 and wait until read returns EPERM. */
        if (write(p[1], "1", 1) != 1) {
            close(fd);
            kill(target, SIGKILL);
            waitpid(target, NULL, 0);
            _exit(28);
        }
        int saw_eperm = 0;
        for (int attempt = 0; attempt < 3000; ++attempt) {
            errno = 0;
            n = pread(fd, line, sizeof(line) - 1, 0);
            if (n == -1 && errno == EPERM) {
                saw_eperm = 1;
                break;
            }
            usleep(1000);
        }
        close(fd);
        /* Direct ptrace(2) syscalls must enforce the same policy without any parent-child bypass:
         * unprivileged parent -> same-UID child with dumpable == 0 MUST fail with EPERM. */
        int attach_denied = (ptrace(PTRACE_ATTACH, target, NULL, NULL) == -1 && errno == EPERM);
        int seize_denied = (ptrace(PTRACE_SEIZE, target, NULL, NULL) == -1 && errno == EPERM);
        if (write(p[1], "2", 1) != 1) {
            kill(target, SIGKILL);
        }
        close(p[1]);
        int st = 0;
        waitpid(target, &st, 0);
        if (!saw_eperm || !attach_denied || !seize_denied || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            _exit(29);
        }

        /* With dumpable == 1 and matching UID/GID, direct PTRACE_ATTACH and PTRACE_SEIZE
         * on separate children blocked in read() must succeed, detach cleanly, and
         * let the child complete its read without losing or corrupting the syscall. */
        int ap[2];
        if (pipe(ap) < 0) _exit(30);
        pid_t attach_child = fork();
        if (attach_child == 0) {
            close(ap[1]);
            unsigned char got = 0;
            ssize_t bn = 0;
            int be = 0;
            if (read_byte_eintr(ap[0], &got, &bn, &be) != 0) {
                fprintf(stderr, "attach_child read failed: n=%zd errno=%d\n", bn, be);
                _exit(bn == 0 ? 40 : 41);
            }
            if (got != 'a') {
                fprintf(stderr, "attach_child read mismatch: got=%#x\n", got);
                _exit(42);
            }
            _exit(0);
        }
        close(ap[0]);
        if (attach_child < 0) _exit(31);
        if (wait_for_blocked_read(attach_child) != 0 ||
            ptrace(PTRACE_ATTACH, attach_child, NULL, NULL) != 0 ||
            waitpid(attach_child, &st, 0) != attach_child || !WIFSTOPPED(st) ||
            ptrace(PTRACE_DETACH, attach_child, NULL, NULL) != 0) {
            fprintf(stderr, "attach_child ptrace failed: st=%#x errno=%d\n", st, errno);
            kill(attach_child, SIGKILL);
            waitpid(attach_child, NULL, 0);
            _exit(32);
        }
        if (write(ap[1], "a", 1) != 1) kill(attach_child, SIGKILL);
        close(ap[1]);
        if (waitpid(attach_child, &st, 0) != attach_child || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            fprintf(stderr, "attach_child exit failed: st=%#x exited=%d code=%d sig=%d\n",
                    st, WIFEXITED(st), WIFEXITED(st) ? WEXITSTATUS(st) : -1,
                    WIFSIGNALED(st) ? WTERMSIG(st) : 0);
            _exit(33);
        }

        int sp[2];
        if (pipe(sp) < 0) _exit(34);
        pid_t seize_child = fork();
        if (seize_child == 0) {
            close(sp[1]);
            unsigned char got = 0;
            /* No userspace EINTR retry loop: PTRACE_INTERRUPT + PTRACE_CONT /
             * PTRACE_DETACH with no delivered signal must transparently restart
             * the blocked read() without leaking a spurious EINTR. */
            errno = 0;
            ssize_t n = read(sp[0], &got, 1);
            if (n != 1) {
                fprintf(stderr, "seize_child read failed: n=%zd errno=%d\n", n, errno);
                _exit(n == 0 ? 40 : (errno == EINTR ? 43 : 41));
            }
            if (got != 's') {
                fprintf(stderr, "seize_child read mismatch: got=%#x\n", got);
                _exit(42);
            }
            _exit(0);
        }
        close(sp[0]);
        if (seize_child < 0) _exit(35);
        /* Exercise both PTRACE_INTERRUPT while blocked before seize (untraced at
         * syscall entry) and a second PTRACE_INTERRUPT after resuming with
         * PTRACE_CONT (already seized at syscall entry). */
        if (wait_for_blocked_read(seize_child) != 0 ||
            ptrace(PTRACE_SEIZE, seize_child, NULL, NULL) != 0 ||
            ptrace(PTRACE_INTERRUPT, seize_child, NULL, NULL) != 0 ||
            waitpid(seize_child, &st, 0) != seize_child ||
            !WIFSTOPPED(st) || ((st >> 16) != PTRACE_EVENT_STOP) ||
            ptrace(PTRACE_CONT, seize_child, NULL, NULL) != 0 ||
            wait_for_blocked_read(seize_child) != 0 ||
            ptrace(PTRACE_INTERRUPT, seize_child, NULL, NULL) != 0 ||
            waitpid(seize_child, &st, 0) != seize_child ||
            !WIFSTOPPED(st) || ((st >> 16) != PTRACE_EVENT_STOP) ||
            ptrace(PTRACE_DETACH, seize_child, NULL, NULL) != 0) {
            fprintf(stderr, "seize_child ptrace failed: st=%#x errno=%d\n", st, errno);
            kill(seize_child, SIGKILL);
            waitpid(seize_child, NULL, 0);
            _exit(36);
        }
        if (write(sp[1], "s", 1) != 1) kill(seize_child, SIGKILL);
        close(sp[1]);
        if (waitpid(seize_child, &st, 0) != seize_child || !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            fprintf(stderr, "seize_child exit failed: st=%#x exited=%d code=%d sig=%d stopped=%d\n",
                    st, WIFEXITED(st), WIFEXITED(st) ? WEXITSTATUS(st) : -1,
                    WIFSIGNALED(st) ? WTERMSIG(st) : 0, WIFSTOPPED(st));
            _exit(37);
        }
        _exit(0);
    }

    int status = 0;
    if (runner < 0 || waitpid(runner, &status, 0) != runner ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        int code = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
        printf("FAIL: unprivileged same-UID / ptrace check failed (stage=%s code=%d status=%#x)\n",
               unprivileged_runner_stage(code), code, status);
        return 1;
    }

    /* Cross-UID unprivileged check: UID 1001 cannot open or read UID 1000's /proc/<pid>/syscall. */
    int xp[2];
    if (pipe(xp) < 0) {
        return fail("create cross-uid pipe");
    }
    pid_t xtarget = fork();
    if (xtarget == 0) {
        close(xp[1]);
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(30);
        }
        unsigned char b = 0;
        _exit(read(xp[0], &b, 1) != 1);
    }
    close(xp[0]);
    if (xtarget < 0) {
        close(xp[1]);
        return fail("fork cross-uid target");
    }

    char xpath[64];
    snprintf(xpath, sizeof(xpath), "/proc/%ld/syscall", (long)xtarget);
    int xfd = open(xpath, O_RDONLY);
    if (xfd < 0) {
        fail("open cross-uid target syscall");
        goto cleanup_xtarget;
    }
    /* Wait until target has dropped to UID 1000 (reflected in /proc/<pid>/syscall st_uid). */
    for (int attempt = 0; attempt < 3000; ++attempt) {
        struct stat xst;
        if (stat(xpath, &xst) == 0 && xst.st_uid == 1000) {
            break;
        }
        usleep(1000);
    }
    pid_t xreader = fork();
    if (xreader == 0) {
        if (setgid(1001) < 0 || setuid(1001) < 0) {
            _exit(31);
        }
        char buf[64];
        int direct = open(xpath, O_RDONLY);
        if (direct >= 0 || errno != EACCES) {
            if (direct >= 0) close(direct);
            _exit(32);
        }
        if (!(pread(xfd, buf, sizeof(buf), 0) == -1 && errno == EPERM)) {
            _exit(33);
        }
        _exit(0);
    }
    close(xfd);
    if (xreader < 0 || waitpid(xreader, &status, 0) != xreader ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("FAIL: cross-UID check failed (status=%#x)\n", status);
    } else {
        result = 0;
    }

cleanup_xtarget:
    if (write(xp[1], "z", 1) != 1) {
        kill(xtarget, SIGKILL);
        result = 1;
    }
    close(xp[1]);
    if (waitpid(xtarget, &status, 0) != xtarget || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        kill(xtarget, SIGKILL);
        waitpid(xtarget, &status, 0);
        result = 1;
    }

    /* Per-TID capability check: target leader drops capabilities on setuid(1000), while its
     * worker thread sets PR_SET_KEEPCAPS=1 beforehand and retains permitted capabilities. An
     * unprivileged UID 1000 tracer must NOT bypass per-TID authorization by substituting leader
     * credentials when attaching/seizing the worker TID. */
    if (result == 0) {
        int tid_p[2] = { -1, -1 };
        int done_p[2] = { -1, -1 };
        if (pipe(tid_p) < 0 || pipe(done_p) < 0) {
            if (tid_p[0] >= 0) { close(tid_p[0]); close(tid_p[1]); }
            if (done_p[0] >= 0) { close(done_p[0]); close(done_p[1]); }
            return fail("create per-tid cred pipes");
        }
        pid_t mtarget = fork();
        if (mtarget == 0) {
            close(tid_p[0]);
            close(done_p[1]);
            struct thread_sync tsync = {
                .lock = PTHREAD_MUTEX_INITIALIZER,
                .ready = PTHREAD_COND_INITIALIZER,
                .done = PTHREAD_COND_INITIALIZER,
                .tid = 0,
                .should_exit = 0,
            };
            pthread_t wthr;
            if (pthread_create(&wthr, NULL, keepcaps_worker_main, &tsync) != 0) {
                _exit(40);
            }
            pthread_mutex_lock(&tsync.lock);
            while (tsync.tid == 0) {
                pthread_cond_wait(&tsync.ready, &tsync.lock);
            }
            pid_t wtid = tsync.tid;
            pthread_mutex_unlock(&tsync.lock);

            /* Transition process to UID 1000: leader clears permitted caps while worker
             * keeps permitted caps via PR_SET_KEEPCAPS=1. Re-enable dumpable=1. */
            if (setgid(1000) < 0 || setuid(1000) < 0 ||
                prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
                stop_worker(&tsync, wthr);
                _exit(41);
            }
            if (write(tid_p[1], &wtid, sizeof(wtid)) != (ssize_t)sizeof(wtid)) {
                stop_worker(&tsync, wthr);
                _exit(42);
            }
            close(tid_p[1]);
            int r = read_byte_eintr(done_p[0], NULL, NULL, NULL);
            stop_worker(&tsync, wthr);
            _exit(r == 0 ? 0 : 43);
        }
        close(tid_p[1]);
        close(done_p[0]);
        pid_t wtid = 0;
        int m_ok = (mtarget > 0 && read(tid_p[0], &wtid, sizeof(wtid)) == (ssize_t)sizeof(wtid) &&
                    wtid > 0 && wtid != mtarget);
        close(tid_p[0]);
        if (m_ok) {
            pid_t mtracer = fork();
            if (mtracer == 0) {
                close(done_p[1]);
                if (setgid(1000) < 0 || setuid(1000) < 0 ||
                    prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
                    _exit(44);
                }
                /* Worker TID retains capabilities missing from unprivileged tracer -> EPERM. */
                if (!(ptrace(PTRACE_ATTACH, wtid, NULL, NULL) == -1 && errno == EPERM)) {
                    _exit(45);
                }
                if (!(ptrace(PTRACE_SEIZE, wtid, NULL, NULL) == -1 && errno == EPERM)) {
                    _exit(46);
                }
                /* Leader dropped its capabilities -> PTRACE_ATTACH must succeed and detach cleanly. */
                int lst = 0;
                if (ptrace(PTRACE_ATTACH, mtarget, NULL, NULL) != 0 ||
                    waitpid(mtarget, &lst, 0) != mtarget || !WIFSTOPPED(lst) ||
                    ptrace(PTRACE_DETACH, mtarget, NULL, NULL) != 0) {
                    _exit(47);
                }
                _exit(0);
            }
            int tr_st = 0;
            if (mtracer < 0 || waitpid(mtracer, &tr_st, 0) != mtracer ||
                !WIFEXITED(tr_st) || WEXITSTATUS(tr_st) != 0) {
                printf("FAIL: per-TID ptrace cred check failed (status=%#x mtarget=%ld wtid=%ld)\n",
                       tr_st, (long)mtarget, (long)wtid);
                result = 1;
            }
        } else {
            printf("FAIL: failed to set up per-TID cred target (mtarget=%ld wtid=%ld)\n",
                   (long)mtarget, (long)wtid);
            result = 1;
        }
        if (mtarget > 0) {
            if (write(done_p[1], "d", 1) != 1) {
                kill(mtarget, SIGKILL);
                result = 1;
            }
            close(done_p[1]);
            if (waitpid(mtarget, &status, 0) != mtarget || !WIFEXITED(status) ||
                WEXITSTATUS(status) != 0) {
                kill(mtarget, SIGKILL);
                waitpid(mtarget, &status, 0);
                result = 1;
            }
        } else {
            close(done_p[1]);
        }
    }
    if (result == 0 && check_cached_record_context_invalidation() != 0) {
        result = 1;
    }
    return result;
}

static int check_syscall_snapshot(int *skipped_checks)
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

    int p1[2] = { -1, -1 };
    int p2[2] = { -1, -1 };
    unsigned char byte1 = 0, byte2 = 0;
    if (pipe(p1) < 0 || pipe(p2) < 0) {
        if (p1[0] >= 0) close(p1[0]);
        if (p1[1] >= 0) close(p1[1]);
        return fail("create snapshot test pipes");
    }
    int p1_rd = p1[0];
    int p2_rd = p2[0];

    pid_t child = fork();
    if (child == 0) {
        close(p1[1]);
        close(p2[1]);
        if (syscall(SYS_read, p1[0], &byte1, 1UL, 4UL, 5UL, 6UL) != 1) {
            _exit(1);
        }
        if (syscall(SYS_read, p2[0], &byte2, 1UL, 7UL, 8UL, 9UL) != 1) {
            _exit(2);
        }
        _exit(0);
    }
    close(p1[0]);
    close(p2[0]);
    if (child < 0) {
        close(p1[1]);
        close(p2[1]);
        return fail("fork snapshot target");
    }

    int result = 1;
    int p1_released = 0;
    char path[96];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)child);
    int fd1 = open(path, O_RDONLY);
    int fd2 = open(path, O_RDONLY);
    int fd1_dup = (fd1 >= 0) ? dup(fd1) : -1;
    if (fd1 < 0 || fd2 < 0 || fd1_dup < 0) {
        fail("open/dup child syscall snapshot");
        goto release_child;
    }

    ssize_t snap1_len = 0;
    if (wait_until_blocked_read(fd1, p1_rd, (unsigned long)&byte1, 4UL, 5UL, 6UL,
                                line, sizeof(line), &snap1_len) != 0) {
        printf("FAIL: child never entered first blocking read, last=%s\n", line);
        goto close_fds;
    }

    /* Cache prefix [0..4) on fd1; test dropped-privilege cached-tail EPERM on a separate open
     * description (fd_auth) because authorization failure invalidates that open's cached record. */
    char head[8], tail[256], combined[256];
    if (lseek(fd1, 0, SEEK_SET) != 0 || read(fd1, head, 4) != 4) {
        fail("cache prefix on fd1");
        goto close_fds;
    }
    if (geteuid() == 0) {
        int fd_auth = open(path, O_RDONLY);
        char head_auth[8];
        if (fd_auth < 0 || read(fd_auth, head_auth, 4) != 4) {
            if (fd_auth >= 0) close(fd_auth);
            fail("cache prefix on fd_auth");
            goto close_fds;
        }
        pid_t reader = fork();
        if (reader == 0) {
            if (setgid(65534) < 0 || setuid(65534) < 0) {
                _exit(1);
            }
            /* Direct non-zero continuation on cached tail must fail with EPERM. */
            char tmp[64];
            if (!(pread(fd_auth, tmp, sizeof(tmp), 4) == -1 && errno == EPERM)) {
                _exit(2);
            }
            if (!(read(fd_auth, tmp, sizeof(tmp)) == -1 && errno == EPERM)) {
                _exit(3);
            }
            _exit(0);
        }
        close(fd_auth);
        int rstatus = 0;
        if (reader < 0 || waitpid(reader, &rstatus, 0) != reader ||
            !WIFEXITED(rstatus) || WEXITSTATUS(rstatus) != 0) {
            printf("FAIL: cached tail exposed to dropped-privilege reader (status=%#x)\n", rstatus);
            goto close_fds;
        }
    } else {
        printf("SKIP: cached-tail dropped-privilege check requires root (euid=%ld)\n",
               (long)geteuid());
        if (skipped_checks) {
            ++(*skipped_checks);
        }
    }

    /*
     * Advance child to phase 2 (different blocked read) while fd1 still holds phase 1 cached
     * at read_pos == 4. Verify:
     *  - independent fd2 observes phase 2;
     *  - dup(fd1) continues reading phase 1's cached tail and hits EOF cleanly;
     *  - discontinuous pread on fd1 (offset 2 != read_pos) regenerates and sees phase 2!
     */
    if (write(p1[1], "x", 1) != 1) {
        fail("release child phase 1");
        goto close_fds;
    }
    p1_released = 1;
    char line2[256];
    ssize_t snap2_len = 0;
    if (wait_until_blocked_read(fd2, p2_rd, (unsigned long)&byte2, 7UL, 8UL, 9UL,
                                line2, sizeof(line2), &snap2_len) != 0) {
        printf("FAIL: independent fd2 did not observe phase 2 read, last=%s\n", line2);
        goto close_fds;
    }

    ssize_t n_dup = read(fd1_dup, tail, sizeof(tail) - 1);
    ssize_t n_eof = read(fd1, tail + (n_dup > 0 ? n_dup : 0), 1);
    if (n_dup <= 0 || n_eof != 0 || (size_t)(4 + n_dup) >= sizeof(combined)) {
        printf("FAIL: dup continuation failed n_dup=%zd n_eof=%zd\n", n_dup, n_eof);
        goto close_fds;
    }
    memcpy(combined, head, 4);
    memcpy(combined + 4, tail, (size_t)n_dup);
    combined[4 + n_dup] = '\0';
    if (strcmp(combined, line) != 0) {
        printf("FAIL: dup cached snapshot mismatch got=%s want=%s\n", combined, line);
        goto close_fds;
    }

    /* Discontinuous pread at offset 2 (read_pos is at EOF = snap1_len) must regenerate phase 2. */
    char jump[256];
    ssize_t n_jump = pread(fd1, jump, sizeof(jump) - 1, 2);
    if (n_jump <= 0) {
        fail("discontinuous pread on fd1");
        goto close_fds;
    }
    jump[n_jump] = '\0';
    if (snap2_len <= 2 || strcmp(jump, line2 + 2) != 0) {
        printf("FAIL: discontinuous pread returned stale snapshot got=%s want=%s\n",
               jump, line2 + 2);
        goto close_fds;
    }

    result = 0;

close_fds:
    if (fd1_dup >= 0) close(fd1_dup);
    if (fd2 >= 0) close(fd2);
    if (fd1 >= 0) close(fd1);
release_child:
    if (!p1_released && write(p1[1], "x", 1) != 1) {
        kill(child, SIGKILL);
        result = 1;
    }
    if (write(p2[1], "y", 1) != 1) {
        kill(child, SIGKILL);
        result = 1;
    }
    close(p1[1]);
    close(p2[1]);
    int status = 0;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        kill(child, SIGKILL);
        waitpid(child, &status, 0);
        result = fail("wait for snapshot target");
    }

    if (result == 0 && check_running_snapshot() != 0) {
        result = 1;
    }
    if (result == 0 && check_multithread_distinct_tid_snapshots() != 0) {
        result = 1;
    }
    if (result == 0 && check_ptrace_stop_register_consistency() != 0) {
        result = 1;
    }
    if (result == 0 && check_unprivileged_permissions(skipped_checks) != 0) {
        result = 1;
    }
    if (result == 0) {
        if (skipped_checks && *skipped_checks > 0) {
            puts("PASS: proc syscall snapshots (root-only permission checks skipped)");
        } else {
            puts("PASS: proc syscall snapshots and read permissions");
        }
    }
    return result;
}

int main(void)
{
    struct thread_sync sync = {
        .lock = PTHREAD_MUTEX_INITIALIZER,
        .ready = PTHREAD_COND_INITIALIZER,
        .done = PTHREAD_COND_INITIALIZER,
        .tid = 0,
        .should_exit = 0,
    };
    pthread_t worker;

    if (pthread_create(&worker, NULL, worker_main, &sync) != 0) {
        return fail("pthread_create");
    }

    pthread_mutex_lock(&sync.lock);
    while (sync.tid == 0) {
        pthread_cond_wait(&sync.ready, &sync.lock);
    }
    pid_t worker_tid = sync.tid;
    pthread_mutex_unlock(&sync.lock);

    int tgid = read_status_value(worker_tid, "Tgid");
    int pid = read_status_value(worker_tid, "Pid");
    if (tgid < 0 || pid < 0) {
        int saved_errno = errno;
        stop_worker(&sync, worker);
        errno = saved_errno;
        return fail("read /proc/self/task/<tid>/status");
    }

    stop_worker(&sync, worker);

    pid_t self_pid = getpid();
    if (tgid != self_pid || pid != worker_tid) {
        printf("FAIL: expected Tgid=%ld Pid=%ld, got Tgid=%d Pid=%d\n",
               (long)self_pid, (long)worker_tid, tgid, pid);
        return 1;
    }

    printf("PASS: /proc/self/task/%ld/status reports Tgid=%d Pid=%d\n",
           (long)worker_tid, tgid, pid);
    int skipped_checks = 0;
    if (check_syscall_snapshot(&skipped_checks) != 0) {
        return 1;
    }
    if (skipped_checks > 0) {
        printf("DONE: 2 pass, 0 fail, %d skip\n", skipped_checks);
    } else {
        puts("DONE: 2 pass, 0 fail");
    }
    return 0;
}
