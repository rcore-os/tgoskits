#define _GNU_SOURCE

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static int write_full(int fd, const void *buf, size_t len)
{
    const char *p = (const char *)buf;
    while (len > 0) {
        ssize_t n = write(fd, p, len);
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

static int read_full(int fd, void *buf, size_t len)
{
    char *p = (char *)buf;
    while (len > 0) {
        ssize_t n = read(fd, p, len);
        if (n == 0)
            return -1;
        if (n < 0) {
            if (errno == EINTR)
                continue;
            return -1;
        }
        p += n;
        len -= (size_t)n;
    }
    return 0;
}

/* Re-exec helper mode: signal readiness on fd 3, wait for release on fd 4. */
static int child_execd_wait_mode(int do_self_setpgid)
{
    if (do_self_setpgid) {
        if (setpgid(0, 0) != 0 || getpgid(0) != getpid()) {
            char fail_byte = 'F';
            (void)write_full(3, &fail_byte, 1);
            return 2;
        }
    }
    char ready_byte = 'R';
    if (write_full(3, &ready_byte, 1) != 0)
        return 3;
    char done_byte = 0;
    (void)read_full(4, &done_byte, 1);
    return 0;
}

/* Case 1: a child process must not change its parent's process group (ESRCH). */
static int test_child_cannot_setpgid_parent(void)
{
    pid_t parent_pid = getpid();
    pid_t orig_pgid = getpgid(0);
    if (orig_pgid < 0) {
        printf("FAIL: getpgid(0) errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    int report_pipe[2];
    if (pipe(report_pipe) != 0) {
        printf("FAIL: pipe errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    pid_t child = fork();
    if (child < 0) {
        printf("FAIL: fork errno=%d (%s)\n", errno, strerror(errno));
        close(report_pipe[0]);
        close(report_pipe[1]);
        return 1;
    }

    if (child == 0) {
        close(report_pipe[0]);
        errno = 0;
        int ret = setpgid(parent_pid, 0);
        int res[2] = { ret, errno };
        (void)write_full(report_pipe[1], res, sizeof(res));
        close(report_pipe[1]);
        _exit(0);
    }

    close(report_pipe[1]);
    int res[2] = { 0, 0 };
    if (read_full(report_pipe[0], res, sizeof(res)) != 0) {
        printf("FAIL: read child result failed\n");
        close(report_pipe[0]);
        waitpid(child, NULL, 0);
        return 1;
    }
    close(report_pipe[0]);
    waitpid(child, NULL, 0);

    if (res[0] != -1 || res[1] != ESRCH) {
        printf("FAIL: child setpgid(parent, 0) expected -1/ESRCH(%d), got ret=%d errno=%d (%s)\n",
               ESRCH, res[0], res[1], strerror(res[1]));
        return 1;
    }
    if (getpgid(0) != orig_pgid) {
        printf("FAIL: parent pgid changed unexpectedly\n");
        return 1;
    }
    printf("PASS: child setpgid(parent, 0) rejected with ESRCH\n");
    return 0;
}

/* Case 2: a grandparent process must not change its grandchild's pgid (ESRCH). */
static int test_grandparent_cannot_setpgid_grandchild(void)
{
    int pid_pipe[2];
    int done_pipe[2];
    if (pipe(pid_pipe) != 0 || pipe(done_pipe) != 0) {
        printf("FAIL: pipe errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    pid_t child = fork();
    if (child < 0) {
        printf("FAIL: fork child errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    if (child == 0) {
        close(pid_pipe[0]);
        close(done_pipe[1]);

        pid_t grandchild = fork();
        if (grandchild < 0) {
            close(pid_pipe[1]);
            close(done_pipe[0]);
            _exit(1);
        }
        if (grandchild == 0) {
            close(pid_pipe[1]);
            char ch = 0;
            (void)read_full(done_pipe[0], &ch, 1);
            close(done_pipe[0]);
            _exit(0);
        }

        close(done_pipe[0]);
        (void)write_full(pid_pipe[1], &grandchild, sizeof(grandchild));
        close(pid_pipe[1]);
        waitpid(grandchild, NULL, 0);
        _exit(0);
    }

    close(pid_pipe[1]);
    close(done_pipe[0]);

    pid_t grandchild = -1;
    if (read_full(pid_pipe[0], &grandchild, sizeof(grandchild)) != 0 || grandchild <= 0) {
        printf("FAIL: failed to receive grandchild pid\n");
        close(pid_pipe[0]);
        close(done_pipe[1]);
        waitpid(child, NULL, 0);
        return 1;
    }
    close(pid_pipe[0]);

    errno = 0;
    int ret = setpgid(grandchild, 0);
    int err = errno;

    char go = 'x';
    (void)write_full(done_pipe[1], &go, 1);
    close(done_pipe[1]);
    waitpid(child, NULL, 0);

    if (ret != -1 || err != ESRCH) {
        printf("FAIL: grandparent setpgid(grandchild, 0) expected -1/ESRCH(%d), got ret=%d errno=%d (%s)\n",
               ESRCH, ret, err, strerror(err));
        return 1;
    }
    printf("PASS: grandparent setpgid(grandchild, 0) rejected with ESRCH\n");
    return 0;
}

/* Case 3: positive check - parent may setpgid on a direct child, child may setpgid on self. */
static int test_allowed_self_and_direct_child(void)
{
    int sync_pipe[2];
    if (pipe(sync_pipe) != 0) {
        printf("FAIL: pipe errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    pid_t child = fork();
    if (child < 0) {
        printf("FAIL: fork errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    if (child == 0) {
        close(sync_pipe[1]);
        char ch = 0;
        (void)read_full(sync_pipe[0], &ch, 1);
        close(sync_pipe[0]);
        if (setpgid(0, 0) != 0) {
            _exit(2);
        }
        _exit(0);
    }

    close(sync_pipe[0]);
    errno = 0;
    int ret = setpgid(child, child);
    int err = errno;
    pid_t actual_pgid = getpgid(child);

    char go = 'x';
    (void)write_full(sync_pipe[1], &go, 1);
    close(sync_pipe[1]);

    int status = 0;
    waitpid(child, &status, 0);

    if (ret != 0 || actual_pgid != child) {
        printf("FAIL: parent setpgid(child, child) failed: ret=%d errno=%d (%s) pgid=%d expected=%d\n",
               ret, err, strerror(err), actual_pgid, child);
        return 1;
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("FAIL: child setpgid(0, 0) failed (status=0x%x)\n", status);
        return 1;
    }
    printf("PASS: parent setpgid(direct_child) and child setpgid(0, 0) succeed\n");
    return 0;
}

/* Case 4: parent setpgid on a child that succeeded execve must fail with EACCES
 * (including ahead of non-existent target pgid EPERM). */
static int test_parent_setpgid_after_child_exec(const char *self_path)
{
    int ready_pipe[2], done_pipe[2];
    if (pipe(ready_pipe) != 0 || pipe(done_pipe) != 0) {
        printf("FAIL: pipe errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    pid_t child = fork();
    if (child < 0) {
        printf("FAIL: fork errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }
    if (child == 0) {
        close(ready_pipe[0]);
        close(done_pipe[1]);
        if (dup2(ready_pipe[1], 3) < 0 || dup2(done_pipe[0], 4) < 0)
            _exit(10);
        if (ready_pipe[1] > 4)
            close(ready_pipe[1]);
        if (done_pipe[0] > 4)
            close(done_pipe[0]);
        char *child_argv[] = { (char *)self_path, "--child-wait", NULL };
        execv(self_path, child_argv);
        _exit(127);
    }

    close(ready_pipe[1]);
    close(done_pipe[0]);

    char ready = 0;
    if (read_full(ready_pipe[0], &ready, 1) != 0 || ready != 'R') {
        printf("FAIL: child did not reach post-exec state\n");
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        close(ready_pipe[0]);
        close(done_pipe[1]);
        return 1;
    }
    close(ready_pipe[0]);

    errno = 0;
    int r1 = setpgid(child, 0);
    int e1 = errno;

    errno = 0;
    int r2 = setpgid(child, 999999);
    int e2 = errno;

    char go = 'G';
    (void)write_full(done_pipe[1], &go, 1);
    close(done_pipe[1]);
    waitpid(child, NULL, 0);

    if (r1 != -1 || e1 != EACCES) {
        printf("FAIL: setpgid(execd_child, 0) expected -1/EACCES(%d), got ret=%d errno=%d (%s)\n",
               EACCES, r1, e1, strerror(e1));
        return 1;
    }
    if (r2 != -1 || e2 != EACCES) {
        printf("FAIL: setpgid(execd_child, 999999) expected -1/EACCES(%d), got ret=%d errno=%d (%s)\n",
               EACCES, r2, e2, strerror(e2));
        return 1;
    }
    printf("PASS: parent setpgid on exec'd child rejected with EACCES\n");
    return 0;
}

/* Case 5: cross-session child that also exec'd must still report EPERM before EACCES. */
static int test_cross_session_precedence_over_eacces(const char *self_path)
{
    int ready_pipe[2], done_pipe[2];
    if (pipe(ready_pipe) != 0 || pipe(done_pipe) != 0) {
        printf("FAIL: pipe errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    pid_t child = fork();
    if (child < 0) {
        printf("FAIL: fork errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }
    if (child == 0) {
        close(ready_pipe[0]);
        close(done_pipe[1]);
        if (setsid() < 0)
            _exit(11);
        if (dup2(ready_pipe[1], 3) < 0 || dup2(done_pipe[0], 4) < 0)
            _exit(12);
        if (ready_pipe[1] > 4)
            close(ready_pipe[1]);
        if (done_pipe[0] > 4)
            close(done_pipe[0]);
        char *child_argv[] = { (char *)self_path, "--child-wait", NULL };
        execv(self_path, child_argv);
        _exit(127);
    }

    close(ready_pipe[1]);
    close(done_pipe[0]);

    char ready = 0;
    if (read_full(ready_pipe[0], &ready, 1) != 0 || ready != 'R') {
        printf("FAIL: setsid+exec child did not start\n");
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        close(ready_pipe[0]);
        close(done_pipe[1]);
        return 1;
    }
    close(ready_pipe[0]);

    errno = 0;
    int r = setpgid(child, 0);
    int e = errno;

    char go = 'G';
    (void)write_full(done_pipe[1], &go, 1);
    close(done_pipe[1]);
    waitpid(child, NULL, 0);

    if (r != -1 || e != EPERM) {
        printf("FAIL: setpgid(setsid+execd_child, 0) expected -1/EPERM(%d), got ret=%d errno=%d (%s)\n",
               EPERM, r, e, strerror(e));
        return 1;
    }
    printf("PASS: cross-session child returns EPERM ahead of EACCES\n");
    return 0;
}

/* Case 6: failed execve must NOT mark did_exec; parent can still setpgid(child). */
static int test_failed_exec_does_not_block_setpgid(void)
{
    int ready_pipe[2], done_pipe[2];
    if (pipe(ready_pipe) != 0 || pipe(done_pipe) != 0) {
        printf("FAIL: pipe errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    pid_t child = fork();
    if (child < 0) {
        printf("FAIL: fork errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }
    if (child == 0) {
        close(ready_pipe[0]);
        close(done_pipe[1]);
        char *bad_argv[] = { "/nonexistent-setpgid-probe", NULL };
        execv("/nonexistent-setpgid-probe", bad_argv);
        char ready = 'R';
        (void)write_full(ready_pipe[1], &ready, 1);
        close(ready_pipe[1]);
        char done = 0;
        (void)read_full(done_pipe[0], &done, 1);
        close(done_pipe[0]);
        _exit(0);
    }

    close(ready_pipe[1]);
    close(done_pipe[0]);

    char ready = 0;
    if (read_full(ready_pipe[0], &ready, 1) != 0 || ready != 'R') {
        printf("FAIL: failed-exec child did not report ready\n");
        kill(child, SIGKILL);
        waitpid(child, NULL, 0);
        close(ready_pipe[0]);
        close(done_pipe[1]);
        return 1;
    }
    close(ready_pipe[0]);

    errno = 0;
    int r = setpgid(child, child);
    int e = errno;
    pid_t pg = getpgid(child);

    char go = 'G';
    (void)write_full(done_pipe[1], &go, 1);
    close(done_pipe[1]);
    waitpid(child, NULL, 0);

    if (r != 0 || pg != child) {
        printf("FAIL: setpgid after failed execve failed: ret=%d errno=%d (%s) pgid=%d expected=%d\n",
               r, e, strerror(e), pg, child);
        return 1;
    }
    printf("PASS: failed execve does not block parent setpgid\n");
    return 0;
}

/* Case 7: an exec'd child must still be allowed to call setpgid(0, 0) on itself. */
static int test_execd_child_can_setpgid_self(const char *self_path)
{
    int ready_pipe[2], done_pipe[2];
    if (pipe(ready_pipe) != 0 || pipe(done_pipe) != 0) {
        printf("FAIL: pipe errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }

    pid_t child = fork();
    if (child < 0) {
        printf("FAIL: fork errno=%d (%s)\n", errno, strerror(errno));
        return 1;
    }
    if (child == 0) {
        close(ready_pipe[0]);
        close(done_pipe[1]);
        if (dup2(ready_pipe[1], 3) < 0 || dup2(done_pipe[0], 4) < 0)
            _exit(10);
        if (ready_pipe[1] > 4)
            close(ready_pipe[1]);
        if (done_pipe[0] > 4)
            close(done_pipe[0]);
        char *child_argv[] = { (char *)self_path, "--child-self-setpgid", NULL };
        execv(self_path, child_argv);
        _exit(127);
    }

    close(ready_pipe[1]);
    close(done_pipe[0]);

    char status_byte = 0;
    int got = read_full(ready_pipe[0], &status_byte, 1);
    close(ready_pipe[0]);
    char go = 'G';
    (void)write_full(done_pipe[1], &go, 1);
    close(done_pipe[1]);
    int status = 0;
    waitpid(child, &status, 0);

    if (got != 0 || status_byte != 'R' || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        printf("FAIL: exec'd child could not setpgid(0, 0) on itself (byte=%c status=0x%x)\n",
               status_byte ? status_byte : '?', status);
        return 1;
    }
    printf("PASS: exec'd child can setpgid(0, 0) on itself\n");
    return 0;
}

int main(int argc, char **argv)
{
    if (argc >= 2 && strcmp(argv[1], "--child-wait") == 0)
        return child_execd_wait_mode(0);
    if (argc >= 2 && strcmp(argv[1], "--child-self-setpgid") == 0)
        return child_execd_wait_mode(1);

    const char *self_path = argv[0];
    if (test_child_cannot_setpgid_parent() != 0)
        return 1;
    if (test_grandparent_cannot_setpgid_grandchild() != 0)
        return 1;
    if (test_allowed_self_and_direct_child() != 0)
        return 1;
    if (test_parent_setpgid_after_child_exec(self_path) != 0)
        return 1;
    if (test_cross_session_precedence_over_eacces(self_path) != 0)
        return 1;
    if (test_failed_exec_does_not_block_setpgid() != 0)
        return 1;
    if (test_execd_child_can_setpgid_self(self_path) != 0)
        return 1;

    printf("PASS: bugfix-setpgid-non-child\n");
    return 0;
}