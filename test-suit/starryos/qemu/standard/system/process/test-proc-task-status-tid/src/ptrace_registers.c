#define _GNU_SOURCE

#include "arch_regs.h"
#include "common.h"

#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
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

int run_ptrace_register_checks(void)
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
