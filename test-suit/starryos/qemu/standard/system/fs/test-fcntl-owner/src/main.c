#include "test_framework.h"

#include <fcntl.h>
#include <limits.h>
#include <sched.h>
#include <signal.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int set_owner_in_nested_pid_namespace(void *arg)
{
    int fd = *(const int *)arg;
    pid_t pid = getpid();
    int failed = pid != 1 || syscall(SYS_fcntl, fd, F_GETOWN, 0) != 0;

    /* The PID exists here, but the child still belongs to its inherited group. */
    failed |= syscall(SYS_fcntl, fd, F_SETOWN, -(long)pid) != 0;
    failed |= syscall(SYS_fcntl, fd, F_GETOWN, 0) != 0;
    failed |= syscall(SYS_fcntl, fd, F_SETOWN, pid) != 0;
    failed |= syscall(SYS_fcntl, fd, F_GETOWN, 0) != pid;
    return failed;
}

static void check_fcntl_owner_pid_namespace(int fd)
{
    _Alignas(16) char stack[64 * 1024];
    pid_t child = clone(set_owner_in_nested_pid_namespace, stack + sizeof(stack),
                        CLONE_NEWPID | SIGCHLD, &fd);
    CHECK(child > 0, "创建继承该 fd 的子 PID 命名空间");
    if (child < 0) return;

    siginfo_t info = {0};
    CHECK_RET(waitid(P_PID, child, &info, WEXITED | WNOWAIT), 0, "等待属主退出但不回收");
    CHECK(info.si_pid == child && info.si_code == CLD_EXITED && info.si_status == 0,
          "子命名空间隐藏外部属主，按角色解析本地属主");
    CHECK_RET(syscall(SYS_fcntl, fd, F_GETOWN, 0), child, "属主未回收时按父命名空间返回 PID");
    CHECK_RET(waitpid(child, NULL, 0), child, "回收子命名空间属主");
    CHECK_RET(syscall(SYS_fcntl, fd, F_GETOWN, 0), 0, "属主回收后返回 0");
}

static void check_regular_file_owner(const char *path)
{
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    CHECK(fd >= 0, "以只读方式打开属主测试文件");
    if (fd < 0) return;

    pid_t pid = getpid();
    CHECK_RET(syscall(SYS_fcntl, fd, F_GETOWN, 0), 0, "普通文件的初始属主为 0");
    CHECK_RET(syscall(SYS_fcntl, fd, F_SETOWN, pid), 0, "普通文件设置属主为当前进程");
    CHECK_RET(syscall(SYS_fcntl, fd, F_GETOWN, 0), pid, "普通文件读回当前进程属主");
    CHECK_ERR(syscall(SYS_fcntl, fd, F_SETOWN, (long)INT_MIN), EINVAL, "拒绝 INT_MIN 属主");
    CHECK_ERR(syscall(SYS_fcntl, fd, F_SETOWN, (long)INT_MAX), ESRCH, "拒绝不存在的属主 PID");
    CHECK_ERR(syscall(SYS_fcntl, fd, F_SETOWN, -(long)INT_MAX), ESRCH, "拒绝不存在的属主 PGID");
    CHECK_RET(syscall(SYS_fcntl, fd, F_GETOWN, 0), pid, "设置失败不改变属主");

    int copy = dup(fd);
    CHECK_RET(syscall(SYS_fcntl, copy, F_GETOWN, 0), pid, "dup 共享属主");
    int copy3 = dup3(fd, 30, O_CLOEXEC);
    CHECK_RET(syscall(SYS_fcntl, copy3, F_GETOWN, 0), pid, "dup3 共享属主");
    if (copy3 >= 0) close(copy3);
    int dupfd = (int)syscall(SYS_fcntl, fd, F_DUPFD, 0);
    CHECK_RET(syscall(SYS_fcntl, dupfd, F_GETOWN, 0), pid, "F_DUPFD 共享属主");
    if (dupfd >= 0) close(dupfd);

    int independent = open(path, O_RDONLY | O_CLOEXEC);
    CHECK_RET(syscall(SYS_fcntl, independent, F_GETOWN, 0), 0, "独立 open 不继承属主");
    if (independent >= 0) close(independent);

    if (copy >= 0) {
        if (getpgrp() != pid) {
            CHECK_RET(setpgid(0, 0), 0, "在当前 PID 命名空间建立进程组");
        }
        pid_t child = fork();
        if (child == 0) {
            _exit(syscall(SYS_fcntl, copy, F_SETOWN, -(long)pid) != 0);
        }
        int status;
        CHECK(child > 0 && waitpid(child, &status, 0) == child &&
              WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "子进程通过 dup 副本设置负进程组属主");

        errno = 0;
        long owner = syscall(SYS_fcntl, fd, F_GETOWN, 0);
        // libc's generic syscall() maps negative results in the errno range to -1.
        if (owner == -1 && errno != 0) owner = -errno;
        CHECK_RET(owner, -(long)pid, "父进程在原 fd 读回有符号进程组属主");
        CHECK_RET(syscall(SYS_fcntl, fd, F_SETOWN, 0), 0, "清除原 fd 的属主");
        CHECK_RET(syscall(SYS_fcntl, copy, F_GETOWN, 0), 0, "副本读到已清除的属主");
        close(copy);
    }

    CHECK_RET(close(fd), 0, "关闭属主测试文件");
    CHECK_ERR(syscall(SYS_fcntl, fd, F_GETOWN, 0), EBADF, "已关闭的 fd 拒绝 F_GETOWN");
    CHECK_ERR(syscall(SYS_fcntl, fd, F_SETOWN, pid), EBADF, "已关闭的 fd 拒绝 F_SETOWN");
}

int main(void)
{
    TEST_START("F_GETOWN/F_SETOWN: open file descriptions");
    char path[] = "/tmp/starry-fcntl-owner-XXXXXX";
    int fixture = mkstemp(path);
    CHECK(fixture >= 0, "创建属主测试文件");
    if (fixture >= 0) {
        close(fixture);
        check_regular_file_owner(path);
        unlink(path);
    }

    pid_t pid = getpid();
    int memfd = (int)syscall(SYS_memfd_create, "fcntl-owner", 0);
    CHECK(memfd >= 0, "创建属主测试的 memfd");
    if (memfd >= 0) {
        CHECK_RET(syscall(SYS_fcntl, memfd, F_GETOWN, 0), 0, "memfd 的初始属主为 0");
        CHECK_RET(syscall(SYS_fcntl, memfd, F_SETOWN, pid), 0, "设置 memfd 的属主");
        CHECK_RET(syscall(SYS_fcntl, memfd, F_GETOWN, 0), pid, "memfd 读回设置的属主");
        check_fcntl_owner_pid_namespace(memfd);
        close(memfd);
    }

    int sockets[2];
    int result = socketpair(AF_UNIX, SOCK_STREAM, 0, sockets);
    CHECK_RET(result, 0, "创建属主测试的 socketpair");
    if (result == 0) {
        CHECK_RET(syscall(SYS_fcntl, sockets[0], F_SETOWN, pid), 0, "socket 仍可设置属主");
        CHECK_RET(syscall(SYS_fcntl, sockets[0], F_GETOWN, 0), pid, "socket 仍可读回属主");
        close(sockets[0]);
        close(sockets[1]);
    }
    TEST_DONE();
}
