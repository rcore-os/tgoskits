#define _GNU_SOURCE

#include <errno.h>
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

int main(void)
{
    if (test_child_cannot_setpgid_parent() != 0)
        return 1;
    if (test_grandparent_cannot_setpgid_grandchild() != 0)
        return 1;
    if (test_allowed_self_and_direct_child() != 0)
        return 1;
    printf("PASS: bugfix-setpgid-non-child\n");
    return 0;
}