#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#define ROOT "/tmp/zombie-cgroup-test"
#define PARENT ROOT "/proc-zombie"
#define CHILD PARENT "/subgroup"
#define PROCS CHILD "/cgroup.procs"

static int check_contents(const char *path, const char *expected)
{
    char buf[256];
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    ssize_t count = read(fd, buf, sizeof(buf));
    int saved_errno = errno;
    close(fd);
    errno = saved_errno;
    return count == (ssize_t)strlen(expected) &&
                   memcmp(buf, expected, (size_t)count) == 0
               ? 0
               : -1;
}

int main(void)
{
    const char *step = "prepare a nested cgroup";
    pid_t child = -1;
    int mounted = 0, success = 0;
    char path[64];
    siginfo_t info = {0};

    if (mkdir(ROOT, 0700) != 0 || mount("none", ROOT, "cgroup2", 0, NULL) != 0)
        goto out;
    mounted = 1;
    if (mkdir(PARENT, 0755) != 0 || mkdir(CHILD, 0755) != 0)
        goto out;

    step = "create an unreaped child in the nested cgroup";
    child = fork();
    if (child == 0) {
        int fd = open(PROCS, O_WRONLY | O_CLOEXEC);
        _exit(fd >= 0 && write(fd, "0", 1) == 1 ? 0 : 1);
    }
    if (child < 0 ||
        waitid(P_PID, child, &info, WEXITED | WNOWAIT) != 0 ||
        info.si_pid != child || info.si_code != CLD_EXITED || info.si_status != 0)
        goto out;

    step = "read the final cgroup from procfs before reaping";
    snprintf(path, sizeof(path), "/proc/%d/cgroup", child);
    if (check_contents(path, "0::/proc-zombie/subgroup\n") != 0 ||
        check_contents(PROCS, "") != 0)
        goto out;

    step = "preserve the path after removing both cgroup directories";
    if (rmdir(CHILD) != 0 || rmdir(PARENT) != 0 ||
        check_contents(path, "0::/proc-zombie/subgroup (deleted)\n") != 0)
        goto out;

    step = "retire the procfs entry on reaping";
    if (waitpid(child, NULL, 0) != child)
        goto out;
    child = -1;
    success = access(path, F_OK) == -1 && errno == ENOENT;

out:
    if (child > 0)
        (void)waitpid(child, NULL, 0);
    if (mounted) {
        (void)rmdir(CHILD);
        (void)rmdir(PARENT);
        (void)umount(ROOT);
    }
    (void)rmdir(ROOT);
    if (!success) {
        fprintf(stderr, "FAIL: %s, errno=%d\n", step, errno);
        return 1;
    }
    puts("PASS: procfs retains the final cgroup of an unreaped child");
    return 0;
}
