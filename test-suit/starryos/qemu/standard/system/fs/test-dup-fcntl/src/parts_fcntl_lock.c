#include "test_framework.h"
#include "test_helpers.h"
#include <fcntl.h>
#include <unistd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <string.h>
#include <errno.h>
#include <sched.h>
#include <time.h>

static void query_socket_lock_from_child(const int pair[2], int expect_conflict)
{
    pid_t child = fork();
    if (child == 0) {
        struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_END};
        int rc = fcntl(pair[0], F_SETLK, &lock);
        int expected = expect_conflict ? rc == -1 && (errno == EAGAIN || errno == EACCES)
                                       : rc == 0;
        _exit(expected && fcntl(pair[1], F_SETLK, &lock) == 0 ? 0 : 1);
    }

    int status;
    CHECK(child > 0 && waitpid(child, &status, 0) == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == 0, "POSIX locks follow socket inode identity across fork");
}

static void check_socket_identity(int fd, ino_t inode)
{
    struct stat status = {0};
    CHECK_RET(fstat(fd, &status), 0, "stat a socket descriptor");
    CHECK(status.st_ino == inode && inode != 0, "socket inode identity is stable");
    char path[64], expected[64], target[128];
    snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
    int length = snprintf(expected, sizeof(expected), "socket:[%llu]", (unsigned long long)inode);
    ssize_t count = readlink(path, target, sizeof(target));
    CHECK(count == length && memcmp(target, expected, (size_t)length) == 0,
          "proc-fd socket link agrees with fstat inode");
}

static int child_is_sleeping(pid_t child)
{
    char path[64], content[512];
    snprintf(path, sizeof(path), "/proc/%d/stat", child);
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t count = read(fd, content, sizeof(content) - 1);
    close(fd);
    if (count <= 0) return 0;
    content[count] = 0;
    char *name_end = strrchr(content, ')');
    return name_end && name_end[1] == ' ' && name_end[2] == 'S';
}

static void check_blocked_socket_lock(int fd)
{
    struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_SET};
    CHECK_RET(fcntl(fd, F_SETLK, &lock), 0, "hold the socket record lock");
    int ready[2];
    int pipe_result = pipe(ready);
    CHECK_RET(pipe_result, 0, "create socket waiter synchronization pipe");
    if (pipe_result < 0) {
        lock.l_type = F_UNLCK;
        fcntl(fd, F_SETLK, &lock);
        return;
    }
    pid_t child = fork();
    if (child < 0) {
        CHECK(0, "fork socket record-lock waiter");
        close(ready[0]);
        close(ready[1]);
        lock.l_type = F_UNLCK;
        fcntl(fd, F_SETLK, &lock);
        return;
    }
    if (child == 0) {
        close(ready[0]);
        char value = 'r';
        int ok = write(ready[1], &value, 1) == 1;
        close(ready[1]);
        ok = ok && fcntl(fd, F_SETLKW, &lock) == 0;
        _exit(ok ? 0 : 1);
    }
    close(ready[1]);
    char value;
    CHECK(child > 0 && read(ready[0], &value, 1) == 1, "socket lock waiter is ready");
    close(ready[0]);
    struct timespec start, now;
    clock_gettime(CLOCK_MONOTONIC, &start);
    int blocked = 0;
    do {
        blocked = child_is_sleeping(child);
        if (blocked) break;
        sched_yield();
        clock_gettime(CLOCK_MONOTONIC, &now);
    } while (now.tv_sec - start.tv_sec < 3);
    CHECK(blocked, "socket waiter actually parks before the owner releases its lock");
    lock.l_type = F_UNLCK;
    CHECK_RET(fcntl(fd, F_SETLK, &lock), 0, "release the socket lock and wake its waiter");
    int status = 0;
    CHECK(child > 0 && waitpid(child, &status, 0) == child && WIFEXITED(status) &&
          WEXITSTATUS(status) == 0, "blocking socket lock waiter makes progress");
}

static void test_socket_record_locks(void)
{
    int pair[2];
    int rc = socketpair(AF_UNIX, SOCK_DGRAM, 0, pair);
    CHECK_RET(rc, 0, "create a Unix socketpair for record locking");
    if (rc < 0)
        return;

    struct stat endpoints[2] = {{0}};
    CHECK_RET(fstat(pair[0], &endpoints[0]), 0, "stat first socketpair endpoint");
    CHECK_RET(fstat(pair[1], &endpoints[1]), 0, "stat second socketpair endpoint");
    CHECK(endpoints[0].st_ino != 0 && endpoints[1].st_ino != 0 &&
          endpoints[0].st_ino != endpoints[1].st_ino, "socketpair endpoint inodes differ");
    check_socket_identity(pair[0], endpoints[0].st_ino);
    check_socket_identity(pair[1], endpoints[1].st_ino);
    struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_CUR};
    rc = fcntl(pair[0], F_SETLKW, &lock);
    CHECK_RET(rc, 0, "F_SETLKW locks a Unix socket inode");
    if (rc == 0) {
        query_socket_lock_from_child(pair, 1);
        int duplicate = dup(pair[0]);
        CHECK(duplicate >= 0, "duplicate socket descriptor");
        if (duplicate >= 0) {
            check_socket_identity(duplicate, endpoints[0].st_ino);
            close(duplicate);
            query_socket_lock_from_child(pair, 0);
        }
    }
    check_blocked_socket_lock(pair[0]);
    close(pair[0]);
    close(pair[1]);
}

int parts_fcntl_lock(void)
{
    for (int round = 0; round < 3; round++)
        test_socket_record_locks();

    int fd;
    struct flock flk;

    /* PART 15: fcntl F_SETLK 写锁与 F_GETLK 查询 */

    create_temp_file_with_data(TMPFILE, "fcntl_lock_data");
    fd = openat(AT_FDCWD, TMPFILE, O_RDWR);
    CHECK(fd >= 0, "fcntl 文件锁测试: 打开文件");

    memset(&flk, 0, sizeof(flk));
    flk.l_type = F_WRLCK;
    flk.l_whence = SEEK_SET;
    flk.l_start = 0;
    flk.l_len = 100;
    flk.l_pid = 0;

    CHECK_RET(fcntl(fd, F_SETLK, &flk), 0, "fcntl F_SETLK(F_WRLCK) 设置写锁成功");

    struct flock flk_query;
    memset(&flk_query, 0, sizeof(flk_query));
    flk_query.l_type = F_WRLCK;
    flk_query.l_whence = SEEK_SET;
    flk_query.l_start = 0;
    flk_query.l_len = 100;

    CHECK_RET(fcntl(fd, F_GETLK, &flk_query), 0, "fcntl F_GETLK 查询锁状态");
    CHECK(flk_query.l_type == F_UNLCK, "F_GETLK: 同进程查询返回 F_UNLCK");

    flk.l_type = F_UNLCK;
    fcntl(fd, F_SETLK, &flk);

    int other_ofd = openat(AT_FDCWD, TMPFILE, O_RDWR);
    CHECK(other_ofd >= 0, "F_OFD_GETLK: 打开独立文件描述");
    if (other_ofd >= 0) {
        struct flock ofd_lock = {
            .l_type = F_WRLCK,
            .l_whence = SEEK_SET,
            .l_start = 200,
            .l_len = 100,
            .l_pid = 0,
        };
        CHECK_RET(syscall(SYS_fcntl, fd, F_OFD_SETLK, &ofd_lock), 0,
                  "F_OFD_SETLK: 建立独立 OFD 锁");
        struct flock ofd_query = ofd_lock;
        CHECK_RET(syscall(SYS_fcntl, other_ofd, F_OFD_GETLK, &ofd_query), 0,
                  "F_OFD_GETLK: 查询另一 OFD 的冲突");
        CHECK(ofd_query.l_type == F_WRLCK && ofd_query.l_pid == -1
              && ofd_query.l_start == 200 && ofd_query.l_len == 100,
              "F_OFD_GETLK: 返回冲突范围与 OFD 所有者");
        ofd_lock.l_type = F_UNLCK;
        CHECK_RET(syscall(SYS_fcntl, fd, F_OFD_SETLK, &ofd_lock), 0,
                  "F_OFD_SETLK: 解除 OFD 锁");

        ofd_lock.l_type = F_WRLCK;
        CHECK_RET(syscall(SYS_fcntl, fd, F_OFD_SETLK, &ofd_lock), 0,
                  "F_OFD_SETLK: 空状态重新加锁");
        int churned = 0;
        for (int i = 0; i < 64; i++) {
            char path[96];
            snprintf(path, sizeof(path), "/tmp/starry_fcntl_churn_%d", i);
            unlink(path);
            int temporary = open(path, O_RDWR | O_CREAT | O_EXCL, 0600);
            if (temporary < 0) {
                break;
            }
            struct flock churn = {
                .l_type = F_WRLCK,
                .l_whence = SEEK_SET,
                .l_len = 1,
            };
            int ok = syscall(SYS_fcntl, temporary, F_OFD_SETLK, &churn) == 0;
            churn.l_type = F_UNLCK;
            ok = ok && syscall(SYS_fcntl, temporary, F_OFD_SETLK, &churn) == 0;
            close(temporary);
            unlink(path);
            if (!ok) {
                break;
            }
            churned++;
        }
        CHECK(churned == 64, "F_OFD_SETLK: 独立 inode 空状态轮换成功");
        if (churned == 64) {
            ofd_query = ofd_lock;
            CHECK_RET(syscall(SYS_fcntl, other_ofd, F_OFD_GETLK, &ofd_query), 0,
                      "F_OFD_GETLK: 轮换后查询另一 OFD");
            CHECK(ofd_query.l_type == F_WRLCK && ofd_query.l_pid == -1,
                  "F_OFD_GETLK: 空状态淘汰不能丢失活动锁");
        }
        ofd_lock.l_type = F_UNLCK;
        CHECK_RET(syscall(SYS_fcntl, fd, F_OFD_SETLK, &ofd_lock), 0,
                  "F_OFD_SETLK: 清理重新建立的锁");
        close(other_ofd);
    }

    /* PART 16: fcntl F_SETLK 跨进程写锁冲突 */

    flk.l_type = F_WRLCK;
    CHECK_RET(fcntl(fd, F_SETLK, &flk), 0, "父进程: F_SETLK(F_WRLCK) 设置写锁");

    pid_t pid = fork();
    if (pid == 0) {
        int fd_child = openat(AT_FDCWD, TMPFILE, O_RDWR);
        if (fd_child >= 0) {
            struct flock flk_child;
            memset(&flk_child, 0, sizeof(flk_child));
            flk_child.l_type = F_WRLCK;
            flk_child.l_whence = SEEK_SET;
            flk_child.l_start = 0;
            flk_child.l_len = 100;

            errno = 0;
            int ret = fcntl(fd_child, F_SETLK, &flk_child);
            if (ret == -1 && (errno == EACCES || errno == EAGAIN)) {
                exit(0);
            } else {
                exit(1);
            }
            close(fd_child);
        }
        exit(1);
    } else if (pid > 0) {
        int status;
        waitpid(pid, &status, 0);
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "fcntl F_SETLK 跨进程冲突: 子进程正确检测到写锁冲突");
    }

    flk.l_type = F_UNLCK;
    fcntl(fd, F_SETLK, &flk);

    /* PART 17: fcntl F_SETLKW 阻塞等待 */

    pid = fork();
    if (pid == 0) {
        struct flock flk_child;
        memset(&flk_child, 0, sizeof(flk_child));
        flk_child.l_type = F_WRLCK;
        flk_child.l_whence = SEEK_SET;
        flk_child.l_start = 0;
        flk_child.l_len = 0;

        fcntl(fd, F_SETLKW, &flk_child);
        sleep(1);

        flk_child.l_type = F_UNLCK;
        fcntl(fd, F_SETLKW, &flk_child);
        exit(0);
    } else if (pid > 0) {
        sleep(1);

        struct flock flk_parent;
        memset(&flk_parent, 0, sizeof(flk_parent));
        flk_parent.l_type = F_WRLCK;
        flk_parent.l_whence = SEEK_SET;
        flk_parent.l_start = 0;
        flk_parent.l_len = 0;

        CHECK_RET(fcntl(fd, F_SETLKW, &flk_parent), 0, "F_SETLKW: 等待后成功获取锁");

        flk_parent.l_type = F_UNLCK;
        fcntl(fd, F_SETLK, &flk_parent);

        wait(NULL);
    }

    close(fd);

    return 0;
}
