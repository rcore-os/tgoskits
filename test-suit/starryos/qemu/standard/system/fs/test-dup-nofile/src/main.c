#include "test_framework.h"

#include <fcntl.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <unistd.h>

static void check_allocation_limits(int fd)
{
    enum { limit = 64, outside = 1000 };
    struct rlimit saved;
    int rc = getrlimit(RLIMIT_NOFILE, &saved);
    CHECK_RET(rc, 0, "读取原 RLIMIT_NOFILE");
    if (rc != 0) return;

    struct rlimit lowered = saved;
    lowered.rlim_cur = limit;
    rc = setrlimit(RLIMIT_NOFILE, &lowered);
    CHECK_RET(rc, 0, "降低 RLIMIT_NOFILE 软上限");
    if (rc != 0) return;

    close(outside);
    CHECK_ERR(syscall(SYS_dup3, fd, outside, 0), EBADF, "dup3 拒绝越过软上限的目标");
    CHECK_ERR(syscall(SYS_fcntl, outside, F_GETFD, 0), EBADF, "越界 dup3 未安装目标");
    close(outside);
#ifdef SYS_dup2
    CHECK_ERR(syscall(SYS_dup2, fd, outside), EBADF, "dup2 拒绝越过软上限的目标");
#else
    CHECK_ERR(dup2(fd, outside), EBADF, "dup2 拒绝越过软上限的目标");
#endif
    close(outside);

    long last = syscall(SYS_dup3, fd, limit - 1, O_CLOEXEC);
    CHECK_RET(last, limit - 1, "dup3 可安装软上限内的最后一个描述符");
    if (last >= 0) {
        int flags = fcntl((int)last, F_GETFD);
        CHECK(flags >= 0 && (flags & FD_CLOEXEC) != 0, "dup3 保留 FD_CLOEXEC");
        CHECK_ERR(syscall(SYS_fcntl, fd, F_DUPFD, limit - 1), EMFILE,
                  "F_DUPFD 起点合法但区间已满时返回 EMFILE");
        close((int)last);
    }

    CHECK_ERR(syscall(SYS_fcntl, fd, F_DUPFD, limit), EINVAL, "F_DUPFD 起点等于软上限时返回 EINVAL");
    CHECK_ERR(syscall(SYS_fcntl, fd, F_DUPFD, limit + 1), EINVAL, "F_DUPFD 起点超过软上限时返回 EINVAL");
    CHECK_ERR(syscall(SYS_fcntl, fd, F_DUPFD_CLOEXEC, limit), EINVAL,
              "F_DUPFD_CLOEXEC 起点等于软上限时返回 EINVAL");

    rc = setrlimit(RLIMIT_NOFILE, &saved);
    CHECK_RET(rc, 0, "恢复原 RLIMIT_NOFILE");
    if (rc != 0) return;

    /* Linux may forbid an unlimited hard limit; Starry permits it for root. */
    struct rlimit unbounded = { .rlim_cur = RLIM_INFINITY, .rlim_max = RLIM_INFINITY };
    if (setrlimit(RLIMIT_NOFILE, &unbounded) == 0) {
        long copy = syscall(SYS_fcntl, fd, F_DUPFD, 0);
        CHECK(copy >= 0, "无界 RLIMIT_NOFILE 下 F_DUPFD 仍可分配");
        if (copy >= 0) close((int)copy);
        CHECK_RET(setrlimit(RLIMIT_NOFILE, &saved), 0, "恢复无界检查前的 RLIMIT_NOFILE");
    } else if (errno == EPERM) {
        puts("SKIP: 无法提升 RLIMIT_NOFILE 硬上限至无限");
    } else {
        CHECK(0, "设置无界 RLIMIT_NOFILE");
    }
}

int main(void)
{
    TEST_START("dup3/dup2/F_DUPFD: RLIMIT_NOFILE");
    int fd = open("/dev/null", O_RDONLY | O_CLOEXEC);
    CHECK(fd >= 0, "打开被复制的描述符");
    if (fd >= 0) {
        check_allocation_limits(fd);
        close(fd);
    }
    TEST_DONE();
}
