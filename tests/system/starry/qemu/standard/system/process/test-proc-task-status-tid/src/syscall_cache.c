#define _GNU_SOURCE

#include "common.h"

#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int check_per_open_cache_dup_and_discontinuous_pread(int *skipped_checks)
{
    int p1[2] = { -1, -1 };
    int p2[2] = { -1, -1 };
    unsigned char byte1 = 0, byte2 = 0;
    if (pipe(p1) < 0 || pipe(p2) < 0) {
        close_pipe(p1);
        close_pipe(p2);
        return fail("create snapshot cache pipes");
    }
    int p1_rd = p1[0];
    int p2_rd = p2[0];

    pid_t child = fork();
    if (child == 0) {
        close_fd(&p1[1]);
        close_fd(&p2[1]);
        if (syscall(SYS_read, p1[0], &byte1, 1UL, 4UL, 5UL, 6UL) != 1) {
            _exit(1);
        }
        if (syscall(SYS_read, p2[0], &byte2, 1UL, 7UL, 8UL, 9UL) != 1) {
            _exit(2);
        }
        _exit(0);
    }
    close_fd(&p1[0]);
    close_fd(&p2[0]);
    if (child < 0) {
        close_pipe(p1);
        close_pipe(p2);
        return fail("fork snapshot cache target");
    }

    int result = 1;
    int p1_released = 0;
    int fd1 = -1, fd2 = -1, fd1_dup = -1;
    char path[96], line[256];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)child);
    fd1 = open(path, O_RDONLY);
    fd2 = open(path, O_RDONLY);
    fd1_dup = (fd1 >= 0) ? dup(fd1) : -1;
    if (fd1 < 0 || fd2 < 0 || fd1_dup < 0) {
        fail("open/dup child syscall snapshot");
        goto cleanup;
    }

    ssize_t snap1_len = 0;
    if (wait_until_blocked_read(fd1, p1_rd, (unsigned long)&byte1, 4UL, 5UL, 6UL,
                                line, sizeof(line), &snap1_len) != 0) {
        printf("FAIL: child never entered first blocking read, last=%s\n", line);
        goto cleanup;
    }

    char head[8], tail[256], combined[256];
    if (lseek(fd1, 0, SEEK_SET) != 0 || read(fd1, head, 4) != 4) {
        fail("cache prefix on fd1");
        goto cleanup;
    }

    if (geteuid() == 0) {
        int fd_auth = open(path, O_RDONLY);
        char head_auth[8];
        if (fd_auth < 0 || read(fd_auth, head_auth, 4) != 4) {
            close_fd(&fd_auth);
            fail("cache prefix on fd_auth");
            goto cleanup;
        }
        pid_t reader = fork();
        if (reader == 0) {
            close_fd(&fd1);
            close_fd(&fd2);
            close_fd(&fd1_dup);
            close_pipe(p1);
            close_pipe(p2);
            if (setgid(65534) < 0 || setuid(65534) < 0) {
                _exit(1);
            }
            char tmp[64];
            if (!(pread(fd_auth, tmp, sizeof(tmp), 4) == -1 && errno == EPERM)) {
                _exit(2);
            }
            if (!(read(fd_auth, tmp, sizeof(tmp)) == -1 && errno == EPERM)) {
                _exit(3);
            }
            _exit(0);
        }
        close_fd(&fd_auth);
        int rstatus = 0;
        if (reader < 0 || waitpid_bounded(reader, &rstatus, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
            !WIFEXITED(rstatus) || WEXITSTATUS(rstatus) != 0) {
            if (reader > 0) {
                kill_and_reap(reader, &rstatus);
            }
            printf("FAIL: cached tail exposed to dropped-privilege reader (status=%#x)\n", rstatus);
            goto cleanup;
        }
    } else {
        printf("SKIP: cached-tail dropped-privilege check requires root (euid=%ld)\n",
               (long)geteuid());
        if (skipped_checks != NULL) {
            ++(*skipped_checks);
        }
    }

    if (write(p1[1], "x", 1) != 1) {
        fail("release child phase 1");
        goto cleanup;
    }
    p1_released = 1;

    char line2[256];
    ssize_t snap2_len = 0;
    if (wait_until_blocked_read(fd2, p2_rd, (unsigned long)&byte2, 7UL, 8UL, 9UL,
                                line2, sizeof(line2), &snap2_len) != 0) {
        printf("FAIL: independent fd2 did not observe phase 2 read, last=%s\n", line2);
        goto cleanup;
    }

    ssize_t n_dup = read(fd1_dup, tail, sizeof(tail) - 1);
    ssize_t n_eof = read(fd1, tail + (n_dup > 0 ? n_dup : 0), 1);
    if (n_dup <= 0 || n_eof != 0 || (size_t)(4 + n_dup) >= sizeof(combined)) {
        printf("FAIL: dup continuation failed n_dup=%zd n_eof=%zd\n", n_dup, n_eof);
        goto cleanup;
    }
    memcpy(combined, head, 4);
    memcpy(combined + 4, tail, (size_t)n_dup);
    combined[4 + n_dup] = '\0';
    if (strcmp(combined, line) != 0) {
        printf("FAIL: dup cached snapshot mismatch got=%s want=%s\n", combined, line);
        goto cleanup;
    }

    char jump[256];
    ssize_t n_jump = pread(fd1, jump, sizeof(jump) - 1, 2);
    if (n_jump <= 0) {
        fail("discontinuous pread on fd1");
        goto cleanup;
    }
    jump[n_jump] = '\0';
    if (snap2_len <= 2 || strcmp(jump, line2 + 2) != 0) {
        printf("FAIL: discontinuous pread returned stale snapshot got=%s want=%s\n",
               jump, line2 + 2);
        goto cleanup;
    }

    result = 0;

cleanup:
    close_fd(&fd1_dup);
    close_fd(&fd2);
    close_fd(&fd1);
    if (!p1_released && write(p1[1], "x", 1) != 1) {
        kill(child, SIGKILL);
        result = 1;
    }
    if (write(p2[1], "y", 1) != 1) {
        kill(child, SIGKILL);
        result = 1;
    }
    close_pipe(p1);
    close_pipe(p2);
    int status = 0;
    if (waitpid_bounded(child, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        kill_and_reap(child, &status);
        result = fail("wait for snapshot cache target");
    }
    return result;
}

/* Verify that:
 * 1. On dumpable 0 -> 1, a cached prefix from dumpable=0 cannot continue at
 *    non-zero offset, nor splice with phase 2, while restarting at 0 succeeds.
 * 2. When a shared open description holding a cached prefix suffers an offset-0
 *    refresh failure (EPERM while dumpable=0), restoring privilege (dumpable=1)
 *    still rejects non-zero continuation (no prefix-A + tail-B splicing), and
 *    only a fresh read at offset 0 recovers phase 2. */
static int check_dumpable_transition_and_refresh_failure_invalidation(void)
{
    int p1[2] = { -1, -1 };
    int p2[2] = { -1, -1 };
    unsigned char b1 = 0, b2 = 0;
    if (pipe(p1) < 0 || pipe(p2) < 0) {
        close_pipe(p1);
        close_pipe(p2);
        return fail("create context-invalidation pipes");
    }
    int p1_rd = p1[0];
    int p2_rd = p2[0];

    pid_t target = fork();
    if (target == 0) {
        close_fd(&p1[1]);
        close_fd(&p2[1]);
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
    close_fd(&p1[0]);
    close_fd(&p2[0]);
    if (target < 0) {
        close_pipe(p1);
        close_pipe(p2);
        return fail("fork dumpable-transition target");
    }

    int result = 1;
    int p1_sent = 0;
    int fd_shared = -1, fd_refresh = -1, fd_probe = -1;
    char path[64], line[256];
    snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)target);
    fd_shared = open(path, O_RDONLY);
    fd_refresh = open(path, O_RDONLY);
    fd_probe = open(path, O_RDONLY);
    if (fd_shared < 0 || fd_refresh < 0 || fd_probe < 0) {
        fail("open dumpable-transition target syscall");
        goto cleanup;
    }

    if (wait_until_blocked_read(fd_probe, p1_rd, (unsigned long)&b1,
                                0x101UL, 0x102UL, 0x103UL, line, sizeof(line), NULL) != 0) {
        printf("FAIL: dumpable-transition target never entered phase 1, last=%s\n", line);
        goto cleanup;
    }
    char head[8];
    if (read(fd_shared, head, 4) != 4 || read(fd_refresh, head, 4) != 4) {
        fail("cache dumpable=0 prefix on shared fds");
        goto cleanup;
    }

    /* Trigger an offset-0 refresh denial on fd_refresh while target is still dumpable=0. */
    pid_t deny_refresh = fork();
    if (deny_refresh == 0) {
        close_fd(&fd_probe);
        close_fd(&fd_shared);
        close_pipe(p1);
        close_pipe(p2);
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(55);
        }
        char tmp[64];
        errno = 0;
        if (!(pread(fd_refresh, tmp, sizeof(tmp), 0) == -1 && errno == EPERM)) {
            _exit(56);
        }
        _exit(0);
    }
    int dr_st = 0;
    if (deny_refresh < 0 || waitpid_bounded(deny_refresh, &dr_st, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(dr_st) || WEXITSTATUS(dr_st) != 0) {
        if (deny_refresh > 0) {
            kill_and_reap(deny_refresh, &dr_st);
        }
        printf("FAIL: dumpable=0 offset-0 refresh denial failed (status=%#x)\n", dr_st);
        goto cleanup;
    }

    if (write(p1[1], "1", 1) != 1) {
        fail("advance dumpable-transition target to phase 2");
        goto cleanup;
    }
    p1_sent = 1;

    char phase2_line[256];
    if (wait_until_blocked_read(fd_probe, p2_rd, (unsigned long)&b2,
                                0x201UL, 0x202UL, 0x203UL, phase2_line, sizeof(phase2_line),
                                NULL) != 0) {
        printf("FAIL: dumpable-transition target never entered phase 2, last=%s\n", phase2_line);
        goto cleanup;
    }

    pid_t reader_b = fork();
    if (reader_b == 0) {
        close_fd(&fd_probe);
        close_pipe(p1);
        close_pipe(p2);
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(60);
        }
        char tmp[256];
        /* fd_shared: contiguous continuation and non-zero retry must both fail with EPERM. */
        errno = 0;
        if (!(read(fd_shared, tmp, sizeof(tmp) - 1) == -1 && errno == EPERM)) {
            _exit(61);
        }
        errno = 0;
        if (!(pread(fd_shared, tmp, sizeof(tmp) - 1, 4) == -1 && errno == EPERM)) {
            _exit(62);
        }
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

        /* fd_refresh: previously invalidated by offset-0 refresh EPERM; non-zero
         * continuation at offset 4 MUST fail rather than splicing phase 2! */
        errno = 0;
        if (!(read(fd_refresh, tmp, sizeof(tmp) - 1) == -1 && errno == EPERM)) {
            _exit(66);
        }
        errno = 0;
        if (!(pread(fd_refresh, tmp, sizeof(tmp) - 1, 4) == -1 && errno == EPERM)) {
            _exit(67);
        }
        if (lseek(fd_refresh, 0, SEEK_SET) != 0) {
            _exit(68);
        }
        n = read(fd_refresh, tmp, sizeof(tmp) - 1);
        if (n <= 0) {
            _exit(69);
        }
        tmp[n] = '\0';
        if (parse_syscall_line(tmp, &snap) != 0 || snap.is_running ||
            snap.nr != SYS_read || snap.args[3] != 0x201UL ||
            snap.args[4] != 0x202UL || snap.args[5] != 0x203UL) {
            _exit(70);
        }
        _exit(0);
    }
    int rb_st = 0;
    if (reader_b < 0 || waitpid_bounded(reader_b, &rb_st, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(rb_st) || WEXITSTATUS(rb_st) != 0) {
        if (reader_b > 0) {
            kill_and_reap(reader_b, &rb_st);
        }
        printf("FAIL: cached record survived dumpable/refresh invalidation (status=%#x code=%d)\n",
               rb_st, WIFEXITED(rb_st) ? WEXITSTATUS(rb_st) : -1);
        goto cleanup;
    }
    result = 0;

cleanup:
    close_fd(&fd_probe);
    close_fd(&fd_refresh);
    close_fd(&fd_shared);
    if (!p1_sent && write(p1[1], "1", 1) != 1) {
        kill(target, SIGKILL);
        result = 1;
    }
    if (write(p2[1], "2", 1) != 1) {
        kill(target, SIGKILL);
        result = 1;
    }
    close_pipe(p1);
    close_pipe(p2);
    int tst = 0;
    if (waitpid_bounded(target, &tst, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(tst) || WEXITSTATUS(tst) != 0) {
        kill_and_reap(target, &tst);
        result = 1;
    }
    return result;
}

static int check_execve_cache_invalidation(void)
{
    int ep_in[2] = { -1, -1 };
    int ep_ready[2] = { -1, -1 };
    if (pipe(ep_in) < 0 || pipe(ep_ready) < 0) {
        close_pipe(ep_in);
        close_pipe(ep_ready);
        return fail("create exec-invalidation pipes");
    }

    pid_t etarget = fork();
    if (etarget == 0) {
        close_fd(&ep_in[1]);
        close_fd(&ep_ready[0]);
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(70);
        }
        unsigned char go = 0;
        if (read_byte_eintr(ep_in[0], &go, NULL, NULL) != 0) {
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
    close_fd(&ep_in[0]);
    close_fd(&ep_ready[1]);
    if (etarget < 0) {
        close_pipe(ep_in);
        close_pipe(ep_ready);
        return fail("fork exec-transition target");
    }

    int result = 1;
    int ep_go_sent = 0;
    int efd = -1;
    char epath[64], line[256], head[8];
    snprintf(epath, sizeof(epath), "/proc/%ld/syscall", (long)etarget);
    efd = open(epath, O_RDONLY);
    if (efd < 0) {
        fail("open exec-transition target syscall");
        goto cleanup;
    }

    int ready_pre = 0;
    int64_t pre_deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
    for (;;) {
        struct stat est;
        struct parsed_syscall esnap;
        if (stat(epath, &est) == 0 && est.st_uid == 1000 &&
            read_syscall_snapshot_at0(efd, line, sizeof(line), &esnap) == 0 &&
            !esnap.is_running && esnap.nr == SYS_read) {
            ready_pre = 1;
            break;
        }
        if (monotonic_ms() >= pre_deadline) {
            break;
        }
        usleep(5000);
    }
    if (!ready_pre || lseek(efd, 0, SEEK_SET) != 0 || read(efd, head, 4) != 4) {
        fail("cache pre-exec prefix on efd");
        goto cleanup;
    }

    if (write(ep_in[1], "g", 1) != 1) {
        fail("trigger execve in etarget");
        goto cleanup;
    }
    ep_go_sent = 1;

    unsigned char ready_ch = 0;
    if (read_full_bounded(ep_ready[0], &ready_ch, 1, TEST_WAIT_TIMEOUT_MS) != 0 || ready_ch != 'R') {
        fail("wait for post-exec shell ready");
        goto cleanup;
    }

    pid_t ereader = fork();
    if (ereader == 0) {
        close_pipe(ep_in);
        close_pipe(ep_ready);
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
    if (ereader < 0 || waitpid_bounded(ereader, &er_st, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(er_st) || WEXITSTATUS(er_st) != 0) {
        if (ereader > 0) {
            kill_and_reap(ereader, &er_st);
        }
        printf("FAIL: cached record survived execve transition (status=%#x code=%d)\n",
               er_st, WIFEXITED(er_st) ? WEXITSTATUS(er_st) : -1);
        goto cleanup;
    }
    result = 0;

cleanup:
    close_fd(&efd);
    close_pipe(ep_ready);
    if (!ep_go_sent) {
        kill(etarget, SIGKILL);
    } else if (write(ep_in[1], "\n", 1) != 1) {
        kill(etarget, SIGKILL);
    }
    close_pipe(ep_in);
    int est = 0;
    if (waitpid_bounded(etarget, &est, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        (ep_go_sent && (!WIFEXITED(est) || WEXITSTATUS(est) != 0))) {
        kill_and_reap(etarget, &est);
        if (result == 0) {
            result = 1;
        }
    }
    return result;
}

int run_syscall_cache_checks(int *skipped_checks)
{
    test_set_stage("3a:per_open_cache_dup");
    if (check_per_open_cache_dup_and_discontinuous_pread(skipped_checks) != 0) {
        return 1;
    }
    if (geteuid() == 0) {
        test_set_stage("3b:dumpable_refresh_invalidation");
        if (check_dumpable_transition_and_refresh_failure_invalidation() != 0) {
            return 1;
        }
        test_set_stage("3c:execve_cache_invalidation");
        if (check_execve_cache_invalidation() != 0) {
            return 1;
        }
        puts("PASS: proc syscall per-open cache, invalidation, and anti-splicing");
    } else {
        printf("SKIP: dumpable/execve cache invalidation checks require root (euid=%ld)\n",
               (long)geteuid());
        if (skipped_checks != NULL) {
            ++(*skipped_checks);
        }
        puts("PASS: proc syscall per-open cache (root-only invalidation checks skipped)");
    }
    return 0;
}
