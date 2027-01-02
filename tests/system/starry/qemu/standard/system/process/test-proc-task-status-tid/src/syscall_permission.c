#define _GNU_SOURCE

#include "arch_regs.h"
#include "common.h"

#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/ptrace.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

/* Generic negative ptrace assertions (cross-UID nobody PTRACE_ATTACH EPERM,
 * invalid-PID PTRACE_ATTACH ESRCH, duplicate PTRACE_TRACEME EPERM) are covered
 * by registered LTP ptrace02 and ptrace03. This file covers only the unique
 * StarryOS /proc/<pid>/syscall and ptrace authorization scenarios not covered
 * by LTP: same-UID dumpable transitions, PTRACE_SEIZE + PTRACE_INTERRUPT
 * signal-free restart, cross-UID /proc/<pid>/syscall open/pread isolation, and
 * per-TID PR_SET_KEEPCAPS capability checks. */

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

static int check_same_uid_dumpable_attach_and_seize(void)
{
    pid_t runner = fork();
    if (runner == 0) {
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(20);
        }

        int p[2] = { -1, -1 };
        if (pipe(p) < 0) {
            _exit(21);
        }
        pid_t target = fork();
        if (target == 0) {
            close_fd(&p[1]);
            unsigned char b = 0;
            if (read_byte_eintr(p[0], &b, NULL, NULL) != 0) {
                _exit(22);
            }
            if (prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) < 0) {
                _exit(23);
            }
            if (read_byte_eintr(p[0], &b, NULL, NULL) != 0) {
                _exit(24);
            }
            _exit(0);
        }
        close_fd(&p[0]);
        if (target < 0) {
            close_pipe(p);
            _exit(25);
        }

        char path[64], line[256];
        snprintf(path, sizeof(path), "/proc/%ld/syscall", (long)target);
        int fd = open(path, O_RDONLY);
        if (fd < 0) {
            kill_and_reap(target, NULL);
            close_pipe(p);
            _exit(26);
        }

        /* Same UID + dumpable == 1 must succeed. */
        ssize_t n = pread(fd, line, sizeof(line) - 1, 0);
        if (n <= 0) {
            close_fd(&fd);
            kill_and_reap(target, NULL);
            close_pipe(p);
            _exit(27);
        }

        /* Transition target to dumpable == 0 and verify EPERM on syscall/ATTACH/SEIZE. */
        if (write(p[1], "1", 1) != 1) {
            close_fd(&fd);
            kill_and_reap(target, NULL);
            close_pipe(p);
            _exit(28);
        }
        int saw_eperm = 0;
        int64_t eperm_deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
        for (;;) {
            errno = 0;
            n = pread(fd, line, sizeof(line) - 1, 0);
            if (n == -1 && errno == EPERM) {
                saw_eperm = 1;
                break;
            }
            if (monotonic_ms() >= eperm_deadline) {
                break;
            }
            usleep(5000);
        }
        close_fd(&fd);
        int attach_denied = (ptrace(PTRACE_ATTACH, target, NULL, NULL) == -1 && errno == EPERM);
        int seize_denied = (ptrace(PTRACE_SEIZE, target, NULL, NULL) == -1 && errno == EPERM);
        if (write(p[1], "2", 1) != 1) {
            kill(target, SIGKILL);
        }
        close_pipe(p);
        int st = 0;
        if (waitpid_bounded(target, &st, 0, TEST_WAIT_TIMEOUT_MS) != 0) {
            kill_and_reap(target, &st);
        }
        if (!saw_eperm || !attach_denied || !seize_denied ||
            !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            _exit(29);
        }

        /* Same-UID dumpable == 1: PTRACE_ATTACH + PTRACE_DETACH on blocked read. */
        int ap[2] = { -1, -1 };
        if (pipe(ap) < 0) _exit(30);
        pid_t attach_child = fork();
        if (attach_child == 0) {
            close_fd(&ap[1]);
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
        close_fd(&ap[0]);
        if (attach_child < 0) {
            close_pipe(ap);
            _exit(31);
        }
        if (wait_for_blocked_read(attach_child) != 0 ||
            ptrace(PTRACE_ATTACH, attach_child, NULL, NULL) != 0 ||
            waitpid_bounded(attach_child, &st, 0, TEST_WAIT_TIMEOUT_MS) != 0 || !WIFSTOPPED(st) ||
            ptrace(PTRACE_DETACH, attach_child, NULL, NULL) != 0) {
            fprintf(stderr, "attach_child ptrace failed: st=%#x errno=%d\n", st, errno);
            kill_and_reap(attach_child, NULL);
            close_pipe(ap);
            _exit(32);
        }
        if (write(ap[1], "a", 1) != 1) kill(attach_child, SIGKILL);
        close_pipe(ap);
        if (waitpid_bounded(attach_child, &st, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
            !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            kill_and_reap(attach_child, &st);
            fprintf(stderr, "attach_child exit failed: st=%#x\n", st);
            _exit(33);
        }

        /* Same-UID dumpable == 1: PTRACE_SEIZE + double PTRACE_INTERRUPT signal-free restart. */
        int sp[2] = { -1, -1 };
        if (pipe(sp) < 0) _exit(34);
        pid_t seize_child = fork();
        if (seize_child == 0) {
            close_fd(&sp[1]);
            unsigned char got = 0;
            errno = 0;
            ssize_t r = read(sp[0], &got, 1);
            if (r != 1) {
                fprintf(stderr, "seize_child read failed: n=%zd errno=%d\n", r, errno);
                _exit(r == 0 ? 40 : (errno == EINTR ? 43 : 41));
            }
            if (got != 's') {
                fprintf(stderr, "seize_child read mismatch: got=%#x\n", got);
                _exit(42);
            }
            _exit(0);
        }
        close_fd(&sp[0]);
        if (seize_child < 0) {
            close_pipe(sp);
            _exit(35);
        }
        if (wait_for_blocked_read(seize_child) != 0 ||
            ptrace(PTRACE_SEIZE, seize_child, NULL, NULL) != 0 ||
            ptrace(PTRACE_INTERRUPT, seize_child, NULL, NULL) != 0 ||
            waitpid_bounded(seize_child, &st, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
            !WIFSTOPPED(st) || ((st >> 16) != TEST_PTRACE_EVENT_STOP) ||
            ptrace(PTRACE_CONT, seize_child, NULL, NULL) != 0 ||
            wait_for_blocked_read(seize_child) != 0 ||
            ptrace(PTRACE_INTERRUPT, seize_child, NULL, NULL) != 0 ||
            waitpid_bounded(seize_child, &st, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
            !WIFSTOPPED(st) || ((st >> 16) != TEST_PTRACE_EVENT_STOP) ||
            ptrace(PTRACE_DETACH, seize_child, NULL, NULL) != 0) {
            fprintf(stderr, "seize_child ptrace failed: st=%#x errno=%d\n", st, errno);
            kill_and_reap(seize_child, NULL);
            close_pipe(sp);
            _exit(36);
        }
        if (write(sp[1], "s", 1) != 1) kill(seize_child, SIGKILL);
        close_pipe(sp);
        if (waitpid_bounded(seize_child, &st, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
            !WIFEXITED(st) || WEXITSTATUS(st) != 0) {
            kill_and_reap(seize_child, &st);
            fprintf(stderr, "seize_child exit failed: st=%#x\n", st);
            _exit(37);
        }
        _exit(0);
    }

    int status = 0;
    if (runner < 0 || waitpid_bounded(runner, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        if (runner > 0) {
            kill_and_reap(runner, &status);
        }
        int code = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
        printf("FAIL: unprivileged same-UID / ptrace check failed (stage=%s code=%d status=%#x)\n",
               unprivileged_runner_stage(code), code, status);
        return 1;
    }
    return 0;
}

static int check_cross_uid_proc_syscall(void)
{
    int xp[2] = { -1, -1 };
    if (pipe(xp) < 0) {
        return fail("create cross-uid pipe");
    }
    pid_t xtarget = fork();
    if (xtarget == 0) {
        close_fd(&xp[1]);
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            _exit(30);
        }
        unsigned char b = 0;
        _exit(read_byte_eintr(xp[0], &b, NULL, NULL) != 0);
    }
    close_fd(&xp[0]);
    if (xtarget < 0) {
        close_pipe(xp);
        return fail("fork cross-uid target");
    }

    int result = 1;
    int xfd = -1;
    char xpath[64];
    snprintf(xpath, sizeof(xpath), "/proc/%ld/syscall", (long)xtarget);
    xfd = open(xpath, O_RDONLY);
    if (xfd < 0) {
        fail("open cross-uid target syscall");
        goto cleanup;
    }

    int owner_ready = 0;
    int64_t owner_deadline = monotonic_ms() + TEST_WAIT_TIMEOUT_MS;
    for (;;) {
        struct stat xst;
        if (stat(xpath, &xst) == 0 && xst.st_uid == 1000) {
            owner_ready = 1;
            break;
        }
        if (monotonic_ms() >= owner_deadline) {
            break;
        }
        usleep(5000);
    }
    if (!owner_ready) {
        fail("wait cross-uid target UID transition");
        goto cleanup;
    }

    pid_t xreader = fork();
    if (xreader == 0) {
        close_pipe(xp);
        if (setgid(1001) < 0 || setuid(1001) < 0) {
            _exit(31);
        }
        char buf[64];
        int direct = open(xpath, O_RDONLY);
        if (direct >= 0 || errno != EACCES) {
            close_fd(&direct);
            _exit(32);
        }
        if (!(pread(xfd, buf, sizeof(buf), 0) == -1 && errno == EPERM)) {
            _exit(33);
        }
        _exit(0);
    }
    close_fd(&xfd);

    int status = 0;
    if (xreader < 0 || waitpid_bounded(xreader, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        if (xreader > 0) {
            kill_and_reap(xreader, &status);
        }
        printf("FAIL: cross-UID /proc/<pid>/syscall check failed (status=%#x)\n", status);
    } else {
        result = 0;
    }

cleanup:
    close_fd(&xfd);
    if (write(xp[1], "z", 1) != 1) {
        kill(xtarget, SIGKILL);
        result = 1;
    }
    close_pipe(xp);
    int tst = 0;
    if (waitpid_bounded(xtarget, &tst, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
        !WIFEXITED(tst) || WEXITSTATUS(tst) != 0) {
        kill_and_reap(xtarget, &tst);
        result = 1;
    }
    return result;
}

static int check_per_tid_keepcaps_authorization(void)
{
    int tid_p[2] = { -1, -1 };
    int done_p[2] = { -1, -1 };
    if (pipe(tid_p) < 0 || pipe(done_p) < 0) {
        close_pipe(tid_p);
        close_pipe(done_p);
        return fail("create per-tid cred pipes");
    }

    pid_t mtarget = fork();
    if (mtarget == 0) {
        close_fd(&tid_p[0]);
        close_fd(&done_p[1]);
        struct thread_sync tsync;
        pthread_t wthr;
        pid_t wtid = 0;
        if (start_worker(&tsync, &wthr, keepcaps_worker_main, &wtid) != 0) {
            _exit(40);
        }
        if (setgid(1000) < 0 || setuid(1000) < 0 ||
            prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
            stop_worker(&tsync, wthr);
            _exit(41);
        }
        if (write(tid_p[1], &wtid, sizeof(wtid)) != (ssize_t)sizeof(wtid)) {
            stop_worker(&tsync, wthr);
            _exit(42);
        }
        close_fd(&tid_p[1]);
        int r = read_byte_eintr(done_p[0], NULL, NULL, NULL);
        stop_worker(&tsync, wthr);
        _exit(r == 0 ? 0 : 43);
    }
    close_fd(&tid_p[1]);
    close_fd(&done_p[0]);

    int result = 0;
    pid_t wtid = 0;
    int m_ok = (mtarget > 0 &&
                read_full_bounded(tid_p[0], &wtid, sizeof(wtid), TEST_WAIT_TIMEOUT_MS) == 0 &&
                wtid > 0 && wtid != mtarget);
    close_fd(&tid_p[0]);

    if (m_ok) {
        pid_t mtracer = fork();
        if (mtracer == 0) {
            close_pipe(done_p);
            if (setgid(1000) < 0 || setuid(1000) < 0 ||
                prctl(PR_SET_DUMPABLE, 1, 0, 0, 0) < 0) {
                _exit(44);
            }
            if (!(ptrace(PTRACE_ATTACH, wtid, NULL, NULL) == -1 && errno == EPERM)) {
                _exit(45);
            }
            if (!(ptrace(PTRACE_SEIZE, wtid, NULL, NULL) == -1 && errno == EPERM)) {
                _exit(46);
            }

            /* Establish PTRACE_SEIZE on the allowed leader mtarget, then prove
             * the unauthorized PR_SET_KEEPCAPS sibling wtid STILL cannot be
             * waited on (ECHILD), interrupted, or have its registers read or
             * written (ESRCH), while the authorized leader mtarget succeeds. */
            int lst = 0;
            int wst = 0;
            siginfo_t wsi;
            struct arch_user_regs regs;
            struct iovec iov = { .iov_base = &regs, .iov_len = sizeof(regs) };
            if (ptrace(PTRACE_SEIZE, mtarget, NULL, NULL) != 0) {
                _exit(47);
            }
            errno = 0;
            if (!(waitpid(wtid, &wst, __WALL | WNOHANG) == -1 && errno == ECHILD)) {
                _exit(59);
            }
            memset(&wsi, 0, sizeof(wsi));
            errno = 0;
            if (!(waitid(P_PID, (id_t)wtid, &wsi, WSTOPPED | WNOHANG | __WALL) == -1 &&
                  errno == ECHILD)) {
                _exit(60);
            }
            if (!(ptrace(PTRACE_INTERRUPT, wtid, NULL, NULL) == -1 && errno == ESRCH)) {
                _exit(48);
            }
            iov.iov_len = sizeof(regs);
            if (!(ptrace(PTRACE_GETREGSET, wtid, (void *)(uintptr_t)NT_PRSTATUS, &iov) == -1 &&
                  errno == ESRCH)) {
                _exit(49);
            }
            if (ptrace(PTRACE_INTERRUPT, mtarget, NULL, NULL) != 0 ||
                waitpid_bounded(mtarget, &lst, __WALL, TEST_WAIT_TIMEOUT_MS) != 0 ||
                !WIFSTOPPED(lst) || ((lst >> 16) != TEST_PTRACE_EVENT_STOP)) {
                _exit(50);
            }
            iov.iov_len = sizeof(regs);
            if (ptrace(PTRACE_GETREGSET, mtarget, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0) {
                _exit(51);
            }
            /* Even while mtarget is stopped, wtid must reject GETREGSET, SETREGSET,
             * waitpid, and waitid. */
            errno = 0;
            if (!(waitpid(wtid, &wst, __WALL | WNOHANG) == -1 && errno == ECHILD)) {
                _exit(61);
            }
            memset(&wsi, 0, sizeof(wsi));
            errno = 0;
            if (!(waitid(P_PID, (id_t)wtid, &wsi, WSTOPPED | WNOHANG | __WALL) == -1 &&
                  errno == ECHILD)) {
                _exit(62);
            }
            iov.iov_len = sizeof(regs);
            if (!(ptrace(PTRACE_GETREGSET, wtid, (void *)(uintptr_t)NT_PRSTATUS, &iov) == -1 &&
                  errno == ESRCH)) {
                _exit(52);
            }
            iov.iov_len = sizeof(regs);
            if (!(ptrace(PTRACE_SETREGSET, wtid, (void *)(uintptr_t)NT_PRSTATUS, &iov) == -1 &&
                  errno == ESRCH)) {
                _exit(53);
            }
            iov.iov_len = sizeof(regs);
            if (ptrace(PTRACE_SETREGSET, mtarget, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0 ||
                ptrace(PTRACE_CONT, mtarget, NULL, NULL) != 0) {
                _exit(54);
            }
            /* Verify waitid also works normally on the authorized leader mtarget. */
            memset(&wsi, 0, sizeof(wsi));
            if (ptrace(PTRACE_INTERRUPT, mtarget, NULL, NULL) != 0 ||
                waitid_bounded(P_PID, (id_t)mtarget, &wsi, WSTOPPED | __WALL,
                               TEST_WAIT_TIMEOUT_MS) != 0 ||
                wsi.si_pid != mtarget || wsi.si_code != CLD_TRAPPED ||
                ptrace(PTRACE_DETACH, mtarget, NULL, NULL) != 0) {
                _exit(63);
            }

            /* Also verify PTRACE_ATTACH on mtarget isolates wtid. */
            if (ptrace(PTRACE_ATTACH, mtarget, NULL, NULL) != 0 ||
                waitpid_bounded(mtarget, &lst, 0, TEST_WAIT_TIMEOUT_MS) != 0 || !WIFSTOPPED(lst)) {
                _exit(55);
            }
            iov.iov_len = sizeof(regs);
            if (!(ptrace(PTRACE_GETREGSET, wtid, (void *)(uintptr_t)NT_PRSTATUS, &iov) == -1 &&
                  errno == ESRCH)) {
                _exit(56);
            }
            iov.iov_len = sizeof(regs);
            if (!(ptrace(PTRACE_SETREGSET, wtid, (void *)(uintptr_t)NT_PRSTATUS, &iov) == -1 &&
                  errno == ESRCH)) {
                _exit(57);
            }
            iov.iov_len = sizeof(regs);
            if (ptrace(PTRACE_GETREGSET, mtarget, (void *)(uintptr_t)NT_PRSTATUS, &iov) != 0 ||
                ptrace(PTRACE_DETACH, mtarget, NULL, NULL) != 0) {
                _exit(58);
            }
            _exit(0);
        }
        int tr_st = 0;
        if (mtracer < 0 || waitpid_bounded(mtracer, &tr_st, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
            !WIFEXITED(tr_st) || WEXITSTATUS(tr_st) != 0) {
            if (mtracer > 0) {
                kill_and_reap(mtracer, &tr_st);
            }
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
        close_pipe(done_p);
        int status = 0;
        if (waitpid_bounded(mtarget, &status, 0, TEST_WAIT_TIMEOUT_MS) != 0 ||
            !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            kill_and_reap(mtarget, &status);
            result = 1;
        }
    } else {
        close_pipe(done_p);
    }
    return result;
}

int run_syscall_permission_checks(int *skipped_checks)
{
    if (geteuid() != 0) {
        printf("SKIP: unprivileged permission checks require root (euid=%ld)\n",
               (long)geteuid());
        if (skipped_checks != NULL) {
            ++(*skipped_checks);
        }
        return 0;
    }

    test_set_stage("4a:same_uid_dumpable_attach_seize");
    if (check_same_uid_dumpable_attach_and_seize() != 0) {
        return 1;
    }
    test_set_stage("4b:cross_uid_proc_syscall");
    if (check_cross_uid_proc_syscall() != 0) {
        return 1;
    }
    test_set_stage("4c:per_tid_keepcaps_authorization");
    if (check_per_tid_keepcaps_authorization() != 0) {
        return 1;
    }
    puts("PASS: proc syscall & ptrace permissions (dumpable, SEIZE restart, cross-UID, per-TID caps)");
    return 0;
}
