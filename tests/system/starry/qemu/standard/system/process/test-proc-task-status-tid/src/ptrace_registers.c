#define _GNU_SOURCE

#include "arch_regs.h"
#include "common.h"

#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ptrace.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

static int get_prstatus_regs(pid_t child, struct arch_user_regs *regs)
{
    struct iovec iov = { .iov_base = regs, .iov_len = sizeof(*regs) };
    return ptrace(PTRACE_GETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov);
}

static int set_prstatus_regs(pid_t child, struct arch_user_regs *regs)
{
    struct iovec iov = { .iov_base = regs, .iov_len = sizeof(*regs) };
    return ptrace(PTRACE_SETREGSET, child, (void *)(uintptr_t)NT_PRSTATUS, &iov);
}

static int verify_same_stop_entry_match(const struct arch_user_regs *regs,
                                        const struct parsed_syscall *snap,
                                        long want_nr,
                                        const unsigned long want_args[6])
{
    unsigned long reg_args[6];
    regs_get_syscall_args(regs, reg_args);
    if (!regs_check_entry_abi(regs)) {
        puts("FAIL: syscall entry ABI check failed (e.g. x86_64 rax != -ENOSYS)");
        return 1;
    }
    if (snap->is_running || snap->nr != want_nr || regs_get_syscall_nr(regs) != want_nr ||
        snap->sp != regs_get_sp(regs) || snap->pc != regs_get_pc(regs)) {
        printf("FAIL: entry stop nr/sp/pc mismatch: snap=(nr=%ld sp=%#lx pc=%#lx) regs=(nr=%ld sp=%#lx pc=%#lx)\n",
               snap->nr, snap->sp, snap->pc,
               regs_get_syscall_nr(regs), regs_get_sp(regs), regs_get_pc(regs));
        return 1;
    }
    for (int i = 0; i < 6; ++i) {
        if (snap->args[i] != want_args[i] || reg_args[i] != want_args[i]) {
            printf("FAIL: entry stop arg[%d] mismatch: snap=%#lx regs=%#lx want=%#lx\n",
                   i, snap->args[i], reg_args[i], want_args[i]);
            return 1;
        }
    }
    return 0;
}

static int verify_same_stop_exit_match(const struct arch_user_regs *regs,
                                       const struct parsed_syscall *snap,
                                       long want_nr,
                                       const unsigned long want_args[6])
{
    unsigned long reg_args[6];
    regs_get_syscall_args(regs, reg_args);
    if (snap->is_running || snap->nr != want_nr || regs_get_syscall_nr(regs) != want_nr ||
        snap->sp != regs_get_sp(regs) || snap->pc != regs_get_pc(regs)) {
        printf("FAIL: exit stop nr/sp/pc mismatch: snap=(nr=%ld sp=%#lx pc=%#lx) regs=(nr=%ld sp=%#lx pc=%#lx)\n",
               snap->nr, snap->sp, snap->pc,
               regs_get_syscall_nr(regs), regs_get_sp(regs), regs_get_pc(regs));
        return 1;
    }
    if (snap->args[0] != want_args[0]) {
        printf("FAIL: exit stop /proc/pid/syscall clobbered arg0: got=%#lx want=%#lx\n",
               snap->args[0], want_args[0]);
        return 1;
    }
    unsigned long regs_orig_a0 = 0;
    if (regs_get_exit_orig_arg0(regs, &regs_orig_a0) && regs_orig_a0 != want_args[0]) {
        printf("FAIL: exit stop GETREGSET orig_arg0 mismatch: got=%#lx want=%#lx\n",
               regs_orig_a0, want_args[0]);
        return 1;
    }
    for (int i = 1; i < 6; ++i) {
        if (snap->args[i] != want_args[i] || reg_args[i] != want_args[i]) {
            printf("FAIL: exit stop arg[%d] mismatch: snap=%#lx regs=%#lx want=%#lx\n",
                   i, snap->args[i], reg_args[i], want_args[i]);
            return 1;
        }
    }
    return 0;
}

static int step_to_syscall_entry(pid_t child, int fd, long target_nr, int require_arg0,
                                 unsigned long target_arg0, char *line, size_t line_sz,
                                 struct parsed_syscall *snap)
{
    int status = 0;
    for (int step = 0; step < 32; ++step) {
        if (ptrace(PTRACE_SYSCALL, child, NULL, NULL) != 0) {
            return fail("PTRACE_SYSCALL to entry stop");
        }
        if (waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 || !WIFSTOPPED(status)) {
            printf("FAIL: unexpected wait status waiting for syscall %ld entry: %#x\n",
                   target_nr, status);
            return 1;
        }
        if (WSTOPSIG(status) != (SIGTRAP | 0x80)) {
            continue;
        }
        if (read_syscall_snapshot_at0(fd, line, line_sz, snap) != 0 || snap->is_running) {
            printf("FAIL: invalid snapshot at syscall entry stop: %s\n", line);
            return 1;
        }
        if (snap->nr == target_nr && (!require_arg0 || snap->args[0] == target_arg0)) {
            return 0;
        }
        if (ptrace(PTRACE_SYSCALL, child, NULL, NULL) != 0 ||
            waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 || !WIFSTOPPED(status)) {
            return fail("advance past unrelated syscall exit");
        }
    }
    printf("FAIL: never observed syscall %ld entry stop\n", target_nr);
    return 1;
}

static int check_ptrace_regset_consistency(void)
{
    int result = 1;
    int fd = -1;
    int resume_pipe[2] = { -1, -1 };
    unsigned char resume_byte = 0;

    if (pipe(resume_pipe) < 0) {
        return fail("create ptrace post-resume pipe");
    }
    int resume_rd = resume_pipe[0];

    pid_t child = fork();
    if (child == 0) {
        close_fd(&resume_pipe[1]);
        if (ptrace(PTRACE_TRACEME, 0, NULL, NULL) != 0) {
            _exit(10);
        }
        if (raise(SIGSTOP) != 0) {
            _exit(11);
        }
        long close_res = syscall(SYS_close, 0x1234UL, 0x2222UL, 0x3333UL, 0x4444UL, 0x5555UL,
                                 0x6666UL);
        if (close_res != 0x4242L) {
            _exit(12);
        }
        long got = syscall(SYS_getpid, 1UL, 2UL, 3UL, 4UL, 5UL, 6UL);
        if (got <= 0) {
            _exit(13);
        }
        /* After PTRACE_CONT, block on a real syscall so the parent can verify
         * /proc/<pid>/syscall transitions cleanly off the ptrace stop state. */
        if (syscall(SYS_read, resume_pipe[0], &resume_byte, 1UL, 0x77UL, 0x88UL, 0x99UL) != 1 ||
            resume_byte != 'r') {
            _exit(14);
        }
        _exit(0);
    }
    close_fd(&resume_pipe[0]);
    if (child < 0) {
        close_pipe(resume_pipe);
        return fail("fork ptrace target");
    }

    int status = 0;
    if (waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 || !WIFSTOPPED(status) ||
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

    /* 1. Initial SIGSTOP: SP/PC match GETREGSET and SETREGSET is immediately visible. */
    struct arch_user_regs regs;
    if (get_prstatus_regs(child, &regs) != 0) {
        fail("PTRACE_GETREGSET at signal stop");
        goto kill_child;
    }
    struct parsed_syscall snap;
    if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running || snap.sp != regs_get_sp(&regs) || snap.pc != regs_get_pc(&regs)) {
        printf("FAIL: signal stop mismatch line=%s regs_sp=%#lx regs_pc=%#lx\n",
               line, regs_get_sp(&regs), regs_get_pc(&regs));
        goto kill_child;
    }

    unsigned long orig_sp = regs_get_sp(&regs);
    unsigned long modified_sp = orig_sp - 16;
    regs_set_sp(&regs, modified_sp);
    if (set_prstatus_regs(child, &regs) != 0) {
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
    if (set_prstatus_regs(child, &regs) != 0) {
        fail("restore SP at signal stop");
        goto kill_child;
    }

    /* 2. SYS_close entry stop: GETREGSET and /proc/pid/syscall must agree on nr,
     * all 6 args, SP, and PC for the exact same stop before and after patching arg4. */
    if (ptrace(PTRACE_SETOPTIONS, child, NULL, (void *)(uintptr_t)PTRACE_O_TRACESYSGOOD) != 0) {
        fail("PTRACE_SETOPTIONS TRACESYSGOOD");
        goto kill_child;
    }
    if (step_to_syscall_entry(child, fd, SYS_close, 1, 0x1234UL, line, sizeof(line), &snap) != 0) {
        goto kill_child;
    }
    if (get_prstatus_regs(child, &regs) != 0) {
        fail("PTRACE_GETREGSET at SYS_close entry");
        goto kill_child;
    }
    unsigned long close_args[6] = {
        0x1234UL, 0x2222UL, 0x3333UL, 0x4444UL, 0x5555UL, 0x6666UL,
    };
    if (verify_same_stop_entry_match(&regs, &snap, SYS_close, close_args) != 0) {
        goto kill_child;
    }

    const unsigned long patched_arg4 = 0x12345678UL;
    regs_set_arg4(&regs, patched_arg4);
    if (set_prstatus_regs(child, &regs) != 0) {
        fail("PTRACE_SETREGSET arg4 at SYS_close entry");
        goto kill_child;
    }
    close_args[4] = patched_arg4;
    if (get_prstatus_regs(child, &regs) != 0 ||
        read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        verify_same_stop_entry_match(&regs, &snap, SYS_close, close_args) != 0) {
        goto kill_child;
    }

    /* 3. SYS_close exit stop: nr and original arg0 (0x1234) survive retval and SETREGSET. */
    if (ptrace(PTRACE_SYSCALL, child, NULL, NULL) != 0 ||
        waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 || !WIFSTOPPED(status) ||
        WSTOPSIG(status) != (SIGTRAP | 0x80)) {
        printf("FAIL: expected SYS_close exit stop, status=%#x\n", status);
        goto kill_child;
    }
    if (get_prstatus_regs(child, &regs) != 0 ||
        read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        verify_same_stop_exit_match(&regs, &snap, SYS_close, close_args) != 0) {
        goto kill_child;
    }

    regs_set_retval(&regs, 0x4242UL);
    if (set_prstatus_regs(child, &regs) != 0) {
        fail("PTRACE_SETREGSET retval at SYS_close exit");
        goto kill_child;
    }
    if (get_prstatus_regs(child, &regs) != 0 ||
        read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        verify_same_stop_exit_match(&regs, &snap, SYS_close, close_args) != 0) {
        goto kill_child;
    }

    /* 4. SYS_getpid entry/exit stop (including x86_64 orig_rax rewrite). */
    if (step_to_syscall_entry(child, fd, SYS_getpid, 0, 0, line, sizeof(line), &snap) != 0) {
        goto kill_child;
    }
    if (get_prstatus_regs(child, &regs) != 0) {
        fail("PTRACE_GETREGSET at getpid entry");
        goto kill_child;
    }
    const unsigned long getpid_args[6] = { 1UL, 2UL, 3UL, 4UL, 5UL, 6UL };
    if (verify_same_stop_entry_match(&regs, &snap, SYS_getpid, getpid_args) != 0) {
        goto kill_child;
    }

    long expected_nr = SYS_getpid;
#if defined(__x86_64__)
    regs.orig_rax = (uint64_t)SYS_getppid;
    expected_nr = SYS_getppid;
    if (set_prstatus_regs(child, &regs) != 0) {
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
        waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 || !WIFSTOPPED(status) ||
        WSTOPSIG(status) != (SIGTRAP | 0x80)) {
        printf("FAIL: expected getpid exit stop, status=%#x\n", status);
        goto kill_child;
    }
    if (get_prstatus_regs(child, &regs) != 0 ||
        read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running || snap.nr != expected_nr || regs_get_syscall_nr(&regs) != expected_nr ||
        snap.sp != regs_get_sp(&regs) || snap.pc != regs_get_pc(&regs)) {
        printf("FAIL: getpid exit stop mismatch: line=%s want_nr=%ld\n", line, expected_nr);
        goto kill_child;
    }

    /* 5. Resume via PTRACE_CONT and observe the real post-resume blocked SYS_read. */
    if (ptrace(PTRACE_CONT, child, NULL, NULL) != 0) {
        fail("PTRACE_CONT after exit stop");
        goto kill_child;
    }
    if (wait_until_blocked_read(fd, resume_rd, (unsigned long)&resume_byte,
                                0x77UL, 0x88UL, 0x99UL, line, sizeof(line), NULL) != 0) {
        printf("FAIL: post-resume blocked SYS_read not observed, last=%s\n", line);
        goto kill_child;
    }
    if (write(resume_pipe[1], "r", 1) != 1) {
        fail("release post-resume blocked child");
        goto kill_child;
    }
    close_pipe(resume_pipe);

    if (waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("FAIL: ptrace target did not exit cleanly, status=%#x\n", status);
        goto kill_child;
    }

    puts("PASS: ptrace GETREGSET/SETREGSET consistency and post-resume blocked syscall");
    result = 0;
    goto cleanup;

kill_child:
    kill_and_reap(child, &status);
cleanup:
    close_fd(&fd);
    close_pipe(resume_pipe);
    return result;
}

static int check_entry_rewrite_survives_interrupt_restart(void)
{
    int result = 1;
    int fd = -1;
    int gate_pipe[2] = { -1, -1 };
    int pipe_a[2] = { -1, -1 };
    int pipe_b[2] = { -1, -1 };
    unsigned char got = 0;

    if (pipe(gate_pipe) < 0 || pipe(pipe_a) < 0 || pipe(pipe_b) < 0) {
        close_pipe(gate_pipe);
        close_pipe(pipe_a);
        close_pipe(pipe_b);
        return fail("create entry-rewrite restart pipes");
    }
    int pipe_a_rd = pipe_a[0];
    int pipe_b_rd = pipe_b[0];

    pid_t child = fork();
    if (child == 0) {
        close_fd(&gate_pipe[1]);
        close_fd(&pipe_a[1]);
        close_fd(&pipe_b[1]);
        unsigned char go = 0;
        if (read_byte_eintr(gate_pipe[0], &go, NULL, NULL) != 0) {
            _exit(20);
        }
        close_fd(&gate_pipe[0]);
        /* Intentionally invoke raw SYS_read on pipe_a[0] without user-space
         * EINTR retry: the tracer rewrites arg0 to pipe_b[0] at entry stop,
         * then interrupts with PTRACE_INTERRUPT and resumes signal-free.
         * Kernel restart must re-enter SYS_read on pipe_b[0] (not pipe_a[0]). */
        errno = 0;
        long n = syscall(SYS_read, (long)pipe_a[0], &got, 1UL, 0x51UL, 0x52UL, 0x53UL);
        if (n != 1 || got != 'B') {
            fprintf(stderr, "entry-rewrite restart child failed: n=%ld got=%#x errno=%d\n",
                    n, (unsigned)got, errno);
            _exit(21);
        }
        _exit(0);
    }
    close_fd(&gate_pipe[0]);
    close_fd(&pipe_a[0]);
    close_fd(&pipe_b[0]);
    if (child < 0) {
        close_pipe(gate_pipe);
        close_pipe(pipe_a);
        close_pipe(pipe_b);
        return fail("fork entry-rewrite restart child");
    }

    int status = 0;
    char path[64], line[256];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)child);
    fd = open(path, O_RDONLY);
    if (fd < 0) {
        fail("open entry-rewrite child /proc/<pid>/syscall");
        goto kill_child;
    }

    /* Seize while child is blocked on gate_pipe, stop with PTRACE_INTERRUPT,
     * release gate_pipe, then step to SYS_read(pipe_a_rd, ...). */
    if (wait_for_blocked_read(child) != 0 ||
        ptrace(PTRACE_SEIZE, child, NULL, (void *)(uintptr_t)PTRACE_O_TRACESYSGOOD) != 0 ||
        ptrace(PTRACE_INTERRUPT, child, NULL, NULL) != 0 ||
        waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || ((status >> 16) != TEST_PTRACE_EVENT_STOP)) {
        printf("FAIL: initial PTRACE_SEIZE+PTRACE_INTERRUPT failed (status=%#x errno=%d)\n",
               status, errno);
        goto kill_child;
    }
    if (write(gate_pipe[1], "g", 1) != 1) {
        fail("release entry-rewrite gate pipe");
        goto kill_child;
    }
    close_pipe(gate_pipe);

    struct parsed_syscall snap;
    if (step_to_syscall_entry(child, fd, SYS_read, 1, (unsigned long)pipe_a_rd,
                              line, sizeof(line), &snap) != 0) {
        goto kill_child;
    }

    /* Rewrite arg0 from pipe_a_rd to pipe_b_rd at the syscall-entry stop. */
    struct arch_user_regs regs;
    if (get_prstatus_regs(child, &regs) != 0) {
        fail("PTRACE_GETREGSET at SYS_read entry");
        goto kill_child;
    }
    regs_set_arg0(&regs, (unsigned long)pipe_b_rd);
    if (set_prstatus_regs(child, &regs) != 0) {
        fail("PTRACE_SETREGSET arg0 -> pipe_b at SYS_read entry");
        goto kill_child;
    }
    if (read_syscall_snapshot_at0(fd, line, sizeof(line), &snap) != 0 ||
        snap.is_running || snap.nr != SYS_read || snap.args[0] != (unsigned long)pipe_b_rd) {
        printf("FAIL: entry arg0 rewrite not visible: line=%s want_fd=%d\n", line, pipe_b_rd);
        goto kill_child;
    }

    /* Resume via PTRACE_CONT and confirm the first real block is on pipe_b_rd. */
    if (ptrace(PTRACE_CONT, child, NULL, NULL) != 0) {
        fail("PTRACE_CONT into rewritten SYS_read");
        goto kill_child;
    }
    if (wait_until_blocked_read(fd, pipe_b_rd, (unsigned long)&got,
                                0x51UL, 0x52UL, 0x53UL, line, sizeof(line), NULL) != 0) {
        printf("FAIL: first block did not land on pipe_b (want_fd=%d last=%s)\n", pipe_b_rd, line);
        goto kill_child;
    }

    /* Make pipe_a readable BEFORE interrupting: if kernel restart erroneously
     * restores pre-edit saved_a0 (pipe_a_rd), the child will immediately read
     * 'A' from pipe_a instead of staying blocked on pipe_b. */
    if (write(pipe_a[1], "A", 1) != 1) {
        fail("seed pipe_a sentinel byte");
        goto kill_child;
    }
    close_pipe(pipe_a);

    if (ptrace(PTRACE_INTERRUPT, child, NULL, NULL) != 0 ||
        waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || ((status >> 16) != TEST_PTRACE_EVENT_STOP)) {
        printf("FAIL: PTRACE_INTERRUPT on rewritten blocked SYS_read failed (status=%#x errno=%d)\n",
               status, errno);
        goto kill_child;
    }

    /* Signal-free resume must restart SYS_read with the edited arg0 (pipe_b_rd). */
    if (ptrace(PTRACE_CONT, child, NULL, NULL) != 0) {
        fail("signal-free PTRACE_CONT after PTRACE_INTERRUPT");
        goto kill_child;
    }
    if (wait_until_blocked_read(fd, pipe_b_rd, (unsigned long)&got,
                                0x51UL, 0x52UL, 0x53UL, line, sizeof(line), NULL) != 0) {
        printf("FAIL: restarted SYS_read did not remain blocked on pipe_b (want_fd=%d last=%s)\n",
               pipe_b_rd, line);
        goto kill_child;
    }

    /* Writing 'B' to pipe_b completes the restarted SYS_read and verifies the byte. */
    if (write(pipe_b[1], "B", 1) != 1) {
        fail("write 'B' to pipe_b");
        goto kill_child;
    }
    close_pipe(pipe_b);

    if (waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("FAIL: entry-rewrite restart child exited unexpectedly (status=%#x)\n", status);
        goto kill_child;
    }

    puts("PASS: entry SETREGSET arg0 rewrite survives PTRACE_INTERRUPT signal-free restart");
    result = 0;
    goto cleanup;

kill_child:
    kill_and_reap(child, &status);
cleanup:
    close_fd(&fd);
    close_pipe(gate_pipe);
    close_pipe(pipe_a);
    close_pipe(pipe_b);
    return result;
}

static volatile sig_atomic_t g_initial_stop_usr1 = 0;

static void initial_stop_usr1_handler(int sig)
{
    (void)sig;
    g_initial_stop_usr1 = 1;
}

/* Verify that a tracer-injected resume signal on a PTRACE_O_TRACEFORK child's
 * inherited initial SIGSTOP is delivered directly to the child without causing
 * a duplicate signal-delivery ptrace stop (matching Linux ptrace_signal). */
static int check_initial_ptrace_stop_resume_signal(void)
{
    int sig_p[2] = { -1, -1 };
    int result = 1;
    pid_t parent_child = -1;
    pid_t grandchild = -1;

    if (pipe(sig_p) < 0) {
        return fail("create initial-stop resume-signal pipe");
    }

    parent_child = fork();
    if (parent_child == 0) {
        close_fd(&sig_p[0]);
        g_initial_stop_usr1 = 0;
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_handler = initial_stop_usr1_handler;
        sigemptyset(&sa.sa_mask);
        if (sigaction(SIGUSR1, &sa, NULL) != 0) {
            _exit(30);
        }
        if (ptrace(PTRACE_TRACEME, 0, NULL, NULL) != 0 || raise(SIGSTOP) != 0) {
            _exit(31);
        }
        /* Use raw SYS_clone(SIGCHLD, ...) rather than libc fork() because musl
         * fork() masks all signals around clone(), which would legitimately
         * defer an injected SIGUSR1 until __restore_sigs(). */
        pid_t gc = (pid_t)syscall(SYS_clone, (unsigned long)SIGCHLD, 0UL, 0UL, 0UL, 0UL);
        if (gc < 0) {
            _exit(32);
        }
        if (gc == 0) {
            unsigned char marker = g_initial_stop_usr1 ? 'U' : 'N';
            ssize_t wn = write(sig_p[1], &marker, 1);
            close_fd(&sig_p[1]);
            syscall(SYS_exit_group, wn == 1 ? 0 : 33);
            for (;;) {}
        }
        close_fd(&sig_p[1]);
        int gst = 0;
        (void)waitpid(gc, &gst, 0);
        _exit(0);
    }
    close_fd(&sig_p[1]);
    if (parent_child < 0) {
        close_pipe(sig_p);
        return fail("fork initial-stop resume-signal parent");
    }

    int status = 0;
    if (waitpid_bounded(parent_child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || WSTOPSIG(status) != SIGSTOP) {
        printf("FAIL: expected parent_child initial SIGSTOP, status=%#x\n", status);
        goto cleanup;
    }
    if (ptrace(PTRACE_SETOPTIONS, parent_child, NULL, (void *)(uintptr_t)PTRACE_O_TRACEFORK) != 0 ||
        ptrace(PTRACE_CONT, parent_child, NULL, NULL) != 0) {
        fail("enable PTRACE_O_TRACEFORK");
        goto cleanup;
    }
    if (waitpid_bounded(parent_child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || ((status >> 16) != PTRACE_EVENT_FORK)) {
        printf("FAIL: expected PTRACE_EVENT_FORK, status=%#x\n", status);
        goto cleanup;
    }
    unsigned long gc_msg = 0;
    if (ptrace(PTRACE_GETEVENTMSG, parent_child, NULL, &gc_msg) != 0 || gc_msg == 0) {
        fail("PTRACE_GETEVENTMSG for forked grandchild");
        goto cleanup;
    }
    grandchild = (pid_t)gc_msg;

    int gstatus = 0;
    if (waitpid_bounded(grandchild, &gstatus, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(gstatus) || WSTOPSIG(gstatus) != SIGSTOP) {
        printf("FAIL: expected grandchild initial SIGSTOP, status=%#x\n", gstatus);
        goto cleanup;
    }
    if (ptrace(PTRACE_CONT, grandchild, NULL, (void *)(uintptr_t)SIGUSR1) != 0) {
        fail("PTRACE_CONT grandchild with SIGUSR1");
        goto cleanup;
    }

    unsigned char got_marker = 0;
    if (read_full_bounded(sig_p[0], &got_marker, 1, TEST_WAIT_TIMEOUT_MS) != 0 ||
        got_marker != 'U') {
        printf("FAIL: grandchild initial ptrace-stop dropped or stalled SIGUSR1 (got=%#x errno=%d)\n",
               (unsigned)got_marker, errno);
        goto cleanup;
    }
    if (waitpid_bounded(grandchild, &gstatus, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(gstatus) || WEXITSTATUS(gstatus) != 0) {
        printf("FAIL: grandchild unexpected exit status after SIGUSR1 resume: %#x\n", gstatus);
        goto cleanup;
    }
    grandchild = -1;

    if (ptrace(PTRACE_DETACH, parent_child, NULL, NULL) != 0 ||
        waitpid_bounded(parent_child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("FAIL: parent_child unexpected exit status: %#x\n", status);
        goto cleanup;
    }
    parent_child = -1;

    puts("PASS: initial ptrace-stop resume signal delivers SIGUSR1 without duplicate stop");
    result = 0;

cleanup:
    close_pipe(sig_p);
    if (grandchild > 0) {
        kill_and_reap(grandchild, NULL);
    }
    if (parent_child > 0) {
        kill_and_reap(parent_child, NULL);
    }
    return result;
}


struct shared_pc_args {
    int pipe_fd;
    int pad;
    int pid;
    int tid;
    unsigned char *buf;
    uint64_t out_val;
};

_Static_assert(offsetof(struct shared_pc_args, pipe_fd) == 0, "pipe_fd offset");
_Static_assert(offsetof(struct shared_pc_args, pid) == 8, "pid offset");
_Static_assert(offsetof(struct shared_pc_args, tid) == 12, "tid offset");
_Static_assert(offsetof(struct shared_pc_args, buf) == 16, "buf offset");
_Static_assert(offsetof(struct shared_pc_args, out_val) == 24, "out_val offset");
_Static_assert(SIGSTOP == 19, "SIGSTOP == 19");
_Static_assert(SIGUSR2 == 12, "SIGUSR2 == 12");

#if defined(__x86_64__)
_Static_assert(SYS_read == 0, "x86_64 SYS_read");
_Static_assert(SYS_exit == 60, "x86_64 SYS_exit");
_Static_assert(SYS_tgkill == 234, "x86_64 SYS_tgkill");
__asm__(
    ".text\n"
    ".p2align 4\n"
    ".globl shared_pc_thread_b_fn\n"
    "shared_pc_thread_b_fn:\n"
    "    movq %rdi, %rbx\n"
    "    xorq %r12, %r12\n"
    "    movl 8(%rbx), %edi\n"
    "    movl 12(%rbx), %esi\n"
    "    movl $19, %edx\n"
    "    movl $234, %eax\n"
    "    syscall\n"
    "    movl 0(%rbx), %edi\n"
    "    movq 16(%rbx), %rsi\n"
    "    movl $1, %edx\n"
    "    xorl %r10d, %r10d\n"
    "    xorl %r8d, %r8d\n"
    "    xorl %r9d, %r9d\n"
    "    xorl %eax, %eax\n"
    ".globl shared_pc_b_syscall\n"
    "shared_pc_b_syscall:\n"
    "    syscall\n"
    ".globl shared_pc_target_x\n"
    "shared_pc_target_x:\n"
    "    addq $0x42, %r12\n"
    ".globl shared_pc_after_x\n"
    "shared_pc_after_x:\n"
    "    addq $0x10, %r12\n"
    "    movq %r12, 24(%rbx)\n"
    "    movl 8(%rbx), %edi\n"
    "    movl 12(%rbx), %esi\n"
    "    movl $12, %edx\n"
    "    movl $234, %eax\n"
    "    syscall\n"
    "    xorl %edi, %edi\n"
    "    movl $60, %eax\n"
    "    syscall\n"
    ".globl shared_pc_thread_a_fn\n"
    "shared_pc_thread_a_fn:\n"
    "    movq %rdi, %rbx\n"
    "    xorq %r12, %r12\n"
    "    movl 8(%rbx), %edi\n"
    "    movl 12(%rbx), %esi\n"
    "    movl $19, %edx\n"
    "    movl $234, %eax\n"
    "    syscall\n"
    ".globl shared_pc_a_jump\n"
    "shared_pc_a_jump:\n"
    "    jmp shared_pc_target_x\n"
);
#elif defined(__aarch64__)
_Static_assert(SYS_read == 63, "aarch64 SYS_read");
_Static_assert(SYS_exit == 93, "aarch64 SYS_exit");
_Static_assert(SYS_tgkill == 131, "aarch64 SYS_tgkill");
__asm__(
    ".text\n"
    ".p2align 4\n"
    ".globl shared_pc_thread_b_fn\n"
    "shared_pc_thread_b_fn:\n"
    "    mov x20, x0\n"
    "    mov x19, #0\n"
    "    ldr w0, [x20, #8]\n"
    "    ldr w1, [x20, #12]\n"
    "    mov w2, #19\n"
    "    mov x8, #131\n"
    "    svc #0\n"
    "    ldr w0, [x20, #0]\n"
    "    ldr x1, [x20, #16]\n"
    "    mov x2, #1\n"
    "    mov x3, #0\n"
    "    mov x4, #0\n"
    "    mov x5, #0\n"
    "    mov x8, #63\n"
    ".globl shared_pc_b_syscall\n"
    "shared_pc_b_syscall:\n"
    "    svc #0\n"
    ".globl shared_pc_target_x\n"
    "shared_pc_target_x:\n"
    "    add x19, x19, #0x42\n"
    ".globl shared_pc_after_x\n"
    "shared_pc_after_x:\n"
    "    add x19, x19, #0x10\n"
    "    str x19, [x20, #24]\n"
    "    ldr w0, [x20, #8]\n"
    "    ldr w1, [x20, #12]\n"
    "    mov w2, #12\n"
    "    mov x8, #131\n"
    "    svc #0\n"
    "    mov x0, #0\n"
    "    mov x8, #93\n"
    "    svc #0\n"
    ".globl shared_pc_thread_a_fn\n"
    "shared_pc_thread_a_fn:\n"
    "    mov x20, x0\n"
    "    mov x19, #0\n"
    "    ldr w0, [x20, #8]\n"
    "    ldr w1, [x20, #12]\n"
    "    mov w2, #19\n"
    "    mov x8, #131\n"
    "    svc #0\n"
    ".globl shared_pc_a_jump\n"
    "shared_pc_a_jump:\n"
    "    b shared_pc_target_x\n"
);
#elif defined(__riscv)
_Static_assert(SYS_read == 63, "riscv64 SYS_read");
_Static_assert(SYS_exit == 93, "riscv64 SYS_exit");
_Static_assert(SYS_tgkill == 131, "riscv64 SYS_tgkill");
__asm__(
    ".text\n"
    ".option push\n"
    ".option norvc\n"
    ".p2align 4\n"
    ".globl shared_pc_thread_b_fn\n"
    "shared_pc_thread_b_fn:\n"
    "    mv s3, a0\n"
    "    li s2, 0\n"
    "    lw a0, 8(s3)\n"
    "    lw a1, 12(s3)\n"
    "    li a2, 19\n"
    "    li a7, 131\n"
    "    ecall\n"
    "    lw a0, 0(s3)\n"
    "    ld a1, 16(s3)\n"
    "    li a2, 1\n"
    "    li a3, 0\n"
    "    li a4, 0\n"
    "    li a5, 0\n"
    "    li a7, 63\n"
    ".globl shared_pc_b_syscall\n"
    "shared_pc_b_syscall:\n"
    "    ecall\n"
    ".globl shared_pc_target_x\n"
    "shared_pc_target_x:\n"
    "    addi s2, s2, 0x42\n"
    ".globl shared_pc_after_x\n"
    "shared_pc_after_x:\n"
    "    addi s2, s2, 0x10\n"
    "    sd s2, 24(s3)\n"
    "    lw a0, 8(s3)\n"
    "    lw a1, 12(s3)\n"
    "    li a2, 12\n"
    "    li a7, 131\n"
    "    ecall\n"
    "    li a0, 0\n"
    "    li a7, 93\n"
    "    ecall\n"
    ".globl shared_pc_thread_a_fn\n"
    "shared_pc_thread_a_fn:\n"
    "    mv s3, a0\n"
    "    li s2, 0\n"
    "    lw a0, 8(s3)\n"
    "    lw a1, 12(s3)\n"
    "    li a2, 19\n"
    "    li a7, 131\n"
    "    ecall\n"
    ".globl shared_pc_a_jump\n"
    "shared_pc_a_jump:\n"
    "    j shared_pc_target_x\n"
    ".option pop\n"
);
#elif defined(__loongarch__)
_Static_assert(SYS_read == 63, "loongarch64 SYS_read");
_Static_assert(SYS_exit == 93, "loongarch64 SYS_exit");
_Static_assert(SYS_tgkill == 131, "loongarch64 SYS_tgkill");
__asm__(
    ".text\n"
    ".p2align 4\n"
    ".globl shared_pc_thread_b_fn\n"
    "shared_pc_thread_b_fn:\n"
    "    move $s3, $a0\n"
    "    move $s2, $zero\n"
    "    ld.w $a0, $s3, 8\n"
    "    ld.w $a1, $s3, 12\n"
    "    addi.w $a2, $zero, 19\n"
    "    addi.w $a7, $zero, 131\n"
    "    syscall 0\n"
    "    ld.w $a0, $s3, 0\n"
    "    ld.d $a1, $s3, 16\n"
    "    addi.d $a2, $zero, 1\n"
    "    move $a3, $zero\n"
    "    move $a4, $zero\n"
    "    move $a5, $zero\n"
    "    addi.w $a7, $zero, 63\n"
    ".globl shared_pc_b_syscall\n"
    "shared_pc_b_syscall:\n"
    "    syscall 0\n"
    ".globl shared_pc_target_x\n"
    "shared_pc_target_x:\n"
    "    addi.d $s2, $s2, 0x42\n"
    ".globl shared_pc_after_x\n"
    "shared_pc_after_x:\n"
    "    addi.d $s2, $s2, 0x10\n"
    "    st.d $s2, $s3, 24\n"
    "    ld.w $a0, $s3, 8\n"
    "    ld.w $a1, $s3, 12\n"
    "    addi.w $a2, $zero, 12\n"
    "    addi.w $a7, $zero, 131\n"
    "    syscall 0\n"
    "    move $a0, $zero\n"
    "    addi.w $a7, $zero, 93\n"
    "    syscall 0\n"
    ".globl shared_pc_thread_a_fn\n"
    "shared_pc_thread_a_fn:\n"
    "    move $s3, $a0\n"
    "    move $s2, $zero\n"
    "    ld.w $a0, $s3, 8\n"
    "    ld.w $a1, $s3, 12\n"
    "    addi.w $a2, $zero, 19\n"
    "    addi.w $a7, $zero, 131\n"
    "    syscall 0\n"
    ".globl shared_pc_a_jump\n"
    "shared_pc_a_jump:\n"
    "    b shared_pc_target_x\n"
);
#endif

extern void shared_pc_thread_b_fn(struct shared_pc_args *args) __attribute__((noreturn));
extern void shared_pc_thread_a_fn(struct shared_pc_args *args) __attribute__((noreturn));
extern const char shared_pc_b_syscall[];
extern const char shared_pc_target_x[];
extern const char shared_pc_after_x[];
extern const char shared_pc_a_jump[];

static struct shared_pc_args g_shared_args_a;
static struct shared_pc_args g_shared_args_b;
static unsigned char g_shared_b_byte = 0;

static void *shared_pc_worker_b_start(void *arg)
{
    struct shared_pc_args *a = (struct shared_pc_args *)arg;
    a->pid = (int)getpid();
    a->tid = (int)raw_gettid();
    shared_pc_thread_b_fn(a);
}

static int step_thread_until_pc(pid_t tid, unsigned long target_pc, int max_steps,
                                struct arch_user_regs *out_regs, int *unsupported_eio)
{
    int status = 0;
    for (int i = 0; i < max_steps; ++i) {
        if (get_prstatus_regs(tid, out_regs) != 0) {
            return fail("GETREGSET while stepping to target PC");
        }
        if (regs_get_pc(out_regs) == target_pc) {
            return 0;
        }
        if (ptrace(PTRACE_SINGLESTEP, tid, NULL, NULL) != 0) {
            if (errno == EIO && unsupported_eio != NULL) {
                *unsupported_eio = 1;
                return 1;
            }
            return fail("PTRACE_SINGLESTEP toward target PC");
        }
        if (waitpid_bounded(tid, &status, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
            !WIFSTOPPED(status) || WSTOPSIG(status) != SIGTRAP) {
            printf("FAIL: expected SIGTRAP stepping tid=%d toward %#lx (status=%#x)\n",
                   (int)tid, target_pc, status);
            return 1;
        }
    }
    if (get_prstatus_regs(tid, out_regs) == 0 && regs_get_pc(out_regs) == target_pc) {
        return 0;
    }
    printf("FAIL: tid=%d did not reach target_pc=%#lx within %d steps (pc=%#lx)\n",
           (int)tid, target_pc, max_steps, regs_get_pc(out_regs));
    return 1;
}

/* Real-userspace multi-thread same-PC single-step test:
 * 1. Thread B steps onto `SYS_read(pipe_b)` so on software-breakpoint arches B
 *    plants a temporary breakpoint at `shared_pc_target_x` and blocks in kernel.
 * 2. Thread A steps via `shared_pc_a_jump` onto `shared_pc_target_x` and stops
 *    first while B remains stably blocked in `SYS_read`.
 * 3. Resuming A with `PTRACE_SINGLESTEP` at `shared_pc_target_x` executes the
 *    original instruction once (`val == 0x42`, `pc == shared_pc_after_x`).
 * 4. Rewinding A to `shared_pc_target_x` (`val == 0`) and resuming A with
 *    `PTRACE_CONT` executes `shared_pc_target_x` + `shared_pc_after_x` once
 *    (`val == 0x52`, reaches `SIGUSR2`) with ZERO duplicate `SIGTRAP`.
 * 5. Unblocking `pipe_b` lets B finish its step once at `shared_pc_target_x`
 *    (`val == 0`), and `PTRACE_CONT(B)` reaches `SIGUSR2` (`val == 0x52`) with
 *    the original instruction cleanly restored. */
static int check_shared_pc_singlestep_cont_and_step(void)
{
    int result = 1;
    int pipe_b[2] = { -1, -1 };
    int fd_b_syscall = -1;
    pid_t child = -1;
    pid_t tid_b = -1;
    int status = 0;
    int unsupported_eio = 0;

    if (pipe(pipe_b) < 0) {
        return fail("create shared-pc pipe_b");
    }
    int pipe_b_rd = pipe_b[0];

    child = fork();
    if (child == 0) {
        close_fd(&pipe_b[1]);
        if (ptrace(PTRACE_TRACEME, 0, NULL, NULL) != 0 || raise(SIGSTOP) != 0) {
            _exit(40);
        }
        g_shared_b_byte = 0;
        memset(&g_shared_args_a, 0, sizeof(g_shared_args_a));
        memset(&g_shared_args_b, 0, sizeof(g_shared_args_b));
        g_shared_args_b.pipe_fd = pipe_b_rd;
        g_shared_args_b.buf = &g_shared_b_byte;

        pthread_t th_b;
        if (pthread_create(&th_b, NULL, shared_pc_worker_b_start, &g_shared_args_b) != 0) {
            _exit(41);
        }
        g_shared_args_a.pid = (int)getpid();
        g_shared_args_a.tid = (int)raw_gettid();
        shared_pc_thread_a_fn(&g_shared_args_a);
    }
    close_fd(&pipe_b[0]);
    if (child < 0) {
        close_pipe(pipe_b);
        return fail("fork shared-pc singlestep child");
    }

    if (waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || WSTOPSIG(status) != SIGSTOP) {
        printf("FAIL: expected shared-pc child initial SIGSTOP, status=%#x\n", status);
        goto kill_child;
    }
    if (ptrace(PTRACE_SETOPTIONS, child, NULL, (void *)(uintptr_t)PTRACE_O_TRACECLONE) != 0 ||
        ptrace(PTRACE_CONT, child, NULL, NULL) != 0) {
        fail("enable PTRACE_O_TRACECLONE on shared-pc child");
        goto kill_child;
    }
    if (waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || ((status >> 16) != PTRACE_EVENT_CLONE)) {
        printf("FAIL: expected PTRACE_EVENT_CLONE from shared-pc child, status=%#x\n", status);
        goto kill_child;
    }
    unsigned long tid_b_msg = 0;
    if (ptrace(PTRACE_GETEVENTMSG, child, NULL, &tid_b_msg) != 0 || tid_b_msg == 0) {
        fail("PTRACE_GETEVENTMSG for shared-pc thread B");
        goto kill_child;
    }
    tid_b = (pid_t)tid_b_msg;

    /* Release thread B from its inherited initial clone SIGSTOP, then let both
     * threads stop deterministically at their explicit tgkill(SIGSTOP). */
    if (waitpid_bounded(tid_b, &status, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || WSTOPSIG(status) != SIGSTOP) {
        printf("FAIL: expected thread B initial clone SIGSTOP, status=%#x\n", status);
        goto kill_child;
    }
    if (ptrace(PTRACE_CONT, tid_b, NULL, NULL) != 0 ||
        ptrace(PTRACE_CONT, child, NULL, NULL) != 0) {
        fail("continue shared-pc threads to explicit SIGSTOP");
        goto kill_child;
    }
    if (waitpid_bounded(tid_b, &status, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || WSTOPSIG(status) != SIGSTOP) {
        printf("FAIL: expected thread B explicit SIGSTOP, status=%#x\n", status);
        goto kill_child;
    }
    if (waitpid_bounded(child, &status, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || WSTOPSIG(status) != SIGSTOP) {
        printf("FAIL: expected thread A explicit SIGSTOP, status=%#x\n", status);
        goto kill_child;
    }

    const unsigned long pc_b_syscall = (unsigned long)(uintptr_t)shared_pc_b_syscall;
    const unsigned long pc_target_x = (unsigned long)(uintptr_t)shared_pc_target_x;
    const unsigned long pc_after_x = (unsigned long)(uintptr_t)shared_pc_after_x;
    const unsigned long pc_a_jump = (unsigned long)(uintptr_t)shared_pc_a_jump;
    struct arch_user_regs regs_a;
    struct arch_user_regs regs_b;

    /* Advance B to `shared_pc_b_syscall`, then issue one PTRACE_SINGLESTEP so B
     * arms its temporary breakpoint at `shared_pc_target_x` and blocks inside
     * `SYS_read(pipe_b_rd)`. */
    if (step_thread_until_pc(tid_b, pc_b_syscall, 16, &regs_b, &unsupported_eio) != 0) {
        if (unsupported_eio) {
            puts("SKIP: PTRACE_SINGLESTEP unsupported (EIO) on this kernel/arch");
            result = 0;
        }
        goto kill_child;
    }
    if (ptrace(PTRACE_SINGLESTEP, tid_b, NULL, NULL) != 0) {
        fail("PTRACE_SINGLESTEP thread B into SYS_read");
        goto kill_child;
    }

    char path_b[128];
    snprintf(path_b, sizeof(path_b), "/proc/%d/task/%d/syscall", (int)child, (int)tid_b);
    fd_b_syscall = open(path_b, O_RDONLY);
    if (fd_b_syscall < 0) {
        fail("open /proc/<pid>/task/<tid_b>/syscall");
        goto kill_child;
    }
    char line[256];
    if (wait_until_blocked_read(fd_b_syscall, pipe_b_rd, (unsigned long)(uintptr_t)&g_shared_b_byte,
                                0UL, 0UL, 0UL, line, sizeof(line), NULL) != 0) {
        printf("FAIL: thread B did not block in SYS_read while single-stepping (last=%s)\n", line);
        goto kill_child;
    }

    /* Advance A to `shared_pc_a_jump` then step onto `shared_pc_target_x` while
     * B stays frozen blocked in `SYS_read`. */
    if (step_thread_until_pc(child, pc_a_jump, 8, &regs_a, NULL) != 0 ||
        step_thread_until_pc(child, pc_target_x, 4, &regs_a, NULL) != 0) {
        goto kill_child;
    }
    if (regs_get_step_val(&regs_a) != 0) {
        printf("FAIL: thread A step_val before target_x expected 0, got %#lx\n",
               regs_get_step_val(&regs_a));
        goto kill_child;
    }

    /* Phase 1: PTRACE_SINGLESTEP(A) at `shared_pc_target_x` while B stays armed. */
    if (ptrace(PTRACE_SINGLESTEP, child, NULL, NULL) != 0) {
        fail("PTRACE_SINGLESTEP thread A at shared target_x");
        goto kill_child;
    }
    if (waitpid_bounded(child, &status, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || WSTOPSIG(status) != SIGTRAP) {
        printf("FAIL: expected SIGTRAP after stepping A at shared target_x, status=%#x\n", status);
        goto kill_child;
    }
    if (get_prstatus_regs(child, &regs_a) != 0) {
        fail("GETREGSET A after shared target_x singlestep");
        goto kill_child;
    }
    if (regs_get_pc(&regs_a) != pc_after_x || regs_get_step_val(&regs_a) != 0x42UL) {
        printf("FAIL: A singlestep at shared target_x bad state: pc=%#lx (want %#lx) val=%#lx (want 0x42)\n",
               regs_get_pc(&regs_a), pc_after_x, regs_get_step_val(&regs_a));
        goto kill_child;
    }

    /* Phase 2: Rewind A to `shared_pc_target_x` (val=0) and PTRACE_CONT(A) while
     * B stays armed. A must execute `target_x` (+0x42) and `after_x` (+0x10)
     * once and reach `SIGUSR2` with val == 0x52 and ZERO duplicate SIGTRAP. */
    regs_set_pc(&regs_a, pc_target_x);
    regs_set_step_val(&regs_a, 0UL);
    if (set_prstatus_regs(child, &regs_a) != 0 ||
        ptrace(PTRACE_CONT, child, NULL, NULL) != 0) {
        fail("rewind and PTRACE_CONT thread A at shared target_x");
        goto kill_child;
    }
    if (waitpid_bounded(child, &status, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || WSTOPSIG(status) != SIGUSR2) {
        printf("FAIL: PTRACE_CONT(A) at shared target_x did not reach SIGUSR2 (status=%#x sig=%d)\n",
               status, WIFSTOPPED(status) ? WSTOPSIG(status) : -1);
        goto kill_child;
    }
    if (get_prstatus_regs(child, &regs_a) != 0 || regs_get_step_val(&regs_a) != 0x52UL) {
        printf("FAIL: thread A post-CONT step_val=%#lx (want 0x52)\n", regs_get_step_val(&regs_a));
        goto kill_child;
    }

    /* Phase 3: Unblock thread B. B must still complete its original single-step
     * once at `shared_pc_target_x` (val == 0), and then `PTRACE_CONT(B)` must
     * execute `target_x` + `after_x` cleanly (reaches `SIGUSR2`, val == 0x52,
     * confirming original instruction restoration). */
    if (write(pipe_b[1], "B", 1) != 1) {
        fail("unblock thread B SYS_read");
        goto kill_child;
    }
    if (waitpid_bounded(tid_b, &status, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || WSTOPSIG(status) != SIGTRAP) {
        printf("FAIL: expected thread B single-step SIGTRAP after read unblock, status=%#x\n", status);
        goto kill_child;
    }
    if (get_prstatus_regs(tid_b, &regs_b) != 0 ||
        regs_get_pc(&regs_b) != pc_target_x || regs_get_step_val(&regs_b) != 0UL) {
        printf("FAIL: thread B single-step stop bad state: pc=%#lx (want %#lx) val=%#lx (want 0)\n",
               regs_get_pc(&regs_b), pc_target_x, regs_get_step_val(&regs_b));
        goto kill_child;
    }
    if (ptrace(PTRACE_CONT, tid_b, NULL, NULL) != 0) {
        fail("PTRACE_CONT thread B after completing step");
        goto kill_child;
    }
    if (waitpid_bounded(tid_b, &status, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFSTOPPED(status) || WSTOPSIG(status) != SIGUSR2) {
        printf("FAIL: PTRACE_CONT(B) after restore did not reach SIGUSR2 (status=%#x sig=%d)\n",
               status, WIFSTOPPED(status) ? WSTOPSIG(status) : -1);
        goto kill_child;
    }
    if (get_prstatus_regs(tid_b, &regs_b) != 0 || regs_get_step_val(&regs_b) != 0x52UL) {
        printf("FAIL: thread B post-CONT step_val=%#lx (want 0x52)\n", regs_get_step_val(&regs_b));
        goto kill_child;
    }

    /* Resume B then A without delivering SIGUSR2 so both exit cleanly with 0.
     * On Linux a ptraced non-leader thread reaps via waitpid(__WALL); on
     * Starry an exiting CLONE_THREAD sub-thread auto-reaps and returns ECHILD. */
    if (ptrace(PTRACE_CONT, tid_b, NULL, NULL) != 0) {
        fail("PTRACE_CONT thread B to exit");
        goto kill_child;
    }
    {
        int b_status = 0;
        int b_rc = waitpid_bounded(tid_b, &b_status, __WALL, TEST_WAIT_TIMEOUT_MS);
        if (b_rc == 0) {
            if (!WIFEXITED(b_status) || WEXITSTATUS(b_status) != 0) {
                printf("FAIL: thread B unexpected exit status=%#x\n", b_status);
                goto kill_child;
            }
        } else if (errno != ECHILD) {
            printf("FAIL: waiting for thread B exit failed (errno=%d)\n", errno);
            goto kill_child;
        }
    }
    tid_b = -1;
    if (ptrace(PTRACE_CONT, child, NULL, NULL) != 0 ||
        waitpid_bounded(child, &status, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("FAIL: thread A did not exit cleanly (status=%#x)\n", status);
        goto kill_child;
    }
    child = -1;

    puts("PASS: multi-thread shared-PC PTRACE_SINGLESTEP and PTRACE_CONT preserve original instruction and peer breakpoint");
    result = 0;
    goto cleanup;

kill_child:
    if (child > 0) {
        kill_and_reap(child, NULL);
    }
    if (tid_b > 0) {
        (void)waitpid_bounded(tid_b, NULL, __WALL, 500);
    }
cleanup:
    close_fd(&fd_b_syscall);
    close_pipe(pipe_b);
    return result;
}

int run_ptrace_register_checks(void)
{
    test_set_stage("5a:ptrace_regset_consistency");
    if (check_ptrace_regset_consistency() != 0) {
        return 1;
    }
    test_set_stage("5b:entry_rewrite_interrupt_restart");
    if (check_entry_rewrite_survives_interrupt_restart() != 0) {
        return 1;
    }
    test_set_stage("5c:initial_ptrace_stop_resume_signal");
    if (check_initial_ptrace_stop_resume_signal() != 0) {
        return 1;
    }
    test_set_stage("5d:shared_pc_singlestep_cont_and_step");
    if (check_shared_pc_singlestep_cont_and_step() != 0) {
        return 1;
    }
    return 0;
}
