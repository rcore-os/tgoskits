/*
 * test-dynamic-fd-table.c — dynamic file descriptor tables.
 *
 * Covers the descriptor table numbers that only exist once the table can grow
 * past the legacy 1024 ceiling: raising RLIMIT_NOFILE, installing and querying
 * high descriptors, RLIMIT boundary errors, /proc/self/fd visibility of high
 * descriptors, private close_range, close_range(CLOSE_RANGE_UNSHARE) and
 * close_range(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) over a table shared
 * with CLONE_FILES, unshare(CLONE_FILES), and execve from a shared table
 * (CLOEXEC collection plus unbinding from the parent's table). Ordinary
 * dup/close_range error handling stays with LTP.
 */
#define _GNU_SOURCE
#include "test_framework.h"
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef CLOSE_RANGE_UNSHARE
#define CLOSE_RANGE_UNSHARE (1U << 1)
#endif
#ifndef CLOSE_RANGE_CLOEXEC
#define CLOSE_RANGE_CLOEXEC (1U << 2)
#endif

#define CHILD_STACK (64 * 1024)
#define DEFAULT_NOFILE_SOFT 1024UL
#define DEFAULT_NOFILE_HARD 4096UL
#define NR_OPEN_LIMIT 1048576UL
#define HIGH_FD 1500
#define RANGE_FIRST 20
#define RANGE_LAST 25
#define SHARED_FD 30
#define UNSHARE_FD 70
#define EXEC_KEPT_FD 80
#define EXEC_CLOEXEC_FD 81
#define CLOEXEC_FIRST 50
#define CLOEXEC_LAST 55
#define CLOEXEC_EXEC_KEPT 85

static long raw_close_range(unsigned int first, unsigned int last,
                            unsigned int flags) {
    return syscall(SYS_close_range, first, last, flags);
}

static int raw_dup3(int old_fd, int new_fd, int flags) {
    return (int)syscall(SYS_dup3, old_fd, new_fd, flags);
}

static int proc_fd_listed(int fd) {
    DIR *dir = opendir("/proc/self/fd");
    if (dir == NULL) {
        return 0;
    }
    char wanted[16];
    snprintf(wanted, sizeof(wanted), "%d", fd);
    int found = 0;
    struct dirent *entry;
    while ((entry = readdir(dir)) != NULL) {
        if (strcmp(entry->d_name, wanted) == 0) {
            found = 1;
            break;
        }
    }
    closedir(dir);
    return found;
}

static int wait_probe_child(pid_t child, int report_fd) {
    char result = 0;
    ssize_t got = read(report_fd, &result, 1);
    int status = 0;
    if (waitpid(child, &status, 0) != child) {
        return 0;
    }
    return got == 1 && result == 'Y' && WIFEXITED(status) &&
           WEXITSTATUS(status) == 0;
}

/* ─── RLIMIT_NOFILE, high descriptors, /proc/self/fd ─────────────── */

static void test_unprivileged_nofile(void) {
    pid_t child = fork();
    CHECK(child >= 0, "fork an unprivileged limit probe");
    if (child < 0) {
        return;
    }
    if (child == 0) {
        int failures = __fail;
        int dropped = setuid(65534) == 0 && geteuid() == 65534;
        CHECK(dropped, "drop root privileges in the limit probe");
        if (!dropped) {
            _exit(1);
        }

        struct rlimit raised = {DEFAULT_NOFILE_HARD, DEFAULT_NOFILE_HARD};
        CHECK(syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, &raised, NULL) == 0,
              "an unprivileged process can raise the soft limit to its hard limit");

        struct rlimit invalid_soft = {DEFAULT_NOFILE_HARD + 1, DEFAULT_NOFILE_HARD};
        errno = 0;
        CHECK(syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, &invalid_soft, NULL) == -1 &&
                  errno == EINVAL,
              "a soft limit above the hard limit is EINVAL");

        struct rlimit higher_hard = {DEFAULT_NOFILE_HARD + 1, DEFAULT_NOFILE_HARD + 1};
        errno = 0;
        CHECK(syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, &higher_hard, NULL) == -1 &&
                  errno == EPERM,
              "an unprivileged process cannot raise the hard limit below nr_open");

        struct rlimit current;
        CHECK(syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, NULL, &current) == 0 &&
                  current.rlim_cur == DEFAULT_NOFILE_HARD &&
                  current.rlim_max == DEFAULT_NOFILE_HARD,
              "rejected updates leave the raised soft limit and the hard limit intact");
        _exit(__fail == failures ? 0 : 1);
    }

    int status = 0;
    CHECK(waitpid(child, &status, 0) == child &&
              WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "the unprivileged limit probe passed");
}

static void test_limits_and_high_fds(void) {
    struct rlimit limit;
    CHECK(getrlimit(RLIMIT_NOFILE, &limit) == 0, "read RLIMIT_NOFILE");
    CHECK(limit.rlim_cur == DEFAULT_NOFILE_SOFT &&
              limit.rlim_max == DEFAULT_NOFILE_HARD,
          "default RLIMIT_NOFILE is soft 1024 and hard 4096");
    test_unprivileged_nofile();

    /* Prove that this caller can raise the hard limit, so EPERM above
     * nr_open cannot be explained by missing privilege. */
    struct rlimit at_nr_open = {DEFAULT_NOFILE_SOFT, NR_OPEN_LIMIT};
    CHECK(setrlimit(RLIMIT_NOFILE, &at_nr_open) == 0,
          "a privileged process can set the hard limit to nr_open");
    struct rlimit over_nr_open = {NR_OPEN_LIMIT + 1, NR_OPEN_LIMIT + 1};
    errno = 0;
    CHECK(setrlimit(RLIMIT_NOFILE, &over_nr_open) == -1 && errno == EPERM,
          "a hard RLIMIT_NOFILE above nr_open is EPERM");
    CHECK(getrlimit(RLIMIT_NOFILE, &limit) == 0 &&
              limit.rlim_cur == DEFAULT_NOFILE_SOFT &&
              limit.rlim_max == NR_OPEN_LIMIT,
          "the rejected hard limit leaves RLIMIT_NOFILE unchanged");

    struct rlimit raised = {DEFAULT_NOFILE_HARD, DEFAULT_NOFILE_HARD};
    CHECK(setrlimit(RLIMIT_NOFILE, &raised) == 0,
          "use the default hard limit for the high-descriptor checks");

    int devnull = open("/dev/null", O_RDONLY);
    CHECK(devnull >= 0, "open /dev/null");

    CHECK(raw_dup3(devnull, HIGH_FD, O_CLOEXEC) == HIGH_FD,
          "dup3 installs a descriptor above 1024");
    int flags = fcntl(HIGH_FD, F_GETFD);
    CHECK(flags != -1 && (flags & FD_CLOEXEC) != 0,
          "dup3 applies O_CLOEXEC to the high descriptor");
    struct stat st;
    CHECK(fstat(HIGH_FD, &st) == 0, "the high descriptor is queryable");
    CHECK(proc_fd_listed(HIGH_FD), "/proc/self/fd lists the high descriptor");
    CHECK(close(HIGH_FD) == 0, "close the high descriptor");
    errno = 0;
    CHECK(fcntl(HIGH_FD, F_GETFD) == -1 && errno == EBADF,
          "the closed high descriptor is gone");
    CHECK(!proc_fd_listed(HIGH_FD),
          "/proc/self/fd drops the closed high descriptor");

    CHECK(fcntl(devnull, F_DUPFD, HIGH_FD) == HIGH_FD,
          "F_DUPFD honours a high allocation start");
    int dup_cloexec = fcntl(devnull, F_DUPFD_CLOEXEC, HIGH_FD + 1);
    CHECK(dup_cloexec == HIGH_FD + 1 &&
              (fcntl(dup_cloexec, F_GETFD) & FD_CLOEXEC) != 0,
          "F_DUPFD_CLOEXEC allocates the next high descriptor");
    errno = 0;
    CHECK(fcntl(devnull, F_DUPFD, (int)DEFAULT_NOFILE_HARD) == -1 &&
              errno == EINVAL,
          "F_DUPFD start at RLIMIT_NOFILE is EINVAL");
    close(HIGH_FD);
    close(dup_cloexec);

    errno = 0;
    CHECK(raw_dup3(999999, HIGH_FD, 0) == -1 && errno == EBADF,
          "dup3 from an invalid source descriptor is EBADF");
    errno = 0;
    CHECK(raw_dup3(devnull, (int)DEFAULT_NOFILE_HARD, 0) == -1 && errno == EBADF,
          "dup3 onto a target at RLIMIT_NOFILE is EBADF");
    errno = 0;
    CHECK(raw_dup3(devnull, devnull, 0) == -1 && errno == EINVAL,
          "dup3 onto the same descriptor is EINVAL");
    errno = 0;
    CHECK(raw_dup3(devnull, HIGH_FD, 0x200000) == -1 && errno == EINVAL,
          "dup3 rejects unknown flags");

    /* Fill every descriptor below the legacy 1024 ceiling so the next openat
     * grows the dynamic table past it. */
    CHECK(raw_dup3(devnull, 1023, 0) == 1023,
          "anchor the fill source above the legacy ceiling");
    close(devnull);
    int filled = 0;
    for (int fd = 3; fd < 1023; fd++) {
        if (raw_dup3(1023, fd, 0) != fd) {
            printf("  FAIL | %s:%d | fill fd %d | errno=%d (%s)\n", __FILE__,
                   __LINE__, fd, errno, strerror(errno));
            __fail++;
            break;
        }
        filled++;
    }
    CHECK(filled == 1020, "fill every descriptor below the legacy ceiling");
    int high_fd = openat(AT_FDCWD, "/dev/null", O_RDONLY);
    CHECK(high_fd == 1024, "openat grows past the legacy 1024 ceiling");
    CHECK(high_fd >= 0 && fcntl(high_fd, F_GETFD) != -1,
          "the descriptor above 1024 is usable");
    CHECK(proc_fd_listed(high_fd),
          "/proc/self/fd lists the descriptor above 1024");

    CHECK(raw_close_range(3, 1022, 0) == 0,
          "close_range closes the filled descriptors");
    errno = 0;
    CHECK(fcntl(1022, F_GETFD) == -1 && errno == EBADF,
          "close_range empties its range");
    CHECK(fcntl(high_fd, F_GETFD) != -1,
          "close_range keeps the descriptor above its range");
    CHECK(fcntl(1023, F_GETFD) != -1,
          "close_range keeps the fill source above its range");
    close(high_fd);
    close(1023);
}

/* ─── Shared file tables ─────────────────────────────────────────── */

struct probe_args {
    int gate;
    int report;
    int fds[4];
    int count;
};

static int probe_child(void *arg) {
    struct probe_args *probe = arg;
    char byte = 0;
    if (read(probe->gate, &byte, 1) != 1) {
        _exit(2);
    }
    struct stat st;
    char result = 'Y';
    for (int i = 0; i < probe->count; i++) {
        if (fstat(probe->fds[i], &st) != 0) {
            result = 'N';
        }
    }
    if (write(probe->report, &result, 1) != 1) {
        _exit(3);
    }
    _exit(result == 'Y' ? 0 : 1);
}

static void test_close_range_unshare(void) {
    int devnull = open("/dev/null", O_RDONLY);
    CHECK(devnull >= 0, "open /dev/null for close_range");
    int gate[2];
    int report[2];
    CHECK(pipe(gate) == 0, "create the close_range gate pipe");
    CHECK(pipe(report) == 0, "create the close_range report pipe");
    CHECK(raw_dup3(devnull, RANGE_FIRST, 0) == RANGE_FIRST,
          "install the first descriptor inside the range");
    CHECK(raw_dup3(devnull, RANGE_LAST, 0) == RANGE_LAST,
          "install the last descriptor inside the range");
    CHECK(raw_dup3(devnull, SHARED_FD, 0) == SHARED_FD,
          "install a descriptor above the range");

    static struct probe_args probe;
    probe.gate = gate[0];
    probe.report = report[1];
    probe.fds[0] = RANGE_FIRST;
    probe.fds[1] = RANGE_LAST;
    probe.fds[2] = SHARED_FD;
    probe.count = 3;

    void *stack = mmap(NULL, CHILD_STACK, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(stack != MAP_FAILED, "allocate the sharing child stack");
    if (stack == MAP_FAILED) {
        return;
    }
    pid_t child = clone(probe_child, (char *)stack + CHILD_STACK,
                        CLONE_FILES | SIGCHLD, &probe);
    CHECK(child > 0, "clone a child that shares the file table");

    CHECK(raw_close_range(RANGE_FIRST, RANGE_LAST, CLOSE_RANGE_UNSHARE) == 0,
          "close_range(UNSHARE) closes the range in a private table");
    errno = 0;
    CHECK(fcntl(RANGE_FIRST, F_GETFD) == -1 && errno == EBADF,
          "the first range descriptor is closed");
    errno = 0;
    CHECK(fcntl(RANGE_LAST, F_GETFD) == -1 && errno == EBADF,
          "the last range descriptor is closed");
    CHECK(fcntl(SHARED_FD, F_GETFD) != -1,
          "a descriptor above the range survives UNSHARE");
    CHECK(fcntl(gate[0], F_GETFD) != -1,
          "a descriptor below the range survives UNSHARE");

    char go = 1;
    CHECK(write(gate[1], &go, 1) == 1, "release the sharing child");
    CHECK(wait_probe_child(child, report[0]),
          "the sharer keeps every descriptor after CLOSE_RANGE_UNSHARE");
    munmap(stack, CHILD_STACK);
    close(SHARED_FD);
    close(gate[0]);
    close(gate[1]);
    close(report[0]);
    close(report[1]);

    /* The table is private now, so a plain close_range only affects this task. */
    CHECK(raw_dup3(devnull, 40, 0) == 40 && raw_dup3(devnull, 45, 0) == 45,
          "install descriptors for a private close_range");
    CHECK(raw_close_range(40, 45, 0) == 0,
          "close_range closes a private table range");
    errno = 0;
    CHECK(fcntl(40, F_GETFD) == -1 && errno == EBADF,
          "the private close_range closes fd 40");
    errno = 0;
    CHECK(fcntl(45, F_GETFD) == -1 && errno == EBADF,
          "the private close_range closes fd 45");
    close(devnull);
}

static void test_unshare_files(void) {
    int devnull = open("/dev/null", O_RDONLY);
    CHECK(devnull >= 0, "open /dev/null for unshare");
    int gate[2];
    int report[2];
    CHECK(pipe(gate) == 0, "create the unshare gate pipe");
    CHECK(pipe(report) == 0, "create the unshare report pipe");
    CHECK(raw_dup3(devnull, UNSHARE_FD, 0) == UNSHARE_FD,
          "install a descriptor before unshare");

    static struct probe_args probe;
    probe.gate = gate[0];
    probe.report = report[1];
    probe.fds[0] = UNSHARE_FD;
    probe.count = 1;

    void *stack = mmap(NULL, CHILD_STACK, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(stack != MAP_FAILED, "allocate the unshare child stack");
    if (stack == MAP_FAILED) {
        return;
    }
    pid_t child = clone(probe_child, (char *)stack + CHILD_STACK,
                        CLONE_FILES | SIGCHLD, &probe);
    CHECK(child > 0, "clone a child that shares the table for unshare");

    CHECK(unshare(CLONE_FILES) == 0, "unshare(CLONE_FILES) privatizes the table");
    CHECK(close(UNSHARE_FD) == 0, "close the descriptor after unshare");
    errno = 0;
    CHECK(fcntl(UNSHARE_FD, F_GETFD) == -1 && errno == EBADF,
          "the close after unshare affects this task only");

    char go = 1;
    CHECK(write(gate[1], &go, 1) == 1, "release the unshare sharer");
    CHECK(wait_probe_child(child, report[0]),
          "the sharer keeps the descriptor after unshare(CLONE_FILES)");
    munmap(stack, CHILD_STACK);
    close(gate[0]);
    close(gate[1]);
    close(report[0]);
    close(report[1]);
    close(devnull);
}

/* ─── exec from a shared table ───────────────────────────────────── */

struct exec_args {
    int kept;
    int cloexec;
    int cloexec2;
    int report;
};

static int exec_child(void *arg) {
    struct exec_args *args = arg;
    char kept[16];
    char cloexec[16];
    char cloexec2[16];
    char report[16];
    snprintf(kept, sizeof(kept), "%d", args->kept);
    snprintf(cloexec, sizeof(cloexec), "%d", args->cloexec);
    snprintf(cloexec2, sizeof(cloexec2), "%d", args->cloexec2);
    snprintf(report, sizeof(report), "%d", args->report);
    char *argv[] = {(char *)"/proc/self/exe", (char *)"--exec-child", kept,
                    cloexec, cloexec2, report, NULL};
    execve("/proc/self/exe", argv, environ);
    _exit(127);
}

static int run_exec_child(char **argv) {
    int kept = atoi(argv[2]);
    int cloexec = atoi(argv[3]);
    int cloexec2 = atoi(argv[4]);
    int report = atoi(argv[5]);
    TEST_START("dynamic_fd_table_exec_child");

    struct stat st;
    CHECK(fstat(kept, &st) == 0, "a non-CLOEXEC descriptor survives exec");
    errno = 0;
    CHECK(fcntl(cloexec, F_GETFD) == -1 && errno == EBADF,
          "a CLOEXEC descriptor is closed by exec");
    errno = 0;
    CHECK(fcntl(cloexec2, F_GETFD) == -1 && errno == EBADF,
          "the second CLOEXEC descriptor is closed by exec");
    CHECK(fcntl(report, F_GETFD) != -1,
          "the non-CLOEXEC report pipe survives exec");
    /* exec unshared the child's table, so closing an inherited descriptor
     * must not reach the parent that still shares the old table. */
    CHECK(close(kept) == 0, "the new image closes its inherited descriptor");
    char result = __fail == 0 ? 'Y' : 'N';
    CHECK(write(report, &result, 1) == 1, "report the exec image result");
    TEST_DONE();
}

static void test_shared_table_exec(void) {
    int devnull = open("/dev/null", O_RDONLY);
    CHECK(devnull >= 0, "open /dev/null for exec");
    int report[2];
    CHECK(pipe(report) == 0, "create the exec report pipe");
    CHECK(raw_dup3(devnull, EXEC_KEPT_FD, 0) == EXEC_KEPT_FD,
          "install the descriptor inherited across exec");
    CHECK(raw_dup3(devnull, EXEC_CLOEXEC_FD, 0) == EXEC_CLOEXEC_FD,
          "install the descriptor closed by exec");
    CHECK(raw_close_range(EXEC_CLOEXEC_FD, EXEC_CLOEXEC_FD,
                          CLOSE_RANGE_CLOEXEC) == 0,
          "close_range(CLOEXEC) marks the descriptor close-on-exec");
    int flags = fcntl(EXEC_CLOEXEC_FD, F_GETFD);
    CHECK(flags != -1 && (flags & FD_CLOEXEC) != 0,
          "close_range(CLOEXEC) sets FD_CLOEXEC");

    static struct exec_args args;
    args.kept = EXEC_KEPT_FD;
    args.cloexec = EXEC_CLOEXEC_FD;
    args.cloexec2 = EXEC_CLOEXEC_FD;
    args.report = report[1];

    void *stack = mmap(NULL, CHILD_STACK, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(stack != MAP_FAILED, "allocate the exec child stack");
    if (stack == MAP_FAILED) {
        return;
    }
    pid_t child = clone(exec_child, (char *)stack + CHILD_STACK,
                        CLONE_FILES | SIGCHLD, &args);
    CHECK(child > 0, "clone a sharing child that execs /proc/self/exe");

    char result = 0;
    ssize_t got = read(report[0], &result, 1);
    int status = 0;
    CHECK(waitpid(child, &status, 0) == child, "wait for the exec child");
    CHECK(got == 1 && result == 'Y',
          "the exec image reported its CLOEXEC and unshared state");
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "the exec child passed every check");

    /* The child's exec unshared its table: closing a descriptor in the new
     * image and collecting CLOEXEC descriptors left the parent untouched. */
    struct stat st;
    CHECK(fstat(EXEC_KEPT_FD, &st) == 0,
          "the parent keeps the descriptor the exec image closed");
    CHECK(fstat(EXEC_CLOEXEC_FD, &st) == 0,
          "the parent keeps its CLOEXEC descriptor across the child exec");
    munmap(stack, CHILD_STACK);
    close(EXEC_KEPT_FD);
    close(EXEC_CLOEXEC_FD);
    close(report[0]);
    close(report[1]);
    close(devnull);
}

/* ─── close_range(UNSHARE | CLOEXEC) on a shared table ───────────── */

struct cloexec_probe_args {
    int gate;
    int report;
    int fds[2];
};

static int cloexec_probe_child(void *arg) {
    struct cloexec_probe_args *probe = arg;
    char byte = 0;
    if (read(probe->gate, &byte, 1) != 1) {
        _exit(2);
    }
    char result = 'Y';
    for (int i = 0; i < 2; i++) {
        int flags = fcntl(probe->fds[i], F_GETFD);
        if (flags == -1 || (flags & FD_CLOEXEC) != 0) {
            result = 'N';
        }
    }
    if (write(probe->report, &result, 1) != 1) {
        _exit(3);
    }
    _exit(result == 'Y' ? 0 : 1);
}

/* Marking CLOEXEC closes nothing, so CLOSE_RANGE_UNSHARE|CLOSE_RANGE_CLOEXEC
 * must copy every installed descriptor even though the highest installed one
 * (CLOEXEC_LAST) sits inside the range that a *closing* close_range would
 * shrink away. The marks stay private to the caller, and the next image
 * closes the marked descriptors while the caller keeps them. */
static void test_shared_table_cloexec_unshare(void) {
    int devnull = open("/dev/null", O_RDONLY);
    CHECK(devnull >= 0, "open /dev/null for the shared CLOEXEC range");
    int gate[2];
    int report[2];
    CHECK(pipe(gate) == 0, "create the CLOEXEC gate pipe");
    CHECK(pipe(report) == 0, "create the CLOEXEC report pipe");
    CHECK(raw_dup3(devnull, CLOEXEC_FIRST, 0) == CLOEXEC_FIRST,
          "install the first descriptor of the CLOEXEC range");
    CHECK(raw_dup3(devnull, CLOEXEC_LAST, 0) == CLOEXEC_LAST,
          "install the highest descriptor inside the CLOEXEC range");

    static struct cloexec_probe_args probe;
    probe.gate = gate[0];
    probe.report = report[1];
    probe.fds[0] = CLOEXEC_FIRST;
    probe.fds[1] = CLOEXEC_LAST;

    void *stack = mmap(NULL, CHILD_STACK, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(stack != MAP_FAILED, "allocate the CLOEXEC sharing child stack");
    if (stack == MAP_FAILED) {
        return;
    }
    pid_t child = clone(cloexec_probe_child, (char *)stack + CHILD_STACK,
                        CLONE_FILES | SIGCHLD, &probe);
    CHECK(child > 0, "clone a child that shares the table for CLOEXEC unshare");

    CHECK(raw_close_range(CLOEXEC_FIRST, CLOEXEC_LAST,
                          CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) == 0,
          "close_range(UNSHARE|CLOEXEC) marks the range in a private table");
    int first_flags = fcntl(CLOEXEC_FIRST, F_GETFD);
    CHECK(first_flags != -1 && (first_flags & FD_CLOEXEC) != 0,
          "the caller keeps the first range descriptor and marks it CLOEXEC");
    int last_flags = fcntl(CLOEXEC_LAST, F_GETFD);
    CHECK(last_flags != -1 && (last_flags & FD_CLOEXEC) != 0,
          "the caller keeps the highest range descriptor and marks it CLOEXEC");

    char go = 1;
    CHECK(write(gate[1], &go, 1) == 1, "release the CLOEXEC sharer");
    CHECK(wait_probe_child(child, report[0]),
          "the sharer keeps the range descriptors without FD_CLOEXEC");
    munmap(stack, CHILD_STACK);

    /* An exec from the marked table closes the marked descriptors in the new
     * image, while the table the process keeps still holds them. */
    int exec_report[2];
    CHECK(pipe(exec_report) == 0, "create the CLOEXEC exec report pipe");
    CHECK(raw_dup3(devnull, CLOEXEC_EXEC_KEPT, 0) == CLOEXEC_EXEC_KEPT,
          "install a descriptor that survives the marked exec");

    static struct exec_args args;
    args.kept = CLOEXEC_EXEC_KEPT;
    args.cloexec = CLOEXEC_LAST;
    args.cloexec2 = CLOEXEC_FIRST;
    args.report = exec_report[1];

    stack = mmap(NULL, CHILD_STACK, PROT_READ | PROT_WRITE,
                 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(stack != MAP_FAILED, "allocate the CLOEXEC exec child stack");
    if (stack == MAP_FAILED) {
        return;
    }
    pid_t exec_pid = clone(exec_child, (char *)stack + CHILD_STACK,
                           CLONE_FILES | SIGCHLD, &args);
    CHECK(exec_pid > 0, "clone a sharing child that execs the marked table");

    char result = 0;
    ssize_t got = read(exec_report[0], &result, 1);
    int status = 0;
    CHECK(waitpid(exec_pid, &status, 0) == exec_pid,
          "wait for the marked exec child");
    CHECK(got == 1 && result == 'Y',
          "the exec image closed both descriptors marked by close_range");
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "the marked exec child passed every check");

    struct stat st;
    CHECK(fstat(CLOEXEC_FIRST, &st) == 0 && fstat(CLOEXEC_LAST, &st) == 0,
          "the parent keeps the marked descriptors across the child exec");
    first_flags = fcntl(CLOEXEC_FIRST, F_GETFD);
    CHECK(first_flags != -1 && (first_flags & FD_CLOEXEC) != 0,
          "the parent keeps the CLOEXEC mark on its private table");
    CHECK(fstat(CLOEXEC_EXEC_KEPT, &st) == 0,
          "the parent keeps the descriptor the exec image closed");
    munmap(stack, CHILD_STACK);
    close(CLOEXEC_FIRST);
    close(CLOEXEC_LAST);
    close(CLOEXEC_EXEC_KEPT);
    close(devnull);
    close(gate[0]);
    close(gate[1]);
    close(report[0]);
    close(report[1]);
    close(exec_report[0]);
    close(exec_report[1]);
}

int test_socket_locks(void);

int test_kcmp(void);

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc >= 6 && strcmp(argv[1], "--exec-child") == 0) {
        return run_exec_child(argv);
    }
    TEST_START("dynamic_fd_table");
    CHECK_RET(test_kcmp(), 0, "kcmp");
    CHECK_RET(test_socket_locks(), 0, "socket locks");
    test_limits_and_high_fds();
    test_close_range_unshare();
    test_unshare_files();
    test_shared_table_exec();
    test_shared_table_cloexec_unshare();
    TEST_DONE();
}
